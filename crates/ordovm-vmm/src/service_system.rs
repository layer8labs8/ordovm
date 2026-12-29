//! A tiny system in memory, with the agent of this installation and nothing else, that changes
//! the disk of a machine that does not run. It takes about a second, and does not depend on what
//! is installed on that disk.

use crate::points::DiskPoints;
use crate::{DiskSource, MicroVm, MicroVmConfig, paths};
use ordovm_dev::virtio::blk::DiskMode;
use ordovm_proto::{GuestRequest, GuestResponse};
use std::fs::OpenOptions;
use std::path::Path;
use std::time::{Duration, Instant};

const RAM_MIB: usize = 256;
const CMDLINE: &str = "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1";
/// The largest disk that a machine can get.
pub const MAX_DISK_GIB: u64 = 1024;
const DEVICE: &str = "/dev/vda";
const DIR: &str = "/disk";

struct ServiceSystem {
    vm: MicroVm,
}

impl ServiceSystem {
    fn start(kernel: &Path, disk: &Path) -> Result<Self, String> {
        let read = |path: &Path| std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()));
        let (kernel, agent) = (read(kernel)?, read(&paths::guestd())?);
        let mut vm = MicroVm::new(MicroVmConfig {
            vcpu_count: 1,
            ram_mib: RAM_MIB,
            enable_local_apic: true,
            enable_virtio_net: false,
            enable_virtio_input: false,
            enable_virtio_gpu: false,
            disks: vec![DiskSource::FileMode { path: disk.into(), mode: DiskMode::Persistent, id: "ordovm-disk".into() }],
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
        let system = ordovm_image::build_guestd_initramfs(&agent, &[]);
        vm.load_linux(&kernel, Some(&system), CMDLINE).map_err(|e| e.to_string())?;
        let boot = vm.run_until(Duration::from_secs(60), Some("RPC_LISTENING")).map_err(|e| e.to_string())?;
        if !boot.serial_output.contains("RPC_LISTENING") {
            return Err(format!("the system for changing disks does not start: {}", boot.serial_output.trim()));
        }
        Ok(Self { vm })
    }

    fn run(&mut self, program: &str, args: &[&str]) -> Result<(), String> {
        let args = args.iter().map(|arg| arg.to_string()).collect();
        let time = Duration::from_secs(300);
        let request = GuestRequest::Exec { program: program.into(), args, timeout_ms: time.as_millis() as u64 };
        match self.vm.rpc_call(request, time).map_err(|e| e.to_string())? {
            GuestResponse::ExecResult { exit_code: 0, .. } => Ok(()),
            GuestResponse::ExecResult { stderr, .. } => Err(stderr.trim().to_string()),
            other => Err(format!("unexpected answer: {other:?}")),
        }
    }

    /// Let the agent do something with the file system of the disk while it is mounted.
    fn change(mut self, args: &[&str]) -> Result<(), String> {
        self.run("builtin:mount", &["ext4", DEVICE, DIR])?;
        let result = self.run("/init", args);
        // Everything is on the disk afterwards.
        let unmounted = self.run("builtin:umount", &[DIR]);
        result.and(unmounted)
    }
}

/// Let the disk image `disk` have `bytes`, and its ext4 file system use them if `has_system`.
/// If that fails, it can be tried again with the same size.
pub fn grow(kernel: &Path, disk: &Path, bytes: u64, has_system: bool) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", disk.display());
    let points = DiskPoints::new(disk);
    if !points.list()?.points.is_empty() {
        return Err("remove its restore points first: they are for a disk of the present size".into());
    }
    points.tidy()?;
    let set_size = |bytes| {
        let image = OpenOptions::new().write(true).open(disk)?;
        image.set_len(bytes)?;
        image.sync_all()
    };
    let old = std::fs::metadata(disk).map_err(failed)?.len();
    if bytes < old {
        return Err(format!("the disk has {} GB already, and cannot become smaller", old >> 30));
    }
    if bytes > MAX_DISK_GIB << 30 {
        return Err(format!("a disk can have up to {MAX_DISK_GIB} GB"));
    }
    set_size(bytes).map_err(failed)?;
    if !has_system {
        return Ok(());
    }
    let begin = Instant::now();
    let system = ServiceSystem::start(kernel, disk).inspect_err(|_| {
        // Nothing has used the new part yet.
        let _ = set_size(old);
    })?;
    system.change(&["--grow", DEVICE, DIR]).map_err(|e| format!("the disk is larger, but not its file system: {e}"))?;
    tracing::info!("{} has {} GB now, after {:?}", disk.display(), bytes >> 30, begin.elapsed());
    Ok(())
}

/// Give the Linux on `disk`, which is a copy, a name and an identity of its own.
pub(crate) fn rename_system(kernel: &Path, disk: &Path, name: &str) -> Result<(), String> {
    ServiceSystem::start(kernel, disk)?.change(&["--rename-system", DIR, name])
}
