//! 64-bit x86_64 Global Descriptor Table (GDT) builder.

use ordovm_hv::regs::{SegmentReg, TableReg};
use ordovm_mem::{GuestMemory, MemError, layout};

pub const CODE64_SELECTOR: u16 = 0x08;
pub const DATA64_SELECTOR: u16 = 0x10;
pub const TSS64_SELECTOR: u16 = 0x18;

/// Write a standard flat 64-bit GDT (Null, Code64, Data64, 64-bit TSS) into `layout::GDT_ADDR`.
pub fn write_gdt(mem: &GuestMemory) -> Result<TableReg, MemError> {
    let entries: [u64; 5] = [
        0x0000_0000_0000_0000, // 0x00: Null descriptor
        0x00AF_9B00_0000_FFFF, // 0x08: 64-bit flat code (L=1, D=0, G=1, P=1, S=1, Type=0xB)
        0x00CF_9300_0000_FFFF, // 0x10: 64-bit flat data (D=1, G=1, P=1, S=1, Type=0x3)
        0x0000_8B00_0000_0067, // 0x18: 64-bit Busy TSS (low qword, base=0, limit=0x67)
        0x0000_0000_0000_0000, // 0x20: 64-bit Busy TSS (high qword)
    ];

    for (i, &entry) in entries.iter().enumerate() {
        mem.write_u64(layout::GDT_ADDR + (i as u64) * 8, entry)?;
    }

    Ok(TableReg {
        base: layout::GDT_ADDR,
        limit: (entries.len() * 8 - 1) as u16,
    })
}

pub const fn code64_segment() -> SegmentReg {
    SegmentReg::code64(CODE64_SELECTOR)
}

pub const fn data64_segment() -> SegmentReg {
    SegmentReg::data64(DATA64_SELECTOR)
}

pub const fn tss64_segment() -> SegmentReg {
    SegmentReg::tss64(TSS64_SELECTOR, 0)
}
