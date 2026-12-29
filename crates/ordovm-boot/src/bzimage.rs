//! Direct 64-bit Linux `bzImage` loader (`Documentation/arch/x86/boot.rst`).

use crate::BootError;
use crate::boot_params::*;
use ordovm_mem::{GuestMemory, layout};

/// Result of loading a kernel image into guest physical RAM.
#[derive(Debug, Clone)]
pub struct LoadedKernel {
    pub entry_rip: u64,
    pub boot_params_gpa: u64,
    pub kernel_load_addr: u64,
    pub kernel_size: usize,
    pub initrd_gpa: Option<u64>,
    pub initrd_size: usize,
    pub protocol_version: u16,
}

/// Load a standard x86_64 Linux `bzImage`, optional `initramfs`, and kernel command line
/// directly into guest RAM for BIOS-free 64-bit Long Mode boot (`startup_64` at `+0x200`).
pub fn load_bzimage(
    mem: &GuestMemory,
    bzimage: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
    acpi_rsdp_gpa: Option<u64>,
) -> Result<LoadedKernel, BootError> {
    if bzimage.len() < 1024 {
        return Err(BootError::InvalidImage("bzImage smaller than 1024 bytes".into()));
    }
    if &bzimage[OFF_HEADER_MAGIC..OFF_HEADER_MAGIC + 4] != b"HdrS" {
        return Err(BootError::InvalidImage(
            "missing Linux `HdrS` magic at offset 0x202".into(),
        ));
    }

    let protocol_version = u16::from_le_bytes(
        bzimage[OFF_BOOT_PROTOCOL_VER..OFF_BOOT_PROTOCOL_VER + 2]
            .try_into()
            .unwrap(),
    );
    if protocol_version < 0x020C {
        return Err(BootError::UnsupportedProtocol(protocol_version));
    }

    let setup_sects = match bzimage[OFF_SETUP_SECTS] {
        0 => 4usize,
        n => n as usize,
    };
    let payload_offset = (setup_sects + 1) * 512;
    if payload_offset >= bzimage.len() {
        return Err(BootError::InvalidImage(format!(
            "payload offset 0x{payload_offset:x} exceeds bzImage size 0x{:x}",
            bzimage.len()
        )));
    }
    let payload = &bzimage[payload_offset..];

    // Load protected-mode kernel payload at 16 MiB (`layout::KERNEL_LOAD_ADDR`).
    let load_addr = layout::KERNEL_LOAD_ADDR;
    mem.write_slice(load_addr, payload)?;

    // Write NUL-terminated kernel command line at `layout::CMDLINE_ADDR`.
    let cmd_bytes = cmdline.as_bytes();
    if cmd_bytes.len() + 1 > layout::CMDLINE_MAX_SIZE {
        return Err(BootError::CmdlineTooLong(cmd_bytes.len()));
    }
    mem.zero_range(layout::CMDLINE_ADDR, layout::CMDLINE_MAX_SIZE)?;
    mem.write_slice(layout::CMDLINE_ADDR, cmd_bytes)?;

    let mut params = BootParams::new();
    params.copy_setup_header(bzimage);
    params.set_loader_defaults(layout::CMDLINE_ADDR as u32);
    if let Some(rsdp) = acpi_rsdp_gpa {
        params.set_acpi_rsdp(rsdp);
    }
    params.populate_standard_e820(mem.size() as u64);

    // Optional initramfs placement near top of guest RAM (4 KiB aligned).
    let mut initrd_gpa = None;
    let mut initrd_size = 0usize;
    if let Some(rd) = initrd {
        if !rd.is_empty() {
            let initrd_max = u32::from_le_bytes(
                bzimage[OFF_INITRD_ADDR_MAX..OFF_INITRD_ADDR_MAX + 4]
                    .try_into()
                    .unwrap(),
            ) as u64;
            let ceiling = (mem.low_size() as u64).min(if initrd_max == 0 {
                0x37FF_FFFF
            } else {
                initrd_max + 1
            });
            let init_size = u32::from_le_bytes(
                bzimage[OFF_INIT_SIZE..OFF_INIT_SIZE + 4]
                    .try_into()
                    .unwrap(),
            ) as u64;
            let kernel_end = load_addr + init_size.max(payload.len() as u64);
            let rd_len = rd.len() as u64;
            if ceiling < rd_len || (ceiling - rd_len) < kernel_end {
                return Err(BootError::InsufficientRam {
                    needed: kernel_end + rd_len,
                    available: mem.size() as u64,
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
        entry_rip: load_addr + layout::BZIMAGE_ENTRY64_OFFSET,
        boot_params_gpa: layout::ZERO_PAGE_ADDR,
        kernel_load_addr: load_addr,
        kernel_size: payload.len(),
        initrd_gpa,
        initrd_size,
        protocol_version,
    })
}
