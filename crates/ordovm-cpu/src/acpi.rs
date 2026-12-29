//! Minimal ACPI 2.0 (HW_REDUCED_ACPI) table & AML DSDT generator in pure Rust.
//!
//! Generates:
//! - RSDP (at `layout::ACPI_RSDP_ADDR`)
//! - XSDT pointing to FADT + MADT
//! - FADT (rev 6, `HW_REDUCED_ACPI` set so Linux avoids legacy PM/GPE/SCI ports)
//! - MADT (Local APICs + 24-pin IOAPIC at `0xFEC0_0000`, `PCAT_COMPAT = 0`)
//! - DSDT (`\_SB` containing `COM1` (`PNP0501`), `VRT0..VRTn` (`LNRO0005` VirtIO-MMIO), and `\_S5`)

use ordovm_mem::{GuestMemory, MemError, layout};

/// Describes one VirtIO-MMIO device to expose in the ACPI DSDT (`_HID = "LNRO0005"`).
#[derive(Debug, Clone, Copy)]
pub struct VirtioAcpiSlot {
    pub index: u32,
    pub mmio_base: u32,
    pub mmio_len: u32,
    pub gsi: u32,
}

#[derive(Debug, Clone)]
pub struct AcpiConfig {
    pub vcpu_count: u32,
    pub virtio_slots: Vec<VirtioAcpiSlot>,
}

const OEM_ID: &[u8; 6] = b"ORDOVM";
const OEM_TABLE_ID: &[u8; 8] = b"ORDOVM01";

/// Compute the byte needed so `sum(bytes) mod 256 == 0`.
pub fn acpi_checksum(bytes: &[u8]) -> u8 {
    let sum: u8 = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

fn finalize_sdt(table: &mut [u8], sig: &[u8; 4], revision: u8) {
    let len = table.len() as u32;
    table[0..4].copy_from_slice(sig);
    table[4..8].copy_from_slice(&len.to_le_bytes());
    table[8] = revision;
    table[9] = 0; // checksum placeholder
    table[10..16].copy_from_slice(OEM_ID);
    table[16..24].copy_from_slice(OEM_TABLE_ID);
    table[24..28].copy_from_slice(&1u32.to_le_bytes()); // OEM revision
    table[28..32].copy_from_slice(b"ORDO"); // Creator ID
    table[32..36].copy_from_slice(&1u32.to_le_bytes()); // Creator revision
    table[9] = acpi_checksum(table);
}

// --- Pure-Rust AML Bytecode Primitives (ACPI 6.5 Spec Section 20.2) ---

fn aml_pkg_length(content_len: usize) -> Vec<u8> {
    if content_len + 1 <= 0x3F {
        vec![(content_len + 1) as u8]
    } else if content_len + 2 <= 0x0FFF {
        let total = content_len + 2;
        vec![0x40 | ((total & 0x0F) as u8), ((total >> 4) & 0xFF) as u8]
    } else {
        let total = content_len + 3;
        vec![
            0x80 | ((total & 0x0F) as u8),
            ((total >> 4) & 0xFF) as u8,
            ((total >> 12) & 0xFF) as u8,
        ]
    }
}

fn aml_int(val: u32) -> Vec<u8> {
    match val {
        0 => vec![0x00],
        1 => vec![0x01],
        2..=0xFF => vec![0x0A, val as u8],
        0x100..=0xFFFF => {
            let b = (val as u16).to_le_bytes();
            vec![0x0B, b[0], b[1]]
        }
        _ => {
            let b = val.to_le_bytes();
            vec![0x0C, b[0], b[1], b[2], b[3]]
        }
    }
}

fn aml_string(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 2);
    v.push(0x0D);
    v.extend_from_slice(s.as_bytes());
    v.push(0x00);
    v
}

fn aml_name(name4: &[u8; 4], obj: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + obj.len());
    v.push(0x08); // NameOp
    v.extend_from_slice(name4);
    v.extend_from_slice(obj);
    v
}

fn aml_buffer(raw: &[u8]) -> Vec<u8> {
    let len_obj = aml_int(raw.len() as u32);
    let content_len = len_obj.len() + raw.len();
    let mut v = Vec::with_capacity(1 + 3 + content_len);
    v.push(0x11); // BufferOp
    v.extend_from_slice(&aml_pkg_length(content_len));
    v.extend_from_slice(&len_obj);
    v.extend_from_slice(raw);
    v
}

fn aml_device(name4: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let content_len = 4 + body.len();
    let mut v = Vec::with_capacity(2 + 3 + content_len);
    v.extend_from_slice(&[0x5B, 0x82]); // ExtOpPrefix + DeviceOp
    v.extend_from_slice(&aml_pkg_length(content_len));
    v.extend_from_slice(name4);
    v.extend_from_slice(body);
    v
}

fn aml_scope_sb(body: &[u8]) -> Vec<u8> {
    // NameString = "\_SB_" (0x5C + 4 bytes)
    let content_len = 5 + body.len();
    let mut v = Vec::with_capacity(1 + 3 + content_len);
    v.push(0x10); // ScopeOp
    v.extend_from_slice(&aml_pkg_length(content_len));
    v.push(0x5C); // RootChar '\'
    v.extend_from_slice(b"_SB_");
    v.extend_from_slice(body);
    v
}

/// Build `Device(COM1)` with `_HID = EISAID("PNP0501")`, `_UID = 1`, `_STA = 0x0F`, `_CRS = IO(0x3F8, 8) + IRQ(4)`.
fn build_com1_aml() -> Vec<u8> {
    let mut body = Vec::new();
    // EISAID("PNP0501") = 0x0105D041
    body.extend_from_slice(&aml_name(b"_HID", &aml_int(0x0105_D041)));
    body.extend_from_slice(&aml_name(b"_UID", &aml_int(1)));
    body.extend_from_slice(&aml_name(b"_STA", &aml_int(0x0F)));

    let mut crs = Vec::new();
    // IO Port Descriptor: 0x3F8..0x3F8, align=1, len=8
    let port = layout::COM1_PORT_BASE.to_le_bytes();
    crs.extend_from_slice(&[0x47, 0x01, port[0], port[1], port[0], port[1], 0x01, 0x08]);
    // IRQNoFlags Descriptor: bitmask = 1 << COM1_IRQ
    let irq_mask = (1u16 << layout::COM1_IRQ).to_le_bytes();
    crs.extend_from_slice(&[0x22, irq_mask[0], irq_mask[1]]);
    // EndTag
    crs.extend_from_slice(&[0x79, 0x00]);

    body.extend_from_slice(&aml_name(b"_CRS", &aml_buffer(&crs)));
    aml_device(b"COM1", &body)
}

/// Build `Device(VRTn)` exposing a VirtIO-MMIO v2 slot via official Linux ACPI `_HID = "LNRO0005"`.
fn build_virtio_aml(slot: VirtioAcpiSlot) -> Vec<u8> {
    let mut name = *b"VRT0";
    let idx = slot.index as u8;
    name[3] = if idx < 10 { b'0' + idx } else { b'A' + ((idx - 10) % 26) };

    let mut body = Vec::new();
    body.extend_from_slice(&aml_name(b"_HID", &aml_string("LNRO0005")));
    body.extend_from_slice(&aml_name(b"_UID", &aml_int(slot.index)));
    body.extend_from_slice(&aml_name(b"_STA", &aml_int(0x0F)));

    let mut crs = Vec::new();
    // Memory32Fixed (Large Resource 0x86, len=9, ReadWrite=1, base, length)
    crs.extend_from_slice(&[0x86, 0x09, 0x00, 0x01]);
    crs.extend_from_slice(&slot.mmio_base.to_le_bytes());
    crs.extend_from_slice(&slot.mmio_len.to_le_bytes());
    // Extended Interrupt Descriptor (Large Resource 0x89, len=6, Consumer|Edge|ActiveHigh|Exclusive=0x03, count=1, gsi)
    crs.extend_from_slice(&[0x89, 0x06, 0x00, 0x03, 0x01]);
    crs.extend_from_slice(&slot.gsi.to_le_bytes());
    // EndTag
    crs.extend_from_slice(&[0x79, 0x00]);

    body.extend_from_slice(&aml_name(b"_CRS", &aml_buffer(&crs)));
    aml_device(&name, &body)
}

/// The clock. Without an interrupt: its usual one belongs to a VirtIO slot here, and Linux would
/// not take the clock at all if it could not have that. So there are no alarms.
fn build_clock_aml() -> Vec<u8> {
    let mut body = aml_name(b"_HID", &aml_int(0x000B_D041)); // EISAID("PNP0B00")
    // IO ports 0x70 and 0x71, and the end.
    body.extend_from_slice(&aml_name(b"_CRS", &aml_buffer(&[0x47, 0x01, 0x70, 0x00, 0x70, 0x00, 0x01, 0x02, 0x79, 0x00])));
    aml_device(b"RTC0", &body)
}

/// The power button, and the device that tells Linux what happened: `POWER_BUTTON_GSI` or
/// `SHUTDOWN_GSI` is raised, and Linux asks `_EVT` what that means. A system then shuts itself
/// down in good order, also one that has no agent. With the button, that is up to its desktop,
/// which often only asks what to do; the other one is a request that the kernel follows itself.
fn build_power_button_aml() -> Vec<u8> {
    let mut button = aml_name(b"_HID", &aml_int(0x0C0C_D041)); // EISAID("PNP0C0C")
    button.extend_from_slice(&aml_name(b"_UID", &aml_int(0)));

    let mut events = aml_name(b"_HID", &aml_string("ACPI0013"));
    events.extend_from_slice(&aml_name(b"_UID", &aml_int(0)));
    // As with the VirtIO slots: Consumer|Edge|ActiveHigh|Exclusive, one interrupt each, and the end.
    let mut crs = Vec::new();
    for gsi in [layout::POWER_BUTTON_GSI, layout::SHUTDOWN_GSI] {
        crs.extend_from_slice(&[0x89, 0x06, 0x00, 0x03, 0x01]);
        crs.extend_from_slice(&gsi.to_le_bytes());
    }
    crs.extend_from_slice(&[0x79, 0x00]);
    events.extend_from_slice(&aml_name(b"_CRS", &aml_buffer(&crs)));
    // Method(_EVT, 1, Serialized) {
    //     If (Arg0 == POWER_BUTTON_GSI) { Notify(\_SB.PWRB, 0x80) } Else { Notify(\_SB, 0x81) }
    // }
    let block = |op: u8, content: &[u8]| [&[op][..], &aml_pkg_length(content.len()), content].concat();
    let button_pressed = [&[0x93, 0x68, 0x0A, layout::POWER_BUTTON_GSI as u8][..], b"\x86\x5C\x2E_SB_PWRB\x0A\x80"].concat();
    let method = [&b"_EVT\x09"[..], &block(0xA0, &button_pressed), &block(0xA1, b"\x86\x5C_SB_\x0A\x81")].concat();
    events.extend_from_slice(&block(0x14, &method));

    let mut both = aml_device(b"PWRB", &button);
    both.extend_from_slice(&aml_device(b"GED0", &events));
    both
}

/// Build `Name(\_S5_, Package(1) { 5 })` so guest `poweroff` cleanly evaluates S5.
fn build_s5_package_aml() -> Vec<u8> {
    let pkg_content = [0x01u8, 0x0A, 0x05]; // NumElements=1, Byte(5)
    let mut pkg = vec![0x12]; // PackageOp
    pkg.extend_from_slice(&aml_pkg_length(pkg_content.len()));
    pkg.extend_from_slice(&pkg_content);

    let mut out = vec![0x08, 0x5C]; // NameOp + '\'
    out.extend_from_slice(b"_S5_");
    out.extend_from_slice(&pkg);
    out
}

fn build_dsdt(config: &AcpiConfig) -> Vec<u8> {
    let mut sb_body = Vec::new();
    sb_body.extend_from_slice(&build_com1_aml());
    for &slot in &config.virtio_slots {
        sb_body.extend_from_slice(&build_virtio_aml(slot));
    }
    sb_body.extend_from_slice(&build_clock_aml());
    sb_body.extend_from_slice(&build_power_button_aml());

    let mut aml = aml_scope_sb(&sb_body);
    aml.extend_from_slice(&build_s5_package_aml());

    let mut dsdt = vec![0u8; 36 + aml.len()];
    dsdt[36..].copy_from_slice(&aml);
    finalize_sdt(&mut dsdt, b"DSDT", 2);
    dsdt
}

fn write_gas_io(dst: &mut [u8], port: u64) {
    // ACPI Generic Address Structure (12 bytes):
    // [0] AddressSpaceId = 1 (System I/O), [1] BitWidth = 8, [2] BitOffset = 0, [3] AccessSize = 1 (Byte)
    dst[0] = 1;
    dst[1] = 8;
    dst[2] = 0;
    dst[3] = 1;
    dst[4..12].copy_from_slice(&port.to_le_bytes());
}

fn build_fadt(dsdt_addr: u64) -> Vec<u8> {
    let mut fadt = vec![0u8; 276];
    fadt[40..44].copy_from_slice(&(dsdt_addr as u32).to_le_bytes());
    fadt[45] = 1; // Preferred_PM_Profile = Desktop/Virtual
    // Century CMOS index (offset 108) = 0x32 so Linux rtc_cmos validates cleanly.
    fadt[108] = 0x32;
    // Flags: PWR_BUTTON (4) | SLP_BUTTON (5) | TMR_VAL_EXT (8) | RESET_REG_SUP (10) | HW_REDUCED_ACPI (20)
    let flags: u32 = (1 << 4) | (1 << 5) | (1 << 8) | (1 << 10) | (1 << 20);
    fadt[112..116].copy_from_slice(&flags.to_le_bytes());
    // RESET_REG (offset 116..128) = PIO 0x606, RESET_VALUE (offset 128) = 0xFE
    write_gas_io(&mut fadt[116..128], 0x606);
    fadt[128] = 0xFE;
    // FADT Minor Version (offset 131) = 5 (ACPI 6.5)
    fadt[131] = 5;
    // X_DSDT (offset 140, 8 bytes)
    fadt[140..148].copy_from_slice(&dsdt_addr.to_le_bytes());
    // HW-Reduced ACPI SLEEP_CONTROL_REG (offset 244..256) = PIO 0x604
    write_gas_io(&mut fadt[244..256], 0x604);
    // HW-Reduced ACPI SLEEP_STATUS_REG (offset 256..268) = PIO 0x605
    write_gas_io(&mut fadt[256..268], 0x605);
    finalize_sdt(&mut fadt, b"FACP", 6);
    fadt
}

fn build_madt(vcpu_count: u32) -> Vec<u8> {
    let mut body = Vec::new();
    // Local APIC Address (0xFEE0_0000)
    body.extend_from_slice(&(layout::LAPIC_ADDR as u32).to_le_bytes());
    // Flags = 0 (PCAT_COMPAT = 0 -> no legacy 8259 PICs; pure LAPIC + IOAPIC)
    body.extend_from_slice(&0u32.to_le_bytes());

    // Processor Local APIC entries (Type 0, Length 8)
    for id in 0..vcpu_count {
        body.push(0); // Type 0: Processor Local APIC
        body.push(8); // Length
        body.push(id as u8); // ACPI Processor UID
        body.push(id as u8); // APIC ID
        body.extend_from_slice(&1u32.to_le_bytes()); // Flags: Enabled
    }

    // I/O APIC entry (Type 1, Length 12)
    body.push(1); // Type 1: I/O APIC
    body.push(12); // Length
    body.push(0); // I/O APIC ID
    body.push(0); // Reserved
    body.extend_from_slice(&(layout::IOAPIC_ADDR as u32).to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes()); // Global System Interrupt Base = 0

    let mut madt = vec![0u8; 36 + body.len()];
    madt[36..].copy_from_slice(&body);
    finalize_sdt(&mut madt, b"APIC", 4);
    madt
}

fn build_xsdt(table_addrs: &[u64]) -> Vec<u8> {
    let mut xsdt = vec![0u8; 36 + table_addrs.len() * 8];
    for (i, &addr) in table_addrs.iter().enumerate() {
        xsdt[36 + i * 8..36 + (i + 1) * 8].copy_from_slice(&addr.to_le_bytes());
    }
    finalize_sdt(&mut xsdt, b"XSDT", 1);
    xsdt
}

fn build_rsdp(xsdt_addr: u64) -> [u8; 36] {
    let mut rsdp = [0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(OEM_ID);
    rsdp[15] = 2; // Revision 2 (ACPI 2.0+)
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&xsdt_addr.to_le_bytes());
    rsdp[8] = acpi_checksum(&rsdp[0..20]);
    rsdp[32] = acpi_checksum(&rsdp[0..36]);
    rsdp
}

fn align16(addr: u64) -> u64 {
    (addr + 15) & !15
}

/// Write RSDP, XSDT, FADT, MADT, and DSDT into guest memory starting at `layout::ACPI_RSDP_ADDR`.
/// Returns the RSDP physical address (`layout::ACPI_RSDP_ADDR`).
pub fn write_acpi_tables(mem: &GuestMemory, config: &AcpiConfig) -> Result<u64, MemError> {
    let dsdt = build_dsdt(config);
    let madt = build_madt(config.vcpu_count);

    let mut cursor = layout::ACPI_TABLES_BASE;
    let dsdt_addr = cursor;
    cursor = align16(cursor + dsdt.len() as u64);

    let fadt = build_fadt(dsdt_addr);
    let fadt_addr = cursor;
    cursor = align16(cursor + fadt.len() as u64);

    let madt_addr = cursor;
    cursor = align16(cursor + madt.len() as u64);

    let xsdt = build_xsdt(&[fadt_addr, madt_addr]);
    let xsdt_addr = cursor;
    let end = align16(cursor + xsdt.len() as u64);
    assert!(end <= layout::ACPI_AREA_END, "ACPI tables overflowed ACPI shadow area");

    let rsdp = build_rsdp(xsdt_addr);

    mem.write_slice(layout::ACPI_RSDP_ADDR, &rsdp)?;
    mem.write_slice(dsdt_addr, &dsdt)?;
    mem.write_slice(fadt_addr, &fadt)?;
    mem.write_slice(madt_addr, &madt)?;
    mem.write_slice(xsdt_addr, &xsdt)?;

    Ok(layout::ACPI_RSDP_ADDR)
}

/// Where a BIOS would be, there is only this: it writes to the reset register. Linux comes here
/// to restart a machine that has hardware-reduced ACPI but no EFI.
pub fn write_reset_code(mem: &GuestMemory) -> Result<(), MemError> {
    let code = [
        0xBA, 0x06, 0x06, // mov dx, 0x606
        0xB0, 0xFE, // mov al, 0xFE
        0xEE, // out dx, al
        0xF4, // hlt
        0xEB, 0xFD, // jmp to the hlt
    ];
    mem.write_slice(layout::RESET_VECTOR_ADDR, &code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acpi_tables_valid_checksums_and_lnro0005() {
        let mem = GuestMemory::with_mib(2).unwrap();
        let cfg = AcpiConfig {
            vcpu_count: 2,
            virtio_slots: vec![
                VirtioAcpiSlot {
                    index: 0,
                    mmio_base: layout::virtio_mmio_addr(0) as u32,
                    mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                    gsi: layout::virtio_mmio_irq(0),
                },
                VirtioAcpiSlot {
                    index: 1,
                    mmio_base: layout::virtio_mmio_addr(1) as u32,
                    mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                    gsi: layout::virtio_mmio_irq(1),
                },
            ],
        };
        let rsdp_addr = write_acpi_tables(&mem, &cfg).unwrap();
        assert_eq!(rsdp_addr, layout::ACPI_RSDP_ADDR);

        let mut rsdp = [0u8; 36];
        mem.read_slice(rsdp_addr, &mut rsdp).unwrap();
        assert_eq!(&rsdp[0..8], b"RSD PTR ");
        assert_eq!(rsdp[0..20].iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert_eq!(rsdp.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);

        let dsdt = build_dsdt(&cfg);
        assert_eq!(dsdt.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert!(dsdt.windows(8).any(|w| w == b"LNRO0005"));
        assert!(dsdt.windows(8).any(|w| w == b"ACPI0013"));
    }

    #[test]
    fn a_request_to_shut_down_is_not_the_power_button() {
        let aml = build_power_button_aml();
        let has = |bytes: &[u8]| aml.windows(bytes.len()).any(|w| w == bytes);
        for gsi in [layout::POWER_BUTTON_GSI as u8, layout::SHUTDOWN_GSI as u8] {
            assert!(has(&[0x89, 0x06, 0x00, 0x03, 0x01, gsi, 0, 0, 0]));
        }
        // If (Arg0 == 22) { Notify(\_SB.PWRB, 0x80) } Else { Notify(\_SB, 0x81) }, and nothing after that.
        let button = [&[0xA0, 18, 0x93, 0x68, 0x0A, 22, 0x86, 0x5C, 0x2E][..], b"_SB_PWRB\x0A\x80"].concat();
        let kernel = b"\xA1\x09\x86\x5C_SB_\x0A\x81";
        assert!(has(&[&button, &kernel[..]].concat()) && aml.ends_with(kernel));
    }

    #[test]
    fn fadt_exposes_hw_reduced_s5_sleep_reset_and_century_regs() {
        let fadt = build_fadt(0xE0100);
        assert_eq!(&fadt[0..4], b"FACP");
        assert_eq!(fadt.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert_eq!(fadt[108], 0x32); // Century CMOS index
        let flags = u32::from_le_bytes(fadt[112..116].try_into().unwrap());
        assert_ne!(flags & (1 << 10), 0, "RESET_REG_SUP");
        assert_ne!(flags & (1 << 20), 0, "HW_REDUCED_ACPI");
        assert_eq!(u64::from_le_bytes(fadt[120..128].try_into().unwrap()), 0x606);
        assert_eq!(u64::from_le_bytes(fadt[248..256].try_into().unwrap()), 0x604);
        assert_eq!(u64::from_le_bytes(fadt[260..268].try_into().unwrap()), 0x605);
    }

    #[test]
    fn the_reset_code_writes_to_the_reset_register() {
        let mem = GuestMemory::with_mib(2).unwrap();
        write_reset_code(&mem).unwrap();
        let mut code = [0u8; 16];
        mem.read_slice(layout::RESET_VECTOR_ADDR, &mut code).unwrap();
        let port = u16::from_le_bytes([code[1], code[2]]);
        let fadt = build_fadt(0xE0100);
        assert_eq!(u64::from(port), u64::from_le_bytes(fadt[120..128].try_into().unwrap()));
        assert_eq!(code[4], fadt[128]);
        assert_eq!(code[5..9], [0xEE, 0xF4, 0xEB, 0xFD]);
    }

    #[test]
    fn madt_scales_from_1_to_8_smp_vcpus_with_valid_checksum() {
        for cpus in [1u32, 2, 4, 8] {
            let madt = build_madt(cpus);
            assert_eq!(&madt[0..4], b"APIC");
            assert_eq!(madt.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
            // 36 hdr + 8 lapic/flags + cpus*8 lapic entries + 12 ioapic entry
            assert_eq!(madt.len(), 36 + 8 + (cpus as usize) * 8 + 12);
        }
    }

    #[test]
    fn dsdt_supports_ten_plus_virtio_slots_and_s5_package() {
        let slots: Vec<VirtioAcpiSlot> = (0..12u32)
            .map(|i| VirtioAcpiSlot {
                index: i,
                mmio_base: layout::virtio_mmio_addr(i) as u32,
                mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                gsi: layout::virtio_mmio_irq(i),
            })
            .collect();
        let dsdt = build_dsdt(&AcpiConfig {
            vcpu_count: 4,
            virtio_slots: slots,
        });
        assert_eq!(dsdt.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert!(dsdt.windows(4).any(|w| w == b"VRT9"));
        assert!(dsdt.windows(4).any(|w| w == b"VRTA"));
        assert!(dsdt.windows(4).any(|w| w == b"VRTB"));
        assert!(dsdt.windows(4).any(|w| w == b"_S5_"));
        assert!(dsdt.windows(4).any(|w| w == b"COM1"));
        assert!(dsdt.windows(4).any(|w| w == b"RTC0"));
    }

    #[test]
    fn setup_long_mode_builds_valid_gdt_and_identity_page_tables() {
        let mem = GuestMemory::with_mib(4).unwrap();
        let sregs = crate::setup_long_mode(&mem, 0).unwrap();
        assert_ne!(sregs.cr0 & 1, 0, "PE bit");
        assert_ne!(sregs.cr0 & (1 << 31), 0, "PG bit");
        assert_ne!(sregs.cr4 & (1 << 5), 0, "PAE bit");
        assert_ne!(sregs.efer & (1 << 8), 0, "LME bit");
        assert_ne!(sregs.efer & (1 << 10), 0, "LMA bit");
        assert_eq!(sregs.cr3, layout::PML4_ADDR);
        // Verify PML4[0] points to PDPT with Present|RW
        let pml4_0 = mem.read_u64(layout::PML4_ADDR).unwrap();
        assert_eq!(pml4_0 & !0xFFF, layout::PDPT_ADDR);
        assert_eq!(pml4_0 & 0x3, 0x3);
    }

    #[test]
    fn mptable_writes_valid_checksums_for_smp() {
        let mem = GuestMemory::with_mib(2).unwrap();
        crate::mptable::write_mptable(&mem, 4).unwrap();
        let mut mp = [0u8; 16];
        mem.read_slice(layout::MPTABLE_ADDR, &mut mp).unwrap();
        assert_eq!(&mp[0..4], b"_MP_");
        assert_eq!(mp.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
    }

    #[test]
    fn linux_entry_regs_sets_rip_rsi_and_rflags() {
        let r = crate::linux_entry_regs(0x100_0200, layout::ZERO_PAGE_ADDR);
        assert_eq!(r.rip, 0x100_0200);
        assert_eq!(r.rsi, layout::ZERO_PAGE_ADDR);
        assert_eq!(r.rflags & 0x2, 0x2);
    }
}
