//! VirtIO memory balloon that never blows up: the guest only tells which RAM it has no use for at
//! the moment ("free page reporting"), and the host takes it back until the guest writes there.

use crate::virtio::mmio::VirtioDevice;
use crate::virtio::queue::VirtQueue;
use ordovm_mem::GuestMemory;

const VIRTIO_ID_BALLOON: u32 = 5;
/// The guest reports free RAM.
const F_REPORTING: u64 = 1 << 5;
const INFLATE: usize = 0;
const DEFLATE: usize = 1;

#[derive(Default)]
pub struct VirtioBalloon;

impl VirtioDevice for VirtioBalloon {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BALLOON
    }

    // Without F_PAGE_POISON, a guest that relies on the content of free RAM does not report any.
    fn features(&self) -> u64 {
        F_REPORTING
    }

    /// Those to blow up and to let go, and the one for reports: drivers leave out the numbers of
    /// queues that the device does not have.
    fn queue_max_sizes(&self) -> &[u16] {
        &[64; 3]
    }

    /// The host wants no pages, and the guest writes that it has given none.
    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }

    fn process_queue(&mut self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        let mut any = false;
        while let Some(chain) = queue.pop(mem) {
            if ![INFLATE, DEFLATE].contains(&queue_idx) {
                for piece in chain.descriptors.iter().filter(|piece| piece.is_write_only()) {
                    // What is not RAM of the guest is not given back.
                    let _ = mem.give_back(piece.addr, piece.len as usize);
                }
            }
            queue.add_used(mem, chain.head_index, 0);
            any = true;
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::queue::VIRTQ_DESC_F_WRITE;

    #[test]
    fn only_reported_ram_is_given_back() {
        let mem = GuestMemory::new(1 << 20).unwrap();
        let mut queue = VirtQueue::new(64);
        (queue.ready, queue.desc_addr, queue.driver_addr, queue.device_addr) = (true, 0x1000, 0x2000, 0x3000);
        let report = |slot: u16, pieces: &[(u64, u32)]| {
            for (i, &(addr, len)) in pieces.iter().enumerate() {
                let at = 0x1000 + i as u64 * 16;
                let more = u16::from(i + 1 < pieces.len());
                mem.write_u64(at, addr).unwrap();
                mem.write_slice(at + 8, &len.to_le_bytes()).unwrap();
                mem.write_slice(at + 12, &(VIRTQ_DESC_F_WRITE | more).to_le_bytes()).unwrap();
                mem.write_slice(at + 14, &(i as u16 + 1).to_le_bytes()).unwrap();
            }
            mem.write_slice(0x2004 + u64::from(slot) * 2, &0u16.to_le_bytes()).unwrap();
            mem.write_slice(0x2002, &(slot + 1).to_le_bytes()).unwrap();
        };
        let full = |mem: &GuestMemory| (0x10..0x20).filter(|page| mem.read_u64(page << 12).unwrap() == 7).collect::<Vec<u64>>();
        for page in 0x10..0x20 {
            mem.write_u64(page << 12, 7).unwrap();
        }
        let mut balloon = VirtioBalloon;
        // Other queues are answered, too, but nothing happens.
        report(0, &[(0x10000, 0x1000)]);
        assert!(balloon.process_queue(INFLATE, &mut queue, &mem));
        assert_eq!(full(&mem).len(), 16);
        // Two pages, one and a half, and something that is not there.
        report(1, &[(0x11000, 0x2000), (0x14000, 0x1800), (0xFFFF_F000, 0x1000), (u64::MAX - 5, u32::MAX)]);
        assert!(balloon.process_queue(2, &mut queue, &mem));
        assert_eq!(full(&mem), [0x10, 0x13, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D, 0x1E, 0x1F]);
        assert_eq!(mem.read_u16(0x3002).unwrap(), 2);
        // It can be used again.
        mem.write_u64(0x11000, 7).unwrap();
        assert_eq!(full(&mem).len(), 14);
    }
}
