//! VirtIO 1.2 MMIO v2 transport (`MagicValue = 0x74726976`, `Version = 2`).

use crate::ioapic::IrqRouter;
use crate::virtio::queue::{DescriptorChain, VirtQueue};
use ordovm_mem::GuestMemory;
use serde::{Deserialize, Serialize};

pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
pub const VIRTIO_MMIO_VERSION: u32 = 2;
pub const VIRTIO_VENDOR_ORDOVM: u32 = 0x4F52_444F; // "ORDO"

/// Mandatory feature bit for VirtIO 1.0+ modern devices.
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

pub const VIRTIO_INT_USED_BUFFER: u32 = 1 << 0;
pub const VIRTIO_INT_CONFIG_CHANGE: u32 = 1 << 1;
const VIRTIO_STATUS_DRIVER_OK: u32 = 1 << 2;

/// Device-specific behavior plugged into a `VirtioMmioTransport`.
pub trait VirtioDevice: Send {
    fn device_id(&self) -> u32;
    fn features(&self) -> u64;
    fn queue_max_sizes(&self) -> &[u16];
    fn read_config(&self, offset: u64, data: &mut [u8]);
    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}
    /// Whether [`Self::read_config`] says something new since the last call.
    fn config_changed(&mut self) -> bool {
        false
    }
    /// Process newly available descriptors in `queue_idx`. Returns `true` if used ring updated.
    fn process_queue(&mut self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool;
    /// Optional periodic / host-driven pump (e.g., Console RX or Input events into queue 0).
    fn poll_host_events(&mut self, _queues: &mut [VirtQueue], _mem: &GuestMemory) -> bool {
        false
    }
    /// The guest is to see one thing after the other: nothing new until it has taken the last interrupt.
    fn one_by_one(&self) -> bool {
        false
    }
    fn reset(&mut self) {}
    /// Wait until nothing is under way any more, so that what [`Self::poll_host_events`] gives the
    /// guest afterwards is all there is.
    fn finish_work(&mut self) {}
    /// Capture device-internal state that must survive a snapshot restore.
    fn save_state(&self) -> DeviceState {
        DeviceState::None
    }
    /// Called after guest RAM was restored to a snapshot. `state` is what [`Self::save_state`]
    /// returned at capture time (`DeviceState::None` for older snapshots). Devices must also
    /// drop host-side state created after the snapshot that the restored guest knows nothing
    /// about (open connections, queued events, ...).
    fn restore_state(&mut self, _state: &DeviceState, _mem: &GuestMemory) {}
}

/// Device-internal state carried inside a VM snapshot, beyond the generic transport state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum DeviceState {
    #[default]
    None,
    /// VirtIO-9P fid table (fid -> path relative to the share root).
    P9 { fids: Vec<P9FidState> },
    /// VirtIO-GPU 2D resources; pixel data is re-read from restored guest RAM.
    Gpu {
        resources: Vec<GpuResourceState>,
        active_scanout: u32,
        /// Which part of it is on the screen; empty for all of it.
        #[serde(default)]
        part: crate::virtio::gpu::Rect,
        #[serde(default)]
        cursor: Option<crate::virtio::gpu::MouseCursor>,
        /// What the host's graphics card holds for the guest.
        #[serde(default)]
        graphics: Option<ordovm_gpu::virgl::Saved>,
    },
    /// Sound that the guest has handed over and not got back yet.
    Sound {
        rate: u32,
        channels: u8,
        /// Between "prepare" and "release".
        open: bool,
        playing: bool,
        give_back: bool,
        pending: Vec<DescriptorChain>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct P9FidState {
    pub fid: u32,
    /// Share-relative path using `/` separators (empty = share root).
    pub rel: String,
    /// `Some(writable)` when the fid had an open file handle.
    pub open: Option<bool>,
    /// Whether everything written goes to the end of the file.
    #[serde(default)]
    pub append: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuResourceState {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    /// Guest backing pages as `(gpa, len)`.
    pub backing: Vec<(u64, u32)>,
}

/// Serializable snapshot of a VirtIO-MMIO transport's state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtioTransportState {
    pub device_features_sel: u32,
    pub driver_features: u64,
    pub driver_features_sel: u32,
    pub queue_sel: u32,
    pub interrupt_status: u32,
    pub status: u32,
    pub config_generation: u32,
    pub queues: Vec<VirtQueue>,
}

/// Complete VirtIO-MMIO v2 transport wrapping any `VirtioDevice`.
pub struct VirtioMmioTransport<D: VirtioDevice> {
    pub device: D,
    pub slot: u32,
    pub gsi: u32,
    irq_router: Option<IrqRouter>,
    device_features_sel: u32,
    driver_features: u64,
    driver_features_sel: u32,
    queue_sel: u32,
    interrupt_status: u32,
    status: u32,
    config_generation: u32,
    queues: Vec<VirtQueue>,
}

impl<D: VirtioDevice> VirtioMmioTransport<D> {
    pub fn new(device: D, slot: u32, gsi: u32, irq_router: Option<IrqRouter>) -> Self {
        let queues = device
            .queue_max_sizes()
            .iter()
            .map(|&max_sz| VirtQueue::new(max_sz))
            .collect();
        Self {
            device,
            slot,
            gsi,
            irq_router,
            device_features_sel: 0,
            driver_features: 0,
            driver_features_sel: 0,
            queue_sel: 0,
            interrupt_status: 0,
            status: 0,
            config_generation: 0,
            queues,
        }
    }

    pub fn snapshot_transport(&self) -> VirtioTransportState {
        VirtioTransportState {
            device_features_sel: self.device_features_sel,
            driver_features: self.driver_features,
            driver_features_sel: self.driver_features_sel,
            queue_sel: self.queue_sel,
            interrupt_status: self.interrupt_status,
            status: self.status,
            config_generation: self.config_generation,
            queues: self.queues.clone(),
        }
    }

    pub fn restore_transport(&mut self, state: &VirtioTransportState) {
        self.device_features_sel = state.device_features_sel;
        self.driver_features = state.driver_features;
        self.driver_features_sel = state.driver_features_sel;
        self.queue_sel = state.queue_sel;
        self.interrupt_status = state.interrupt_status;
        self.status = state.status;
        self.config_generation = state.config_generation;
        self.queues = state.queues.clone();
    }

    pub fn save_device_state(&self) -> DeviceState {
        self.device.save_state()
    }

    pub fn restore_device_state(&mut self, state: &DeviceState, mem: &GuestMemory) {
        self.device.restore_state(state, mem);
    }

    fn raise_used_irq(&mut self) {
        self.interrupt_status |= VIRTIO_INT_USED_BUFFER;
        if let Some(router) = &self.irq_router {
            router.raise_gsi(self.gsi);
        }
    }

    /// Let the device finish what it was asked to do, and tell the guest.
    pub fn quiesce(&mut self, mem: &GuestMemory) {
        self.device.finish_work();
        self.poll_host(mem);
    }

    /// Pump any pending host-to-guest events (e.g. console RX or touch input) into the guest.
    /// `true` if the guest was given something.
    pub fn poll_host(&mut self, mem: &GuestMemory) -> bool {
        // Before that, no driver would hear of it.
        if self.status & VIRTIO_STATUS_DRIVER_OK != 0 && self.device.config_changed() {
            self.interrupt_status |= VIRTIO_INT_CONFIG_CHANGE;
            self.config_generation = self.config_generation.wrapping_add(1);
            if let Some(router) = &self.irq_router {
                router.raise_gsi(self.gsi);
            }
        }
        if self.interrupt_status != 0 && self.device.one_by_one() {
            return false;
        }
        let worked = self.device.poll_host_events(&mut self.queues, mem);
        if worked {
            self.raise_used_irq();
        }
        worked
    }

    fn reset(&mut self) {
        self.device_features_sel = 0;
        self.driver_features = 0;
        self.driver_features_sel = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        self.status = 0;
        for q in &mut self.queues {
            q.reset();
        }
        self.device.reset();
    }

    pub fn mmio_read(&self, offset: u64, data: &mut [u8]) {
        if offset >= 0x100 {
            self.device.read_config(offset - 0x100, data);
            return;
        }
        let val: u32 = match offset {
            0x000 => VIRTIO_MMIO_MAGIC,
            0x004 => VIRTIO_MMIO_VERSION,
            0x008 => self.device.device_id(),
            0x00C => VIRTIO_VENDOR_ORDOVM,
            0x010 => {
                let feats = self.device.features() | VIRTIO_F_VERSION_1;
                match self.device_features_sel {
                    0 => feats as u32,
                    1 => (feats >> 32) as u32,
                    _ => 0,
                }
            }
            0x034 => self
                .queues
                .get(self.queue_sel as usize)
                .map(|q| q.max_size as u32)
                .unwrap_or(0),
            0x044 => self
                .queues
                .get(self.queue_sel as usize)
                .map(|q| u32::from(q.ready))
                .unwrap_or(0),
            0x060 => self.interrupt_status,
            0x070 => self.status,
            // SHMLenLow/High and SHMBaseLow/High: OrdoVM devices expose no shared memory
            // regions, which the spec (4.2.2) encodes as an all-ones length. Returning 0 made
            // Linux virtio-gpu try to reserve a zero-sized region at 0 and fail with -EBUSY.
            0x0B0 | 0x0B4 | 0x0B8 | 0x0BC => u32::MAX,
            0x0FC => self.config_generation,
            _ => 0,
        };
        let bytes = val.to_le_bytes();
        let n = data.len().min(4);
        data[..n].copy_from_slice(&bytes[..n]);
    }

    pub fn mmio_write(&mut self, offset: u64, data: &[u8], mem: &GuestMemory) {
        if offset >= 0x100 {
            self.device.write_config(offset - 0x100, data);
            return;
        }
        let mut bytes = [0u8; 4];
        let n = data.len().min(4);
        bytes[..n].copy_from_slice(&data[..n]);
        let val = u32::from_le_bytes(bytes);

        match offset {
            0x014 => self.device_features_sel = val,
            0x020 => match self.driver_features_sel {
                0 => {
                    self.driver_features =
                        (self.driver_features & 0xFFFF_FFFF_0000_0000) | (val as u64);
                }
                1 => {
                    self.driver_features =
                        (self.driver_features & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
                }
                _ => {}
            },
            0x024 => self.driver_features_sel = val,
            0x030 => self.queue_sel = val,
            0x038 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.size = (val as u16).min(q.max_size);
                }
            }
            0x044 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.ready = val != 0;
                }
            }
            0x050 => {
                let q_idx = val as usize;
                if let Some(q) = self.queues.get_mut(q_idx) {
                    q.take_what_is_there(mem);
                    let worked = self.device.process_queue(q_idx, q, mem);
                    q.take_everything();
                    if worked {
                        self.raise_used_irq();
                    }
                }
            }
            0x064 => {
                self.interrupt_status &= !val;
            }
            0x070 => {
                if val == 0 {
                    self.reset();
                } else {
                    self.status = val;
                }
            }
            0x080 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.desc_addr = (q.desc_addr & 0xFFFF_FFFF_0000_0000) | (val as u64);
                }
            }
            0x084 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.desc_addr = (q.desc_addr & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
                }
            }
            0x090 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.driver_addr = (q.driver_addr & 0xFFFF_FFFF_0000_0000) | (val as u64);
                }
            }
            0x094 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.driver_addr = (q.driver_addr & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
                }
            }
            0x0A0 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.device_addr = (q.device_addr & 0xFFFF_FFFF_0000_0000) | (val as u64);
                }
            }
            0x0A4 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.device_addr = (q.device_addr & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
                }
            }
            _ => {}
        }
    }
}
