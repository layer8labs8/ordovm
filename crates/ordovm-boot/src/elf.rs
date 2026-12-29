//! Minimal ELF64 (`vmlinux` / bare-metal x86_64 kernel) loader in pure Rust.

use crate::BootError;
use crate::boot_params::BootParams;
use crate::bzimage::LoadedKernel;
use ordovm_mem::{GuestMemory, layout};

const PT_LOAD: u32 = 1;

/// Load an uncompressed x86_64 ELF64 binary (`vmlinux` or custom Rust OS kernel) into guest RAM.
pub fn load_elf64(
    mem: &GuestMemory,
    elf: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
    acpi_rsdp_gpa: Option<u64>,
) -> Result<LoadedKernel, BootError> {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" {
        return Err(BootError::InvalidImage("missing ELF magic".into()));
    }
    if elf[4] != 2 || elf[5] != 1 {
        return Err(BootError::InvalidImage(
            "expected 64-bit little-endian ELF64".into(),
        ));
    }

    let entry = u64::from_le_bytes(elf[24..32].try_into().unwrap());
    let phoff = u64::from_le_bytes(elf[32..40].try_into().unwrap()) as usize;
    let phentsize = u16::from_le_bytes(elf[54..56].try_into().unwrap()) as usize;
    let phnum = u16::from_le_bytes(elf[56..58].try_into().unwrap()) as usize;

    let mut min_addr = u64::MAX;
    let mut max_addr = 0u64;

    for i in 0..phnum {
        let off = phoff + i * phentsize;
        if off + 56 > elf.len() {
            return Err(BootError::InvalidImage("truncated ELF program header".into()));
        }
        let p_type = u32::from_le_bytes(elf[off..off + 4].try_into().unwrap());
        if p_type != PT_LOAD {
            continue;
        }
        let p_offset = u64::from_le_bytes(elf[off + 8..off + 16].try_into().unwrap()) as usize;
        let p_paddr = u64::from_le_bytes(elf[off + 24..off + 32].try_into().unwrap());
        let p_filesz = u64::from_le_bytes(elf[off + 32..off + 40].try_into().unwrap()) as usize;
        let p_memsz = u64::from_le_bytes(elf[off + 40..off + 48].try_into().unwrap()) as usize;

        if p_offset + p_filesz > elf.len() {
            return Err(BootError::InvalidImage("ELF segment exceeds file length".into()));
        }
        if p_memsz > 0 {
            mem.zero_range(p_paddr, p_memsz)?;
            if p_filesz > 0 {
                mem.write_slice(p_paddr, &elf[p_offset..p_offset + p_filesz])?;
            }
            min_addr = min_addr.min(p_paddr);
            max_addr = max_addr.max(p_paddr + p_memsz as u64);
        }
    }

    if min_addr == u64::MAX {
        return Err(BootError::InvalidImage("ELF has no PT_LOAD segments".into()));
    }

    // Write cmdline & boot_params for PVH / Linux vmlinux compatibility.
    let cmd_bytes = cmdline.as_bytes();
    if cmd_bytes.len() + 1 > layout::CMDLINE_MAX_SIZE {
        return Err(BootError::CmdlineTooLong(cmd_bytes.len()));
    }
    mem.zero_range(layout::CMDLINE_ADDR, layout::CMDLINE_MAX_SIZE)?;
    mem.write_slice(layout::CMDLINE_ADDR, cmd_bytes)?;

    let mut params = BootParams::new();
    params.set_loader_defaults(layout::CMDLINE_ADDR as u32);
    if let Some(rsdp) = acpi_rsdp_gpa {
        params.set_acpi_rsdp(rsdp);
    }
    params.populate_standard_e820(mem.size() as u64);

    let mut initrd_gpa = None;
    let mut initrd_size = 0usize;
    if let Some(rd) = initrd {
        if !rd.is_empty() {
            let ceiling = mem.low_size() as u64;
            let rd_len = rd.len() as u64;
            if ceiling < rd_len || ceiling - rd_len < max_addr {
                return Err(BootError::InsufficientRam {
                    needed: max_addr + rd_len,
                    available: ceiling,
                });
            }
            let addr = (ceiling - rd_len) & !(layout::PAGE_SIZE - 1);
            mem.write_slice(addr, rd)?;
            params.set_initrd(addr as u32, rd.len() as u32);
            initrd_gpa = Some(addr);
            initrd_size = rd.len();
        }
    }

    mem.write_slice(layout::ZERO_PAGE_ADDR, params.as_bytes())?;

    Ok(LoadedKernel {
        entry_rip: entry,
        boot_params_gpa: layout::ZERO_PAGE_ADDR,
        kernel_load_addr: min_addr,
        kernel_size: (max_addr - min_addr) as usize,
        initrd_gpa,
        initrd_size,
        protocol_version: 0,
    })
}
