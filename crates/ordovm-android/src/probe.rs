//! Boot a kernel on OrdoVM's full virtual hardware and verify, from inside the guest, the
//! features an Android userspace depends on (binderfs, binder devices, input, GPU, network).

use std::path::Path;
use std::time::Duration;

use ordovm_image::build_guestd_initramfs;
use ordovm_proto::{GuestRequest, GuestResponse};
use ordovm_vmm::{MicroVm, MicroVmConfig};

use crate::kernel_build::KernelBuildError;

const PROBE_CMDLINE: &str = "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1";

/// One verified capability.
#[derive(Debug, Clone)]
pub struct ProbeCheck {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct ProbeReport {
    pub kernel_release: String,
    pub boot_ms: u64,
    pub display_flushes: u64,
    /// Kernel console output up to the point ordovm-guestd started.
    pub serial_log: String,
    pub checks: Vec<ProbeCheck>,
}

impl ProbeReport {
    pub fn all_ok(&self) -> bool {
        self.checks.iter().all(|c| c.ok)
    }
}

fn exec(vm: &mut MicroVm, program: &str, args: &[&str]) -> Result<(i32, String, String), KernelBuildError> {
    let req = GuestRequest::Exec {
        program: program.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        timeout_ms: 5000,
    };
    match vm.rpc_call(req, Duration::from_secs(10))? {
        GuestResponse::ExecResult { exit_code, stdout, stderr, .. } => Ok((exit_code, stdout, stderr)),
        other => Err(KernelBuildError::Other(format!("unexpected reply: {other:?}"))),
    }
}

fn listing(vm: &mut MicroVm, dir: &str) -> Result<Vec<String>, KernelBuildError> {
    let (code, out, _) = exec(vm, "builtin:ls", &[dir])?;
    Ok(if code == 0 {
        out.lines().map(str::to_string).filter(|l| !l.is_empty()).collect()
    } else {
        Vec::new()
    })
}

/// Boot `kernel` with a minimal `ordovm-guestd` initramfs and check Android prerequisites.
pub fn probe_android_kernel(
    kernel: &Path,
    guestd: &Path,
    verbose: bool,
) -> Result<ProbeReport, KernelBuildError> {
    let kernel_bytes = std::fs::read(kernel)?;
    let initrd = build_guestd_initramfs(&std::fs::read(guestd)?, &[]);
    let mut vm = MicroVm::new(MicroVmConfig {
        ram_mib: 512,
        ..Default::default()
    })?;
    let cmdline = if verbose {
        PROBE_CMDLINE.replace(" quiet", " loglevel=7")
    } else {
        PROBE_CMDLINE.to_string()
    };
    vm.load_linux(&kernel_bytes, Some(&initrd), &cmdline)?;
    let boot = vm.run_until(Duration::from_secs(20), Some("RPC_LISTENING"))?;
    if !boot.serial_output.contains("RPC_LISTENING") {
        return Err(KernelBuildError::Other(format!(
            "kernel did not reach ordovm-guestd (stop={}):\n{}",
            boot.stop_reason, boot.serial_output
        )));
    }

    let (_, release, _) = exec(&mut vm, "builtin:cat", &["/proc/sys/kernel/osrelease"])?;
    let mut checks = Vec::new();

    let (_, filesystems, _) = exec(&mut vm, "builtin:cat", &["/proc/filesystems"])?;
    let has_binderfs = filesystems.lines().any(|l| l.split_whitespace().last() == Some("binder"));
    checks.push(ProbeCheck {
        name: "binderfs filesystem registered",
        ok: has_binderfs,
        detail: "/proc/filesystems".into(),
    });

    let (code, _, err) = exec(&mut vm, "builtin:mount", &["binder", "binder", "/dev/binderfs"])?;
    checks.push(ProbeCheck {
        name: "binderfs mounts",
        ok: code == 0,
        detail: if code == 0 { "/dev/binderfs".into() } else { err },
    });

    let binder = listing(&mut vm, "/dev/binderfs")?;
    let want = ["binder", "hwbinder", "vndbinder", "binder-control"];
    let missing: Vec<&str> = want.iter().copied().filter(|w| !binder.iter().any(|b| b == w)).collect();
    checks.push(ProbeCheck {
        name: "binder devices created",
        ok: missing.is_empty(),
        detail: if missing.is_empty() { binder.join(", ") } else { format!("missing {}", missing.join(", ")) },
    });

    let input = listing(&mut vm, "/dev/input")?;
    checks.push(ProbeCheck {
        name: "virtio-input evdev nodes",
        ok: input.iter().any(|d| d.starts_with("event")),
        detail: input.join(", "),
    });

    let dri = listing(&mut vm, "/dev/dri")?;
    checks.push(ProbeCheck {
        name: "virtio-gpu DRM device",
        ok: dri.iter().any(|d| d.starts_with("card")),
        detail: dri.join(", "),
    });

    let net = listing(&mut vm, "/sys/class/net")?;
    checks.push(ProbeCheck {
        name: "virtio-net interface",
        ok: net.iter().any(|n| n == "eth0"),
        detail: net.join(", "),
    });

    let display_flushes = vm.display_handle().map(|d| d.flush_count()).unwrap_or(0);
    Ok(ProbeReport {
        kernel_release: release.trim().to_string(),
        boot_ms: boot.elapsed_ms,
        display_flushes,
        serial_log: boot.serial_output,
        checks,
    })
}
