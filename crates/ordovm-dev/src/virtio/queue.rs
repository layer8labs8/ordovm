//! VirtIO 1.2 Split Virtqueue ring engine (descriptors, indirect tables, avail/used rings).

use ordovm_mem::GuestMemory;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{Ordering, fence};

pub const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2;
pub const VIRTQ_DESC_F_INDIRECT: u16 = 4;

/// The device takes chains that are in tables of their own.
pub const VIRTIO_F_INDIRECT_DESC: u64 = 1 << 28;

/// Linux makes chains in tables of their own that are longer than the queue: one descriptor for
/// every page of a list of pages, which itself says where the memory of a large picture is.
const LONGEST_CHAIN: usize = 4096;

/// More than any command to a device has. What is read from and written to disks is not copied as
/// one piece.
const LARGEST_MESSAGE: usize = 64 << 20;

/// A single decoded VirtIO descriptor entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl Descriptor {
    #[inline]
    pub const fn is_write_only(self) -> bool {
        (self.flags & VIRTQ_DESC_F_WRITE) != 0
    }

    #[inline]
    pub const fn has_next(self) -> bool {
        (self.flags & VIRTQ_DESC_F_NEXT) != 0
    }

    #[inline]
    pub const fn is_indirect(self) -> bool {
        (self.flags & VIRTQ_DESC_F_INDIRECT) != 0
    }
}

/// Complete chain of descriptors popped from the available ring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescriptorChain {
    pub head_index: u16,
    pub descriptors: Vec<Descriptor>,
}

impl DescriptorChain {
    /// The first readable bytes, at most `most`.
    pub fn read_first(&self, mem: &GuestMemory, most: usize) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for d in self.descriptors.iter().filter(|d| !d.is_write_only()) {
            let start = out.len();
            out.resize(start + (d.len as usize).min(most - start), 0);
            mem.read_slice(d.addr, &mut out[start..]).ok()?;
        }
        Some(out)
    }

    /// Gather all readable (device-read) descriptor bytes into a contiguous Vec.
    pub fn read_all(&self, mem: &GuestMemory) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for d in &self.descriptors {
            if !d.is_write_only() {
                let start = out.len();
                if d.len as usize > LARGEST_MESSAGE.min(mem.size()) - start {
                    return None;
                }
                out.resize(start + d.len as usize, 0);
                mem.read_slice(d.addr, &mut out[start..]).ok()?;
            }
        }
        Some(out)
    }

    /// Scatter `data` across all writable (device-write) descriptors. Returns bytes written.
    pub fn write_all(&self, mem: &GuestMemory, data: &[u8]) -> Option<u32> {
        let mut offset = 0usize;
        for d in &self.descriptors {
            if d.is_write_only() {
                let avail = d.len as usize;
                let to_write = (data.len() - offset).min(avail);
                if to_write > 0 {
                    mem.write_slice(d.addr, &data[offset..offset + to_write]).ok()?;
                    offset += to_write;
                }
                if offset == data.len() {
                    break;
                }
            }
        }
        Some(offset as u32)
    }
}

/// Serializable Split VirtQueue state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtQueue {
    pub max_size: u16,
    pub size: u16,
    pub ready: bool,
    pub desc_addr: u64,
    pub driver_addr: u64,
    pub device_addr: u64,
    pub next_avail: u16,
    pub next_used: u16,
    /// Up to where the chains are taken while a notification is answered. Another processor of the
    /// guest could go on adding some, and nobody else would ever get to the devices.
    #[serde(skip)]
    until: Option<u16>,
}

impl VirtQueue {
    pub fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            ready: false,
            desc_addr: 0,
            driver_addr: 0,
            device_addr: 0,
            next_avail: 0,
            next_used: 0,
            until: None,
        }
    }

    /// From now on, [`Self::pop`] gives only the chains that are there already. The driver notifies
    /// the device of all that come later.
    pub fn take_what_is_there(&mut self, mem: &GuestMemory) {
        self.until = mem.read_u16(self.driver_addr.wrapping_add(2)).ok();
    }

    pub fn take_everything(&mut self) {
        self.until = None;
    }

    /// Let the chain that [`Self::pop`] gave last be the next one again.
    pub fn put_back(&mut self) {
        self.next_avail = self.next_avail.wrapping_sub(1);
    }

    pub fn reset(&mut self) {
        self.size = self.max_size;
        self.ready = false;
        self.desc_addr = 0;
        self.driver_addr = 0;
        self.device_addr = 0;
        self.next_avail = 0;
        self.next_used = 0;
    }

    fn read_desc(mem: &GuestMemory, table_addr: u64, idx: u16) -> Option<Descriptor> {
        let base = table_addr.checked_add((idx as u64) * 16)?;
        let addr = mem.read_u64(base).ok()?;
        let len = mem.read_u32(base + 8).ok()?;
        let flags = mem.read_u16(base + 12).ok()?;
        let next = mem.read_u16(base + 14).ok()?;
        Some(Descriptor {
            addr,
            len,
            flags,
            next,
        })
    }

    /// Pop the next available descriptor chain if the driver has published one.
    pub fn pop(&mut self, mem: &GuestMemory) -> Option<DescriptorChain> {
        if !self.ready || self.size == 0 || !self.size.is_power_of_two() {
            return None;
        }
        // No more chains are out than fit in the queue, however often the driver says that there are
        // new ones: each of them is kept somewhere until it is answered.
        if self.next_avail.wrapping_sub(self.next_used) >= self.size {
            return None;
        }
        fence(Ordering::Acquire);
        let avail_idx = match self.until {
            Some(until) => until,
            None => mem.read_u16(self.driver_addr.wrapping_add(2)).ok()?,
        };
        // There is room for `size` chains, so a driver never has more of them waiting.
        let waiting = avail_idx.wrapping_sub(self.next_avail);
        if waiting == 0 || waiting > self.size {
            return None;
        }

        let ring_slot = self.next_avail % self.size;
        let head_index = mem.read_u16(self.driver_addr.wrapping_add(4 + (ring_slot as u64) * 2)).ok()?;
        self.next_avail = self.next_avail.wrapping_add(1);
        let descriptors = self.chain(mem, head_index)?;
        Some(DescriptorChain { head_index, descriptors })
    }

    /// The descriptors from `head` on; `None` if they are not what a driver may write.
    fn chain(&self, mem: &GuestMemory, head: u16) -> Option<Vec<Descriptor>> {
        let (mut table, mut entries, mut index) = (self.desc_addr, u32::from(self.size), head);
        let (mut longest, mut indirect) = (usize::from(self.size), false);
        let mut room = mem.size().min(u32::MAX as usize);
        let mut descriptors = Vec::new();
        loop {
            if u32::from(index) >= entries {
                return None;
            }
            let desc = Self::read_desc(mem, table, index)?;
            if desc.is_indirect() && !indirect {
                (table, entries, index) = (desc.addr, desc.len / 16, 0);
                (longest, indirect) = (LONGEST_CHAIN, true);
                continue;
            }
            room = room.checked_sub(desc.len as usize)?;
            descriptors.push(desc);
            if !desc.has_next() {
                return Some(descriptors);
            }
            if descriptors.len() >= longest {
                return None;
            }
            index = desc.next;
        }
    }

    /// Publish a completed descriptor chain back to the driver's used ring.
    pub fn add_used(&mut self, mem: &GuestMemory, head_index: u16, written_len: u32) {
        if !self.ready || self.size == 0 {
            return;
        }
        let ring_slot = self.next_used % self.size;
        let elem_addr = self.device_addr.wrapping_add(4 + (ring_slot as u64) * 8);
        let _ = mem.write_u32(elem_addr, head_index as u32);
        let _ = mem.write_u32(elem_addr.wrapping_add(4), written_len);
        fence(Ordering::Release);
        self.next_used = self.next_used.wrapping_add(1);
        let _ = mem.write_u16(self.device_addr.wrapping_add(2), self.next_used);
        fence(Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: u64 = 0x1000;
    const AVAILABLE: u64 = 0x2000;
    const LIST: u64 = 0x10000;

    fn queue() -> (VirtQueue, GuestMemory) {
        let mut queue = VirtQueue::new(4);
        (queue.ready, queue.desc_addr, queue.driver_addr, queue.device_addr) = (true, TABLE, AVAILABLE, 0x3000);
        (queue, GuestMemory::with_mib(2).unwrap())
    }

    fn describe(mem: &GuestMemory, table: u64, index: u16, (addr, len, flags, next): (u64, u32, u16, u16)) {
        let at = table + u64::from(index) * 16;
        mem.write_u64(at, addr).unwrap();
        mem.write_u32(at + 8, len).unwrap();
        mem.write_u16(at + 12, flags).unwrap();
        mem.write_u16(at + 14, next).unwrap();
    }

    /// Offer the chain that begins with the first descriptor.
    fn offer(queue: &mut VirtQueue, mem: &GuestMemory) -> Option<DescriptorChain> {
        mem.write_u16(AVAILABLE + 4 + u64::from(queue.next_avail % 4) * 2, 0).unwrap();
        mem.write_u16(AVAILABLE + 2, queue.next_avail.wrapping_add(1)).unwrap();
        // Those before are answered.
        queue.next_used = queue.next_avail;
        queue.pop(mem)
    }

    #[test]
    fn chains_are_as_long_as_drivers_make_them() {
        let (mut queue, mem) = queue();
        // As long as the queue, and then in a circle.
        (0..4).for_each(|i| describe(&mem, TABLE, i, (0x8000, 16, VIRTQ_DESC_F_NEXT * u16::from(i < 3), i + 1)));
        assert_eq!(offer(&mut queue, &mem).unwrap().read_all(&mem).unwrap().len(), 64);
        describe(&mem, TABLE, 3, (0x8000, 16, VIRTQ_DESC_F_NEXT, 0));
        assert_eq!(offer(&mut queue, &mem), None);
        // The next one is not in the table.
        describe(&mem, TABLE, 0, (0x8000, 16, VIRTQ_DESC_F_NEXT, 4));
        assert_eq!(offer(&mut queue, &mem), None);

        // A table of its own may be longer than the queue.
        let list = |entries: u32| describe(&mem, TABLE, 0, (LIST, entries * 16, VIRTQ_DESC_F_INDIRECT, 0));
        for i in 0..5000 {
            describe(&mem, LIST, i, (0x8000, 16, VIRTQ_DESC_F_NEXT, i + 1));
        }
        describe(&mem, LIST, 999, (0x8000, 16, 0, 0));
        list(1000);
        assert_eq!(offer(&mut queue, &mem).unwrap().descriptors.len(), 1000);
        list(999);
        assert_eq!(offer(&mut queue, &mem), None);
        describe(&mem, LIST, 999, (0x8000, 16, VIRTQ_DESC_F_NEXT, 1000));
        list(5000);
        assert_eq!(offer(&mut queue, &mem), None);
    }

    #[test]
    fn a_chain_does_not_describe_more_than_there_is() {
        let (mut queue, mem) = queue();
        describe(&mem, TABLE, 0, (0, 1 << 20, VIRTQ_DESC_F_NEXT, 1));
        describe(&mem, TABLE, 1, (0, 1 << 20, 0, 0));
        assert_eq!(offer(&mut queue, &mem).unwrap().read_all(&mem).unwrap().len(), 2 << 20);
        describe(&mem, TABLE, 1, (0, (1 << 20) + 1, 0, 0));
        assert_eq!(offer(&mut queue, &mem), None);
        describe(&mem, TABLE, 1, (0, u32::MAX, 0, 0));
        assert_eq!(offer(&mut queue, &mem), None);
    }

    #[test]
    fn no_more_chains_wait_than_fit_in_the_queue() {
        let (mut queue, mem) = queue();
        describe(&mem, TABLE, 0, (0x8000, 16, 0, 0));
        (queue.next_avail, queue.next_used) = (u16::MAX - 1, u16::MAX - 1);
        // Four, across the end of the numbers.
        mem.write_u16(AVAILABLE + 2, 2).unwrap();
        assert_eq!(std::iter::from_fn(|| queue.pop(&mem)).count(), 4);
        // Not one more before one of them is answered.
        mem.write_u16(AVAILABLE + 2, 6).unwrap();
        assert_eq!(queue.pop(&mem), None);
        queue.add_used(&mem, 0, 0);
        assert_eq!(std::iter::from_fn(|| queue.pop(&mem)).count(), 1);
        queue.next_used = 2;
        queue.next_avail = 2;
        mem.write_u16(AVAILABLE + 2, 7).unwrap();
        assert_eq!(queue.pop(&mem), None);
        assert_eq!(queue.next_avail, 2);
    }
}
