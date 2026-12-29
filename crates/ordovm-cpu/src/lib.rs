//! x86_64 Long Mode CPU bootstrap, GDT, identity page tables, ACPI 2.0, and MP Table setup.

pub mod acpi;
pub mod gdt;
pub mod mptable;
pub mod paging;

use ordovm_hv::regs::{SegmentReg, SpecialRegs, StandardRegs, TableReg};
use ordovm_mem::{GuestMemory, MemError, layout};

/// Populate GDT + 4-level identity page tables in guest RAM and return initial 64-bit Long Mode
/// `SpecialRegs` ready for booting a 64-bit Linux kernel (`bzImage` / `vmlinux`) or bare-metal ELF.
pub fn setup_long_mode(mem: &GuestMemory, apic_id: u32) -> Result<SpecialRegs, MemError> {
    let gdtr = gdt::write_gdt(mem)?;
    let cr3 = paging::write_identity_page_tables(mem)?;

    let mut apic_base = layout::LAPIC_ADDR | (1 << 11); // Global APIC Enable
    if apic_id == 0 {
        apic_base |= 1 << 8; // BSP flag
    }

    Ok(SpecialRegs {
        cs: gdt::code64_segment(),
        ds: gdt::data64_segment(),
        es: gdt::data64_segment(),
        fs: gdt::data64_segment(),
        gs: gdt::data64_segment(),
        ss: gdt::data64_segment(),
        tr: gdt::tss64_segment(),
        ldtr: SegmentReg::unusable(),
        gdtr,
        idtr: TableReg { base: 0, limit: 0 },
        cr0: 0x8005_0033, // PE | MP | ET | NE | WP | PG
        cr2: 0,
        cr3,
        cr4: 0x0000_0020, // PAE
        cr8: 0,
        efer: 0x0000_0D01, // SCE | LME | LMA | NXE
        apic_base,
    })
}

/// Build initial `StandardRegs` for direct 64-bit Linux kernel entry (`RSI = boot_params`).
pub fn linux_entry_regs(entry_rip: u64, boot_params_gpa: u64) -> StandardRegs {
    StandardRegs {
        rip: entry_rip,
        rsp: layout::BOOT_STACK_TOP,
        rsi: boot_params_gpa,
        rflags: 0x2, // Reserved bit 1 set, interrupts disabled (IF=0)
        ..Default::default()
    }
}
