//! Intel MultiProcessor (MP 1.4) table generator at `layout::MPTABLE_ADDR` (EBDA)
//! for compatibility with `acpi=off` Linux kernels (Firecracker-style).

use crate::acpi::acpi_checksum;
use ordovm_mem::{GuestMemory, MemError, layout};

/// Write an Intel MP 1.4 Floating Pointer Structure + MP Configuration Table
/// describing `vcpu_count` LAPICs, 1 IOAPIC (`0xFEC0_0000`), and ISA IRQ mappings 0..16.
pub fn write_mptable(mem: &GuestMemory, vcpu_count: u32) -> Result<u64, MemError> {
    let mpf_addr = layout::MPTABLE_ADDR;
    let mpc_addr = mpf_addr + 16;

    let mut entries = Vec::new();
    let mut entry_count: u16 = 0;

    // Processor entries (Type 0, 20 bytes each).
    for id in 0..vcpu_count {
        let mut e = [0u8; 20];
        e[0] = 0; // Type: Processor
        e[1] = id as u8; // Local APIC ID
        e[2] = 0x14; // Local APIC version
        e[3] = 0x01 | if id == 0 { 0x02 } else { 0x00 }; // EN | BP
        e[4..8].copy_from_slice(&0x0000_0600u32.to_le_bytes()); // Family 6
        e[8..12].copy_from_slice(&0x0000_0201u32.to_le_bytes()); // FPU + APIC
        entries.extend_from_slice(&e);
        entry_count += 1;
    }

    // Bus entry (Type 1, 8 bytes): Bus 0 = "ISA   "
    let mut bus = [0u8; 8];
    bus[0] = 1;
    bus[1] = 0;
    bus[2..8].copy_from_slice(b"ISA   ");
    entries.extend_from_slice(&bus);
    entry_count += 1;

    // IOAPIC entry (Type 2, 8 bytes)
    let mut ioapic = [0u8; 8];
    ioapic[0] = 2;
    ioapic[1] = 0; // IOAPIC ID
    ioapic[2] = 0x11; // IOAPIC version
    ioapic[3] = 0x01; // Enabled
    ioapic[4..8].copy_from_slice(&(layout::IOAPIC_ADDR as u32).to_le_bytes());
    entries.extend_from_slice(&ioapic);
    entry_count += 1;

    // I/O Interrupt Assignment entries (Type 3, 8 bytes) for IRQs 0..16
    for irq in 0..16u8 {
        let mut intr = [0u8; 8];
        intr[0] = 3; // Type: I/O Interrupt
        intr[1] = 0; // INT (vectored)
        intr[2] = 0x00; // Conforms to bus spec
        intr[3] = 0x00;
        intr[4] = 0; // Source bus ID (ISA = 0)
        intr[5] = irq; // Source bus IRQ
        intr[6] = 0; // Dest IOAPIC ID
        intr[7] = irq; // Dest IOAPIC INTIN#
        entries.extend_from_slice(&intr);
        entry_count += 1;
    }

    // MP Configuration Table Header (44 bytes) + entries
    let mpc_len = 44 + entries.len();
    let mut mpc = vec![0u8; mpc_len];
    mpc[0..4].copy_from_slice(b"PCMP");
    mpc[4..6].copy_from_slice(&(mpc_len as u16).to_le_bytes());
    mpc[6] = 4; // Spec rev 1.4
    mpc[8..16].copy_from_slice(b"ORDOVM  ");
    mpc[16..28].copy_from_slice(b"MICROVM00000");
    mpc[34..36].copy_from_slice(&entry_count.to_le_bytes());
    mpc[36..40].copy_from_slice(&(layout::LAPIC_ADDR as u32).to_le_bytes());
    mpc[44..].copy_from_slice(&entries);
    mpc[7] = acpi_checksum(&mpc);

    // MP Floating Pointer Structure (16 bytes)
    let mut mpf = [0u8; 16];
    mpf[0..4].copy_from_slice(b"_MP_");
    mpf[4..8].copy_from_slice(&(mpc_addr as u32).to_le_bytes());
    mpf[8] = 1; // Length = 1 paragraph (16 bytes)
    mpf[9] = 4; // Spec rev 1.4
    mpf[10] = acpi_checksum(&mpf);

    mem.write_slice(mpf_addr, &mpf)?;
    mem.write_slice(mpc_addr, &mpc)?;
    Ok(mpf_addr)
}
