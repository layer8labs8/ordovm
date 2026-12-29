//! Unified PIO + MMIO device bus implementing `ordovm_hv::IoHandler`.

use crate::cmos::{CmosRtc, ResetSignal};
use crate::ioapic::{IoApic, IoApicState};
use crate::uart16550::{Uart16550, UartState};
use crate::virtio::balloon::VirtioBalloon;
use crate::virtio::blk::{DiskSignature, VirtioBlk};
use crate::virtio::layers::LayeredDisk;
use crate::virtio::console::VirtioConsole;
use crate::virtio::gpu::VirtioGpu;
use crate::virtio::input::VirtioInput;
use crate::virtio::cdrom::VirtioCdrom;
use crate::virtio::mmio::{DeviceState, VirtioMmioTransport, VirtioTransportState};
use crate::virtio::net::VirtioNet;
use crate::virtio::p9::Virtio9p;
use crate::virtio::snd::VirtioSnd;
use ordovm_hv::IoHandler;
use ordovm_mem::{GuestMemory, layout};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// What a balloon is called in snapshots.
const BALLOON: &str = "balloon";

/// Enum wrapper for all supported VirtIO-MMIO devices on the OrdoVM bus.
pub enum VirtioSlot {
    Blk(VirtioMmioTransport<VirtioBlk>),
    Console(VirtioMmioTransport<VirtioConsole>),
    Net(VirtioMmioTransport<VirtioNet>),
    Input(VirtioMmioTransport<VirtioInput>),
    Gpu(VirtioMmioTransport<VirtioGpu>),
    P9(VirtioMmioTransport<Virtio9p>),
    Snd(VirtioMmioTransport<VirtioSnd>),
    Cd(VirtioMmioTransport<VirtioCdrom>),
    Balloon(VirtioMmioTransport<VirtioBalloon>),
}

impl VirtioSlot {
    pub fn slot_index(&self) -> u32 {
        match self {
            Self::Blk(t) => t.slot,
            Self::Console(t) => t.slot,
            Self::Net(t) => t.slot,
            Self::Input(t) => t.slot,
            Self::Gpu(t) => t.slot,
            Self::P9(t) => t.slot,
            Self::Snd(t) => t.slot,
            Self::Cd(t) => t.slot,
            Self::Balloon(t) => t.slot,
        }
    }

    pub fn gsi(&self) -> u32 {
        match self {
            Self::Blk(t) => t.gsi,
            Self::Console(t) => t.gsi,
            Self::Net(t) => t.gsi,
            Self::Input(t) => t.gsi,
            Self::Gpu(t) => t.gsi,
            Self::P9(t) => t.gsi,
            Self::Snd(t) => t.gsi,
            Self::Cd(t) => t.gsi,
            Self::Balloon(t) => t.gsi,
        }
    }

    pub fn mmio_read(&self, offset: u64, data: &mut [u8]) {
        match self {
            Self::Blk(t) => t.mmio_read(offset, data),
            Self::Console(t) => t.mmio_read(offset, data),
            Self::Net(t) => t.mmio_read(offset, data),
            Self::Input(t) => t.mmio_read(offset, data),
            Self::Gpu(t) => t.mmio_read(offset, data),
            Self::P9(t) => t.mmio_read(offset, data),
            Self::Snd(t) => t.mmio_read(offset, data),
            Self::Cd(t) => t.mmio_read(offset, data),
            Self::Balloon(t) => t.mmio_read(offset, data),
        }
    }

    pub fn mmio_write(&mut self, offset: u64, data: &[u8], mem: &GuestMemory) {
        match self {
            Self::Blk(t) => t.mmio_write(offset, data, mem),
            Self::Console(t) => t.mmio_write(offset, data, mem),
            Self::Net(t) => t.mmio_write(offset, data, mem),
            Self::Input(t) => t.mmio_write(offset, data, mem),
            Self::Gpu(t) => t.mmio_write(offset, data, mem),
            Self::P9(t) => t.mmio_write(offset, data, mem),
            Self::Snd(t) => t.mmio_write(offset, data, mem),
            Self::Cd(t) => t.mmio_write(offset, data, mem),
            Self::Balloon(t) => t.mmio_write(offset, data, mem),
        }
    }

    pub fn poll_host(&mut self, mem: &GuestMemory) -> bool {
        match self {
            Self::Blk(t) => t.poll_host(mem),
            Self::Console(t) => t.poll_host(mem),
            Self::Net(t) => t.poll_host(mem),
            Self::Input(t) => t.poll_host(mem),
            Self::Gpu(t) => t.poll_host(mem),
            Self::P9(t) => t.poll_host(mem),
            Self::Snd(t) => t.poll_host(mem),
            Self::Cd(t) => t.poll_host(mem),
            Self::Balloon(t) => t.poll_host(mem),
        }
    }

    pub fn snapshot_transport(&self) -> VirtioTransportState {
        match self {
            Self::Blk(t) => t.snapshot_transport(),
            Self::Console(t) => t.snapshot_transport(),
            Self::Net(t) => t.snapshot_transport(),
            Self::Input(t) => t.snapshot_transport(),
            Self::Gpu(t) => t.snapshot_transport(),
            Self::P9(t) => t.snapshot_transport(),
            Self::Snd(t) => t.snapshot_transport(),
            Self::Cd(t) => t.snapshot_transport(),
            Self::Balloon(t) => t.snapshot_transport(),
        }
    }

    pub fn restore_transport(&mut self, state: &VirtioTransportState) {
        match self {
            Self::Blk(t) => t.restore_transport(state),
            Self::Console(t) => t.restore_transport(state),
            Self::Net(t) => t.restore_transport(state),
            Self::Input(t) => t.restore_transport(state),
            Self::Gpu(t) => t.restore_transport(state),
            Self::P9(t) => t.restore_transport(state),
            Self::Snd(t) => t.restore_transport(state),
            Self::Cd(t) => t.restore_transport(state),
            Self::Balloon(t) => t.restore_transport(state),
        }
    }

    pub fn save_device_state(&self) -> DeviceState {
        match self {
            Self::Blk(t) => t.save_device_state(),
            Self::Console(t) => t.save_device_state(),
            Self::Net(t) => t.save_device_state(),
            Self::Input(t) => t.save_device_state(),
            Self::Gpu(t) => t.save_device_state(),
            Self::P9(t) => t.save_device_state(),
            Self::Snd(t) => t.save_device_state(),
            Self::Cd(t) => t.save_device_state(),
            Self::Balloon(t) => t.save_device_state(),
        }
    }

    pub fn restore_device_state(&mut self, state: &DeviceState, mem: &GuestMemory) {
        match self {
            Self::Blk(t) => t.restore_device_state(state, mem),
            Self::Console(t) => t.restore_device_state(state, mem),
            Self::Net(t) => t.restore_device_state(state, mem),
            Self::Input(t) => t.restore_device_state(state, mem),
            Self::Gpu(t) => t.restore_device_state(state, mem),
            Self::P9(t) => t.restore_device_state(state, mem),
            Self::Snd(t) => t.restore_device_state(state, mem),
            Self::Cd(t) => t.restore_device_state(state, mem),
            Self::Balloon(t) => t.restore_device_state(state, mem),
        }
    }

    /// Stable description of this slot used to check snapshot/VM compatibility.
    pub fn signature(&self) -> SlotSignature {
        let (kind, disk) = match self {
            Self::Blk(t) => ("blk", Some(t.device.disk_signature())),
            Self::Console(_) => ("console", None),
            Self::Net(_) => ("net", None),
            Self::Input(_) => ("input", None),
            Self::Gpu(t) if t.device.is_accelerated() => ("gpu-3d", None),
            Self::Gpu(_) => ("gpu", None),
            Self::P9(_) => ("9p", None),
            Self::Snd(_) => ("snd", None),
            Self::Cd(_) => ("cd", None),
            Self::Balloon(_) => (BALLOON, None),
        };
        SlotSignature {
            slot: self.slot_index(),
            kind: kind.to_string(),
            disk,
        }
    }
}

/// Identity of one VirtIO slot recorded in snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotSignature {
    pub slot: u32,
    pub kind: String,
    pub disk: Option<DiskSignature>,
}

/// Complete serializable snapshot of all virtual hardware devices on `DeviceBus`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevicesSnapshot {
    pub uart: UartState,
    pub ioapic: IoApicState,
    pub virtio_transports: Vec<(u32, VirtioTransportState)>,
    /// CoW block overlays indexed by VirtIO slot index -> Vec<(sector, bytes)>.
    pub blk_overlays: Vec<(u32, Vec<(u64, Vec<u8>)>)>,
    /// Device-internal state per VirtIO slot (absent in snapshots from older builds).
    #[serde(default)]
    pub device_states: Vec<(u32, DeviceState)>,
    /// Slot layout at capture time (absent in snapshots from older builds).
    #[serde(default)]
    pub slots: Vec<SlotSignature>,
}

/// Complete OrdoVM virtual hardware bus routing guest PIO and MMIO accesses.
pub struct DeviceBus {
    pub mem: Arc<GuestMemory>,
    pub uart: Arc<Mutex<Uart16550>>,
    pub ioapic: Arc<Mutex<IoApic>>,
    pub cmos: CmosRtc,
    pub reset_signal: ResetSignal,
    pub virtio_slots: Vec<VirtioSlot>,
}

impl DeviceBus {
    pub fn new(
        mem: Arc<GuestMemory>,
        uart: Arc<Mutex<Uart16550>>,
        ioapic: Arc<Mutex<IoApic>>,
        reset_signal: ResetSignal,
    ) -> Self {
        Self {
            mem,
            uart,
            ioapic,
            cmos: CmosRtc::default(),
            reset_signal,
            virtio_slots: Vec::new(),
        }
    }

    pub fn add_virtio(&mut self, slot: VirtioSlot) {
        self.virtio_slots.push(slot);
    }

    /// Pump any pending async host inputs (VirtIO-Console RX, VirtIO-Input events) into guest rings.
    /// Hand waiting input, console and network data to the guest; `true` if there was any.
    pub fn poll_host_events(&mut self) -> bool {
        let mem = &self.mem;
        self.virtio_slots.iter_mut().fold(false, |worked, dev| dev.poll_host(mem) | worked)
    }

    /// Let the first disk go on with `disk`, which has the same content.
    pub fn switch_disk(&mut self, disk: LayeredDisk) {
        let mut disks = self.virtio_slots.iter_mut();
        if let Some(t) = disks.find_map(|slot| if let VirtioSlot::Blk(t) = slot { Some(t) } else { None }) {
            t.device.switch_disk(disk);
        }
    }

    /// See [`LayeredDisk::sync_at_the_end`].
    pub fn sync_disks_at_the_end(&mut self) {
        for slot in &mut self.virtio_slots {
            if let VirtioSlot::Blk(t) = slot {
                t.device.sync_at_the_end();
            }
        }
    }

    /// Let devices finish work that goes on while the guest stands still.
    pub fn quiesce(&mut self) {
        for dev in &mut self.virtio_slots {
            if let VirtioSlot::Gpu(t) = dev {
                t.quiesce(&self.mem);
            }
        }
    }

    /// Capture a complete snapshot of UART, IOAPIC, VirtIO rings, and VirtIO-Blk CoW overlays.
    pub fn snapshot(&self) -> DevicesSnapshot {
        let virtio_transports = self
            .virtio_slots
            .iter()
            .map(|s| (s.slot_index(), s.snapshot_transport()))
            .collect();

        let mut blk_overlays = Vec::new();
        for s in &self.virtio_slots {
            if let VirtioSlot::Blk(t) = s {
                let ov = t
                    .device
                    .snapshot_overlay()
                    .into_iter()
                    .map(|(sec, data)| (sec, data.to_vec()))
                    .collect();
                blk_overlays.push((t.slot, ov));
            }
        }

        DevicesSnapshot {
            uart: self.uart.lock().unwrap().snapshot(),
            ioapic: self.ioapic.lock().unwrap().snapshot(),
            virtio_transports,
            blk_overlays,
            device_states: self
                .virtio_slots
                .iter()
                .map(|s| (s.slot_index(), s.save_device_state()))
                .collect(),
            slots: self.slot_signatures(),
        }
    }

    /// Current VirtIO slot layout, including backing-disk identity.
    pub fn slot_signatures(&self) -> Vec<SlotSignature> {
        self.virtio_slots.iter().map(|s| s.signature()).collect()
    }

    /// Verify `snap` can be restored onto this bus without corrupting guest state.
    ///
    /// Snapshots from older builds carry no slot layout and are accepted as before.
    pub fn check_restore_compatible(&self, snap: &DevicesSnapshot) -> Result<(), String> {
        if snap.slots.is_empty() {
            return Ok(());
        }
        let mut current = self.slot_signatures();
        // Machines had none before. It is the last device, and a guest that has not met it does
        // not miss it.
        if current.len() == snap.slots.len() + 1 {
            current.pop_if(|last| last.kind == BALLOON);
        }
        if current.len() != snap.slots.len() {
            return Err(format!(
                "snapshot has {} VirtIO devices but this VM has {}",
                snap.slots.len(),
                current.len()
            ));
        }
        for (then, now) in snap.slots.iter().zip(&current) {
            if then.slot != now.slot || then.kind != now.kind {
                return Err(format!(
                    "VirtIO slot {} was `{}` in the snapshot but is `{}` now",
                    then.slot, then.kind, now.kind
                ));
            }
            if let (Some(d_then), Some(d_now)) = (&then.disk, &now.disk) {
                d_then.check_unchanged(d_now).map_err(|e| format!("slot {}: {e}", then.slot))?;
            }
        }
        Ok(())
    }

    /// Restore all virtual device states & CoW block overlays from a snapshot.
    pub fn restore(&mut self, snap: &DevicesSnapshot) {
        self.uart.lock().unwrap().restore(&snap.uart);
        self.ioapic.lock().unwrap().restore(&snap.ioapic);
        self.reset_signal.clear();

        for (slot_idx, state) in &snap.virtio_transports {
            if let Some(dev) = self.virtio_slots.iter_mut().find(|d| d.slot_index() == *slot_idx) {
                dev.restore_transport(state);
            }
        }
        for (slot_idx, sectors) in &snap.blk_overlays {
            if let Some(VirtioSlot::Blk(t)) =
                self.virtio_slots.iter_mut().find(|d| d.slot_index() == *slot_idx)
            {
                let mut map = HashMap::with_capacity(sectors.len());
                for (sec, bytes) in sectors {
                    if bytes.len() == 512 {
                        let mut arr = [0u8; 512];
                        arr.copy_from_slice(bytes);
                        map.insert(*sec, arr);
                    }
                }
                t.device.restore_overlay(map);
            }
        }
        let none = DeviceState::None;
        for dev in &mut self.virtio_slots {
            let idx = dev.slot_index();
            let state = snap
                .device_states
                .iter()
                .find(|(slot, _)| *slot == idx)
                .map(|(_, st)| st)
                .unwrap_or(&none);
            dev.restore_device_state(state, &self.mem);
        }
    }
}

impl IoHandler for DeviceBus {
    fn pio_read(&mut self, port: u16, data: &mut [u8]) {
        // COM1 UART: 0x3F8..=0x3FF
        if (layout::COM1_PORT_BASE..layout::COM1_PORT_BASE + 8).contains(&port) {
            let off = port - layout::COM1_PORT_BASE;
            let val = self.uart.lock().unwrap().pio_read(off);
            if !data.is_empty() {
                data[0] = val;
                for b in &mut data[1..] {
                    *b = 0;
                }
            }
            return;
        }
        // CMOS/RTC data port 0x71
        if port == 0x71 && !data.is_empty() {
            data[0] = self.cmos.read_data();
            return;
        }
        // i8042 status port 0x64 (not busy)
        if port == 0x64 && !data.is_empty() {
            data[0] = 0x00;
            return;
        }
        // ACPI HW-Reduced SLEEP_CONTROL_REG (0x604) / SLEEP_STATUS_REG (0x605) / RESET_REG (0x606)
        if (0x604..=0x606).contains(&port) {
            data.fill(0x00);
            return;
        }
        // Unmapped PIO reads return all-ones (standard x86 bus float behavior).
        data.fill(0xFF);
    }

    fn pio_write(&mut self, port: u16, data: &[u8]) {
        let first = data.first().copied().unwrap_or(0);
        // COM1 UART: 0x3F8..=0x3FF
        if (layout::COM1_PORT_BASE..layout::COM1_PORT_BASE + 8).contains(&port) {
            let off = port - layout::COM1_PORT_BASE;
            self.uart.lock().unwrap().pio_write(off, first);
            return;
        }
        // CMOS/RTC index port 0x70 and data port 0x71
        if port == 0x70 {
            self.cmos.write_index(first);
            return;
        }
        if port == 0x71 {
            self.cmos.write_data(first);
            return;
        }
        // Off: ACPI HW-Reduced SLEEP_CONTROL_REG (0x604, SLP_EN bit 5 = 0x20), debug exit (0xF4)
        if (port == 0x604 && (first & 0x20) != 0) || port == 0xF4 {
            self.reset_signal.trigger();
        }
        // Restart: ACPI RESET_REG (0x606), i8042 (0x64=0xFE), PCI reset (0xCF9 bit 2)
        if port == 0x606 || (port == 0x64 && first == 0xFE) || (port == 0xCF9 && (first & 0x04) != 0) {
            self.reset_signal.trigger_restart();
        }
    }

    fn mmio_read(&mut self, gpa: u64, data: &mut [u8]) {
        // IOAPIC: 0xFEC0_0000 .. +0x1000
        if (layout::IOAPIC_ADDR..layout::IOAPIC_ADDR + layout::IOAPIC_SIZE).contains(&gpa) {
            self.ioapic
                .lock()
                .unwrap()
                .mmio_read(gpa - layout::IOAPIC_ADDR, data);
            return;
        }
        // VirtIO-MMIO slots: 0xD000_0000 + slot * 0x1000
        if gpa >= layout::VIRTIO_MMIO_BASE {
            let rel = gpa - layout::VIRTIO_MMIO_BASE;
            let slot = (rel / layout::VIRTIO_MMIO_STRIDE) as u32;
            let off = rel % layout::VIRTIO_MMIO_STRIDE;
            if let Some(dev) = self.virtio_slots.iter().find(|d| d.slot_index() == slot) {
                dev.mmio_read(off, data);
                return;
            }
        }
        data.fill(0);
    }

    fn mmio_write(&mut self, gpa: u64, data: &[u8]) {
        // IOAPIC
        if (layout::IOAPIC_ADDR..layout::IOAPIC_ADDR + layout::IOAPIC_SIZE).contains(&gpa) {
            self.ioapic
                .lock()
                .unwrap()
                .mmio_write(gpa - layout::IOAPIC_ADDR, data);
            return;
        }
        // VirtIO-MMIO slots
        if gpa >= layout::VIRTIO_MMIO_BASE {
            let rel = gpa - layout::VIRTIO_MMIO_BASE;
            let slot = (rel / layout::VIRTIO_MMIO_STRIDE) as u32;
            let off = rel % layout::VIRTIO_MMIO_STRIDE;
            if let Some(dev) = self.virtio_slots.iter_mut().find(|d| d.slot_index() == slot) {
                dev.mmio_write(off, data, &self.mem);
            }
        }
    }

    fn apic_eoi(&mut self, vector: u8) {
        self.ioapic.lock().unwrap().handle_eoi(vector);
    }
}

/// Thread-safe `IoHandler` adapter allowing SMP multi-vCPU threads to share one `DeviceBus`.
#[derive(Clone)]
pub struct SharedDeviceBus {
    pub inner: Arc<Mutex<DeviceBus>>,
}

impl SharedDeviceBus {
    pub fn new(bus: DeviceBus) -> Self {
        Self {
            inner: Arc::new(Mutex::new(bus)),
        }
    }

    pub fn poll_host_events(&self) -> bool {
        self.inner.lock().unwrap().poll_host_events()
    }
}

impl IoHandler for SharedDeviceBus {
    fn pio_read(&mut self, port: u16, data: &mut [u8]) {
        self.inner.lock().unwrap().pio_read(port, data);
    }

    fn pio_write(&mut self, port: u16, data: &[u8]) {
        self.inner.lock().unwrap().pio_write(port, data);
    }

    fn mmio_read(&mut self, gpa: u64, data: &mut [u8]) {
        self.inner.lock().unwrap().mmio_read(gpa, data);
    }

    fn mmio_write(&mut self, gpa: u64, data: &[u8]) {
        self.inner.lock().unwrap().mmio_write(gpa, data);
    }

    fn apic_eoi(&mut self, vector: u8) {
        self.inner.lock().unwrap().apic_eoi(vector);
    }
}
