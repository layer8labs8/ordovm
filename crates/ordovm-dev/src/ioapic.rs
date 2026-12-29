//! 24-pin Intel 82093AA IOAPIC MMIO emulation (`0xFEC0_0000`) routing GSIs directly
//! into the hypervisor's in-kernel Local APIC (`WHvRequestInterrupt` / KVM IRQ).

use ordovm_hv::VmControl;
use ordovm_hv::regs::InterruptRequest;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use tracing::trace;

pub const IOAPIC_NUM_PINS: usize = 24;

const IOREGSEL: u64 = 0x00;
const IOWIN: u64 = 0x10;
const IOAPIC_EOI: u64 = 0x40;

const REG_ID: u32 = 0x00;
const REG_VER: u32 = 0x01;
const REG_ARB: u32 = 0x02;
const REG_REDTBL_BASE: u32 = 0x10;

/// Serializable snapshot of IOAPIC register state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IoApicState {
    pub id: u32,
    pub reg_sel: u32,
    pub redtbl: Vec<u64>,
}

/// Emulated 24-pin IOAPIC device.
pub struct IoApic {
    id: u32,
    reg_sel: u32,
    /// Redirection table entries (default masked: bit 16 = 1).
    redtbl: [u64; IOAPIC_NUM_PINS],
    vm_control: Arc<dyn VmControl>,
}

impl IoApic {
    pub fn new(vm_control: Arc<dyn VmControl>) -> Self {
        Self {
            id: 0,
            reg_sel: 0,
            redtbl: [1u64 << 16; IOAPIC_NUM_PINS], // all pins masked at power-on
            vm_control,
        }
    }

    pub fn snapshot(&self) -> IoApicState {
        IoApicState {
            id: self.id,
            reg_sel: self.reg_sel,
            redtbl: self.redtbl.to_vec(),
        }
    }

    pub fn restore(&mut self, state: &IoApicState) {
        self.id = state.id;
        self.reg_sel = state.reg_sel;
        for (i, &val) in state.redtbl.iter().take(IOAPIC_NUM_PINS).enumerate() {
            self.redtbl[i] = val;
        }
    }

    pub fn mmio_read(&self, offset: u64, data: &mut [u8]) {
        let val: u32 = match offset {
            IOREGSEL => self.reg_sel,
            IOWIN => self.read_selected_reg(),
            _ => 0,
        };
        let bytes = val.to_le_bytes();
        let n = data.len().min(4);
        data[..n].copy_from_slice(&bytes[..n]);
    }

    pub fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let mut bytes = [0u8; 4];
        let n = data.len().min(4);
        bytes[..n].copy_from_slice(&data[..n]);
        let val = u32::from_le_bytes(bytes);

        match offset {
            IOREGSEL => self.reg_sel = val,
            IOWIN => self.write_selected_reg(val),
            IOAPIC_EOI => self.handle_eoi((val & 0xFF) as u8),
            _ => {}
        }
    }

    /// Clear Remote IRR (bit 14) on every pin routed to `vector`.
    ///
    /// Called for both the IOAPIC EOI register and Local APIC EOI broadcasts
    /// (hypervisor `ApicEoi` exits), matching real 82093AA behavior.
    pub fn handle_eoi(&mut self, vector: u8) {
        for entry in &mut self.redtbl {
            if (*entry & 0xFF) == vector as u64 {
                *entry &= !(1u64 << 14);
            }
        }
    }

    /// Whether Remote IRR is currently set on `pin` (test/diagnostic helper).
    pub fn remote_irr(&self, pin: usize) -> bool {
        self.redtbl.get(pin).is_some_and(|e| (e & (1u64 << 14)) != 0)
    }

    fn read_selected_reg(&self) -> u32 {
        match self.reg_sel {
            REG_ID => (self.id & 0x0F) << 24,
            // Version 0x20 (supports EOI register), Max Redirection Entry = 23 (24 pins)
            REG_VER => ((IOAPIC_NUM_PINS as u32 - 1) << 16) | 0x20,
            REG_ARB => (self.id & 0x0F) << 24,
            r if r >= REG_REDTBL_BASE && r < REG_REDTBL_BASE + (IOAPIC_NUM_PINS as u32) * 2 => {
                let idx = ((r - REG_REDTBL_BASE) / 2) as usize;
                if (r - REG_REDTBL_BASE) % 2 == 0 {
                    self.redtbl[idx] as u32
                } else {
                    (self.redtbl[idx] >> 32) as u32
                }
            }
            _ => 0,
        }
    }

    fn write_selected_reg(&mut self, val: u32) {
        match self.reg_sel {
            REG_ID => self.id = (val >> 24) & 0x0F,
            r if r >= REG_REDTBL_BASE && r < REG_REDTBL_BASE + (IOAPIC_NUM_PINS as u32) * 2 => {
                let idx = ((r - REG_REDTBL_BASE) / 2) as usize;
                if (r - REG_REDTBL_BASE) % 2 == 0 {
                    // Low 32 bits (preserve read-only DeliveryStatus bit 12 and RemoteIRR bit 14).
                    let ro_mask = (1u64 << 12) | (1u64 << 14);
                    let kept = self.redtbl[idx] & ro_mask;
                    self.redtbl[idx] =
                        (self.redtbl[idx] & 0xFFFF_FFFF_0000_0000) | ((val as u64) & !ro_mask) | kept;
                } else {
                    // High 32 bits (Destination APIC ID in bits 56..63).
                    self.redtbl[idx] = (self.redtbl[idx] & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
                }
            }
            _ => {}
        }
    }

    /// Assert a Global System Interrupt pin (0..23) and inject the routed vector into LAPIC.
    pub fn raise_gsi(&mut self, gsi: u32) {
        let pin = gsi as usize;
        if pin >= IOAPIC_NUM_PINS {
            return;
        }
        let entry = self.redtbl[pin];
        // Bit 16: Interrupt Mask (1 = masked).
        if (entry & (1 << 16)) != 0 {
            return;
        }
        let vector = (entry & 0xFF) as u8;
        if vector < 0x10 {
            return;
        }
        let delivery_mode = (entry >> 8) & 0x7;
        let logical_dest = ((entry >> 11) & 1) != 0;
        let trigger_level = ((entry >> 15) & 1) != 0;
        let dest_apic_id = ((entry >> 56) & 0xFF) as u32;

        if trigger_level {
            self.redtbl[pin] |= 1u64 << 14; // Remote IRR
        }

        let req = InterruptRequest {
            vector,
            dest_apic_id,
            trigger_level,
            logical_dest,
            lowest_priority: delivery_mode == 1,
        };
        trace!("IOAPIC raise GSI {} -> vec 0x{:02x} dest {}", gsi, vector, dest_apic_id);
        let _ = self.vm_control.request_interrupt(req);
    }
}

/// Thread-safe handle allowing any emulated device (UART, VirtIO) to assert its GSI.
#[derive(Clone)]
pub struct IrqRouter {
    ioapic: Arc<Mutex<IoApic>>,
}

impl IrqRouter {
    pub fn new(ioapic: Arc<Mutex<IoApic>>) -> Self {
        Self { ioapic }
    }

    pub fn raise_gsi(&self, gsi: u32) {
        self.ioapic.lock().unwrap().raise_gsi(gsi);
    }
}
