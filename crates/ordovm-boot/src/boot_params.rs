//! Linux x86_64 Boot Protocol `boot_params` ("Zero Page", 4096 bytes at `0x7000`).

use ordovm_mem::layout;

pub const BOOT_PARAMS_SIZE: usize = 4096;

// Verified byte offsets in Linux `struct boot_params` (`arch/x86/include/uapi/asm/bootparam.h`):
pub const OFF_ACPI_RSDP_ADDR: usize = 0x070;
pub const OFF_E820_ENTRIES: usize = 0x1E8;
pub const OFF_SETUP_SECTS: usize = 0x1F1;
pub const OFF_HEADER_MAGIC: usize = 0x202; // b"HdrS"
pub const OFF_BOOT_PROTOCOL_VER: usize = 0x206;
pub const OFF_TYPE_OF_LOADER: usize = 0x210;
pub const OFF_LOADFLAGS: usize = 0x211;
pub const OFF_RAMDISK_IMAGE: usize = 0x218;
pub const OFF_RAMDISK_SIZE: usize = 0x21C;
pub const OFF_HEAP_END_PTR: usize = 0x224;
pub const OFF_CMD_LINE_PTR: usize = 0x228;
pub const OFF_INITRD_ADDR_MAX: usize = 0x22C;
pub const OFF_KERNEL_ALIGNMENT: usize = 0x230;
pub const OFF_RELOCATABLE_KERNEL: usize = 0x234;
pub const OFF_XLOADFLAGS: usize = 0x236;
pub const OFF_CMDLINE_SIZE: usize = 0x238;
pub const OFF_INIT_SIZE: usize = 0x260;
pub const OFF_E820_TABLE: usize = 0x2D0;

pub const LOADFLAG_LOADED_HIGH: u8 = 1 << 0;
pub const LOADFLAG_KEEP_SEGMENTS: u8 = 1 << 6;
pub const LOADFLAG_CAN_USE_HEAP: u8 = 1 << 7;

pub const E820_RAM: u32 = 1;
pub const E820_RESERVED: u32 = 2;

/// Builder for the 4 KiB Linux x86_64 `boot_params` structure.
pub struct BootParams {
    buf: [u8; BOOT_PARAMS_SIZE],
    e820_count: u8,
}

impl Default for BootParams {
    fn default() -> Self {
        Self::new()
    }
}

impl BootParams {
    pub fn new() -> Self {
        Self {
            buf: [0u8; BOOT_PARAMS_SIZE],
            e820_count: 0,
        }
    }

    /// Copy the original `setup_header` (`0x1F1..0x290`) directly out of a `bzImage`.
    pub fn copy_setup_header(&mut self, bzimage: &[u8]) {
        let end = bzimage.len().min(0x290);
        if end > OFF_SETUP_SECTS {
            self.buf[OFF_SETUP_SECTS..end].copy_from_slice(&bzimage[OFF_SETUP_SECTS..end]);
        }
    }

    pub fn set_acpi_rsdp(&mut self, rsdp_gpa: u64) {
        self.buf[OFF_ACPI_RSDP_ADDR..OFF_ACPI_RSDP_ADDR + 8]
            .copy_from_slice(&rsdp_gpa.to_le_bytes());
    }

    pub fn set_loader_defaults(&mut self, cmdline_gpa: u32) {
        // 0xFF = unassigned/custom VMM bootloader
        self.buf[OFF_TYPE_OF_LOADER] = 0xFF;
        // Preserve existing loadflags and ensure LOADED_HIGH | KEEP_SEGMENTS | CAN_USE_HEAP
        self.buf[OFF_LOADFLAGS] |=
            LOADFLAG_LOADED_HIGH | LOADFLAG_KEEP_SEGMENTS | LOADFLAG_CAN_USE_HEAP;
        self.buf[OFF_HEAP_END_PTR..OFF_HEAP_END_PTR + 2]
            .copy_from_slice(&0xFE00u16.to_le_bytes());
        self.buf[OFF_CMD_LINE_PTR..OFF_CMD_LINE_PTR + 4]
            .copy_from_slice(&cmdline_gpa.to_le_bytes());
    }

    pub fn set_initrd(&mut self, addr: u32, size: u32) {
        self.buf[OFF_RAMDISK_IMAGE..OFF_RAMDISK_IMAGE + 4].copy_from_slice(&addr.to_le_bytes());
        self.buf[OFF_RAMDISK_SIZE..OFF_RAMDISK_SIZE + 4].copy_from_slice(&size.to_le_bytes());
    }

    pub fn add_e820(&mut self, addr: u64, size: u64, entry_type: u32) {
        assert!((self.e820_count as usize) < 128, "E820 table full");
        let off = OFF_E820_TABLE + (self.e820_count as usize) * 20;
        self.buf[off..off + 8].copy_from_slice(&addr.to_le_bytes());
        self.buf[off + 8..off + 16].copy_from_slice(&size.to_le_bytes());
        self.buf[off + 16..off + 20].copy_from_slice(&entry_type.to_le_bytes());
        self.e820_count += 1;
        self.buf[OFF_E820_ENTRIES] = self.e820_count;
    }

    /// Populate standard OrdoVM E820 layout matching `ordovm_mem::layout`.
    pub fn populate_standard_e820(&mut self, ram_size: u64) {
        // 0 .. 639 KiB: Conventional low RAM
        self.add_e820(0, layout::EBDA_START, E820_RAM);
        // 639 KiB .. 1 MiB: Reserved (EBDA, MP Table, ACPI RSDP/Tables)
        self.add_e820(
            layout::EBDA_START,
            layout::HIGH_MEM_START - layout::EBDA_START,
            E820_RESERVED,
        );
        // 1 MiB on: the usable RAM, with the devices between its parts.
        for region in ordovm_mem::ram_regions(ram_size as usize) {
            let begin = region.gpa.max(layout::HIGH_MEM_START);
            let end = region.gpa + region.len as u64;
            if begin < end {
                self.add_e820(begin, end - begin, E820_RAM);
            }
        }
    }

    pub fn as_bytes(&self) -> &[u8; BOOT_PARAMS_SIZE] {
        &self.buf
    }
}
