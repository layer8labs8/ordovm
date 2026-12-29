//! A CD drive with an ISO file in it: VirtIO-SCSI (`DeviceID = 8`) with one device behind it.
//!
//! Installers of Linux look for their medium in CD drives, so it cannot be a plain disk.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use ordovm_mem::GuestMemory;

use crate::virtio::mmio::VirtioDevice;
use crate::virtio::queue::{DescriptorChain, VirtQueue};

const VIRTIO_ID_SCSI: u32 = 8;
const SECTOR: u64 = 2048;

const CONTROL: usize = 0;
const REQUESTS: usize = 2;
const QUEUE_SIZE: u16 = 128;

/// Before what the guest sends: the unit, a tag, three bytes, and the command.
const COMMAND_AT: usize = 19;
const COMMAND_SIZE: usize = 32;
/// Before what the guest gets: 12 bytes, and the reason if something went wrong.
const SENSE_SIZE: usize = 96;
const ANSWER_SIZE: usize = 12 + SENSE_SIZE;

const S_OK: u8 = 0;
const S_BAD_TARGET: u8 = 3;
const CHECK_CONDITION: u8 = 2;

/// What went wrong, as a sense key and an additional code.
type Sense = (u8, u8);
const UNREADABLE: Sense = (3, 0x11);
const NO_SUCH_COMMAND: Sense = (5, 0x20);
const NO_SUCH_SECTOR: Sense = (5, 0x21);
const NO_SUCH_FIELD: Sense = (5, 0x24);

enum Answer {
    Bytes(Vec<u8>),
    Sectors { first: u64, count: u64 },
}

pub struct VirtioCdrom {
    iso: File,
    sectors: u64,
}

fn be16(command: &[u8], at: usize) -> u64 {
    u64::from(u16::from_be_bytes([command[at], command[at + 1]]))
}

fn be32(command: &[u8], at: usize) -> u64 {
    be16(command, at) << 16 | be16(command, at + 2)
}

/// Where a sector is on a CD, in minutes, seconds and frames.
fn position(sector: u32, in_time: bool) -> [u8; 4] {
    if !in_time {
        return sector.to_be_bytes();
    }
    let frames = u64::from(sector) + 150;
    [0, (frames / 75 / 60).min(255) as u8, (frames / 75 % 60) as u8, (frames % 75) as u8]
}

impl VirtioCdrom {
    pub fn open(iso: &Path) -> io::Result<Self> {
        let iso = File::open(iso)?;
        let sectors = iso.metadata()?.len().div_ceil(SECTOR);
        Ok(Self { iso, sectors })
    }

    fn last_sector(&self) -> u32 {
        self.sectors.saturating_sub(1).min(u32::MAX.into()) as u32
    }

    fn sectors(&self, first: u64, count: u64) -> Result<Answer, Sense> {
        if first + count > self.sectors {
            return Err(NO_SUCH_SECTOR);
        }
        Ok(Answer::Sectors { first, count })
    }

    /// `c` is a command, with zeros after its end.
    fn obey(&self, c: &[u8; COMMAND_SIZE]) -> Result<Answer, Sense> {
        let (mut answer, room) = match c[0] {
            // Is it ready, start and stop, keep the medium in, write everything, how fast to turn.
            0x00 | 0x1B | 0x1E | 0x35 | 0xBB => return Ok(Answer::Bytes(Vec::new())),
            0x08 => {
                let count = if c[4] == 0 { 256 } else { u64::from(c[4]) };
                return self.sectors(be32(c, 0) & 0x1F_FFFF, count);
            }
            0x28 => return self.sectors(be32(c, 2), be16(c, 7)),
            0xA8 => return self.sectors(be32(c, 2), be32(c, 6)),
            0x03 => (sense((0, 0)).to_vec(), u64::from(c[4])),
            0x12 if c[1] & 1 != 0 => return Err(NO_SUCH_FIELD),
            0x12 => {
                // A CD drive, whose medium can be taken out.
                let mut about = vec![5, 0x80, 5, 2, 31, 0, 0, 0];
                about.extend_from_slice(b"ORDOVM  ISO file        1.0 ");
                (about, be16(c, 3))
            }
            0x1A | 0x5A => {
                if !matches!(c[2] & 0x3F, 0x2A | 0x3F) {
                    return Err(NO_SUCH_FIELD);
                }
                // It reads CDs and DVDs, and has a tray.
                let page = [0x2A, 18, 0x3B, 0, 0x71, 0x60, 0x21, 0, 0x16, 0, 0, 0, 2, 0, 0x16, 0, 0, 0, 0, 0];
                let (head, room) = match c[0] {
                    0x1A => (vec![3 + page.len() as u8, 0, 0x80, 0], u64::from(c[4])),
                    _ => (vec![0, 6 + page.len() as u8, 0, 0x80, 0, 0, 0, 0], be16(c, 7)),
                };
                ([&head[..], &page].concat(), room)
            }
            0x25 => ([self.last_sector().to_be_bytes(), (SECTOR as u32).to_be_bytes()].concat(), 8),
            0x43 => (self.contents(c)?, be16(c, 7)),
            // A DVD that can only be read.
            0x46 => (vec![0, 0, 0, 12, 0, 0, 0, 0x10, 0, 0, 3, 4, 0, 0x10, 1, 0], be16(c, 7)),
            // Whether the medium was changed; it never is.
            0x4A if c[1] & 1 == 0 => return Err(NO_SUCH_FIELD),
            0x4A if c[4] & 0x10 == 0 => (vec![0, 2, 0x80, 0x10], be16(c, 7)),
            0x4A => (vec![0, 6, 4, 0x10, 0, 2, 0, 0], be16(c, 7)),
            0x51 => {
                // Complete, with one track.
                let mut about = vec![0; 34];
                about[..8].copy_from_slice(&[0, 32, 0x0E, 1, 1, 1, 1, 0x20]);
                (about, be16(c, 7))
            }
            0xA0 => (vec![0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], be32(c, 6)),
            _ => return Err(NO_SUCH_COMMAND),
        };
        answer.truncate(room as usize);
        Ok(Answer::Bytes(answer))
    }

    /// The table of contents: a single track with data.
    fn contents(&self, c: &[u8; COMMAND_SIZE]) -> Result<Vec<u8>, Sense> {
        let in_time = c[1] & 2 != 0;
        let track = |number: u8, sector: u32| [[0, 0x14, number, 0], position(sector, in_time)].concat();
        let tracks = match (c[2] & 0x0F, c[6]) {
            (0, 0 | 1) => [track(1, 0), track(0xAA, self.last_sector().saturating_add(1))].concat(),
            (0, 0xAA) => track(0xAA, self.last_sector().saturating_add(1)),
            (1, _) => track(1, 0),
            _ => return Err(NO_SUCH_FIELD),
        };
        Ok([&[0, 2 + tracks.len() as u8, 1, 1][..], &tracks].concat())
    }

    /// Put sectors where the guest wants them, and tell how many bytes that were.
    fn read(&mut self, first: u64, count: u64, places: &[(u64, u64)], mem: &GuestMemory) -> Result<u64, Sense> {
        const LARGEST: u64 = 256 << 10;
        let mut left = count * SECTOR;
        let mut done = 0;
        let mut buffer = Vec::new();
        self.iso.seek(SeekFrom::Start(first * SECTOR)).map_err(|_| UNREADABLE)?;
        for &(mut place, room) in places {
            let mut room = room.min(left);
            left -= room;
            while room > 0 {
                let part = room.min(LARGEST);
                buffer.clear();
                (&mut self.iso).take(part).read_to_end(&mut buffer).map_err(|_| UNREADABLE)?;
                // After the end of a file that is no whole number of sectors.
                buffer.resize(part as usize, 0);
                mem.write_slice(place, &buffer).map_err(|_| UNREADABLE)?;
                (place, room, done) = (place + part, room - part, done + part);
            }
        }
        Ok(done)
    }

    /// Returns how many bytes the guest got.
    fn request(&mut self, chain: &DescriptorChain, mem: &GuestMemory) -> Option<u32> {
        let mut head = [0; COMMAND_AT + COMMAND_SIZE];
        let mut have = 0;
        for d in chain.descriptors.iter().filter(|d| !d.is_write_only()) {
            let part = (d.len as usize).min(head.len() - have);
            mem.read_slice(d.addr, &mut head[have..have + part]).ok()?;
            have += part;
        }
        if have < head.len() {
            return None;
        }
        // What is left of the writable places after the answer is for data.
        let mut skip = ANSWER_SIZE as u64;
        let mut places = Vec::new();
        for d in chain.descriptors.iter().filter(|d| d.is_write_only()) {
            let skipped = skip.min(d.len.into());
            skip -= skipped;
            if u64::from(d.len) > skipped {
                places.push((d.addr.checked_add(skipped)?, u64::from(d.len) - skipped));
            }
        }
        if skip > 0 {
            return None;
        }
        let room: u64 = places.iter().map(|(_, room)| room).sum();
        let mut answer = [0; ANSWER_SIZE];
        // The one device is unit 0 of target 0. A list of the units may be asked of a unit of its own.
        let command: [u8; COMMAND_SIZE] = head[COMMAND_AT..].try_into().unwrap();
        let here = head[..2] == [1, 0] && head[2] & 0x3F == 0 && head[3] == 0;
        let done = if !here && !(command[0] == 0xA0 && head[0] == 0xC1) {
            answer[11] = S_BAD_TARGET;
            0
        } else {
            let done = self.obey(&command).and_then(|what| match what {
                Answer::Sectors { first, count } => self.read(first, count, &places, mem),
                Answer::Bytes(bytes) => {
                    let mut left = &bytes[..];
                    for &(place, room) in &places {
                        let (part, rest) = left.split_at(left.len().min(room as usize));
                        mem.write_slice(place, part).map_err(|_| UNREADABLE)?;
                        left = rest;
                    }
                    Ok((bytes.len() - left.len()) as u64)
                }
            });
            answer[11] = S_OK;
            done.unwrap_or_else(|why| {
                let why = sense(why);
                answer[..4].copy_from_slice(&(why.len() as u32).to_le_bytes());
                answer[10] = CHECK_CONDITION;
                answer[12..12 + why.len()].copy_from_slice(&why);
                0
            })
        };
        answer[4..8].copy_from_slice(&((room - done).min(u32::MAX.into()) as u32).to_le_bytes());
        chain.write_all(mem, &answer)?;
        Some((ANSWER_SIZE as u64 + done).min(u32::MAX.into()) as u32)
    }
}

fn sense((key, code): Sense) -> [u8; 18] {
    let mut sense = [0; 18];
    (sense[0], sense[2], sense[7], sense[12]) = (0x70, key, 10, code);
    sense
}

impl VirtioDevice for VirtioCdrom {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_SCSI
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE; 3]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // Queues for requests, pieces in one of them, 512 byte sectors in one of them, requests
        // at a time, size of an event, of the sense, of a command; one channel, target and unit.
        let words = [1, u32::from(QUEUE_SIZE) - 4, 0xFFFF, 32, 16, SENSE_SIZE as u32, COMMAND_SIZE as u32, 0, 0];
        let config: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        for (i, b) in data.iter_mut().enumerate() {
            *b = config.get(offset as usize + i).copied().unwrap_or(0);
        }
    }

    fn process_queue(&mut self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let mut any = false;
        // The guest leaves room for events in the third queue. There are none.
        while let Some(chain) = [CONTROL, REQUESTS].contains(&queue_idx).then(|| queue.pop(mem)).flatten() {
            let written = match queue_idx {
                // Requests are over before the guest can call them off: zeros say that this is done.
                CONTROL => chain.write_all(mem, &[0; 5]),
                _ => self.request(&chain, mem),
            };
            queue.add_used(mem, chain.head_index, written.unwrap_or(0));
            any = true;
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::queue::{Descriptor, VIRTQ_DESC_F_WRITE};

    struct Drive {
        cd: VirtioCdrom,
        mem: GuestMemory,
        path: std::path::PathBuf,
    }

    impl Drop for Drive {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    impl Drive {
        /// With three and a half sectors, filled with 1, 2, 3 and 4.
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("ordovm_cd_{name}_{}.iso", std::process::id()));
            let content: Vec<u8> = (0..7 * 1024).map(|i| (i / 2048) as u8 + 1).collect();
            std::fs::write(&path, content).unwrap();
            let cd = VirtioCdrom::open(&path).unwrap();
            Self { cd, mem: GuestMemory::new(1 << 20).unwrap(), path }
        }

        /// The status, the sense key with its code, the residual and the data of an answer.
        fn ask(&mut self, unit: [u8; 4], command: &[u8], room: u32) -> (u8, u8, Sense, u32, Vec<u8>) {
            let mut head = [0; COMMAND_AT + COMMAND_SIZE];
            head[..4].copy_from_slice(&unit);
            head[COMMAND_AT..COMMAND_AT + command.len()].copy_from_slice(command);
            self.mem.write_slice(0x1000, &head).unwrap();
            let part = |addr, len, flags| Descriptor { addr, len, flags, next: 0 };
            // The data in two places, of which the first is behind the answer.
            let first = room.min(100);
            let descriptors = vec![
                part(0x1000, head.len() as u32, 0),
                part(0x2000, ANSWER_SIZE as u32 + first, VIRTQ_DESC_F_WRITE),
                part(0x4000, room - first, VIRTQ_DESC_F_WRITE),
            ];
            let written = self.cd.request(&DescriptorChain { head_index: 0, descriptors }, &self.mem).unwrap();
            let mut answer = vec![0; ANSWER_SIZE + first as usize];
            self.mem.read_slice(0x2000, &mut answer).unwrap();
            let mut data = answer.split_off(ANSWER_SIZE);
            let mut rest = vec![0; (room - first) as usize];
            self.mem.read_slice(0x4000, &mut rest).unwrap();
            data.extend(rest);
            data.truncate(written as usize - ANSWER_SIZE);
            let residual = u32::from_le_bytes(answer[4..8].try_into().unwrap());
            (answer[11], answer[10], (answer[14], answer[24]), residual, data)
        }

        fn data(&mut self, command: &[u8], room: u32) -> Vec<u8> {
            let (response, status, _, residual, data) = self.ask([1, 0, 0x40, 0], command, room);
            assert_eq!((response, status), (S_OK, 0), "{command:x?}");
            assert_eq!(residual + data.len() as u32, room, "{command:x?}");
            data
        }
    }

    #[test]
    fn a_drive_with_a_disc_is_found() {
        let mut drive = Drive::new("found");
        let about = drive.data(&[0x12, 0, 0, 0, 96], 96);
        assert_eq!((about[0], about.len(), &about[8..14]), (5, 36, &b"ORDOVM"[..]));
        assert!(drive.data(&[0x00], 0).is_empty());
        assert_eq!(drive.data(&[0x25], 8), [0, 0, 0, 3, 0, 0, 8, 0]);
        assert_eq!(drive.data(&[0xA0, 0, 0, 0, 0, 0, 0, 0, 0, 16], 16)[3], 8);
        let contents = drive.data(&[0x43, 0, 0, 0, 0, 0, 0, 0, 20], 20);
        assert_eq!(contents, [0, 18, 1, 1, 0, 0x14, 1, 0, 0, 0, 0, 0, 0, 0x14, 0xAA, 0, 0, 0, 0, 4]);
        // The first sector is at two seconds.
        assert_eq!(drive.data(&[0x43, 2, 0, 0, 0, 0, 0, 0, 12], 12)[8..], [0, 0, 2, 0]);
        assert_eq!(drive.data(&[0x5A, 0, 0x2A, 0, 0, 0, 0, 0, 128], 128)[8], 0x2A);
        assert_eq!(drive.data(&[0x4A, 1, 0, 0, 0x10, 0, 0, 0, 8], 8)[5], 2);
    }

    #[test]
    fn sectors_are_read_and_nothing_behind_them() {
        let mut drive = Drive::new("read");
        let two = drive.data(&[0x28, 0, 0, 0, 0, 1, 0, 0, 2], 4096);
        assert!(two[..2048].iter().all(|&b| b == 2) && two[2048..].iter().all(|&b| b == 3));
        let last = drive.data(&[0xA8, 0, 0, 0, 0, 3, 0, 0, 0, 1], 2048);
        assert!(last[..1024].iter().all(|&b| b == 4) && last[1024..].iter().all(|&b| b == 0));
        // Less room than sectors.
        assert_eq!(drive.data(&[0x28, 0, 0, 0, 0, 0, 0, 0, 2], 512).len(), 512);
        let (_, status, why, ..) = drive.ask([1, 0, 0x40, 0], &[0x28, 0, 0, 0, 0, 3, 0, 0, 2], 4096);
        assert_eq!((status, why), (CHECK_CONDITION, NO_SUCH_SECTOR));
        let (_, status, why, ..) = drive.ask([1, 0, 0x40, 0], &[0x28, 0, 255, 255, 255, 255, 0, 255, 255], 512);
        assert_eq!((status, why), (CHECK_CONDITION, NO_SUCH_SECTOR));
    }

    #[test]
    fn nothing_else_is_there() {
        let mut drive = Drive::new("else");
        assert_eq!(drive.ask([1, 1, 0x40, 0], &[0x12, 0, 0, 0, 36], 36).0, S_BAD_TARGET);
        assert_eq!(drive.ask([1, 0, 0x40, 1], &[0x12, 0, 0, 0, 36], 36).0, S_BAD_TARGET);
        // It does not write.
        let (response, status, why, residual, _) = drive.ask([1, 0, 0x40, 0], &[0x2A, 0, 0, 0, 0, 0, 0, 0, 1], 0);
        assert_eq!((response, status, why, residual), (S_OK, CHECK_CONDITION, NO_SUCH_COMMAND, 0));
    }
}
