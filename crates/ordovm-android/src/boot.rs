//! Boot an Android system disk on OrdoVM with the Android guest kernel.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ordovm_dev::virtio::blk::DiskMode;
use ordovm_dev::virtio::nat::{
    DNS_IP, GATEWAY_IP, GUEST_DEFAULT_IP, NetSimConfig, PortForwardSpec, SUBNET_MASK,
};
use ordovm_vmm::{DiskSource, MicroVm, MicroVmConfig, RunReport, SharedDirConfig, mac_for_name};

use crate::android_disk::ANDROID_SHARE_TAG;

use crate::kernel_build::KernelBuildError;

#[derive(Debug, Clone)]
pub struct AndroidBootOptions {
    pub kernel: PathBuf,
    pub disk: PathBuf,
    /// Container entrypoint from the image (e.g. `/init qemu=1 androidboot.hardware=redroid`).
    pub entrypoint: Vec<String>,
    pub vcpus: u32,
    pub ram_mib: usize,
    pub timeout: Duration,
    /// Extra `androidboot.*` / init arguments.
    pub extra_args: Vec<String>,
    pub width: u32,
    pub height: u32,
    /// Host directory exposed to Android as the `droidbox` 9P share (`/mnt/droidbox`).
    pub share_dir: Option<PathBuf>,
    /// A folder of this computer that people and apps find at [`PC_FOLDER`].
    pub pc_folder: Option<PcFolder>,
    /// Host port forwarded to adbd (TCP 5555) inside Android, if any.
    pub adb_port: Option<u16>,
    /// guestd build copied to `<share>/bin/` before boot; Android runs it instead of the
    /// copy baked into the disk.
    pub guestd: Option<PathBuf>,
    /// Prepare the guest for a compact reset snapshot: the kernel zeroes freed pages
    /// (`init_on_free=1`) and the boot page cache is dropped once Android is ready, so the
    /// snapshot skips that memory. Costs some boot time; pointless without a snapshot.
    pub compact_snapshot: bool,
    /// How the system disk is opened: `CopyOnWrite` keeps every change in RAM and drops it
    /// at shutdown (required with a reset snapshot), `Persistent` writes through to the file.
    pub disk_mode: DiskMode,
    /// Instance name (MAC address, logs); defaults to the disk file name.
    pub instance: Option<String>,
    /// Android draws on the host's graphics card instead of its CPU.
    pub host_graphics: bool,
}

/// A folder of this computer that Android may use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PcFolder {
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}

/// Where Android shows the shared folder: next to `Download` and `Pictures`.
pub const PC_FOLDER: &str = "/sdcard/PC";
const PC_FOLDER_TAG: &str = "pcfolder";

/// The folder goes over Android's own view of its storage as well: that keeps what it has read of
/// a file, and would not notice when a program on this computer changes it.
const MOUNT_PC_FOLDER: &str = r#"
at=/data/media/0/PC
i=0
until [ -d /mnt/user/0/emulated/0/Android/data ] || [ $i -ge 100 ]; do sleep 0.1; i=$((i+1)); done
mkdir -p $at || exit 1
mount -t 9p -o trans=virtio,version=9p2000.L "$0" $at || { rmdir $at; exit 1; }
for view in user installer androidwritable; do
    mount -o bind $at /mnt/$view/0/emulated/0/PC || exit 1
done
"#;

/// Android must have started: before that, its storage is not there yet.
fn mount_pc_folder(vm: &mut MicroVm) -> Result<(), String> {
    use ordovm_proto::{GuestRequest, GuestResponse};
    let args = ["-c", MOUNT_PC_FOLDER, PC_FOLDER_TAG].map(String::from).to_vec();
    let request = GuestRequest::Exec { program: "sh".into(), args, timeout_ms: 20_000 };
    match vm.rpc_call(request, Duration::from_secs(25)) {
        Ok(GuestResponse::ExecResult { exit_code: 0, .. }) => Ok(()),
        Ok(GuestResponse::ExecResult { stderr, .. }) => Err(stderr),
        Ok(other) => Err(format!("unexpected answer: {other:?}")),
        Err(e) => Err(e.to_string()),
    }
}

/// Without a folder of this computer, nobody is to put files where it was.
fn remove_pc_folder(vm: &mut MicroVm) {
    let args = vec!["-c".into(), "rmdir /data/media/0/PC 2>/dev/null".into()];
    let request = ordovm_proto::GuestRequest::Exec { program: "sh".into(), args, timeout_ms: 5_000 };
    let _ = vm.rpc_call(request, Duration::from_secs(8));
}

/// Virtual CPUs of an Android guest unless told otherwise: four, or all that a small computer has.
pub fn default_vcpus() -> u32 {
    host_threads().min(4)
}

fn host_threads() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
}

/// Default Android guest RAM in MiB.
pub const DEFAULT_RAM_MIB: usize = 3008;
/// Smallest guest RAM accepted for Android, in MiB.
pub const MIN_RAM_MIB: usize = 640;
/// Largest number of virtual CPUs accepted for one guest.
pub const MAX_VCPUS: u32 = 64;

impl AndroidBootOptions {
    /// Reject resource settings Android cannot run with, before anything is started.
    pub fn validate(&self) -> Result<(), KernelBuildError> {
        if self.ram_mib < MIN_RAM_MIB {
            return Err(KernelBuildError::Other(format!(
                "Android needs at least {MIN_RAM_MIB} MiB of RAM (asked for {} MiB)",
                self.ram_mib
            )));
        }
        let max_vcpus = host_threads().min(MAX_VCPUS);
        if self.vcpus == 0 || self.vcpus > max_vcpus {
            return Err(KernelBuildError::Other(format!(
                "vCPUs must be between 1 and {max_vcpus} on this host (asked for {})",
                self.vcpus
            )));
        }
        Ok(())
    }

    /// Defaults for a pulled image under the OrdoVM data directory.
    pub fn new(kernel: PathBuf, disk: PathBuf, entrypoint: Vec<String>) -> Self {
        Self {
            kernel,
            disk,
            entrypoint,
            vcpus: default_vcpus(),
            ram_mib: DEFAULT_RAM_MIB,
            timeout: Duration::from_secs(120),
            extra_args: Vec::new(),
            width: 720,
            height: 1280,
            share_dir: None,
            pc_folder: None,
            adb_port: None,
            guestd: None,
            compact_snapshot: true,
            disk_mode: DiskMode::CopyOnWrite,
            instance: None,
            host_graphics: false,
        }
    }
}

/// Default Redroid runtime parameters: memfd, 60 FPS HWC frame stream.
pub const REDROID_DEFAULT_ARGS: &[&str] = &[
    "androidboot.use_memfd=1",
    "androidboot.use_redroid_stream=1",
    "androidboot.redroid_fps=60",
];

/// Kernel command line: kernel options, `androidboot.*` copies for `ro.boot.*` import, and
/// after `--` the container entrypoint arguments, which the kernel hands to init as argv.
pub fn android_cmdline(opts: &AndroidBootOptions) -> String {
    let init = opts.entrypoint.first().map(String::as_str).unwrap_or("/init");
    let mut init_args: Vec<String> = opts.entrypoint.iter().skip(1).cloned().collect();
    let graphics = if opts.host_graphics { "host" } else { "guest" };
    init_args.push(format!("androidboot.redroid_gpu_mode={graphics}"));
    init_args.extend(REDROID_DEFAULT_ARGS.iter().map(|s| s.to_string()));
    init_args.push(format!("androidboot.redroid_width={}", opts.width));
    init_args.push(format!("androidboot.redroid_height={}", opts.height));
    init_args.extend(opts.extra_args.iter().cloned());

    // Redroid stores eth0's address as a static IP config at post-fs-data (ipconfigstore),
    // as Docker configures it before the container starts. Without an address there,
    // NetworkStack crashes on a null LinkAddress and takes system_server down with it.
    init_args.push("androidboot.redroid_net_ndns=1".into());
    init_args.push(format!("androidboot.redroid_net_dns1={}", dotted(DNS_IP)));

    let androidboot: Vec<&str> = init_args
        .iter()
        .map(String::as_str)
        .filter(|a| a.starts_with("androidboot."))
        .collect();
    format!(
        "console=ttyS0 nokaslr no_timer_check tsc=reliable lpj=4000000 printk.devkmsg=on panic=-1{} \
         {} root=/dev/vda rw rootfstype=ext4 rootwait init={init} \
         androidboot.selinux=permissive {} -- {}",
        if opts.compact_snapshot { " init_on_free=1" } else { "" },
        kernel_ip_config(),
        androidboot.join(" "),
        init_args.join(" ")
    )
}

fn dotted(ip: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
}

/// Kernel IP autoconfiguration (`CONFIG_IP_PNP`) matching OrdoVM's user-mode NAT, so
/// eth0 is configured before Android's init runs.
pub fn kernel_ip_config() -> String {
    format!(
        "ip={}::{}:{}:ordovm:eth0:off",
        dotted(GUEST_DEFAULT_IP),
        dotted(GATEWAY_IP),
        dotted(SUBNET_MASK)
    )
}

/// Diagnostics gathered from inside Android over the guestd RPC channel.
#[derive(Debug, Clone)]
pub struct AndroidDiagnostics {
    /// `(label, output or error)` per query.
    pub sections: Vec<(String, String)>,
}

/// Queries run inside Android after boot: boot state, crash buffer, recent main/system log.
const DIAGNOSTIC_QUERIES: &[(&str, &str, &[&str])] = &[
    ("sys.boot_completed", "getprop", &["sys.boot_completed"]),
    ("crash buffer", "logcat", &["-d", "-b", "crash"]),
    ("main+system log (last 400)", "logcat", &["-d", "-b", "main", "-b", "system", "-t", "400"]),
];

/// Ask `ordovm-guestd` inside Android for diagnostics. Each query is independent so one
/// failing (e.g. guestd not started) still reports the others' errors.
pub fn collect_diagnostics(vm: &mut MicroVm) -> AndroidDiagnostics {
    use ordovm_proto::{GuestRequest, GuestResponse};
    let mut sections = Vec::new();
    let agent = match vm.rpc_call(GuestRequest::Ping { seq: 0 }, Duration::from_secs(20)) {
        Ok(GuestResponse::Pong { uptime_ms, exe, .. }) => {
            format!("exe={exe} uptime_ms={uptime_ms}")
        }
        Ok(other) => format!("unexpected reply: {other:?}"),
        Err(e) => format!("RPC failed: {e}"),
    };
    sections.push(("ordovm-guestd".to_string(), agent));
    for (label, program, args) in DIAGNOSTIC_QUERIES {
        let req = GuestRequest::Exec {
            program: program.to_string(),
            args: args.iter().map(|s| s.to_string()).collect(),
            timeout_ms: 15_000,
        };
        let text = match vm.rpc_call(req, Duration::from_secs(20)) {
            Ok(GuestResponse::ExecResult { exit_code, stdout, stderr, .. }) => {
                format!("(exit {exit_code})\n{stdout}{stderr}")
            }
            Ok(other) => format!("unexpected reply: {other:?}"),
            Err(e) => format!("RPC failed: {e}"),
        };
        sections.push((label.to_string(), text));
    }
    AndroidDiagnostics { sections }
}

/// Boot the disk (copy-on-write, so the image stays pristine) and run until `timeout`,
/// guest reset or shutdown. Returns the run report including the full serial log, and
/// with `diagnostics` also logcat / properties collected through ordovm-guestd.
pub fn boot_android_with_diagnostics(
    opts: &AndroidBootOptions,
    diagnostics: bool,
) -> Result<(RunReport, Option<AndroidDiagnostics>), KernelBuildError> {
    let mut vm = new_android_vm(opts)?;
    let report = vm.run_until(opts.timeout, None)?;
    let diag = diagnostics.then(|| collect_diagnostics(&mut vm));
    Ok((report, diag))
}

/// Boot and run until `timeout` (see [`boot_android_with_diagnostics`]).
pub fn boot_android(opts: &AndroidBootOptions) -> Result<RunReport, KernelBuildError> {
    Ok(boot_android_with_diagnostics(opts, false)?.0)
}

/// Timing of a ready Android instance.
#[derive(Debug, Clone, Copy)]
pub struct AndroidReady {
    /// Time until ordovm-guestd answered inside Android.
    pub agent_ms: u64,
    /// Time until `sys.boot_completed=1`.
    pub boot_completed_ms: u64,
}

/// Boot Android and return the running VM once `sys.boot_completed=1` (within `opts.timeout`),
/// with adb switched to TCP when `opts.adb_port` is set. The VM keeps running.
pub fn boot_android_ready(
    opts: &AndroidBootOptions,
) -> Result<(MicroVm, AndroidReady), KernelBuildError> {
    use ordovm_proto::{GuestRequest, GuestResponse};

    let mut vm = new_android_vm(opts)?;
    let started = Instant::now();
    vm.start();
    let deadline = started + opts.timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());

    // 1. Wait for the agent: early pings go unanswered until the service starts.
    let agent_ms = loop {
        if remaining().is_zero() {
            return Err(KernelBuildError::Other(format!(
                "ordovm-guestd did not answer within {:?}; serial tail:\n{}",
                opts.timeout,
                serial_tail(&vm.serial_output(), 40)
            )));
        }
        let wait = remaining().min(Duration::from_secs(3));
        if let Ok(GuestResponse::Pong { .. }) = vm.rpc_call(GuestRequest::Ping { seq: 0 }, wait) {
            break started.elapsed().as_millis() as u64;
        }
    };

    // 2. Wait for the framework to finish booting.
    let boot_completed_ms = loop {
        let req = GuestRequest::Exec {
            program: "getprop".into(),
            args: vec!["sys.boot_completed".into()],
            timeout_ms: 5_000,
        };
        if let Ok(GuestResponse::ExecResult { stdout, .. }) =
            vm.rpc_call(req, Duration::from_secs(10))
        {
            if stdout.trim() == "1" {
                break started.elapsed().as_millis() as u64;
            }
        }
        if remaining().is_zero() {
            return Err(KernelBuildError::Other(format!(
                "Android did not finish booting within {:?}",
                opts.timeout
            )));
        }
        std::thread::sleep(Duration::from_millis(500));
    };

    // 3. sys.boot_completed can be set before the first home screen frame is on screen; the
    //    boot animation only exits once the window manager has drawn it.
    loop {
        let req = GuestRequest::Exec {
            program: "getprop".into(),
            args: vec!["init.svc.bootanim".into()],
            timeout_ms: 5_000,
        };
        if let Ok(GuestResponse::ExecResult { stdout, .. }) =
            vm.rpc_call(req, Duration::from_secs(10))
        {
            if stdout.trim() != "running" {
                break;
            }
        }
        if remaining().is_zero() {
            return Err(KernelBuildError::Other(format!(
                "the boot animation did not finish within {:?}",
                opts.timeout
            )));
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    // 4. The home screen still fades in for a moment after that. Wait (bounded) until the
    //    screen shows something, so a snapshot taken now resets to a visible home screen.
    let settle_deadline = Instant::now() + Duration::from_secs(20).min(remaining());
    while Instant::now() < settle_deadline {
        if let Ok(GuestResponse::Screenshot { png_base64, .. }) =
            vm.rpc_call(GuestRequest::Screenshot, Duration::from_secs(20))
        {
            if screen_is_lit(&png_base64) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    if let Some(folder) = &opts.pc_folder {
        if let Err(e) = mount_pc_folder(&mut vm) {
            tracing::warn!("Android cannot use the folder {}: {e}", folder.path.display());
        }
    } else {
        remove_pc_folder(&mut vm);
    }

    if opts.adb_port.is_some() {
        enable_adb_tcp(&mut vm)?;
    }

    if opts.compact_snapshot {
        wait_until_quiet(&mut vm, Duration::from_secs(60).min(remaining()));
    }

    // 5. Drop the clean page cache left over from booting. With `init_on_free=1` the freed
    //    pages become zero pages, which a reset snapshot does not store at all (about 600 MiB
    //    less host memory for a 2 GiB guest). Files are re-read from disk when needed.
    let drop_caches = GuestRequest::Exec {
        program: "sh".into(),
        args: vec!["-c".into(), "sync && echo 3 > /proc/sys/vm/drop_caches".into()],
        timeout_ms: 20_000,
    };
    if opts.compact_snapshot {
        if let Err(e) = vm.rpc_call(drop_caches, Duration::from_secs(25)) {
            tracing::warn!("dropping the guest page cache failed: {e}");
        }
    }
    Ok((vm, AndroidReady { agent_ms, boot_completed_ms }))
}

/// `(idle, all)` CPU ticks since boot, out of `/proc/stat`.
fn cpu_ticks(stat: &str) -> Option<(u64, u64)> {
    let ticks: Vec<u64> = stat.lines().next()?.strip_prefix("cpu ")?.split_whitespace().map_while(|t| t.parse().ok()).collect();
    Some((*ticks.get(3)?, ticks.iter().take(8).sum()))
}

/// Wait, for at most `limit`, until Android has done most of the work it puts off until after
/// booting. A snapshot taken before that would repeat this work after every reset.
fn wait_until_quiet(vm: &mut MicroVm, limit: Duration) {
    use ordovm_proto::{GuestRequest, GuestResponse};
    let deadline = Instant::now() + limit;
    let mut before = None;
    let mut quiet = 0;
    while quiet < 2 && Instant::now() < deadline {
        let req = GuestRequest::Exec { program: "cat".into(), args: vec!["/proc/stat".into()], timeout_ms: 5_000 };
        let now = match vm.rpc_call(req, Duration::from_secs(10)) {
            Ok(GuestResponse::ExecResult { stdout, .. }) => cpu_ticks(&stdout),
            _ => None,
        };
        if let (Some((idle0, all0)), Some((idle, all))) = (before, now) {
            // At least three quarters of the time idle.
            quiet = if (idle - idle0) * 4 >= (all - all0) * 3 { quiet + 1 } else { 0 };
        }
        before = now;
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// `true` when at least 5% of a base64 PNG screenshot's pixels are not near-black.
fn screen_is_lit(png_base64: &str) -> bool {
    use base64::Engine as _;
    let Ok(png) = base64::engine::general_purpose::STANDARD.decode(png_base64.trim()) else {
        return false;
    };
    let Ok((_, _, rgba)) = ordovm_dev::virtio::gpu::decode_png(&png) else {
        return false;
    };
    let pixels = rgba.len() / 4;
    let lit = rgba
        .chunks_exact(4)
        .filter(|p| p[0] as u32 + p[1] as u32 + p[2] as u32 > 48)
        .count();
    pixels > 0 && lit * 20 >= pixels
}

fn serial_tail(serial: &str, lines: usize) -> String {
    let all: Vec<&str> = serial.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

pub(crate) fn new_android_vm_empty(opts: &AndroidBootOptions) -> Result<MicroVm, KernelBuildError> {
    opts.validate()?;
    let mut shared_dirs = Vec::new();
    if let Some(share) = &opts.share_dir {
        std::fs::create_dir_all(share.join("bin"))?;
        std::fs::create_dir_all(share.join("apk"))?;
        if let Some(guestd) = &opts.guestd {
            std::fs::copy(guestd, share.join("bin").join("droidbox-guestd"))?;
        }
        shared_dirs.push(SharedDirConfig {
            tag: ANDROID_SHARE_TAG.into(),
            host_path: share.clone(),
            read_only: false,
            // The agent in it runs as root.
            for_everyone: false,
        });
    }
    if let Some(folder) = &opts.pc_folder {
        shared_dirs.push(SharedDirConfig {
            tag: PC_FOLDER_TAG.into(),
            host_path: folder.path.clone(),
            read_only: folder.read_only,
            for_everyone: true,
        });
    }
    let vm = MicroVm::new(MicroVmConfig {
        vcpu_count: opts.vcpus,
        ram_mib: opts.ram_mib,
        display_width: opts.width,
        display_height: opts.height,
        disks: vec![DiskSource::FileMode {
            path: opts.disk.clone(),
            mode: opts.disk_mode,
            id: "ordovm-android".into(),
        }],
        shared_dirs,
        mac: mac_for_name(&instance_name(opts)),
        net_sim: android_net_sim(opts),
        host_graphics: opts.host_graphics,
        ..Default::default()
    })?;
    Ok(vm)
}

pub(crate) fn new_android_vm(opts: &AndroidBootOptions) -> Result<MicroVm, KernelBuildError> {
    let mut vm = new_android_vm_empty(opts)?;
    let kernel = std::fs::read(&opts.kernel)?;
    vm.load_linux(&kernel, None, &android_cmdline(opts))?;
    Ok(vm)
}

/// Instance name used for the MAC address: `opts.instance`, else the disk file name.
fn instance_name(opts: &AndroidBootOptions) -> String {
    if let Some(name) = &opts.instance {
        return name.clone();
    }
    opts.disk
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "android".into())
}

/// Default NAT plus the optional `127.0.0.1:<adb_port>` -> guest `5555` forward.
fn android_net_sim(opts: &AndroidBootOptions) -> NetSimConfig {
    let mut sim = NetSimConfig::internet_default();
    if let Some(port) = opts.adb_port {
        sim.port_forwards.push(PortForwardSpec {
            host_port: port,
            guest_port: ADB_GUEST_PORT,
        });
    }
    sim
}

/// adbd's TCP port inside Android.
pub const ADB_GUEST_PORT: u16 = 5555;

/// Make adbd listen on TCP [`ADB_GUEST_PORT`] (Redroid ships `ro.adb.secure=0`, so no key
/// exchange is needed). Pair with [`AndroidBootOptions::adb_port`] to reach it from the host.
pub fn enable_adb_tcp(vm: &mut MicroVm) -> Result<(), KernelBuildError> {
    use ordovm_proto::{GuestRequest, GuestResponse};
    let port = ADB_GUEST_PORT.to_string();
    for args in [
        vec!["service.adb.tcp.port".to_string(), port],
        vec!["ctl.restart".to_string(), "adbd".to_string()],
    ] {
        let req = GuestRequest::Exec {
            program: "setprop".into(),
            args,
            timeout_ms: 10_000,
        };
        match vm.rpc_call(req, Duration::from_secs(15))? {
            GuestResponse::ExecResult { exit_code: 0, .. } => {}
            other => {
                return Err(KernelBuildError::Other(format!("enabling adb over TCP failed: {other:?}")));
            }
        }
    }

    // The restart is asynchronous: wait until adbd listens, so callers (and the reset
    // snapshot taken right after boot) see a working adb.
    let listen = format!(":{:04X} ", ADB_GUEST_PORT);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let req = GuestRequest::Exec {
            program: "cat".into(),
            args: vec!["/proc/net/tcp6".into(), "/proc/net/tcp".into()],
            timeout_ms: 5_000,
        };
        if let Ok(GuestResponse::ExecResult { stdout, .. }) = vm.rpc_call(req, Duration::from_secs(10)) {
            if tcp_table_has_listener(&stdout, &listen) {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err(KernelBuildError::Other(format!(
                "adbd is not listening on port {ADB_GUEST_PORT} after restart"
            )));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// `true` when a `/proc/net/tcp{,6}` dump has a LISTEN (`0A`) socket on `local_port_suffix`
/// (formatted as `":15B3 "`).
fn tcp_table_has_listener(table: &str, local_port_suffix: &str) -> bool {
    table.lines().any(|line| {
        let mut cols = line.split_whitespace();
        let (Some(_), Some(local), Some(_), Some(state)) = (cols.next(), cols.next(), cols.next(), cols.next())
        else {
            return false;
        };
        format!("{local} ").ends_with(local_port_suffix) && state == "0A"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_settings_are_validated() {
        let mut opts = AndroidBootOptions::new(PathBuf::new(), PathBuf::new(), Vec::new());
        assert!(opts.validate().is_ok());
        opts.ram_mib = MIN_RAM_MIB - 1;
        assert!(opts.validate().is_err());
        opts.ram_mib = MIN_RAM_MIB;
        opts.vcpus = 1;
        assert!(opts.validate().is_ok());
        opts.vcpus = 0;
        assert!(opts.validate().is_err());
        opts.vcpus = MAX_VCPUS + 1;
        assert!(opts.validate().is_err());
    }

    #[test]
    fn idle_time_is_read_from_proc_stat() {
        let stat = "cpu  10 1 5 100 7 0 2 0 0 0\ncpu0 1 1 1 1\n";
        assert_eq!(cpu_ticks(stat), Some((100, 125)));
        assert_eq!(cpu_ticks(""), None);
    }

    #[test]
    fn adb_listener_is_found_only_in_listen_state() {
        let table = "  sl  local_address rem_address   st
   0: 00000000000000000000000000000000:15B3 00000000000000000000000000000000:0000 0A 0
   1: 0F02000A:15B3 0202000A:9C41 01 0
";
        assert!(tcp_table_has_listener(table, ":15B3 "));
        let established_only = "   1: 0F02000A:15B3 0202000A:9C41 01 0
";
        assert!(!tcp_table_has_listener(established_only, ":15B3 "));
        assert!(!tcp_table_has_listener(table, ":15B4 "));
    }

    #[test]
    fn cmdline_passes_entrypoint_args_to_init_after_double_dash() {
        let opts = AndroidBootOptions {
            kernel: PathBuf::new(),
            disk: PathBuf::new(),
            entrypoint: vec!["/init".into(), "qemu=1".into(), "androidboot.hardware=redroid".into()],
            vcpus: 4,
            ram_mib: 3008,
            timeout: Duration::from_secs(1),
            extra_args: vec!["androidboot.redroid_dpi=320".into()],
            width: 720,
            height: 1280,
            share_dir: None,
            pc_folder: None,
            adb_port: None,
            guestd: None,
            compact_snapshot: true,
            disk_mode: DiskMode::CopyOnWrite,
            instance: None,
            host_graphics: false,
        };
        let c = android_cmdline(&opts);
        let (kernel_part, init_part) = c.split_once(" -- ").unwrap();
        assert!(kernel_part.contains("init=/init"));
        assert!(kernel_part.contains("androidboot.hardware=redroid"));
        assert!(!kernel_part.contains("qemu=1"));
        assert!(init_part.starts_with("qemu=1 androidboot.hardware=redroid"));
        assert!(init_part.contains("androidboot.use_memfd=1"));
        assert!(init_part.contains("androidboot.redroid_dpi=320"));
        assert!(kernel_part.contains("ip=10.0.2.15::10.0.2.2:255.255.255.0:ordovm:eth0:off"));
        assert!(init_part.contains("androidboot.redroid_net_dns1=10.0.2.3"));
        assert!(c.len() < 4096);
    }
}
