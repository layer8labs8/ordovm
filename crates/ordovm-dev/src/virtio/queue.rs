//! VirtIO 1.2 Split Virtqueue ring engine (descriptors, indirect tables, avail/used rings).

use ordovm_mem::GuestMemory;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{Ordering, fence};

pub const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2;
pub const VIRTQ_DESC_F_INDIRECT: u16 = 4;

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
    /// Gather all readable (device-read) descriptor bytes into a contiguous Vec.
    pub fn read_all(&self, mem: &GuestMemory) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for d in &self.descriptors {
            if !d.is_write_only() {
                if d.len as usize > mem.size() {
                    return None;
                }
                let start = out.len();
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
        }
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
        fence(Ordering::Acquire);
        let avail_idx = mem.read_u16(self.driver_addr + 2).ok()?;
        if avail_idx == self.next_avail {
            return None;
        }

        let ring_slot = self.next_avail % self.size;
        let head_index = mem.read_u16(self.driver_addr + 4 + (ring_slot as u64) * 2).ok()?;
        self.next_avail = self.next_avail.wrapping_add(1);

        let mut descriptors = Vec::new();
        let mut idx = head_index;
        let mut visited = 0u16;

        while visited < self.size {
            let desc = Self::read_desc(mem, self.desc_addr, idx)?;
            if desc.is_indirect() {
                let count = (desc.len / 16) as u16;
                let mut iidx = 0u16;
                let mut ivisited = 0u16;
                while ivisited < count {
                    let idesc = Self::read_desc(mem, desc.addr, iidx)?;
                    let has_next = idesc.has_next();
                    let inext = idesc.next;
                    descriptors.push(idesc);
                    ivisited += 1;
                    if !has_next {
                        break;
                    }
                    iidx = inext;
                }
                break;
            }
            let has_next = desc.has_next();
            let next = desc.next;
            descriptors.push(desc);
            visited += 1;
            if !has_next {
                break;
            }
            idx = next;
        }

        Some(DescriptorChain {
            head_index,
            descriptors,
        })
    }

    /// Publish a completed descriptor chain back to the driver's used ring.
    pub fn add_used(&mut self, mem: &GuestMemory, head_index: u16, written_len: u32) {
        if !self.ready || self.size == 0 {
            return;
        }
        let ring_slot = self.next_used % self.size;
        let elem_addr = self.device_addr + 4 + (ring_slot as u64) * 8;
        let _ = mem.write_u32(elem_addr, head_index as u32);
        let _ = mem.write_u32(elem_addr + 4, written_len);
        fence(Ordering::Release);
        self.next_used = self.next_used.wrapping_add(1);
        let _ = mem.write_u16(self.device_addr + 2, self.next_used);
        fence(Ordering::SeqCst);
    }
}
