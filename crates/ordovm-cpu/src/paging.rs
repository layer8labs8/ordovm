//! 4-level x86_64 identity-mapped Long Mode page tables (0..4 GiB via 2 MiB huge pages).

use ordovm_mem::{GuestMemory, MemError, layout};

const PTE_PRESENT: u64 = 1 << 0;
const PTE_WRITABLE: u64 = 1 << 1;
const PTE_PAGE_SIZE_2M: u64 = 1 << 7;

/// Populate identity-mapped 4-level page tables at `layout::PML4_ADDR` covering
/// the entire 0..4 GiB physical address space (RAM + MMIO hole + IOAPIC + LAPIC)
/// using 2 MiB huge pages. Returns the physical CR3 value (`layout::PML4_ADDR`).
pub fn write_identity_page_tables(mem: &GuestMemory) -> Result<u64, MemError> {
    // Zero PML4 + PDPT + 4x PD (6 pages = 24 KiB).
    let total_len = (layout::PAGE_TABLES_END - layout::PML4_ADDR) as usize;
    mem.zero_range(layout::PML4_ADDR, total_len)?;

    // PML4[0] -> PDPT
    mem.write_u64(layout::PML4_ADDR, layout::PDPT_ADDR | PTE_PRESENT | PTE_WRITABLE)?;

    // PDPT[0..4] -> 4 Page Directories (each maps 1 GiB using 512 x 2 MiB entries).
    for gb in 0..4u64 {
        let pd_addr = layout::PD_BASE_ADDR + gb * layout::PAGE_SIZE;
        mem.write_u64(
            layout::PDPT_ADDR + gb * 8,
            pd_addr | PTE_PRESENT | PTE_WRITABLE,
        )?;
        for entry in 0..512u64 {
            let phys = (gb << 30) | (entry << 21);
            mem.write_u64(
                pd_addr + entry * 8,
                phys | PTE_PRESENT | PTE_WRITABLE | PTE_PAGE_SIZE_2M,
            )?;
        }
    }

    Ok(layout::PML4_ADDR)
}
