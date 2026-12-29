//! Direct 64-bit Linux `bzImage`, uncompressed `vmlinux` ELF64, and pure-Rust `cpio` initramfs loader.

pub mod boot_params;
pub mod bzimage;
pub mod cpio;
pub mod elf;
pub mod kconfig;

pub use bzimage::{LoadedKernel, load_bzimage};
pub use cpio::CpioBuilder;
pub use elf::load_elf64;

use ordovm_mem::{GuestMemory, MemError};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BootError {
    #[error("memory error: {0}")]
    Mem(#[from] MemError),
    #[error("invalid kernel image: {0}")]
    InvalidImage(String),
    #[error("unsupported Linux boot protocol version 0x{0:04x} (need >= 0x020c)")]
    UnsupportedProtocol(u16),
    #[error("kernel command line too long: {0} bytes")]
    CmdlineTooLong(usize),
    #[error("insufficient guest RAM: need at least {needed} bytes, have {available} bytes")]
    InsufficientRam { needed: u64, available: u64 },
}

/// Auto-detect `ELF64` vs `bzImage` and load the kernel directly into guest RAM.
pub fn load_kernel(
    mem: &GuestMemory,
    image: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
    acpi_rsdp_gpa: Option<u64>,
) -> Result<LoadedKernel, BootError> {
    if image.len() >= 4 && &image[0..4] == b"\x7fELF" {
        load_elf64(mem, image, initrd, cmdline, acpi_rsdp_gpa)
    } else {
        load_bzimage(mem, image, initrd, cmdline, acpi_rsdp_gpa)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpio_builder_creates_valid_newc_and_gzip() {
        let mut b = CpioBuilder::new();
        b.add_dir("dev", 0o755)
            .add_dir("proc", 0o755)
            .add_file("init", 0o755, b"#!/bin/sh\necho ok\n");
        let raw = b.finish();
        assert!(raw.starts_with(b"070701"));
        assert!(raw.windows(10).any(|w| w == b"TRAILER!!!"));
        assert_eq!(raw.len() % 512, 0);

        let mut b2 = CpioBuilder::new();
        b2.add_file("hello", 0o644, b"world");
        let gz = b2.finish_gzip().unwrap();
        assert_eq!(&gz[0..2], &[0x1F, 0x8B]); // gzip magic
    }

    #[test]
    fn loads_local_bzimage_if_available() {
        let path = std::path::Path::new(r"C:\Program Files\WSL\tools\kernel");
        if !path.exists() {
            return;
        }
        let kernel = std::fs::read(path).unwrap();
        let mem = GuestMemory::with_mib(256).unwrap();
        let mut cpio = CpioBuilder::new();
        cpio.add_dir("dev", 0o755);
        let initrd = cpio.finish();

        let loaded = load_kernel(
            &mem,
            &kernel,
            Some(&initrd),
            "console=ttyS0 earlycon=uart,io,0x3f8",
            Some(ordovm_mem::layout::ACPI_RSDP_ADDR),
        )
        .expect("load real Linux 6.18 bzImage");

        assert!(loaded.protocol_version >= 0x020C);
        assert_eq!(
            loaded.entry_rip,
            ordovm_mem::layout::KERNEL_LOAD_ADDR + ordovm_mem::layout::BZIMAGE_ENTRY64_OFFSET
        );
        assert!(loaded.initrd_gpa.is_some());
    }

    #[test]
    fn cpio_builder_supports_symlinks_nested_paths_and_empty_files() {
        let mut b = CpioBuilder::new();
        b.add_dir("bin", 0o755)
            .add_file("bin/empty", 0o644, b"")
            .add_symlink("bin/sh", "busybox");
        let raw = b.finish();
        assert!(raw.windows(6).any(|w| w == b"bin/sh"));
        assert!(raw.windows(7).any(|w| w == b"busybox"));
        assert!(raw.windows(9).any(|w| w == b"bin/empty"));
        assert_eq!(raw.len() % 512, 0);
    }

    #[test]
    fn bzimage_rejects_truncated_and_bad_magic_images() {
        let mem = GuestMemory::with_mib(16).unwrap();
        assert!(matches!(
            load_bzimage(&mem, &[0u8; 64], None, "", None),
            Err(BootError::InvalidImage(_))
        ));
        let mut bad = vec![0u8; 4096];
        bad[0x202..0x206].copy_from_slice(b"NOPE");
        assert!(matches!(
            load_bzimage(&mem, &bad, None, "", None),
            Err(BootError::InvalidImage(_))
        ));
    }

    #[test]
    fn bzimage_rejects_old_boot_protocol_version() {
        let mem = GuestMemory::with_mib(16).unwrap();
        let mut img = vec![0u8; 8192];
        img[0x1F1] = 1; // setup_sects
        img[0x202..0x206].copy_from_slice(b"HdrS");
        img[0x206..0x208].copy_from_slice(&0x0200u16.to_le_bytes()); // old protocol
        assert!(matches!(
            load_bzimage(&mem, &img, None, "", None),
            Err(BootError::UnsupportedProtocol(0x0200))
        ));
    }

    #[test]
    fn bzimage_rejects_oversized_cmdline() {
        let mem = GuestMemory::with_mib(32).unwrap();
        let mut img = vec![0u8; 8192];
        img[0x1F1] = 1;
        img[0x202..0x206].copy_from_slice(b"HdrS");
        img[0x206..0x208].copy_from_slice(&0x020Fu16.to_le_bytes());
        let huge = "a".repeat(8192);
        assert!(matches!(
            load_bzimage(&mem, &img, None, &huge, None),
            Err(BootError::CmdlineTooLong(_))
        ));
    }

    #[test]
    fn elf64_rejects_invalid_magic_and_32bit_elf() {
        let mem = GuestMemory::with_mib(32).unwrap();
        assert!(matches!(
            load_elf64(&mem, b"NOT_ELF", None, "", None),
            Err(BootError::InvalidImage(_))
        ));
        let mut elf32 = vec![0u8; 64];
        elf32[0..4].copy_from_slice(b"\x7fELF");
        elf32[4] = 1; // ELFCLASS32
        assert!(matches!(
            load_elf64(&mem, &elf32, None, "", None),
            Err(BootError::InvalidImage(_))
        ));
    }

    #[test]
    fn elf64_loads_minimal_synthetic_64bit_kernel_and_sets_entry() {
        let mem = GuestMemory::with_mib(32).unwrap();
        // Construct a valid minimal ELF64 with 1 PT_LOAD segment at 0x100_0000 containing 0xF4 (HLT)
        let mut elf = vec![0u8; 0x200];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // 64-bit
        elf[5] = 1; // little-endian
        elf[6] = 1; // version
        elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        elf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        elf[24..32].copy_from_slice(&0x100_0000u64.to_le_bytes()); // e_entry
        elf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        elf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        elf[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

        // Program header @ offset 64: PT_LOAD = 1
        let ph = 64;
        elf[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes()); // p_type = PT_LOAD
        elf[ph + 4..ph + 8].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
        elf[ph + 8..ph + 16].copy_from_slice(&0x100u64.to_le_bytes()); // p_offset
        elf[ph + 16..ph + 24].copy_from_slice(&0x100_0000u64.to_le_bytes()); // p_vaddr
        elf[ph + 24..ph + 32].copy_from_slice(&0x100_0000u64.to_le_bytes()); // p_paddr
        elf[ph + 32..ph + 40].copy_from_slice(&4u64.to_le_bytes()); // p_filesz
        elf[ph + 40..ph + 48].copy_from_slice(&16u64.to_le_bytes()); // p_memsz
        elf[0x100..0x104].copy_from_slice(&[0x90, 0x90, 0x90, 0xF4]);

        let loaded = load_kernel(&mem, &elf, None, "console=ttyS0", None).unwrap();
        assert_eq!(loaded.entry_rip, 0x100_0000);
        assert_eq!(mem.read_u8(0x100_0003).unwrap(), 0xF4);
        assert_eq!(mem.read_u8(0x100_0008).unwrap(), 0); // zeroed .bss tail
    }
}
