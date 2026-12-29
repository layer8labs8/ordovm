//! VirtIO sound card: one stereo output, played by this computer.
//!
//! The guest hands over pieces of sound and takes each one back when it has been heard, which is
//! also how it learns the time.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use ordovm_mem::GuestMemory;

use crate::speaker::{Clock, Order};
use crate::virtio::mmio::{DeviceState, VirtioDevice};
use crate::virtio::queue::{DescriptorChain, VirtQueue};

const VIRTIO_ID_SOUND: u32 = 25;

const R_PCM_INFO: u32 = 0x0100;
const R_PCM_SET_PARAMS: u32 = 0x0101;
const R_PCM_PREPARE: u32 = 0x0102;
const R_PCM_RELEASE: u32 = 0x0103;
const R_PCM_START: u32 = 0x0104;
const R_PCM_STOP: u32 = 0x0105;
const S_OK: u32 = 0x8000;
const S_BAD_MSG: u32 = 0x8001;
const S_NOT_SUPP: u32 = 0x8002;

/// Signed 16 bit samples.
const FORMAT_S16: u8 = 5;
const RATES: [(u8, u32); 2] = [(6, 44_100), (7, 48_000)];

const CONTROL: usize = 0;
const PLAY: usize = 2;
/// Of one piece of sound. Linux sends some thousand.
const MAX_PIECE: usize = 1 << 20;
/// Linux only knows how far it is within its buffer. If the whole buffer comes back before it has
/// looked, nothing seems to have happened, and it waits forever.
const BETWEEN_PIECES: Duration = Duration::from_millis(5);

pub struct VirtioSnd {
    speaker: Sender<Order>,
    rate: u32,
    channels: u8,
    /// Pieces that have not been heard yet.
    pending: VecDeque<DescriptorChain>,
    /// How many of them went back since the last [`Self::fall_silent`], and how many may.
    returned: u64,
    clock: Arc<Clock>,
    /// Everything goes back at once, heard or not.
    give_back: bool,
    last_returned: Instant,
    /// The guest has prepared its stream, and lets it run.
    open: bool,
    playing: bool,
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

impl VirtioSnd {
    /// `speaker` plays, for example that of [`crate::speaker::start`].
    pub fn new(speaker: Sender<Order>) -> Self {
        Self {
            speaker,
            rate: 48_000,
            channels: 2,
            pending: VecDeque::new(),
            returned: 0,
            clock: Arc::default(),
            give_back: false,
            last_returned: Instant::now(),
            open: false,
            playing: false,
        }
    }

    fn tell(&self, order: Order) {
        // Without the thread of the speaker, the program is about to end.
        let _ = self.speaker.send(order);
    }

    fn fall_silent(&mut self) {
        self.tell(Order::Close);
        (self.returned, self.clock) = (0, Arc::default());
        (self.open, self.playing) = (false, false);
    }

    fn open(&mut self) {
        self.fall_silent();
        self.tell(Order::Open { rate: self.rate, channels: self.channels });
        self.open = true;
    }

    fn play(&mut self, on: bool) {
        self.tell(if on { Order::Start } else { Order::Stop });
        self.playing = on;
    }

    /// Take a piece of sound; it goes back to the guest when it has been heard.
    fn take(&mut self, chain: DescriptorChain, mem: &GuestMemory) {
        let mut sound = chain.read_all(mem).unwrap_or_default();
        // The number of the stream comes first; the only one is 0.
        sound.drain(..sound.len().min(4));
        sound.truncate(MAX_PIECE);
        self.pending.push_back(chain);
        self.tell(Order::Play { sound, clock: self.clock.clone() });
    }

    fn info() -> [u8; 32] {
        let mut info = [0; 32];
        info[8..16].copy_from_slice(&(1u64 << FORMAT_S16).to_le_bytes());
        let rates = RATES.iter().fold(0u64, |all, (bit, _)| all | 1 << bit);
        info[16..24].copy_from_slice(&rates.to_le_bytes());
        // An output with one or two channels.
        info[24..27].copy_from_slice(&[0, 1, 2]);
        info
    }

    fn control(&mut self, request: &[u8]) -> Vec<u8> {
        tracing::debug!("sound: {request:02x?}, {} pieces wait", self.pending.len());
        let status = |status: u32| status.to_le_bytes().to_vec();
        let (Some(code), Some(stream)) = (word(request, 0), word(request, 4)) else { return status(S_BAD_MSG) };
        if code == R_PCM_INFO {
            // Here the second word is the first stream of `count`.
            return match (stream, word(request, 8)) {
                (0, Some(1)) => [&status(S_OK)[..], &Self::info()].concat(),
                _ => status(S_BAD_MSG),
            };
        }
        if stream != 0 {
            return status(S_BAD_MSG);
        }
        match code {
            R_PCM_SET_PARAMS => {
                let Some(&[channels, format, rate, _]) = request.get(20..24) else { return status(S_BAD_MSG) };
                let Some((_, rate)) = RATES.iter().find(|(bit, _)| *bit == rate) else { return status(S_NOT_SUPP) };
                if format != FORMAT_S16 || !(1..=2).contains(&channels) {
                    return status(S_NOT_SUPP);
                }
                (self.rate, self.channels) = (*rate, channels);
            }
            R_PCM_PREPARE => self.open(),
            R_PCM_START => self.play(true),
            R_PCM_STOP => self.play(false),
            R_PCM_RELEASE => {
                self.fall_silent();
                self.give_back = true;
            }
            _ => return status(S_NOT_SUPP),
        }
        status(S_OK)
    }

    /// Returns the pieces that have been heard to the guest.
    fn return_heard(&mut self, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let heard = self.clock.heard.load(Ordering::Acquire);
        let behind = self.clock.behind.load(Ordering::Acquire);
        let mut any = false;
        while self.give_back || (!any && self.returned < heard && self.last_returned.elapsed() >= BETWEEN_PIECES) {
            let Some(chain) = self.pending.pop_front() else { break };
            self.returned += u64::from(!self.give_back);
            let written = chain.write_all(mem, &[S_OK, behind].map(u32::to_le_bytes).concat()).unwrap_or(0);
            queue.add_used(mem, chain.head_index, written);
            self.last_returned = Instant::now();
            any = true;
        }
        self.give_back = false;
        any
    }
}

impl VirtioDevice for VirtioSnd {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_SOUND
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        // Control, events, output, input.
        &[64, 64, 256, 64]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // virtio_snd_config: jacks, streams, channel maps (all u32)
        let config = [0u32, 1, 0].map(u32::to_le_bytes).concat();
        for (i, b) in data.iter_mut().enumerate() {
            *b = config.get(offset as usize + i).copied().unwrap_or(0);
        }
    }

    fn process_queue(&mut self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let mut used = false;
        match queue_idx {
            CONTROL => {
                while let Some(chain) = queue.pop(mem) {
                    let answer = self.control(&chain.read_all(mem).unwrap_or_default());
                    let written = chain.write_all(mem, &answer).unwrap_or(0);
                    queue.add_used(mem, chain.head_index, written);
                    used = true;
                }
            }
            PLAY => {
                while let Some(chain) = queue.pop(mem) {
                    self.take(chain, mem);
                }
            }
            // Buffers for events, which do not happen, and for recordings, which nobody can start.
            _ => {}
        }
        used
    }

    fn poll_host_events(&mut self, queues: &mut [VirtQueue], mem: &GuestMemory) -> bool {
        queues.get_mut(PLAY).is_some_and(|queue| self.return_heard(queue, mem))
    }

    fn one_by_one(&self) -> bool {
        !self.give_back
    }

    fn reset(&mut self) {
        self.fall_silent();
        self.pending.clear();
        self.give_back = false;
    }

    fn save_state(&self) -> DeviceState {
        DeviceState::Sound {
            rate: self.rate,
            channels: self.channels,
            open: self.open,
            playing: self.playing,
            give_back: self.give_back,
            pending: self.pending.iter().cloned().collect(),
        }
    }

    /// Goes on with the sound that was not over yet. The guest would wait for it forever.
    fn restore_state(&mut self, state: &DeviceState, mem: &GuestMemory) {
        self.reset();
        let DeviceState::Sound { rate, channels, open, playing, give_back, pending } = state else { return };
        (self.rate, self.channels) = (*rate, *channels);
        if *open {
            self.open();
        }
        for chain in pending {
            self.take(chain.clone(), mem);
        }
        if *playing {
            self.play(true);
        }
        self.give_back = *give_back;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn request(code: u32, rest: &[u32]) -> Vec<u8> {
        [&[code], rest].concat().iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn sound_goes_to_the_speaker_and_comes_back_when_it_was_heard() {
        let (speaker, orders) = mpsc::channel();
        let mut card = VirtioSnd::new(speaker);
        let mem = GuestMemory::new(1 << 20).unwrap();
        let ok = S_OK.to_le_bytes().to_vec();
        let info = card.control(&request(R_PCM_INFO, &[0, 1, 32]));
        assert_eq!((info.len(), &info[28..31]), (36, &[0, 1, 2][..]));
        let parameters = |rate: u8, format| [0, 19200, 4800, 0, u32::from_le_bytes([2, format, rate, 0])];
        assert_eq!(card.control(&request(R_PCM_SET_PARAMS, &parameters(6, 5))), ok);
        assert_ne!(card.control(&request(R_PCM_SET_PARAMS, &parameters(9, 5))), ok);
        assert_ne!(card.control(&request(R_PCM_SET_PARAMS, &parameters(6, 17))), ok);
        assert_eq!(card.control(&request(R_PCM_PREPARE, &[0])), ok);
        assert!(matches!(orders.try_recv(), Ok(Order::Close)));
        assert!(matches!(orders.try_recv(), Ok(Order::Open { rate: 44_100, channels: 2 })));

        // Three pieces of sound: a stream number with samples, and room for the answer.
        let (table, available, used) = (0x1000, 0x2000, 0x3000);
        let mut queue = VirtQueue::new(16);
        (queue.size, queue.ready) = (16, true);
        (queue.desc_addr, queue.driver_addr, queue.device_addr) = (table, available, used);
        for i in 0..3u16 {
            let (at, sound) = (0x8000 + u64::from(i) * 64, [0, 0, 0, 0, i as u8 + 1, 7, 8, 9]);
            mem.write_slice(at, &sound).unwrap();
            for (n, (addr, len, flags, next)) in [(at, 8u32, 1u16, i * 2 + 1), (at + 32, 8, 2, 0)].into_iter().enumerate() {
                let entry = [&addr.to_le_bytes()[..], &len.to_le_bytes(), &flags.to_le_bytes(), &next.to_le_bytes()];
                mem.write_slice(table + u64::from(i * 2 + n as u16) * 16, &entry.concat()).unwrap();
            }
            mem.write_slice(available + 4 + u64::from(i) * 2, &(i * 2).to_le_bytes()).unwrap();
        }
        mem.write_slice(available + 2, &3u16.to_le_bytes()).unwrap();
        assert!(!card.process_queue(PLAY, &mut queue, &mem));
        card.control(&request(R_PCM_START, &[0]));
        let mut clocks = Vec::new();
        for i in 1..=3 {
            let Ok(Order::Play { sound, clock }) = orders.try_recv() else { panic!("no sound") };
            assert_eq!(sound, [i, 7, 8, 9]);
            clocks.push(clock);
        }
        assert!(matches!(orders.try_recv(), Ok(Order::Start)));

        let returned = |mem: &GuestMemory| {
            let mut index = [0; 2];
            mem.read_slice(used + 2, &mut index).unwrap();
            u16::from_le_bytes(index)
        };
        let mut queues = [VirtQueue::new(1), VirtQueue::new(1), queue, VirtQueue::new(1)];
        assert!(!card.poll_host_events(&mut queues, &mem));
        // Even if two are over, they come back one after the other.
        clocks[0].heard.fetch_add(2, Ordering::Release);
        std::thread::sleep(BETWEEN_PIECES);
        assert!(card.poll_host_events(&mut queues, &mem) && !card.poll_host_events(&mut queues, &mem));
        assert_eq!(returned(&mem), 1);
        std::thread::sleep(BETWEEN_PIECES);
        assert!(card.poll_host_events(&mut queues, &mem));
        assert_eq!(returned(&mem), 2);
        let mut answer = [0; 4];
        mem.read_slice(0x8020, &mut answer).unwrap();
        assert_eq!(answer, S_OK.to_le_bytes());
        // Another card goes on where this one was.
        let saved = card.save_state();
        let (speaker, later) = mpsc::channel();
        let mut other = VirtioSnd::new(speaker);
        other.restore_state(&saved, &mem);
        assert!(matches!(later.try_recv(), Ok(Order::Close)));
        assert!(matches!(later.try_recv(), Ok(Order::Close)));
        assert!(matches!(later.try_recv(), Ok(Order::Open { rate: 44_100, channels: 2 })));
        assert!(matches!(later.try_recv(), Ok(Order::Play { sound, .. }) if sound == [3, 7, 8, 9]));
        assert!(matches!(later.try_recv(), Ok(Order::Start)));
        assert_eq!(other.save_state(), card.save_state());
        // The rest comes back when the guest stops, and what the speaker says later does not count.
        assert_eq!(card.control(&request(R_PCM_RELEASE, &[0])), ok);
        clocks[1].heard.fetch_add(1, Ordering::Release);
        assert!(card.poll_host_events(&mut queues, &mem) && !card.poll_host_events(&mut queues, &mem));
        assert_eq!((returned(&mem), card.returned), (3, 0));
        // Nonsense gets an answer, too.
        for nonsense in [vec![], request(R_PCM_START, &[4]), request(7, &[0]), request(R_PCM_SET_PARAMS, &[0])] {
            assert_ne!(card.control(&nonsense), ok);
        }
    }
}
