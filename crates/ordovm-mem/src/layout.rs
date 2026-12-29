//! Canonical Guest Physical Address (GPA) memory map shared across all OrdoVM crates.
//!
//! Layout guarantees zero overlap between boot structures, kernel payload, initramfs,
//! VirtIO-MMIO devices, IOAPIC, and Local APIC.

/// Hardware page size (4 KiB).
pub const PAGE_SIZE: u64 = 0x1000;

/// GDT table address (64-bit Null, Code64, Data64, TSS descriptors).
pub const GDT_ADDR: u64 = 0x0000_0500;

/// Initial 64-bit boot stack top (grows downward toward 0x0800).
pub const BOOT_STACK_TOP: u64 = 0x0000_6FF0;

/// Linux `boot_params` ("Zero Page", 4 KiB).
pub const ZERO_PAGE_ADDR: u64 = 0x0000_7000;
pub const ZERO_PAGE_SIZE: u64 = 0x1000;

/// Initial 4-level identity page tables (covering 0..4 GiB with 2 MiB huge pages):
/// - `0x9000`: PML4 (1 page)
/// - `0xA000`: PDPT (1 page)
/// - `0xB000..0xEFFF`: 4x PD (4 pages, 512 * 2 MiB = 1 GiB each)
pub const PML4_ADDR: u64 = 0x0000_9000;
pub const PDPT_ADDR: u64 = 0x0000_A000;
pub const PD_BASE_ADDR: u64 = 0x0000_B000;
pub const PAGE_TABLES_END: u64 = 0x0000_F000;

/// Linux kernel command-line string buffer (4 KiB, NUL-terminated).
pub const CMDLINE_ADDR: u64 = 0x0002_0000;
pub const CMDLINE_MAX_SIZE: usize = 0x1000;

/// End of conventional low memory below EBDA / BIOS area (639 KiB).
pub const EBDA_START: u64 = 0x0009_FC00;

/// Intel MP Floating Pointer & Configuration Table inside EBDA.
pub const MPTABLE_ADDR: u64 = 0x0009_FC00;

/// Minimal ACPI 2.0 tables inside BIOS ROM shadow area (0xE0000..0xEFFFF).
pub const ACPI_RSDP_ADDR: u64 = 0x000E_0000;
pub const ACPI_TABLES_BASE: u64 = 0x000E_0100;
pub const ACPI_AREA_END: u64 = 0x000F_0000;

/// Where a processor starts after a reset, and where Linux jumps to for a restart.
pub const RESET_VECTOR_ADDR: u64 = 0x000F_FFF0;

/// Start of extended RAM above 1 MiB.
pub const HIGH_MEM_START: u64 = 0x0010_0000;

/// Standard x86_64 relocatable Linux kernel load address (16 MiB).
pub const KERNEL_LOAD_ADDR: u64 = 0x0100_0000;

/// 64-bit entry offset from `KERNEL_LOAD_ADDR` for `bzImage` (per Linux x86 boot protocol).
pub const BZIMAGE_ENTRY64_OFFSET: u64 = 0x0200;

/// Where the devices begin (3 GiB). RAM that a machine has beyond that goes on after them.
pub const MMIO_HOLE_START: u64 = 0xC000_0000;

/// Where RAM goes on after the devices (4 GiB).
pub const HIGH_RAM_START: u64 = 0x1_0000_0000;

/// The most RAM that a machine may have (64 GiB): less than any processor can address.
pub const MAX_RAM: u64 = 64 << 30;

/// VirtIO-MMIO v2 device slot base address and stride (4 KiB per device).
pub const VIRTIO_MMIO_BASE: u64 = 0xD000_0000;
pub const VIRTIO_MMIO_STRIDE: u64 = 0x1000;
pub const VIRTIO_MMIO_MAX_SLOTS: u32 = 10;

/// Base GSI (IOAPIC pin) assigned to VirtIO-MMIO slot 0 (slots 0..9 use GSIs 5..14).
pub const VIRTIO_MMIO_IRQ_BASE: u32 = 5;

/// IOAPIC pin of the power button, beyond those of the VirtIO slots.
pub const POWER_BUTTON_GSI: u32 = 22;

/// IOAPIC pin of the request to shut down, which goes to the kernel of the guest.
pub const SHUTDOWN_GSI: u32 = 23;

/// Compute the GPA base address for VirtIO-MMIO slot `index`.
pub const fn virtio_mmio_addr(index: u32) -> u64 {
    VIRTIO_MMIO_BASE + (index as u64) * VIRTIO_MMIO_STRIDE
}

/// Compute the IOAPIC GSI for VirtIO-MMIO slot `index`.
pub const fn virtio_mmio_irq(index: u32) -> u32 {
    VIRTIO_MMIO_IRQ_BASE + index
}

/// COM1 16550A UART I/O port base and GSI.
pub const COM1_PORT_BASE: u16 = 0x03F8;
pub const COM1_IRQ: u32 = 4;

/// IOAPIC MMIO base address and size (4 KiB).
pub const IOAPIC_ADDR: u64 = 0xFEC0_0000;
pub const IOAPIC_SIZE: u64 = 0x1000;

/// Local APIC MMIO base address (emulated in-kernel by WHPX / KVM).
pub const LAPIC_ADDR: u64 = 0xFEE0_0000;
pub const LAPIC_SIZE: u64 = 0x1000;

// Compile-time invariants ensuring zero memory-map overlap.
const _: () = {
    assert!(VIRTIO_MMIO_IRQ_BASE + VIRTIO_MMIO_MAX_SLOTS <= POWER_BUTTON_GSI);
    assert!(GDT_ADDR < BOOT_STACK_TOP);
    assert!(BOOT_STACK_TOP < ZERO_PAGE_ADDR);
    assert!(ZERO_PAGE_ADDR + ZERO_PAGE_SIZE <= PML4_ADDR);
    assert!(PAGE_TABLES_END <= CMDLINE_ADDR);
    assert!(CMDLINE_ADDR + (CMDLINE_MAX_SIZE as u64) < EBDA_START);
    assert!(EBDA_START < ACPI_RSDP_ADDR);
    assert!(ACPI_AREA_END <= RESET_VECTOR_ADDR);
    assert!(RESET_VECTOR_ADDR < HIGH_MEM_START);
    assert!(HIGH_MEM_START < KERNEL_LOAD_ADDR);
    assert!(MMIO_HOLE_START <= VIRTIO_MMIO_BASE);
    assert!(
        VIRTIO_MMIO_BASE + (VIRTIO_MMIO_MAX_SLOTS as u64) * VIRTIO_MMIO_STRIDE < IOAPIC_ADDR
    );
    assert!(IOAPIC_ADDR + IOAPIC_SIZE <= LAPIC_ADDR);
    assert!(LAPIC_ADDR + LAPIC_SIZE <= HIGH_RAM_START);
};
