//! `ordovm` — Single native pure-Rust CLI for the OrdoVM WHPX/KVM MicroVM,
//! Stage 1 Parallel CI/CD Test Runner, and Stage 2 AI Phone Agent Runtime / MCP Server.

mod agent;
mod gpu;
mod lab;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use ordovm_ai::client::{LiveApiInfo, RemoteHttpRuntime, find_live_api, remove_live_api, write_live_api};
use ordovm_ai::mcp::serve_mcp_stdio;
use ordovm_android::kernel_build::{KernelBuildOptions, KernelBuilder};
use ordovm_android::boot::{
    AndroidBootOptions, PC_FOLDER, PcFolder, android_cmdline, boot_android_ready, boot_android_with_diagnostics,
};
use ordovm_android::probe::probe_android_kernel;
use ordovm_android::system;
use ordovm_ai::server::{HttpAuth, generate_api_token, serve_http_listener};
use ordovm_android::devices::{DeviceSpec, DeviceStore, boot_device};
use ordovm_ai::{AgentRuntime, DeferredRuntime, LiveAgentSession, parse_android_ui_xml};
use ordovm_boot::kconfig::{AndroidReadiness, Need, OptionState, extract_kernel_config};
use ordovm_ci::junit::write_junit_xml;
use ordovm_ci::{CiSuiteConfig, CiTestSpec, run_suite_parallel, run_suite_single_vm};
use ordovm_dev::virtio::blk::{DiskMode, create_raw_disk_file};
use ordovm_dev::virtio::gpu::ScreenshotFormat;
use ordovm_dev::virtio::nat::{NetSimConfig, PortForwardSpec};
use ordovm_hv::default_backend;
use ordovm_image::iso9660::IsoImage;
use ordovm_image::oci::{ImageRef, OciPuller, PulledImage};
use ordovm_image::{
    DEFAULT_ALPINE_MINIROOTFS_URL, DEFAULT_UBUNTU_BASE_URL, OS_CATALOG, build_guestd_initramfs,
    find_catalog_entry, import_custom_tar_os, install_alpine_os, install_catalog_os,
    install_ubuntu_os, strip_aosp_rootfs,
};
use ordovm_mem::layout;
use ordovm_proto::{GuestRequest, GuestResponse};
use ordovm_snap::VmSnapshot;
use ordovm_vmm::linux_setup::{DEFAULT_USER, DESKTOP_DISK_MIB, DESKTOP_RAM_MIB, LinuxSetup, NewVm};
use ordovm_vmm::manager::{DesktopSpec, DiskLock, ManagedVmSpec, SharedDirSpec, VmManager, installer_needs};
use ordovm_vmm::paths;
use ordovm_vmm::raw_console::set_console_title;
use ordovm_vmm::{
    DiskSource, EXT4_ROOTFS_CMDLINE, MicroVm, MicroVmConfig, SharedDirConfig,
    provision_ext4_rootfs_disk,
};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "ordovm",
    version,
    about = "100% pure-Rust hardware-accelerated WHPX/KVM MicroVM for Mini-Android CI/CD & AI Phone Agents"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the graphics card of this computer and how fast it draws.
    Gpu,
    /// Inspect host hardware hypervisor capabilities (WHPX / KVM).
    Check,

    /// Inspect a kernel's embedded config and report whether it can run Android on OrdoVM.
    KernelCheck {
        #[arg(long, default_value_os_t = paths::kernel())]
        kernel: PathBuf,
        /// Also print every config option whose name contains this text (repeatable).
        #[arg(long)]
        show: Vec<String>,
    },

    /// Run bare-metal 64-bit Long Mode + UART + MMIO + Hardware Dirty-Page Snapshot self-test.
    Selftest,

    /// Boot any x86_64 Linux or Mini-Android kernel directly inside OrdoVM MicroVM.
    Run {
        #[arg(long, default_value_os_t = paths::kernel())]
        kernel: PathBuf,
        #[arg(long)]
        initrd: Option<PathBuf>,
        #[arg(long)]
        guestd: Option<PathBuf>,
        #[arg(long)]
        disk: Option<PathBuf>,
        /// Boot directly from `disk` as a persistent `ext4` root filesystem (`root=/dev/vda rw`, `initrd = None`).
        #[arg(long)]
        rootfs_disk: bool,
        /// Disk write mode: `persistent`, `cow`, or `ro`.
        #[arg(long, default_value = "persistent")]
        disk_mode: String,
        /// Number of virtual CPU cores (SMP).
        #[arg(long, default_value_t = 1)]
        cpus: u32,
        #[arg(long, default_value_t = 256)]
        ram: usize,
        /// Attach host folder via VirtIO-9P (`tag=C:\path\to\dir`, repeatable).
        #[arg(long)]
        share: Vec<String>,
        /// Simulated one-way network latency in milliseconds (VMware NetSim).
        #[arg(long, default_value_t = 0)]
        net_latency_ms: u32,
        /// Simulated packet loss percentage 0.0..100.0 (VMware NetSim).
        #[arg(long, default_value_t = 0.0)]
        net_loss_pct: f32,
        /// Simulated bandwidth cap in kbps, 0 = unlimited (VMware NetSim).
        #[arg(long, default_value_t = 0)]
        net_kbps: u32,
        /// Disable host NAT internet routing (keep local 10.0.2.2 gateway only).
        #[arg(long)]
        no_nat: bool,
        /// Forward host TCP port to guest TCP port (`HOST:GUEST`, e.g. `33890:3389`, `2222:22`, repeatable).
        #[arg(long)]
        port: Vec<String>,
        #[arg(
            long,
            default_value = "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1"
        )]
        cmdline: String,
        /// Run in live interactive terminal mode (stdin <-> COM1 ttyS0; press Ctrl+] to exit).
        #[arg(long)]
        interactive: bool,
        /// Optional Windows console window title (useful for GUI / EYRA automation).
        #[arg(long)]
        title: Option<String>,
        #[arg(long, default_value_t = 5)]
        timeout_secs: u64,
        #[arg(long)]
        stop_on: Option<String>,
    },

    /// Persistent VMware-style VM Manager (`create`, `list`, `info`, `start`, `exec`, `snapshot`, `clone`, `delete`).
    Vm {
        #[arg(long, default_value_os_t = paths::vm_store())]
        store: PathBuf,
        #[command(subcommand)]
        action: VmCmd,
    },

    /// Raw VirtIO-Blk disk image management (`create`, `info`).
    Disk {
        #[command(subcommand)]
        action: DiskCmd,
    },

    /// Android guest tooling (kernel build, ...).
    Android {
        #[command(subcommand)]
        action: AndroidCmd,
    },

    /// Capture and verify a compressed `.dbsnap` VM snapshot on disk.
    Snapshot {
        #[arg(long, default_value_os_t = paths::kernel())]
        kernel: PathBuf,
        #[arg(long, default_value_os_t = paths::guestd())]
        guestd: PathBuf,
        #[arg(long, default_value_t = 256)]
        ram: usize,
        #[arg(long)]
        out: PathBuf,
    },

    /// Image tools: AOSP stripper and pure-Rust CPIO initramfs packer.
    Image {
        #[command(subcommand)]
        action: ImageCmd,
    },

    /// Stage 1: Run a CI/CD test suite (supports true multi-VM `--parallel N` & JUnit XML).
    Test {
        /// Path to a JSON `CiSuiteConfig` file (omit with `--demo` to run built-in live suite).
        #[arg(long)]
        suite: Option<PathBuf>,
        /// Run built-in live 4-case isolation + VirtIO-Blk suite against local Linux + guestd.
        #[arg(long)]
        demo: bool,
        #[arg(long, default_value_os_t = paths::kernel())]
        kernel: PathBuf,
        #[arg(long, default_value_os_t = paths::guestd())]
        guestd: PathBuf,
        #[arg(long, default_value_t = 2)]
        parallel: usize,
        #[arg(long)]
        junit: Option<PathBuf>,
        #[arg(long)]
        json: Option<PathBuf>,
    },

    /// Internal isolated per-VM worker invoked by `ordovm test --parallel N`.
    #[command(hide = true)]
    CiWorker {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },

    /// Stage 2: Launch the pure-Rust AI Phone Agent HTTP API server.
    AiServe {
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: String,
        /// Bearer token clients must send (default: $ORDOVM_API_TOKEN, else a random one).
        #[arg(long)]
        token: Option<String>,
        /// Disable API authentication entirely (only for isolated test setups).
        #[arg(long)]
        insecure_no_auth: bool,
        #[arg(long, default_value_os_t = paths::kernel())]
        kernel: PathBuf,
        #[arg(long, default_value_os_t = paths::guestd())]
        guestd: PathBuf,
        #[arg(long, default_value_t = 256)]
        ram: usize,
        #[command(flatten)]
        target: AndroidTarget,
    },

    /// Background service that owns running Android devices, with one API and MCP for all.
    Lab {
        #[command(subcommand)]
        cmd: lab::LabCmd,
    },

    /// Drive a running Android device: screen elements, taps, shell, screenshots, benchmark.
    Agent {
        /// `auto` (first running device), a device name, or an API URL.
        #[arg(long, default_value = "auto")]
        to: String,
        /// Bearer token when `--to` is a URL (default: $ORDOVM_API_TOKEN).
        #[arg(long)]
        token: Option<String>,
        #[command(subcommand)]
        cmd: agent::AgentCmd,
    },

    /// Stage 2: Launch the universal MCP (Model Context Protocol) JSON-RPC 2.0 server over stdio.
    Mcp {
        /// Attach to an already-running OrdoVM device HTTP API instead of booting a new VM.
        /// Accepts `auto` (first live device in OrdoVM Manager / ai-serve), a device name (e.g.
        /// `pixel`), or an HTTP URL (e.g. `http://127.0.0.1:8080`).
        #[arg(long)]
        attach: Option<String>,
        /// Bearer token for `--attach http://...` (default: $ORDOVM_API_TOKEN).
        #[arg(long)]
        token: Option<String>,
        /// Attach to any live OrdoVM GUI / ai-serve device if one is running; otherwise boot a new VM.
        #[arg(long)]
        auto_attach: bool,
        #[arg(long, default_value_os_t = paths::kernel())]
        kernel: PathBuf,
        #[arg(long, default_value_os_t = paths::guestd())]
        guestd: PathBuf,
        #[arg(long, default_value_t = 256)]
        ram: usize,
        #[command(flatten)]
        target: AndroidTarget,
    },

    /// Run full live benchmark: cold boot, RAM usage, VirtIO RPC, 5x Dirty-Page Reset, UI tree & WebP screenshot.
    Bench {
        #[arg(long, default_value_os_t = paths::kernel())]
        kernel: PathBuf,
        #[arg(long, default_value_os_t = paths::guestd())]
        guestd: PathBuf,
        #[arg(long, default_value_t = 256)]
        ram: usize,
        #[arg(long, default_value_t = 5)]
        reset_iters: usize,
    },
}

/// Select a full Android guest instead of the minimal Linux agent VM.
#[derive(clap::Args, Debug, Clone)]
struct AndroidTarget {
    /// Serve a real Android instance (Redroid disk + Android kernel).
    #[arg(long)]
    android: bool,
    #[arg(long, default_value_os_t = paths::android_kernel())]
    android_kernel: PathBuf,
    #[arg(long, default_value_os_t = system::base_disk())]
    android_disk: PathBuf,
    #[arg(long, default_value_os_t = system::image_dir())]
    android_image: PathBuf,
    /// Host port forwarded to adbd inside Android (0 disables).
    #[arg(long, default_value_t = 5555)]
    adb_port: u16,
    /// Guest RAM for Android in MiB.
    #[arg(long, default_value_t = ordovm_android::boot::DEFAULT_RAM_MIB)]
    android_ram: usize,
    /// Virtual CPUs for Android.
    #[arg(long, default_value_t = ordovm_android::boot::default_vcpus())]
    android_vcpus: u32,
    /// Do not keep a reset snapshot: uses less host memory, but `reset` is unavailable.
    #[arg(long)]
    no_reset: bool,
    /// Serve a saved Android device (`ordovm android device create`); its own settings
    /// replace the --android-* options above.
    #[arg(long)]
    device: Option<String>,
}

fn existing_folder(folder: &std::path::Path) -> Result<PathBuf> {
    let folder = std::path::absolute(folder)?;
    if !folder.is_dir() {
        bail!("{} is not a folder", folder.display());
    }
    Ok(folder)
}

/// Prints how much of a disk is copied.
fn copy_progress(what: &'static str) -> impl FnMut(u64, u64) {
    let mut last = u64::MAX;
    move |done, total| {
        let percent = done * 100 / total.max(1);
        if percent / 10 != last / 10 {
            eprint!("\r[ordovm] {what}: {percent:>3}%");
            last = percent;
        }
    }
}

fn run_device_cmd(action: DeviceCmd) -> Result<()> {
    let store = DeviceStore::default_location();
    match action {
        DeviceCmd::Create { name, ram, vcpus, screen, dpi, adb_port, api_port, ai_testing, host_graphics } => {
            let (width, height) = parse_size(&screen).context("--screen must look like 720x1280")?;
            let (free_adb, free_api) = store.free_ports()?;
            let mut spec = DeviceSpec::new(&name);
            spec.ram_mib = ram;
            spec.vcpus = vcpus;
            spec.width = width;
            spec.height = height;
            spec.dpi = dpi;
            spec.adb_port = adb_port.unwrap_or(free_adb);
            spec.api_port = api_port.unwrap_or(free_api);
            spec.ai_testing = ai_testing;
            spec.host_graphics = host_graphics;
            let started = Instant::now();
            store.create(&spec, &mut copy_progress("copying the system disk"))?;
            eprintln!();
            println!(
                "Created device `{name}` in {:.1} s: {} MiB RAM, {} vCPUs, {width}x{height} @ {dpi} dpi, adb {}, AI API port {}, {} mode",
                started.elapsed().as_secs_f64(),
                spec.ram_mib,
                spec.vcpus,
                if spec.adb_port == 0 { "off".to_string() } else { spec.adb_port.to_string() },
                spec.api_port,
                if spec.ai_testing { "AI testing" } else { "normal" }
            );
        }
        DeviceCmd::List => {
            let devices = store.list()?;
            if devices.is_empty() {
                println!("No Android devices yet (ordovm android device create <name>).");
            }
            for d in devices {
                println!(
                    "{:<20} {:>6} MiB {:>2} vCPU {:>4}x{:<4} adb {:<5} api {:<5} {:<10} {}",
                    d.name,
                    d.ram_mib,
                    d.vcpus,
                    d.width,
                    d.height,
                    d.adb_port,
                    d.api_port,
                    if d.ai_testing { "AI testing" } else { "normal" },
                    if store.is_running(&d.name) { "running" } else { "stopped" }
                );
            }
        }
        DeviceCmd::Clone { from, to } => {
            let spec = store.clone_device(&from, &to, &mut copy_progress("copying the disk"))?;
            eprintln!();
            println!("Device `{to}` is a copy of `{from}`: adb {}, AI API port {}", spec.adb_port, spec.api_port);
        }
        DeviceCmd::Share { name, folder, read_only } => {
            let folder = folder.map(|folder| existing_folder(&folder)).transpose()?;
            let shared = folder.as_ref().map(|folder| format!("`{name}` has {} at {}.", folder.display(), PC_FOLDER));
            store.share_folder(&name, folder.map(|path| PcFolder { path, read_only }))?;
            println!("{}", shared.unwrap_or_else(|| format!("Nothing is shared with `{name}`.")));
        }
        DeviceCmd::Grow { name, gib } => {
            store.grow_disk(&name, gib)?;
            println!("The disk of `{name}` has {gib} GB now.");
        }
        DeviceCmd::Delete { name } => {
            store.delete(&name)?;
            println!("Deleted device `{name}`.");
        }
    }
    Ok(())
}

/// Boot Android until `sys.boot_completed=1` and wrap it in an agent session whose reset
/// snapshot is taken at that moment. Progress goes to stderr (stdout may carry MCP).
fn boot_android_agent(t: &AndroidTarget) -> Result<LiveAgentSession> {
    if let Some(name) = &t.device {
        let store = DeviceStore::default_location();
        eprintln!("[ordovm] booting Android device `{name}`");
        let running = boot_device(&store, name, t.android_kernel.clone(), &t.android_image, Some(paths::guestd()))?;
        eprintln!(
            "[ordovm] device `{name}` ready{}: agent after {} ms, boot_completed after {} ms ({} mode){}",
            if running.restored_from_quickboot { " [Quick-Boot]" } else { "" },
            running.ready.agent_ms,
            running.ready.boot_completed_ms,
            if running.spec.ai_testing { "AI testing" } else { "normal" },
            (running.spec.adb_port != 0)
                .then(|| format!(", adb on 127.0.0.1:{}", running.spec.adb_port))
                .unwrap_or_default()
        );
        // The run lock lives as long as this process (the OS releases it on exit).
        std::mem::forget(running.lock);
        let session = LiveAgentSession::new_android_with_snapshot(running.vm, running.base_snapshot)?
            .with_share(store.share_dir(name), ordovm_proto::ANDROID_SHARE);
        return Ok(session);
    }
    let entrypoint = PulledImage::open_config(&t.android_image)?.entrypoint()?;
    let share = paths::data_dir().join("android").join("share");
    let mut opts = AndroidBootOptions::new(t.android_kernel.clone(), t.android_disk.clone(), entrypoint);
    opts.timeout = Duration::from_secs(180);
    opts.share_dir = Some(share.clone());
    opts.guestd = Some(paths::guestd());
    opts.adb_port = (t.adb_port != 0).then_some(t.adb_port);
    opts.ram_mib = t.android_ram;
    opts.vcpus = t.android_vcpus;
    opts.compact_snapshot = !t.no_reset;
    eprintln!(
        "[ordovm] booting Android from {} ({} vCPUs, {} MiB RAM)",
        t.android_disk.display(),
        opts.vcpus,
        opts.ram_mib
    );
    let (vm, ready) = boot_android_ready(&opts)?;
    eprintln!(
        "[ordovm] Android ready: agent after {} ms, boot_completed after {} ms{}",
        ready.agent_ms,
        ready.boot_completed_ms,
        opts.adb_port
            .map(|p| format!(", adb on 127.0.0.1:{p}"))
            .unwrap_or_default()
    );
    let session = LiveAgentSession::new_android(vm, !t.no_reset)?.with_share(share, ordovm_proto::ANDROID_SHARE);
    match session.reset_snapshot_size() {
        Some((stored, raw)) => eprintln!(
            "[ordovm] reset snapshot: {} MiB in host memory ({} MiB of guest pages before compression)",
            stored >> 20,
            raw >> 20
        ),
        None => eprintln!("[ordovm] no reset snapshot (--no-reset): reset is disabled"),
    }
    Ok(session)
}

#[derive(Subcommand)]
enum AndroidCmd {
    /// Build the Android guest kernel (binder, binderfs, VirtIO built in) in a Debian builder VM.
    BuildKernel {
        /// Kernel series; the newest kernel.org release of it is used. Or a whole version, such as 6.18.70.
        #[arg(long, default_value = "6.18")]
        series: String,
        #[arg(long, default_value_os_t = paths::data_dir().join("android").join("kernel-build"))]
        work_dir: PathBuf,
        /// Kernel that runs the builder VM.
        #[arg(long, default_value_os_t = paths::kernel())]
        builder_kernel: PathBuf,
        #[arg(long, default_value_os_t = paths::data_file("debian-13-trixie-amd64.tar.gz"))]
        debian_rootfs: PathBuf,
        #[arg(long, default_value_os_t = paths::guestd())]
        guestd: PathBuf,
        #[arg(long, default_value_t = 4)]
        vcpus: u32,
        #[arg(long, default_value_t = 2816)]
        ram: usize,
        #[arg(long, default_value_t = 24)]
        disk_gib: u64,
        #[arg(long, default_value_t = 4)]
        jobs: u32,
    },
    /// Get Android ready for devices: download it (about 650 MB, once) and write its disk.
    Prepare,
    /// Build an ext4 Android system disk from a pulled OCI image (e.g. Redroid).
    BuildDisk {
        #[arg(long, default_value_os_t = system::image_dir())]
        image_dir: PathBuf,
        #[arg(long, default_value_os_t = system::base_disk())]
        disk: PathBuf,
        #[arg(long, default_value_t = 8)]
        size_gib: u64,
    },
    /// Boot an Android system disk with the Android guest kernel and capture its log.
    Boot {
        #[arg(long, default_value_os_t = paths::android_kernel())]
        kernel: PathBuf,
        #[arg(long, default_value_os_t = system::base_disk())]
        disk: PathBuf,
        /// OCI image dir whose entrypoint is used as init arguments.
        #[arg(long, default_value_os_t = system::image_dir())]
        image_dir: PathBuf,
        #[arg(long, default_value_t = 4)]
        vcpus: u32,
        #[arg(long, default_value_t = 3008)]
        ram: usize,
        #[arg(long, default_value_t = 120)]
        timeout_secs: u64,
        /// Extra init arguments, e.g. `androidboot.redroid_dpi=320` (repeatable).
        #[arg(long = "arg")]
        args: Vec<String>,
        /// Write the full serial log here.
        #[arg(long)]
        log: Option<PathBuf>,
        /// After the run, collect logcat and boot properties through ordovm-guestd.
        #[arg(long)]
        diagnostics: bool,
        /// Draw on the graphics card of this computer (experimental).
        #[arg(long)]
        host_graphics: bool,
    },
    /// Boot a kernel on OrdoVM and verify binderfs, binder devices, input, GPU and network.
    ProbeKernel {
        #[arg(long, default_value_os_t = paths::android_kernel())]
        kernel: PathBuf,
        #[arg(long, default_value_os_t = paths::guestd())]
        guestd: PathBuf,
        /// Boot with a verbose kernel log and print it.
        #[arg(long)]
        verbose: bool,
    },
    /// Manage saved Android devices (each with its own persistent disk).
    Device {
        #[command(subcommand)]
        action: DeviceCmd,
    },
    /// Run diagnostic commands in the kernel builder VM (`/build` mounted, tools installed).
    BuilderExec {
        /// Command to run, words separated by spaces (repeatable, run in order).
        #[arg(long = "cmd", required = true)]
        cmds: Vec<String>,
        #[arg(long, default_value_os_t = paths::data_dir().join("android").join("kernel-build"))]
        work_dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum DeviceCmd {
    /// Create a device with a private copy of the Android system disk.
    Create {
        name: String,
        /// Guest RAM in MiB.
        #[arg(long, default_value_t = ordovm_android::boot::DEFAULT_RAM_MIB)]
        ram: usize,
        #[arg(long, default_value_t = ordovm_android::boot::default_vcpus())]
        vcpus: u32,
        /// Screen size, e.g. 720x1280.
        #[arg(long, default_value = "720x1280")]
        screen: String,
        #[arg(long, default_value_t = 320)]
        dpi: u32,
        /// Host adb port (0: none); default: the first free one from 5555.
        #[arg(long)]
        adb_port: Option<u16>,
        /// Host port for the AI API; default: the first free one from 8080.
        #[arg(long)]
        api_port: Option<u16>,
        /// AI testing mode: changes are discarded at shutdown and reset is available.
        #[arg(long)]
        ai_testing: bool,
        /// Draw on the graphics card of this computer (experimental).
        #[arg(long)]
        host_graphics: bool,
    },
    /// List devices.
    List,
    /// Make a device that is what another one is now.
    Clone { from: String, to: String },
    /// Choose the folder of this computer that the system inside can use; it must be off.
    Share {
        name: String,
        /// Without one, nothing is shared any more.
        folder: Option<PathBuf>,
        /// The system inside cannot change anything in it.
        #[arg(long)]
        read_only: bool,
    },
    /// Make the disk of a device larger; it must be off.
    Grow {
        name: String,
        /// The new size in GB.
        gib: u64,
    },
    /// Delete a device and its disk.
    Delete { name: String },
}

#[derive(Subcommand)]
enum VmCmd {
    /// Create a persistent managed VM profile with optional disk & shared folders.
    Create {
        name: String,
        #[arg(long, default_value_t = 2)]
        cpus: u32,
        /// In MiB: 256, or 1536 with `--desktop`.
        #[arg(long)]
        ram: Option<usize>,
        /// 64, 8192 with `--system`, or 12288 with `--desktop`.
        #[arg(long)]
        disk_mib: Option<u64>,
        #[arg(long, default_value = "persistent")]
        disk_mode: String,
        #[arg(long, default_value_os_t = paths::kernel())]
        kernel: PathBuf,
        #[arg(long, default_value_os_t = paths::data_file("alpine-initrd.cpio.gz"))]
        initrd: PathBuf,
        /// Provision `disk.img` as a persistent `ext4` root filesystem (`root=/dev/vda`, `initrd = None` on boot).
        #[arg(long)]
        rootfs_disk: bool,
        /// Set up a complete system from the catalog (`ubuntu-24`, `debian-13`, `fedora-45`; all of them:
        /// `ordovm image catalog`): services, a user with `sudo`,
        /// tools and SSH. Downloads about 100 MB.
        #[arg(long, conflicts_with_all = ["initrd", "rootfs_disk", "no_nat"])]
        system: Option<String>,
        /// The user of that system.
        #[arg(long, default_value = DEFAULT_USER, requires = "system")]
        user: String,
        /// Public key that SSH lets in (a file such as `id_ed25519.pub`, repeatable).
        #[arg(long, requires = "system")]
        ssh_key: Vec<PathBuf>,
        /// With a graphical desktop (XFCE), a browser and a screen of this size. Downloads about
        /// 270 MB in all.
        #[arg(long, value_name = "SIZE", requires = "system", num_args = 0..=1, default_missing_value = "1280x800")]
        desktop: Option<String>,
        /// Draw on the graphics card of this computer: for 3D and videos.
        #[arg(long, requires = "desktop")]
        host_graphics: bool,
        #[arg(long)]
        share: Vec<String>,
        #[arg(long)]
        no_nat: bool,
        /// Forward host TCP port to guest TCP port (`HOST:GUEST`, e.g. `33890:3389`, repeatable).
        #[arg(long)]
        port: Vec<String>,
    },
    /// List all managed VMs, CPU/RAM/Disk specs, and snapshots.
    List,
    /// Show detailed JSON specification & snapshot inventory of a managed VM.
    Info { name: String },
    /// Boot a managed VM (interactive console or timed run).
    Start {
        name: String,
        #[arg(long)]
        interactive: bool,
        /// Auto-launch Windows built-in Remote Desktop (`mstsc.exe`) connected to the VM's forwarded RDP port (3389).
        #[arg(long)]
        rdp: bool,
        /// Extra runtime TCP port forwards (`HOST:GUEST`, repeatable; merged with vm.json ports).
        #[arg(long)]
        port: Vec<String>,
        /// Let the guest reach host 127.0.0.1 services via gateway 10.0.2.2 (off by default).
        #[arg(long)]
        allow_host_loopback: bool,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, default_value_t = 10)]
        timeout_secs: u64,
    },
    /// Boot a managed VM, execute a shell command inside guest OS, print output, and power off cleanly.
    Exec {
        name: String,
        /// Shell command string to execute inside guest OS.
        command: String,
        #[arg(long, default_value_t = 15)]
        timeout_secs: u64,
    },
    /// Capture a named `.dbsnap` snapshot of a managed VM after booting to prompt.
    Snapshot {
        name: String,
        snap_name: String,
        /// Seconds to wait for the guest shell prompt before giving up.
        #[arg(long, default_value_t = 30)]
        boot_timeout_secs: u64,
    },
    /// Resume a managed VM from a named snapshot (disk is copy-on-write unless `--persist`).
    Restore {
        name: String,
        snap_name: String,
        /// Write guest disk changes through to the VM disk (the snapshot becomes single-use).
        #[arg(long)]
        persist: bool,
        #[arg(long)]
        interactive: bool,
        #[arg(long, default_value_t = 10)]
        timeout_secs: u64,
    },
    /// List all named snapshots for a managed VM.
    Snapshots { name: String },
    /// Import ANY local OS file (`.tar.gz`, `.tar`, `.cpio.gz`, `.img`, or `.iso`) as a managed VM.
    Import {
        name: String,
        /// Path to local `.tar.gz`, `.tgz`, `.tar`, `.cpio.gz`, `.img`, `.raw`, or `.iso` file.
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value_t = 2)]
        cpus: u32,
        /// 256, or 1024 for an `.iso`, or 3072 for one with a screen.
        #[arg(long)]
        ram: Option<usize>,
        /// 512, or 8192 for an `.iso`, whose installer puts a system on it, or 25600 for one with a screen.
        #[arg(long)]
        disk_mib: Option<u64>,
        /// A screen of this size, a mouse and a keyboard, for an `.iso` with a graphical installer.
        #[arg(long, value_name = "SIZE", num_args = 0..=1, default_missing_value = "1280x800")]
        desktop: Option<String>,
        /// Draw on the graphics card of this computer: for 3D and videos.
        #[arg(long, requires = "desktop")]
        host_graphics: bool,
        /// For `.tar.gz`/`.tar` rootfs archives, install directly onto a persistent `ext4` `/dev/vda` disk.
        #[arg(long)]
        rootfs_disk: bool,
        #[arg(long, default_value_os_t = paths::kernel())]
        kernel: PathBuf,
        #[arg(long)]
        share: Vec<String>,
        /// Forward host TCP port to guest TCP port (`HOST:GUEST`, e.g. `33890:3389`, repeatable).
        #[arg(long)]
        port: Vec<String>,
    },
    /// Make a VM that is what another one is now; the Linux in it gets a name and an identity of its own.
    Clone { src: String, dst: String },
    /// Choose the folder of this computer that the system inside can use; it must be off.
    Share {
        name: String,
        /// Without one, nothing is shared any more.
        folder: Option<PathBuf>,
        /// The system inside cannot change anything in it.
        #[arg(long)]
        read_only: bool,
    },
    /// Make the disk of a VM larger; it must be off.
    Grow {
        name: String,
        /// The new size in GB.
        gib: u64,
    },
    /// Choose the ports of this computer that lead into a VM, such as `2222:22`; it must be off.
    Ports {
        name: String,
        /// `HOST:GUEST`; without any, none leads there any more.
        ports: Vec<String>,
    },
    /// Permanently delete a managed VM and its disk/snapshots.
    Delete { name: String },
}

#[derive(Subcommand)]
enum DiskCmd {
    /// Create a new sparse raw `.img` virtual disk for VirtIO-Blk.
    Create {
        path: PathBuf,
        #[arg(long, default_value_t = 64)]
        size_mib: u64,
    },
    /// Build a bootable persistent `ext4` rootfs `.img` disk from an existing `.cpio.gz` OS initramfs.
    BuildRootfs {
        path: PathBuf,
        #[arg(long, default_value_os_t = paths::data_file("ubuntu-initrd.cpio.gz"))]
        initrd: PathBuf,
        #[arg(long, default_value_os_t = paths::kernel())]
        kernel: PathBuf,
        #[arg(long, default_value_t = 512)]
        size_mib: u64,
    },
    /// Display raw disk image size and sector count.
    Info { path: PathBuf },
}

/// The managed VM's hardware (see [`ManagedVmSpec::vm_config`]).
fn managed_vm_config(spec: &ManagedVmSpec, echo_serial_stdout: bool, disk_mode: DiskMode) -> MicroVmConfig {
    MicroVmConfig { echo_serial_stdout, ..spec.vm_config(disk_mode) }
}

/// Run `command` as root with the agent of a complete system, and shut that down afterwards.
fn exec_with_agent(mut vm: MicroVm, command: &str, timeout: Duration) -> Result<()> {
    let mut shell = |command: &str, timeout: Duration| {
        let args = vec!["-c".into(), command.into()];
        let request = GuestRequest::Exec { program: "sh".into(), args, timeout_ms: timeout.as_millis() as u64 };
        vm.rpc_call(request, timeout + Duration::from_secs(5))
    };
    let answer = shell(command, timeout)?;
    let _ = shell("sync; (sleep 0.1; exec /usr/local/bin/ordovm-guestd --poweroff) >/dev/null 2>&1 &", Duration::from_secs(20));
    let _ = vm.run_until(Duration::from_secs(20), None);
    let GuestResponse::ExecResult { exit_code, stdout, stderr, .. } = answer else { bail!("the VM answered {answer:?}") };
    print!("{stdout}");
    eprint!("{stderr}");
    if exit_code != 0 {
        bail!("exit code {exit_code}");
    }
    Ok(())
}

fn load_managed_kernel(vm: &mut MicroVm, spec: &ManagedVmSpec) -> Result<()> {
    spec.load_kernel(vm).map(|_| ()).map_err(anyhow::Error::msg)
}

/// A disk that is there already may be the only copy of a machine.
fn refuse_to_replace(path: &Path) -> Result<()> {
    if path.exists() {
        bail!("{} exists already and is left as it is; choose another name, or delete it first", path.display());
    }
    Ok(())
}

/// `1280x800`
fn parse_size(size: &str) -> Option<(u32, u32)> {
    let (width, height) = size.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

fn parse_desktop(size: &str, host_graphics: bool) -> Result<DesktopSpec> {
    let (width, height) = parse_size(size).context("--desktop must look like 1280x800")?;
    Ok(DesktopSpec { width, height, host_graphics, ..Default::default() })
}

fn parse_disk_mode(s: &str) -> Result<DiskMode> {
    match s.to_ascii_lowercase().as_str() {
        "persistent" | "rw" => Ok(DiskMode::Persistent),
        "cow" | "overlay" => Ok(DiskMode::CopyOnWrite),
        "ro" | "readonly" | "read-only" => Ok(DiskMode::ReadOnly),
        other => bail!("invalid --disk-mode '{other}' (expected persistent, cow, or ro)"),
    }
}

fn parse_share_arg(s: &str) -> Result<SharedDirSpec> {
    let (tag, path) = s
        .split_once('=')
        .ok_or_else(|| anyhow::anyhow!("invalid --share '{s}' (expected tag=C:\\path\\dir)"))?;
    if tag.is_empty() || path.is_empty() {
        bail!("invalid --share '{s}' (tag and path must be non-empty)");
    }
    Ok(SharedDirSpec {
        tag: tag.to_string(),
        host_path: PathBuf::from(path),
        read_only: false,
    })
}

fn parse_port_forward(s: &str) -> Result<PortForwardSpec> {
    let (h, g) = s.split_once(':').ok_or_else(|| {
        anyhow::anyhow!("invalid --port '{s}' (expected HOST:GUEST, e.g. 33890:3389)")
    })?;
    let host_port: u16 = h
        .trim()
        .parse()
        .with_context(|| format!("invalid host port in --port '{s}'"))?;
    let guest_port: u16 = g
        .trim()
        .parse()
        .with_context(|| format!("invalid guest port in --port '{s}'"))?;
    if host_port == 0 || guest_port == 0 {
        bail!("invalid --port '{s}' (ports must be in range 1..=65535)");
    }
    Ok(PortForwardSpec {
        host_port,
        guest_port,
    })
}

fn format_port_forwards(pfs: &[PortForwardSpec]) -> String {
    if pfs.is_empty() {
        return "-".to_string();
    }
    pfs.iter()
        .map(|p| {
            if p.guest_port == 3389 {
                format!("RDP:{}", p.host_port)
            } else {
                format!("{}->{}", p.host_port, p.guest_port)
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Spawn Windows's built-in Remote Desktop client (`mstsc.exe`) after a short delay
/// so guest `xrdp` has finished binding port 3389. Zero custom GUI code required.
fn schedule_rdp_client_launch(host_port: u16) {
    let target = format!("127.0.0.1:{host_port}");
    eprintln!(
        "[ordovm-rdp] Remote Desktop 127.0.0.1:{host_port} -> guest:3389 active."
    );
    eprintln!(
        "[ordovm-rdp] Launching Windows Remote Desktop (mstsc.exe /v:{target} /w:1152 /h:680) in 2s..."
    );
    eprintln!(
        "[ordovm-rdp] Desktop Login: username = ordovm | password = ordovm"
    );
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(2200));
        #[cfg(target_os = "windows")]
        {
            let _ = std::process::Command::new("mstsc.exe")
                .args([format!("/v:{target}"), "/w:1152".to_string(), "/h:680".to_string()])
                .spawn();
        }
        #[cfg(not(target_os = "windows"))]
        {
            eprintln!("[ordovm-rdp] Connect any RDP client to {target}");
        }
    });
}

#[derive(Subcommand)]
enum ImageCmd {
    /// Pull an OCI / Docker image (e.g. `redroid/redroid:12.0.0_64only-latest`) with digest checks.
    Pull {
        image: String,
        /// Output directory (default: `<data>/oci/<repository>_<tag>`).
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long, default_value = "linux")]
        os: String,
        #[arg(long, default_value = "amd64")]
        arch: String,
    },
    /// List all built-in official x86_64 Linux OS distros available for 1-click install.
    Catalog,
    /// Download & install any official OS from the built-in catalog (`ordovm image catalog` lists them).
    Install {
        /// Catalog OS ID (run `ordovm image catalog` to see all options).
        os: String,
        #[arg(long, default_value_os_t = paths::data_dir())]
        data_dir: PathBuf,
        #[arg(long)]
        guestd: Option<PathBuf>,
    },
    /// Convert ANY local x86_64 Linux `.tar.gz`, `.tgz`, or `.tar` rootfs into a bootable OrdoVM initramfs.
    ImportTar {
        #[arg(long)]
        tar: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        guestd: Option<PathBuf>,
    },
    /// Inspect an ISO-9660 `.iso` image in pure Rust and show detected Linux/Android boot assets.
    InspectIso {
        iso: PathBuf,
    },
    /// Download official Alpine Linux x86_64 (~3.4 MiB) in pure Rust and pack a bootable OS initramfs.
    InstallAlpine {
        #[arg(long, default_value = DEFAULT_ALPINE_MINIROOTFS_URL)]
        url: String,
        #[arg(long, default_value_os_t = paths::data_file("alpine-minirootfs.tar.gz"))]
        cache: PathBuf,
        #[arg(long, default_value_os_t = paths::data_file("alpine-initrd.cpio.gz"))]
        out: PathBuf,
        #[arg(long)]
        guestd: Option<PathBuf>,
    },
    /// Download official Ubuntu 24.04.3 LTS x86_64 Base (~28.6 MiB) in pure Rust and pack a bootable OS initramfs.
    InstallUbuntu {
        #[arg(long, default_value = DEFAULT_UBUNTU_BASE_URL)]
        url: String,
        #[arg(long, default_value_os_t = paths::data_file("ubuntu-base-24.04.3-amd64.tar.gz"))]
        cache: PathBuf,
        #[arg(long, default_value_os_t = paths::data_file("ubuntu-initrd.cpio.gz"))]
        out: PathBuf,
        #[arg(long)]
        guestd: Option<PathBuf>,
    },
    /// Strip an unpacked AOSP rootfs into OrdoVM's low-RAM headless "Alpine Android" profile.
    Strip {
        #[arg(long)]
        rootfs: PathBuf,
        #[arg(long)]
        guestd: Option<PathBuf>,
    },
    /// Pack a pure-Rust static `ordovm-guestd` binary into a bootable Linux CPIO initramfs.
    PackInitrd {
        #[arg(long, default_value_os_t = paths::guestd())]
        guestd: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
}

fn boot_guestd_vm(kernel: &Path, guestd: &Path, ram_mib: usize) -> Result<(MicroVm, u64)> {
    let kernel_bytes = fs::read(kernel)
        .with_context(|| format!("failed to read kernel: {}", kernel.display()))?;
    let guestd_bytes = fs::read(guestd)
        .with_context(|| format!("failed to read guestd binary: {}", guestd.display()))?;
    let initrd = build_guestd_initramfs(&guestd_bytes, &[]);

    let mut vda = vec![0u8; 64 * 1024];
    vda[..13].copy_from_slice(b"ORDOVM-VDA-OK");

    let mut vm = MicroVm::new(MicroVmConfig {
        ram_mib,
        enable_local_apic: true,
        echo_serial_stdout: false,
        disks: vec![DiskSource::Memory {
            bytes: vda,
            read_only: false,
            id: "ordovm-vda".into(),
        }],
        ..Default::default()
    })?;

    vm.load_linux(
        &kernel_bytes,
        Some(&initrd),
        "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1",
    )?;
    // Immediately free host heap copies of kernel & initramfs before running vCPU.
    drop(kernel_bytes);
    drop(guestd_bytes);
    drop(initrd);
    let report = vm.run_until(
        Duration::from_secs(10),
        Some("RPC_LISTENING"),
    )?;
    if !report
        .serial_output
        .contains("RPC_LISTENING")
    {
        bail!(
            "guestd failed to reach RPC_LISTENING (stop={}): {}",
            report.stop_reason,
            report.serial_output
        );
    }
    Ok((vm, report.elapsed_ms))
}

fn prompt_line(prompt: &str) -> Result<String> {
    use std::io::Write;
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    let n = io::stdin().read_line(&mut line)?;
    if n == 0 {
        return Ok("0".to_string());
    }
    Ok(line.trim().to_string())
}

fn run_self_subcommand(args: &[&str]) -> Result<()> {
    let exe = std::env::current_exe().context("locate ordovm.exe")?;
    let status = std::process::Command::new(exe)
        .args(args)
        .status()
        .context("launch ordovm subcommand")?;
    if !status.success() {
        eprintln!("\n[ordovm] command exited with status: {status}");
    }
    Ok(())
}

/// Interactive single-window launcher menu opened when `ordovm.exe` is double-clicked with no arguments.
fn run_interactive_launcher_menu() -> Result<()> {
    set_console_title("OrdoVM - Pure-Rust Hardware MicroVM");
    let mgr = VmManager::new(paths::vm_store()).map_err(|e| anyhow::anyhow!(e))?;

    loop {
        let vms = mgr.list().unwrap_or_default();
        println!("\n==============================================================");
        println!("  OrdoVM - Pure-Rust Hardware MicroVM (WHPX / Intel VT-x)");
        println!("==============================================================");
        if vms.is_empty() {
            println!("  No VMs yet. Press [O] to create Ubuntu/Debian/Alpine.");
        } else {
            println!("  Virtual Machines ({}):", paths::vm_store().display());
            for (idx, vm) in vms.iter().enumerate() {
                let pf_tag = if vm.port_forwards.is_empty() {
                    String::new()
                } else {
                    format!(" | {}", format_port_forwards(&vm.port_forwards))
                };
                println!(
                    "    [{}] {:<14} | {} vCPU | {} MiB RAM | {} MiB ({}){}",
                    idx + 1,
                    vm.name,
                    vm.vcpus,
                    vm.ram_mib,
                    vm.disk_mib,
                    if vm.root_on_disk { "ext4-disk" } else { "initramfs" },
                    pf_tag
                );
            }
        }
        println!();
        println!("  Actions:");
        if !vms.is_empty() {
            println!("    [1..{}] Start VM (press Enter to start '{}')", vms.len(), vms[0].name);
            println!("    [R]    Start VM + Open Windows Remote Desktop (mstsc.exe GUI)");
        }
        println!("    [O]    Create VM from OS Catalog (Ubuntu, Debian, Alpine...)");
        println!("    [I]    Import Custom OS File (.tar.gz / .tar / .cpio.gz / .img / .iso)");
        println!("    [K]    Clone a VM");
        println!("    [D]    Delete a VM");
        println!("    [C]    Hardware Hypervisor Check");
        println!("    [0]    Exit");
        println!();

        let default_hint = if !vms.is_empty() { "1" } else { "O" };
        let choice = prompt_line(&format!("Select [{default_hint}]: "))?;
        let choice = if choice.is_empty() {
            default_hint.to_string()
        } else {
            choice
        };

        if choice == "0" || choice.eq_ignore_ascii_case("q") || choice.eq_ignore_ascii_case("exit") {
            break;
        }

        if let Ok(num) = choice.parse::<usize>() {
            if num >= 1 && num <= vms.len() {
                let vm = &vms[num - 1];
                let has_rdp = vm.port_forwards.iter().any(|p| p.guest_port == 3389);
                let mut open_rdp = false;
                if has_rdp {
                    let ans = prompt_line(
                        "Open Windows Remote Desktop (mstsc.exe) automatically? (y/n) [y]: ",
                    )?;
                    open_rdp = ans.is_empty()
                        || ans.eq_ignore_ascii_case("y")
                        || ans.eq_ignore_ascii_case("yes");
                }
                println!(
                    "\nStarting '{}'{}... (type 'poweroff' or press Ctrl+] to return to menu)\n",
                    vm.name,
                    if open_rdp { " + Remote Desktop (mstsc.exe)" } else { "" }
                );
                if open_rdp {
                    let _ = run_self_subcommand(&["vm", "start", &vm.name, "--interactive", "--rdp"]);
                } else {
                    let _ = run_self_subcommand(&["vm", "start", &vm.name, "--interactive"]);
                }
                set_console_title("OrdoVM - Pure-Rust Hardware MicroVM");
                continue;
            }
        }

        match choice.to_ascii_uppercase().as_str() {
            "R" => {
                if vms.is_empty() {
                    println!("No VMs found.");
                    continue;
                }
                let default_rdp_vm = vms
                    .iter()
                    .find(|v| v.port_forwards.iter().any(|p| p.guest_port == 3389))
                    .unwrap_or(&vms[0]);
                let pick = prompt_line(&format!(
                    "VM name or number to open with Remote Desktop [{}]: ",
                    default_rdp_vm.name
                ))?;
                let target_name = if pick.is_empty() {
                    default_rdp_vm.name.clone()
                } else if let Ok(n) = pick.parse::<usize>() {
                    if n >= 1 && n <= vms.len() {
                        vms[n - 1].name.clone()
                    } else {
                        println!("Invalid VM number.");
                        continue;
                    }
                } else {
                    pick
                };
                println!(
                    "\nStarting '{target_name}' + Windows Remote Desktop (mstsc.exe)..."
                );
                let _ = run_self_subcommand(&[
                    "vm",
                    "start",
                    &target_name,
                    "--interactive",
                    "--rdp",
                ]);
                set_console_title("OrdoVM - Pure-Rust Hardware MicroVM");
            }
            "O" | "U" | "A" => {
                println!("\n--- Official x86_64 Linux OS Catalog ---");
                for (i, os) in OS_CATALOG.iter().enumerate() {
                    println!(
                        "  [{}] {:<12} - {} ({} MiB RAM, {})",
                        i + 1,
                        os.id,
                        os.display_name,
                        os.default_ram_mib,
                        if os.supports_ext4_rootfs { "ext4 disk" } else { "initramfs" }
                    );
                }
                let os_pick = prompt_line("Select OS [1]: ")?;
                let os_idx = os_pick.parse::<usize>().unwrap_or(1).saturating_sub(1);
                let Some(entry) = OS_CATALOG.get(os_idx) else {
                    println!("Invalid OS selection.");
                    continue;
                };
                let initrd_path = paths::data_dir().join(entry.initrd_filename);
                if !initrd_path.exists() {
                    println!("\nDownloading & preparing {} ...", entry.display_name);
                    run_self_subcommand(&["image", "install", entry.id])?;
                }
                let default_name = entry.id.replace('.', "");
                let name = prompt_line(&format!("VM name [{default_name}]: "))?;
                let name = if name.is_empty() { default_name } else { name };
                let cpus = prompt_line("vCPUs [2]: ")?;
                let cpus = if cpus.is_empty() { "2".to_string() } else { cpus };
                let ram = prompt_line(&format!("RAM MiB [{}]: ", entry.default_ram_mib))?;
                let ram = if ram.is_empty() {
                    entry.default_ram_mib.to_string()
                } else {
                    ram
                };
                let disk = prompt_line(&format!("Disk MiB [{}]: ", entry.default_disk_mib))?;
                let disk = if disk.is_empty() {
                    entry.default_disk_mib.to_string()
                } else {
                    disk
                };
                let _ = fs::create_dir_all(paths::shared_dir());
                let share = format!("hostshare={}", paths::shared_dir().display());
                let initrd_str = initrd_path.to_string_lossy().to_string();
                let mut args = vec![
                    "vm",
                    "create",
                    &name,
                    "--cpus",
                    &cpus,
                    "--ram",
                    &ram,
                    "--disk-mib",
                    &disk,
                    "--disk-mode",
                    "persistent",
                    "--initrd",
                    &initrd_str,
                    "--share",
                    &share,
                ];
                if entry.supports_ext4_rootfs {
                    args.push("--rootfs-disk");
                }
                run_self_subcommand(&args)?;
            }
            "I" => {
                println!("\n--- Import Custom OS (.tar.gz / .tar / .cpio.gz / .img / .iso) ---");
                let raw_path = prompt_line("Drag & drop or paste file path: ")?;
                let cleaned = raw_path.trim().trim_matches('"').trim_matches('\'').to_string();
                if cleaned.is_empty() {
                    continue;
                }
                let name = prompt_line("VM name [custom-vm]: ")?;
                let name = if name.is_empty() { "custom-vm".to_string() } else { name };
                let cpus = prompt_line("vCPUs [2]: ")?;
                let cpus = if cpus.is_empty() { "2".to_string() } else { cpus };
                let ram = prompt_line("RAM MiB [256]: ")?;
                let ram = if ram.is_empty() { "256".to_string() } else { ram };
                let _ = fs::create_dir_all(paths::shared_dir());
                let share = format!("hostshare={}", paths::shared_dir().display());
                let lower = cleaned.to_ascii_lowercase();
                let mut args = vec![
                    "vm",
                    "import",
                    &name,
                    "--file",
                    &cleaned,
                    "--cpus",
                    &cpus,
                    "--ram",
                    &ram,
                    "--share",
                    &share,
                ];
                if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") || lower.ends_with(".tar") {
                    let ext4 = prompt_line("Install onto persistent ext4 root disk? (y/n) [y]: ")?;
                    if ext4.is_empty() || ext4.eq_ignore_ascii_case("y") || ext4.eq_ignore_ascii_case("yes") {
                        args.push("--rootfs-disk");
                    }
                }
                run_self_subcommand(&args)?;
                let _ = prompt_line("\nPress Enter to continue...");
            }
            "K" => {
                let src = prompt_line("Source VM name: ")?;
                let dst = prompt_line("New clone name: ")?;
                if !src.is_empty() && !dst.is_empty() {
                    run_self_subcommand(&["vm", "clone", &src, &dst])?;
                }
            }
            "D" => {
                let name = prompt_line("VM name to delete: ")?;
                if !name.is_empty() {
                    let confirm = prompt_line(&format!("Delete '{name}' permanently? (yes/no): "))?;
                    if confirm.eq_ignore_ascii_case("yes") || confirm.eq_ignore_ascii_case("y") {
                        run_self_subcommand(&["vm", "delete", &name])?;
                    }
                }
            }
            "C" => {
                run_self_subcommand(&["check"])?;
                let _ = prompt_line("\nPress Enter to continue...");
            }
            _ => {
                println!("Invalid choice '{choice}'.");
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,ordovm_lab=info")),
        )
        .init();

    let cli = Cli::parse();
    let Some(cmd) = cli.cmd else {
        if let Err(e) = run_interactive_launcher_menu() {
            eprintln!("\n[ordovm error] {e:#}");
            let _ = prompt_line("Press Enter to close...");
        }
        return Ok(());
    };

    match cmd {
        Cmd::Android {
            action:
                AndroidCmd::BuildKernel {
                    series,
                    work_dir,
                    builder_kernel,
                    debian_rootfs,
                    guestd,
                    vcpus,
                    ram,
                    disk_gib,
                    jobs,
                },
        } => {
            let started = Instant::now();
            let mut log = |msg: &str| {
                println!("[{:>6.1}s] {msg}", started.elapsed().as_secs_f64());
            };
            let image = KernelBuilder::new(
                KernelBuildOptions {
                    work_dir,
                    builder_kernel,
                    debian_rootfs,
                    guestd,
                    series,
                    vcpus,
                    ram_mib: ram,
                    disk_gib,
                    jobs,
                },
                &mut log,
            )
            .run()?;
            println!("Kernel: {}", image.display());
        }
        Cmd::Android { action: AndroidCmd::Prepare } => {
            if system::is_prepared() {
                println!("Android is ready already: {}", system::base_disk().display());
                return Ok(());
            }
            let started = Instant::now();
            system::prepare(&mut |what, percent| {
                println!("[{:>6.1}s] {percent:>3} %  {what}", started.elapsed().as_secs_f64());
            })?;
        }
        Cmd::Android {
            action: AndroidCmd::BuildDisk { image_dir, disk, size_gib },
        } => {
            let started = Instant::now();
            let mut log = |msg: &str| println!("[{:>6.1}s] {msg}", started.elapsed().as_secs_f64());
            let image = PulledImage::open(&image_dir)?;
            system::build_disk(&image, &disk, size_gib, &mut log)?;
            println!("Android disk: {}", disk.display());
        }
        Cmd::Android {
            action:
                AndroidCmd::Boot {
                    kernel,
                    disk,
                    image_dir,
                    vcpus,
                    ram,
                    timeout_secs,
                    args,
                    log,
                    diagnostics,
                    host_graphics,
                },
        } => {
            let entrypoint = PulledImage::open_config(&image_dir)?.entrypoint()?;
            let opts = AndroidBootOptions {
                pc_folder: None,
                kernel,
                disk,
                entrypoint,
                vcpus,
                ram_mib: ram,
                timeout: Duration::from_secs(timeout_secs),
                extra_args: args,
                width: 720,
                height: 1280,
                share_dir: Some(paths::data_dir().join("android").join("share")),
                guestd: Some(paths::guestd()),
                adb_port: None,
                compact_snapshot: false,
                disk_mode: ordovm_dev::virtio::blk::DiskMode::CopyOnWrite,
                instance: None,
                host_graphics,
            };
            println!("cmdline: {}", android_cmdline(&opts));
            let (report, diag) = boot_android_with_diagnostics(&opts, diagnostics)?;
            if let Some(path) = &log {
                let mut text = report.serial_output.clone();
                if let Some(d) = &diag {
                    for (label, out) in &d.sections {
                        text.push_str(&format!("\n\n===== {label} =====\n{out}"));
                    }
                }
                fs::write(path, text)?;
            }
            if let Some(d) = &diag {
                for (label, out) in &d.sections {
                    let lines: Vec<&str> = out.lines().collect();
                    let start = lines.len().saturating_sub(25);
                    println!("===== {label} ({} lines) =====", lines.len());
                    for l in &lines[start..] {
                        println!("{l}");
                    }
                }
            }
            let tail: Vec<&str> = report.serial_output.lines().rev().take(60).collect();
            for line in tail.iter().rev() {
                println!("{line}");
            }
            println!(
                "\n[android] stopped={} elapsed={} ms serial={} bytes",
                report.stop_reason,
                report.elapsed_ms,
                report.serial_output.len()
            );
        }
        Cmd::Android {
            action: AndroidCmd::ProbeKernel { kernel, guestd, verbose },
        } => {
            let report = probe_android_kernel(&kernel, &guestd, verbose)?;
            if verbose {
                println!("--- kernel log ---
{}--- end kernel log ---
", report.serial_log);
            }
            println!("Kernel      : {}", report.kernel_release);
            println!("Boot to RPC : {} ms", report.boot_ms);
            println!("GPU flushes : {}\n", report.display_flushes);
            for c in &report.checks {
                println!("  [{}] {:<32} {}", if c.ok { "ok" } else { "FAIL" }, c.name, c.detail);
            }
            if !report.all_ok() {
                bail!("kernel is missing Android prerequisites at runtime");
            }
            println!("\nAll Android runtime prerequisites verified inside the guest.");
        }
        Cmd::Android {
            action: AndroidCmd::Device { action },
        } => run_device_cmd(action)?,
        Cmd::Android {
            action: AndroidCmd::BuilderExec { cmds, work_dir },
        } => {
            let mut log = |msg: &str| eprintln!("{msg}");
            let commands: Vec<Vec<String>> = cmds
                .iter()
                .map(|c| c.split_whitespace().map(str::to_string).collect())
                .collect();
            let results = KernelBuilder::new(
                KernelBuildOptions {
                    work_dir,
                    builder_kernel: paths::kernel(),
                    debian_rootfs: paths::data_file("debian-13-trixie-amd64.tar.gz"),
                    guestd: paths::guestd(),
                    series: String::new(),
                    vcpus: 2,
                    ram_mib: 2048,
                    disk_gib: 24,
                    jobs: 1,
                },
                &mut log,
            )
            .exec_in_builder(&commands)?;
            for (cmd, (code, stdout, stderr)) in cmds.iter().zip(results) {
                println!("$ {cmd}  (exit {code})\n{stdout}{stderr}");
            }
        }
        Cmd::KernelCheck { kernel, show } => {
            let image = fs::read(&kernel)
                .with_context(|| format!("reading kernel {}", kernel.display()))?;
            println!("Kernel: {} ({:.1} MiB)", kernel.display(), image.len() as f64 / 1048576.0);
            let Some(cfg) = extract_kernel_config(&image)? else {
                bail!(
                    "kernel was built without CONFIG_IKCONFIG; its configuration cannot be inspected"
                );
            };
            println!("Embedded .config: {} options\n", cfg.len());
            for pattern in &show {
                let needle = pattern.trim_start_matches("CONFIG_").to_ascii_uppercase();
                for (name, value) in cfg.iter().filter(|(n, _)| n.contains(&needle)) {
                    println!("  CONFIG_{name}={value}");
                }
                println!();
            }
            let report = AndroidReadiness::check(&cfg);
            for r in &report.results {
                let state = match r.state {
                    OptionState::BuiltIn => "built-in",
                    OptionState::Module => "module",
                    OptionState::Missing => "MISSING",
                };
                let need = match r.requirement.need {
                    Need::Required => "required",
                    Need::Recommended => "recommended",
                };
                println!(
                    "  {:<22} {:<9} {:<11} {}",
                    r.option, state, need, r.requirement.why
                );
            }
            let missing = report.missing_required();
            let modules = report.modules_needed();
            println!();
            if missing.is_empty() {
                println!("Android readiness: READY");
            } else {
                let names: Vec<_> = missing.iter().map(|r| r.option).collect();
                println!("Android readiness: NOT READY (missing required: {})", names.join(", "));
            }
            if !modules.is_empty() {
                let names: Vec<_> = modules.iter().map(|r| r.option).collect();
                println!("Must be loaded as modules before Android starts: {}", names.join(", "));
            }
        }
        Cmd::Check => {
            let backend = default_backend()?;
            let caps = backend.capabilities()?;
            println!("=== OrdoVM Hardware Hypervisor Check ===");
            println!("Backend             : {}", caps.backend);
            println!("Hypervisor Present  : {}", caps.hypervisor_present);
            println!("Local APIC Emul.    : {}", caps.local_apic_emulation);
            println!("Dirty Page Tracking : {}", caps.dirty_page_tracking);
            println!("XSAVE Support       : {}", caps.xsave);
            println!(
                "Processor Clock     : {:.2} MHz",
                caps.processor_clock_hz as f64 / 1_000_000.0
            );
            let kernel = paths::kernel();
            let guestd = paths::guestd();
            println!("Data Directory      : {}", paths::data_dir().display());
            println!(
                "Default Linux Kernel: {} ({})",
                kernel.display(),
                if kernel.exists() { "FOUND" } else { "not found; set ORDOVM_KERNEL" }
            );
            println!(
                "Default Guestd ELF  : {} ({})",
                guestd.display(),
                if guestd.exists() { "FOUND" } else { "not built yet; set ORDOVM_GUESTD" }
            );
        }

        Cmd::Selftest => {
            let t0 = Instant::now();
            let mut vm = MicroVm::new(MicroVmConfig {
                ram_mib: 32,
                enable_local_apic: false,
                ..Default::default()
            })?;

            // 64-bit bare-metal machine code writing "ORDOVM-VT-X-OK" to COM1 & dirtying page 0x200.
            let msg = b"ORDOVM-VT-X-OK";
            let mut code = Vec::new();
            code.extend_from_slice(&[0x66, 0xBA, 0xF8, 0x03]); // mov dx, 0x3F8
            for &b in msg {
                code.extend_from_slice(&[0xB0, b, 0xEE]); // mov al, b; out dx, al
            }
            code.extend_from_slice(&[
                0x41, 0xB8, 0x00, 0x00, 0x20, 0x00, // mov r8d, 0x200000
                0x41, 0xC7, 0x00, 0xEF, 0xBE, 0xAD, 0xDE, // mov dword ptr [r8], 0xDEADBEEF
                0xF4, // hlt
            ]);

            vm.load_raw64(&code, layout::HIGH_MEM_START)?;
            let base_snap = vm.capture_snapshot()?;
            let report = vm.run_until(Duration::from_secs(2), None)?;
            if report.serial_output != "ORDOVM-VT-X-OK" {
                bail!("unexpected COM1 output: {:?}", report.serial_output);
            }
            let marker = vm.mem().read_u32(0x200000)?;
            if marker != 0xDEAD_BEEF {
                bail!("unexpected guest RAM marker: 0x{marker:08x}");
            }
            let rm = vm.restore_snapshot_dirty(&base_snap)?;
            let cleared = vm.mem().read_u32(0x200000)?;
            if cleared != 0 {
                bail!("dirty-page restore failed to zero marker: 0x{cleared:08x}");
            }

            println!("=== OrdoVM Bare-Metal 64-bit Intel VT-x Selftest ===");
            println!("Serial Output       : {}", report.serial_output);
            println!("RAM Marker Written  : 0x{marker:08X} -> Restored: 0x{cleared:08X}");
            println!(
                "Dirty-Page Reset    : {} pages restored in {} us",
                rm.restored_pages, rm.elapsed_us
            );
            println!("Total Elapsed       : {} ms", t0.elapsed().as_millis());
            println!("STATUS              : PASS");
        }

        Cmd::Run {
            kernel,
            initrd,
            guestd,
            disk,
            rootfs_disk,
            disk_mode,
            cpus,
            ram,
            share,
            net_latency_ms,
            net_loss_pct,
            net_kbps,
            no_nat,
            port,
            cmdline,
            interactive,
            title,
            timeout_secs,
            stop_on,
        } => {
            if let Some(ref t) = title {
                set_console_title(t);
            }
            let mode = parse_disk_mode(&disk_mode)?;
            let shared_dirs: Vec<SharedDirConfig> = share
                .iter()
                .map(|s| {
                    parse_share_arg(s).map(|sp| SharedDirConfig {
                        tag: sp.tag,
                        host_path: sp.host_path,
                        read_only: sp.read_only,
                        for_everyone: true,
                    })
                })
                .collect::<Result<Vec<_>>>()?;

            let mut disks = Vec::new();
            let mut _disk_lock = None;
            if let Some(d) = disk {
                if mode == DiskMode::Persistent {
                    _disk_lock = DiskLock::new(&d).map_err(anyhow::Error::msg)?;
                }
                disks.push(DiskSource::FileMode {
                    path: d,
                    mode,
                    id: "ordovm-disk0".into(),
                });
            } else if interactive {
                let mut mem_disk = vec![0u8; 4 * 1024 * 1024];
                mem_disk[..19].copy_from_slice(b"ORDOVM-ALPINE-VDA!\n");
                disks.push(DiskSource::Memory {
                    bytes: mem_disk,
                    read_only: false,
                    id: "ordovm-vda".into(),
                });
            }

            let port_forwards = port
                .iter()
                .map(|p| parse_port_forward(p))
                .collect::<Result<Vec<_>>>()?;
            let net_sim = NetSimConfig {
                latency_ms: net_latency_ms,
                packet_loss_pct: net_loss_pct,
                bandwidth_kbps: net_kbps,
                enable_nat: !no_nat,
                port_forwards,
                allow_host_loopback: false,
            };

            let mut vm = MicroVm::new(MicroVmConfig {
                vcpu_count: cpus,
                ram_mib: ram,
                enable_local_apic: true,
                echo_serial_stdout: true,
                net_sim,
                disks,
                shared_dirs,
                ..Default::default()
            })?;
            if let Some(nh) = vm.net_handle() {
                for pf in nh.active_port_forwards() {
                    eprintln!(
                        "[ordovm-port] Forwarding 127.0.0.1:{} -> guest 10.0.2.15:{}",
                        pf.host_port, pf.guest_port
                    );
                }
            }

            // Load kernel & optional initramfs in a dedicated scope so host Vec<u8> buffers
            // (~15–50 MiB) are dropped immediately before vCPU execution begins!
            {
                let kernel_bytes = fs::read(&kernel)
                    .with_context(|| format!("failed to read kernel: {}", kernel.display()))?;
                let initrd_bytes = if rootfs_disk {
                    None
                } else if let Some(rd) = initrd {
                    Some(
                        fs::read(&rd)
                            .with_context(|| format!("failed to read initrd: {}", rd.display()))?,
                    )
                } else if let Some(gd) = guestd {
                    let elf = fs::read(&gd)?;
                    Some(build_guestd_initramfs(&elf, &[]))
                } else {
                    None
                };
                let effective_cmdline = if rootfs_disk && !cmdline.contains("root=") {
                    EXT4_ROOTFS_CMDLINE.to_string()
                } else {
                    cmdline
                };
                vm.load_linux(&kernel_bytes, initrd_bytes.as_deref(), &effective_cmdline)?;
            }
            let report = if interactive {
                let limit = if timeout_secs > 5 {
                    Some(Duration::from_secs(timeout_secs))
                } else {
                    None
                };
                vm.run_interactive(limit)?
            } else {
                vm.run_until(Duration::from_secs(timeout_secs), stop_on.as_deref())?
            };
            let net_stats = vm.net_handle().map(|h| h.stats());
            eprintln!(
                "\n[ordovm] stopped={} vcpus={} elapsed={}ms exits={} cpu={:.1}ms mapped_ram={:.1}MiB",
                report.stop_reason,
                vm.vcpu_count(),
                report.elapsed_ms,
                report.exits,
                report.counters.cpu_runtime_ms(),
                report.counters.mapped_ram_bytes() as f64 / (1024.0 * 1024.0)
            );
            if let Some(ns) = net_stats {
                if ns.tx_packets > 0 || ns.rx_packets > 0 {
                    eprintln!(
                        "[ordovm-net] tx={}p/{}B rx={}p/{}B drop={} dns={} tcp={}",
                        ns.tx_packets,
                        ns.tx_bytes,
                        ns.rx_packets,
                        ns.rx_bytes,
                        ns.dropped_packets,
                        ns.dns_queries,
                        ns.tcp_connections_opened
                    );
                }
            }
        }

        Cmd::Disk { action } => match action {
            DiskCmd::Create { path, size_mib } => {
                refuse_to_replace(&path)?;
                let bytes = create_raw_disk_file(&path, size_mib)?;
                println!("=== OrdoVM Virtual Disk Created ===");
                println!("Path    : {}", path.display());
                println!("Size    : {} MiB ({} sectors)", size_mib, bytes / 512);
            }
            DiskCmd::BuildRootfs {
                path,
                initrd,
                kernel,
                size_mib,
            } => {
                refuse_to_replace(&path)?;
                println!(
                    "Provisioning persistent ext4 rootfs disk {} ({} MiB) from {} ...",
                    path.display(),
                    size_mib,
                    initrd.display()
                );
                provision_ext4_rootfs_disk(&kernel, &initrd, &path, size_mib)?;
                println!("=== OrdoVM Persistent ext4 RootFS Disk Ready ===");
                println!("Path    : {}", path.display());
                println!("Size    : {} MiB (boot with `--disk {} --rootfs-disk`)", size_mib, path.display());
            }
            DiskCmd::Info { path } => {
                let meta = fs::metadata(&path)
                    .with_context(|| format!("disk not found: {}", path.display()))?;
                println!("Path    : {}", path.display());
                println!(
                    "Size    : {:.2} MiB ({} bytes, {} sectors)",
                    meta.len() as f64 / (1024.0 * 1024.0),
                    meta.len(),
                    meta.len() / 512
                );
            }
        },

        Cmd::Vm { store, action } => {
            let mgr = VmManager::new(&store).map_err(|e| anyhow::anyhow!(e))?;
            match action {
                VmCmd::Create {
                    name,
                    cpus,
                    ram,
                    disk_mib,
                    disk_mode,
                    kernel,
                    initrd,
                    rootfs_disk,
                    system,
                    user,
                    ssh_key,
                    desktop,
                    host_graphics,
                    share,
                    no_nat,
                    port,
                } => {
                    let mode = parse_disk_mode(&disk_mode)?;
                    let shares = share
                        .iter()
                        .map(|s| parse_share_arg(s))
                        .collect::<Result<Vec<_>>>()?;
                    let port_forwards = port
                        .iter()
                        .map(|p| parse_port_forward(p))
                        .collect::<Result<Vec<_>>>()?;
                    let net_sim = NetSimConfig {
                        enable_nat: !no_nat,
                        port_forwards,
                        ..Default::default()
                    };
                    let desktop = desktop.map(|size| parse_desktop(&size, host_graphics)).transpose()?;
                    let ram = ram.unwrap_or(if desktop.is_some() { DESKTOP_RAM_MIB } else { 256 });
                    let disk = disk_mib.unwrap_or(match (&system, &desktop) {
                        (_, Some(_)) => DESKTOP_DISK_MIB,
                        (Some(_), None) => 8192,
                        (None, None) => 64,
                    });
                    let spec = if let Some(id) = system {
                        let system = find_catalog_entry(&id).with_context(|| format!("no system `{id}`; `ordovm image catalog` lists them"))?;
                        let mut setup = LinuxSetup { user, desktop, ..Default::default() };
                        for file in ssh_key {
                            let key = fs::read_to_string(&file).with_context(|| file.display().to_string())?;
                            setup.ssh_keys.push_str(key.trim());
                            setup.ssh_keys.push('\n');
                        }
                        let vm = NewVm { name, vcpus: cpus, ram_mib: ram, kernel, disk_mib: disk, shared_dirs: shares, net: net_sim };
                        let mut said = String::new();
                        let mut progress = |what: &str, percent: u32| {
                            if said != what {
                                println!("{percent:3}% {what}…");
                                said = what.to_string();
                            }
                        };
                        mgr.create_linux(vm, system, Some(&setup), &mut progress).map_err(|e| anyhow::anyhow!(e))?
                    } else if rootfs_disk {
                        println!(
                            "Formatting & populating persistent ext4 root disk (/dev/vda) from {} ...",
                            initrd.display()
                        );
                        mgr.create_rootfs_disk_vm(
                            &name,
                            cpus,
                            ram,
                            kernel,
                            &initrd,
                            disk.max(256),
                            mode,
                            shares,
                            net_sim,
                        )
                        .map_err(|e| anyhow::anyhow!(e))?
                    } else {
                        mgr.create(
                            &name,
                            cpus,
                            ram,
                            kernel,
                            Some(initrd),
                            "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1".into(),
                            disk,
                            mode,
                            shares,
                            net_sim,
                        )
                        .map_err(|e| anyhow::anyhow!(e))?
                    };
                    println!("=== Managed VM Created ===");
                    println!("Name    : {}", spec.name);
                    println!("CPUs    : {} vCPU(s)", spec.vcpus);
                    println!("RAM     : {} MiB", spec.ram_mib);
                    println!(
                        "RootFS  : {}",
                        if spec.root_on_disk {
                            "ext4 persistent disk (root=/dev/vda, initrd=None)"
                        } else {
                            "initramfs (RAM)"
                        }
                    );
                    println!(
                        "Disk    : {:?} ({:?})",
                        spec.disk_path, spec.disk_mode
                    );
                    println!("Shares  : {}", spec.shared_dirs.len());
                    if !spec.net_sim.port_forwards.is_empty() {
                        println!(
                            "Ports   : {}",
                            format_port_forwards(&spec.net_sim.port_forwards)
                        );
                    }
                    println!("Store   : {}", mgr.vm_dir(&spec.name).display());
                }
                VmCmd::List => {
                    let vms = mgr.list().map_err(|e| anyhow::anyhow!(e))?;
                    if vms.is_empty() {
                        println!("No managed VMs found in {}", mgr.root().display());
                    } else {
                        println!(
                            "{:<16} {:<5} {:<8} {:<9} {:<10} {:<11} {:<14} {}",
                            "NAME", "VCPU", "RAM(MiB)", "DISK(MiB)", "ROOTFS", "MODE", "PORTS", "SNAPSHOTS"
                        );
                        for v in vms {
                            println!(
                                "{:<16} {:<5} {:<8} {:<9} {:<10} {:<11} {:<14} {}",
                                v.name,
                                v.vcpus,
                                v.ram_mib,
                                v.disk_mib,
                                if v.root_on_disk { "ext4-disk" } else { "initramfs" },
                                format!("{:?}", v.disk_mode),
                                format_port_forwards(&v.port_forwards),
                                if v.snapshots.is_empty() {
                                    "-".to_string()
                                } else {
                                    v.snapshots.join(",")
                                }
                            );
                        }
                    }
                }
                VmCmd::Info { name } => {
                    let spec = mgr.get(&name).map_err(|e| anyhow::anyhow!(e))?;
                    let snaps = mgr.list_snapshots(&name).map_err(|e| anyhow::anyhow!(e))?;
                    println!("{}", serde_json::to_string_pretty(&spec)?);
                    println!("Snapshots: {:?}", snaps);
                }
                VmCmd::Start {
                    name,
                    interactive,
                    rdp,
                    port,
                    allow_host_loopback,
                    title,
                    timeout_secs,
                } => {
                    let mut spec = mgr.get(&name).map_err(|e| anyhow::anyhow!(e))?;
                    let _lock = mgr.lock(&name).map_err(anyhow::Error::msg)?;
                    let _ = mgr.touch_started(&name);
                    if allow_host_loopback {
                        spec.net_sim.allow_host_loopback = true;
                    }
                    if let Some(ref t) = title {
                        set_console_title(t);
                    } else {
                        set_console_title(&format!("OrdoVM VM - {}", spec.name));
                    }
                    for p_str in &port {
                        let pf = parse_port_forward(p_str)?;
                        if !spec.net_sim.port_forwards.contains(&pf) {
                            spec.net_sim.port_forwards.push(pf);
                        }
                    }
                    let rdp_host_port = if rdp {
                        if let Some(existing) = spec
                            .net_sim
                            .port_forwards
                            .iter()
                            .find(|p| p.guest_port == 3389)
                        {
                            Some(existing.host_port)
                        } else {
                            let default_pf = PortForwardSpec {
                                host_port: 33890,
                                guest_port: 3389,
                            };
                            spec.net_sim.port_forwards.push(default_pf);
                            Some(33890)
                        }
                    } else {
                        None
                    };
                    let mut vm = MicroVm::new(managed_vm_config(&spec, true, spec.disk_mode))?;
                    if let Some(nh) = vm.net_handle() {
                        let active_pfs = nh.active_port_forwards();
                        for pf in &active_pfs {
                            eprintln!(
                                "[ordovm-port] Forwarding 127.0.0.1:{} -> guest 10.0.2.15:{}",
                                pf.host_port, pf.guest_port
                            );
                        }
                    }
                    load_managed_kernel(&mut vm, &spec)?;
                    if let Some(hp) = rdp_host_port {
                        schedule_rdp_client_launch(hp);
                    }
                    let report = if interactive {
                        vm.run_interactive(None)?
                    } else {
                        vm.run_until(Duration::from_secs(timeout_secs), None)?
                    };
                    eprintln!(
                        "\n[ordovm vm {}] stopped={} elapsed={}ms cpu={:.1}ms",
                        spec.name,
                        report.stop_reason,
                        report.elapsed_ms,
                        report.counters.cpu_runtime_ms()
                    );
                }
                VmCmd::Exec {
                    name,
                    command,
                    timeout_secs,
                } => {
                    let spec = mgr.get(&name).map_err(|e| anyhow::anyhow!(e))?;
                    let _lock = mgr.lock(&name).map_err(anyhow::Error::msg)?;
                    let _ = mgr.touch_started(&name);
                    let mut vm = MicroVm::new(managed_vm_config(&spec, false, spec.disk_mode))?;
                    load_managed_kernel(&mut vm, &spec)?;
                    let begin = std::time::Instant::now();
                    let boot = loop {
                        let boot = vm.run_until(Duration::from_millis(300), Some(":~#"))?;
                        // A complete system lets its user in there, who may not do everything.
                        if boot.serial_output.contains("(automatic login)") {
                            return exec_with_agent(vm, &command, Duration::from_secs(timeout_secs));
                        }
                        if boot.serial_output.contains(":~#") || begin.elapsed() > Duration::from_secs(30) {
                            break boot;
                        }
                    };
                    if !boot.serial_output.contains(":~#") {
                        bail!("VM '{}' failed to reach shell prompt: {}", name, boot.serial_output);
                    }
                    vm.clear_serial_output();
                    let payload = format!(
                        "echo __DBX_BEGIN__; {command}; echo __DBX_RC=$?__; sync; poweroff -f 2>/dev/null || /usr/local/bin/ordovm-guestd --poweroff || /usr/local/bin/droidbox-guestd --poweroff\n"
                    );
                    vm.send_serial_input(payload.as_bytes());
                    let run = vm.run_until(Duration::from_secs(timeout_secs), None)?;
                    let out = &run.serial_output;
                    if let Some(start) = out.find("__DBX_BEGIN__\r\n").or_else(|| out.find("__DBX_BEGIN__\n")) {
                        let rest = &out[start..];
                        let body_start = rest.find('\n').map(|i| i + 1).unwrap_or(0);
                        let body = &rest[body_start..];
                        if let Some(end) = body.find("__DBX_RC=") {
                            print!("{}", &body[..end]);
                        } else {
                            print!("{body}");
                        }
                    } else {
                        print!("{out}");
                    }
                }
                VmCmd::Snapshot {
                    name,
                    snap_name,
                    boot_timeout_secs,
                } => {
                    let spec = mgr.get(&name).map_err(|e| anyhow::anyhow!(e))?;
                    let _lock = mgr.lock(&name).map_err(anyhow::Error::msg)?;
                    let snap_out = mgr
                        .snapshot_path(&name, &snap_name)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    let mut vm = MicroVm::new(managed_vm_config(&spec, false, spec.disk_mode))?;
                    load_managed_kernel(&mut vm, &spec)?;
                    let boot =
                        vm.run_until(Duration::from_secs(boot_timeout_secs), Some(":~#"))?;
                    if !boot.serial_output.contains(":~#") {
                        bail!(
                            "VM '{name}' did not reach a shell prompt (stop={}); refusing to save a \
                             snapshot of a half-booted guest. Serial output:\n{}",
                            boot.stop_reason,
                            boot.serial_output
                        );
                    }
                    let snap = vm.capture_snapshot()?;
                    let bytes = snap.save_to_file(&snap_out)?;
                    println!(
                        "Snapshot '{snap_name}' saved for VM '{name}' ({:.2} MiB -> {})",
                        bytes as f64 / (1024.0 * 1024.0),
                        snap_out.display()
                    );
                }
                VmCmd::Restore {
                    name,
                    snap_name,
                    persist,
                    interactive,
                    timeout_secs,
                } => {
                    let spec = mgr.get(&name).map_err(|e| anyhow::anyhow!(e))?;
                    let snap_path = mgr
                        .snapshot_path(&name, &snap_name)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    if !snap_path.exists() {
                        bail!("snapshot '{snap_name}' does not exist for VM '{name}'");
                    }
                    let snap = VmSnapshot::load_from_file(&snap_path)?;
                    // By default the session runs on a copy-on-write view of the disk, so the
                    // base image stays identical to snapshot time and the snapshot remains
                    // restorable. `--persist` writes through, which makes it single-use.
                    let disk_mode = if persist || spec.disk_mode == DiskMode::ReadOnly {
                        spec.disk_mode
                    } else {
                        DiskMode::CopyOnWrite
                    };
                    let _lock = mgr.lock(&name).map_err(anyhow::Error::msg)?;
                    let mut vm = MicroVm::new(managed_vm_config(&spec, true, disk_mode))?;
                    let metrics = vm.restore_snapshot_full(&snap)?;
                    let _ = mgr.touch_started(&name);
                    eprintln!(
                        "[ordovm vm {name}] restored '{snap_name}' ({} pages) in {:.1} ms (disk={disk_mode:?})",
                        metrics.restored_pages,
                        metrics.elapsed_us as f64 / 1000.0
                    );
                    let report = if interactive {
                        vm.run_interactive(None)?
                    } else {
                        vm.run_until(Duration::from_secs(timeout_secs), None)?
                    };
                    eprintln!(
                        "\n[ordovm vm {name}] stopped={} elapsed={}ms",
                        report.stop_reason, report.elapsed_ms
                    );
                }
                VmCmd::Snapshots { name } => {
                    let snaps = mgr.list_snapshots(&name).map_err(|e| anyhow::anyhow!(e))?;
                    println!("Snapshots for '{name}': {:?}", snaps);
                }
                VmCmd::Import {
                    name,
                    file,
                    cpus,
                    ram,
                    disk_mib,
                    desktop,
                    host_graphics,
                    rootfs_disk,
                    kernel,
                    share,
                    port,
                } => {
                    if !file.exists() {
                        bail!("file not found: {}", file.display());
                    }
                    let desktop = desktop.map(|size| parse_desktop(&size, host_graphics)).transpose()?;
                    let shares = share
                        .iter()
                        .map(|s| parse_share_arg(s))
                        .collect::<Result<Vec<_>>>()?;
                    let port_forwards = port
                        .iter()
                        .map(|p| parse_port_forward(p))
                        .collect::<Result<Vec<_>>>()?;
                    let mut net_sim = NetSimConfig::internet_default();
                    net_sim.port_forwards = port_forwards;
                    let lower = file.to_string_lossy().to_ascii_lowercase();
                    let (usual_ram, usual_disk) = if lower.ends_with(".iso") { installer_needs(desktop.is_some()) } else { (256, 512) };
                    let (ram, disk_mib) = (ram.unwrap_or(usual_ram), disk_mib.unwrap_or(usual_disk));

                    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") || lower.ends_with(".tar") {
                        let gd_bytes = {
                            let def = paths::guestd();
                            if def.exists() { Some(fs::read(def)?) } else { None }
                        };
                        let packed_initrd = paths::data_dir().join(format!("{name}-initrd.cpio.gz"));
                        println!("Packing custom Linux rootfs {} -> {} ...", file.display(), packed_initrd.display());
                        let report = import_custom_tar_os(&file, &packed_initrd, gd_bytes.as_deref())?;
                        println!(
                            "Packed {} files, {} dirs, {} symlinks ({:.2} MiB).",
                            report.files,
                            report.dirs,
                            report.symlinks,
                            report.cpio_bytes as f64 / (1024.0 * 1024.0)
                        );
                        let spec = if rootfs_disk {
                            println!("Provisioning persistent ext4 root disk (/dev/vda) ...");
                            mgr.create_rootfs_disk_vm(
                                &name,
                                cpus,
                                ram,
                                kernel,
                                &packed_initrd,
                                disk_mib.max(256),
                                DiskMode::Persistent,
                                shares,
                                net_sim,
                            )
                            .map_err(|e| anyhow::anyhow!(e))?
                        } else {
                            mgr.create(
                                &name,
                                cpus,
                                ram,
                                kernel,
                                Some(packed_initrd),
                                "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1".into(),
                                disk_mib,
                                DiskMode::Persistent,
                                shares,
                                net_sim,
                            )
                            .map_err(|e| anyhow::anyhow!(e))?
                        };
                        println!("=== Imported Linux RootFS VM Ready ===");
                        println!("Name   : {} ({} vCPU, {} MiB RAM)", spec.name, spec.vcpus, spec.ram_mib);
                        println!("RootFS : {}", if spec.root_on_disk { "ext4 persistent disk" } else { "initramfs" });
                    } else if lower.ends_with(".cpio.gz") || lower.ends_with(".cpio") {
                        let spec = mgr
                            .create(
                                &name,
                                cpus,
                                ram,
                                kernel,
                                Some(file),
                                "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1".into(),
                                disk_mib,
                                DiskMode::Persistent,
                                shares,
                                net_sim,
                            )
                            .map_err(|e| anyhow::anyhow!(e))?;
                        println!("=== Imported Initramfs VM Ready ===");
                        println!("Name : {} ({} vCPU, {} MiB RAM)", spec.name, spec.vcpus, spec.ram_mib);
                    } else if lower.ends_with(".img") || lower.ends_with(".raw") {
                        let spec = mgr
                            .create_from_existing_disk(
                                &name,
                                cpus,
                                ram,
                                kernel,
                                None,
                                EXT4_ROOTFS_CMDLINE.to_string(),
                                file,
                                DiskMode::Persistent,
                                true,
                                shares,
                                net_sim,
                            )
                            .map_err(|e| anyhow::anyhow!(e))?;
                        println!("=== Imported Raw/ext4 Disk VM Ready ===");
                        println!("Name : {} ({} vCPU, {} MiB RAM, root=/dev/vda)", spec.name, spec.vcpus, spec.ram_mib);
                        if spec.installed {
                            mgr.change(&name, |spec| spec.desktop = desktop).map_err(anyhow::Error::msg)?;
                            println!("It starts with the kernel and the settings that its own system has on this disk.");
                        }
                        println!("The machine works on this file itself, not on a copy: keep it where it is.");
                    } else if lower.ends_with(".iso") {
                        let vm = NewVm { name, vcpus: cpus, ram_mib: ram, kernel, disk_mib, shared_dirs: shares, net: net_sim };
                        let spec = mgr.create_from_iso(vm, &file, desktop).map_err(anyhow::Error::msg)?;
                        println!("=== VM With an Installer Ready ===");
                        println!("Name : {} ({} vCPU, {} MiB RAM)", spec.name, spec.vcpus, spec.ram_mib);
                        println!("Start it and install the system to /dev/vda. It starts from its disk after that.");
                    } else if [".vmdk", ".vdi", ".vhd", ".vhdx", ".qcow2", ".ova", ".vmx"].iter().any(|end| lower.ends_with(end)) {
                        bail!(
                            "{} is a machine of another program. OrdoVM reads plain disks (.img): make one with \
                             `qemu-img convert -O raw <disk> {name}.img`, then `ordovm vm import {name} --file {name}.img`. \
                             Only Linux starts in OrdoVM, not Windows",
                            file.display()
                        );
                    } else {
                        bail!("unsupported file type '{}'. Supported: .tar.gz, .tgz, .tar, .cpio.gz, .img, .raw, .iso", file.display());
                    }
                }
                VmCmd::Clone { src, dst } => {
                    let spec = mgr.clone_vm(&src, &dst, &mut copy_progress("copying the disk")).map_err(anyhow::Error::msg)?;
                    eprintln!();
                    println!(
                        "Cloned VM '{}' -> '{}' at {}",
                        src,
                        spec.name,
                        mgr.vm_dir(&spec.name).display()
                    );
                }
                VmCmd::Share { name, folder, read_only } => {
                    let folder = folder.map(|folder| existing_folder(&folder)).transpose()?;
                    let shared = folder.as_ref().map(|folder| format!("VM '{name}' has {} at /mnt/host.", folder.display()));
                    mgr.share_folder(&name, folder.map(|path| (path, read_only))).map_err(anyhow::Error::msg)?;
                    println!("{}", shared.unwrap_or_else(|| format!("Nothing is shared with VM '{name}'.")));
                }
                VmCmd::Ports { name, ports } => {
                    let ports = ports.iter().map(|p| parse_port_forward(p)).collect::<Result<Vec<_>>>()?;
                    let outside: Vec<u16> = ports.iter().map(|p| p.host_port).collect();
                    let machines = ordovm_lab::Machines::default_location();
                    machines.check_ports(&ordovm_lab::linux::key(&name), &outside).map_err(anyhow::Error::msg)?;
                    println!("Ports of VM '{name}': {}", format_port_forwards(&ports));
                    mgr.set_ports(&name, ports).map_err(anyhow::Error::msg)?;
                }
                VmCmd::Grow { name, gib } => {
                    mgr.grow_disk(&name, gib).map_err(anyhow::Error::msg)?;
                    println!("The disk of VM '{name}' has {gib} GB now.");
                }
                VmCmd::Delete { name } => {
                    mgr.delete(&name).map_err(|e| anyhow::anyhow!(e))?;
                    println!("Deleted VM '{name}'");
                }
            }
        }

        Cmd::Snapshot {
            kernel,
            guestd,
            ram,
            out,
        } => {
            let (mut vm, boot_ms) = boot_guestd_vm(&kernel, &guestd, ram)?;
            let _ = vm.rpc_call(GuestRequest::Ping { seq: 1 }, Duration::from_secs(3))?;
            let snap = vm.capture_snapshot()?;
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let saved_bytes = snap.save_to_file(&out)?;
            let reloaded = VmSnapshot::load_from_file(&out)?;
            let restore_m = vm.restore_snapshot_full(&reloaded)?;
            let pong = vm.rpc_call(GuestRequest::Ping { seq: 2 }, Duration::from_secs(3))?;

            println!("=== OrdoVM Snapshot Save & Hydrate Verification ===");
            println!("Cold Boot Time      : {} ms", boot_ms);
            println!("Snapshot File       : {}", out.display());
            println!(
                "Compressed Size     : {:.2} MiB ({} non-zero pages)",
                saved_bytes as f64 / (1024.0 * 1024.0),
                reloaded.ram.non_zero_page_count()
            );
            println!(
                "Cold Hydrate Time   : {:.2} ms",
                restore_m.elapsed_us as f64 / 1000.0
            );
            println!("Post-Hydrate RPC    : {:?}", pong);
        }

        Cmd::Image { action } => match action {
            ImageCmd::Pull { image, out, os, arch } => {
                let started = Instant::now();
                let mut log = |msg: &str| println!("[{:>6.1}s] {msg}", started.elapsed().as_secs_f64());
                let reference = ImageRef::parse(&image)?;
                let out = out.unwrap_or_else(|| {
                    let safe: String = format!("{}_{}", reference.repository, reference.reference)
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
                        .collect();
                    paths::data_dir().join("oci").join(safe)
                });
                let pulled = OciPuller::new(reference, &mut log).pull(&out, &os, &arch)?;
                println!(
                    "Pulled {} layers into {} (manifest {})",
                    pulled.layers.len(),
                    out.display(),
                    pulled.manifest_digest
                );
            }
            ImageCmd::Catalog => {
                println!("=== OrdoVM Official x86_64 Linux OS Catalog ===");
                println!("{:<14} {:<40} {:<10} {}", "ID", "DISTRIBUTION", "RAM(MiB)", "ROOTFS");
                for os in OS_CATALOG {
                    println!(
                        "{:<14} {:<40} {:<10} {}",
                        os.id,
                        os.display_name,
                        os.default_ram_mib,
                        if os.supports_ext4_rootfs { "ext4-disk" } else { "initramfs" }
                    );
                }
                println!("\nInstall any OS with: ordovm image install <ID>");
                println!("Or import ANY custom .tar.gz / .tar / .img / .iso with: ordovm vm import <NAME> --file <PATH>");
            }
            ImageCmd::Install {
                os,
                data_dir,
                guestd,
            } => {
                let entry = find_catalog_entry(&os).ok_or_else(|| {
                    anyhow::anyhow!("unknown catalog OS '{os}'. Run `ordovm image catalog` to list valid IDs.")
                })?;
                let gd_bytes = match guestd {
                    Some(p) => Some(fs::read(&p)?),
                    None => {
                        let def = paths::guestd();
                        if def.exists() { Some(fs::read(def)?) } else { None }
                    }
                };
                println!("Installing {} from {} ...", entry.display_name, entry.url);
                let (out, report) = install_catalog_os(entry, &data_dir, gd_bytes.as_deref())?;
                println!("=== {} Installed ===", entry.display_name);
                println!("Output Initramfs : {}", out.display());
                println!("Compressed Size  : {:.2} MiB", report.cpio_bytes as f64 / (1024.0 * 1024.0));
                println!(
                    "RootFS Entries   : {} files, {} dirs, {} symlinks",
                    report.files, report.dirs, report.symlinks
                );
            }
            ImageCmd::ImportTar { tar, out, guestd } => {
                let gd_bytes = match guestd {
                    Some(p) => Some(fs::read(&p)?),
                    None => {
                        let def = paths::guestd();
                        if def.exists() { Some(fs::read(def)?) } else { None }
                    }
                };
                let report = import_custom_tar_os(&tar, &out, gd_bytes.as_deref())?;
                println!("=== Custom Linux RootFS Imported ===");
                println!("Source Archive   : {}", tar.display());
                println!("Output Initramfs : {}", out.display());
                println!(
                    "Compressed Size  : {:.2} MiB ({} files, {} dirs, {} symlinks)",
                    report.cpio_bytes as f64 / (1024.0 * 1024.0),
                    report.files,
                    report.dirs,
                    report.symlinks
                );
            }
            ImageCmd::InspectIso { iso } => {
                let reader = IsoImage::open(&iso)
                    .with_context(|| format!("failed to open ISO-9660: {}", iso.display()))?;
                let assets = reader.detect_boot_assets();
                println!("=== Pure-Rust ISO-9660 Inspector ===");
                println!("File         : {}", iso.display());
                println!("Volume ID    : {}", assets.volume_id);
                println!("Total Files  : {}", assets.total_files);
                println!("Kernel       : {:?}", assets.kernel_path);
                println!("Initrd       : {:?}", assets.initrd_path);
                println!("SquashFS/SFS : {:?}", assets.squashfs_path);
                println!("Android-x86  : {}", assets.is_android_x86);
                println!("Windows ISO  : {}", assets.is_windows_iso);
                println!("\nSample entries (first 25):");
                for e in reader.entries().iter().take(25) {
                    println!(
                        "  {} {:<42} {:>10} bytes",
                        if e.is_dir { "[DIR]" } else { "     " },
                        e.path,
                        e.size
                    );
                }
            }
            ImageCmd::InstallAlpine {
                url,
                cache,
                out,
                guestd,
            } => {
                let gd_bytes = match guestd {
                    Some(p) => Some(fs::read(&p)?),
                    None => {
                        let def = paths::guestd();
                        if def.exists() {
                            Some(fs::read(def)?)
                        } else {
                            None
                        }
                    }
                };
                println!("Installing Alpine Linux x86_64 from {url} ...");
                let report = install_alpine_os(&url, &cache, &out, gd_bytes.as_deref())?;
                println!("=== Alpine Linux OS Image Installed ===");
                println!("Output Initramfs    : {}", out.display());
                println!(
                    "Compressed Size     : {:.2} MiB",
                    report.cpio_bytes as f64 / (1024.0 * 1024.0)
                );
                println!(
                    "RootFS Entries      : {} files, {} dirs, {} symlinks, {} hardlinks->symlinks",
                    report.files, report.dirs, report.symlinks, report.hardlinks_as_symlinks
                );
            }
            ImageCmd::InstallUbuntu {
                url,
                cache,
                out,
                guestd,
            } => {
                let gd_bytes = match guestd {
                    Some(p) => Some(fs::read(&p)?),
                    None => {
                        let def = paths::guestd();
                        if def.exists() {
                            Some(fs::read(def)?)
                        } else {
                            None
                        }
                    }
                };
                println!("Installing Ubuntu 24.04.3 LTS x86_64 from {url} ...");
                let report = install_ubuntu_os(&url, &cache, &out, gd_bytes.as_deref())?;
                println!("=== Ubuntu 24.04.3 LTS OS Image Installed ===");
                println!("Output Initramfs    : {}", out.display());
                println!(
                    "Compressed Size     : {:.2} MiB",
                    report.cpio_bytes as f64 / (1024.0 * 1024.0)
                );
                println!(
                    "RootFS Entries      : {} files, {} dirs, {} symlinks, {} hardlinks->symlinks",
                    report.files, report.dirs, report.symlinks, report.hardlinks_as_symlinks
                );
            }
            ImageCmd::Strip { rootfs, guestd } => {
                let gd_bytes = match guestd {
                    Some(p) => Some(fs::read(&p)?),
                    None => None,
                };
                let report = strip_aosp_rootfs(&rootfs, gd_bytes.as_deref())?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            ImageCmd::PackInitrd { guestd, out } => {
                let elf = fs::read(&guestd)?;
                let cpio = build_guestd_initramfs(&elf, &[]);
                if let Some(parent) = out.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent)?;
                    }
                }
                fs::write(&out, &cpio)?;
                println!(
                    "Packed initramfs: {} ({:.2} MiB)",
                    out.display(),
                    cpio.len() as f64 / (1024.0 * 1024.0)
                );
            }
        },

        Cmd::Test {
            suite,
            demo,
            kernel,
            guestd,
            parallel,
            junit,
            json,
        } => {
            let cfg = if let Some(path) = suite {
                serde_json::from_slice::<CiSuiteConfig>(&fs::read(&path)?)?
            } else if demo {
                CiSuiteConfig {
                    suite_name: "ordovm-stage1-demo".into(),
                    kernel_path: kernel,
                    guestd_path: guestd,
                    disk_image: None,
                    ram_mib: 256,
                    reset_between_tests: true,
                    cases: vec![
                        CiTestSpec::Exec {
                            classname: "ordovm.VirtioBlk".into(),
                            name: "test_vda_block_read".into(),
                            program: "builtin:blkread".into(),
                            args: vec!["/dev/vda".into()],
                            expected_exit: 0,
                            expected_stdout_contains: Some("ORDOVM-CI-VDA".into()),
                            timeout_ms: 5000,
                        },
                        CiTestSpec::Exec {
                            classname: "ordovm.Rpc".into(),
                            name: "test_echo_roundtrip".into(),
                            program: "builtin:echo".into(),
                            args: vec!["hello-from-rust-microvm".into()],
                            expected_exit: 0,
                            expected_stdout_contains: Some("hello-from-rust-microvm".into()),
                            timeout_ms: 5000,
                        },
                        CiTestSpec::Exec {
                            classname: "ordovm.Isolation".into(),
                            name: "test_write_state_then_reset".into(),
                            program: "builtin:write".into(),
                            args: vec!["/tmp/ci_state.txt".into(), "DIRTY".into()],
                            expected_exit: 0,
                            expected_stdout_contains: Some("ok".into()),
                            timeout_ms: 5000,
                        },
                        CiTestSpec::Exec {
                            classname: "ordovm.Isolation".into(),
                            name: "test_clean_state_after_dirty_reset".into(),
                            program: "builtin:cat".into(),
                            args: vec!["/tmp/ci_state.txt".into()],
                            expected_exit: 1,
                            expected_stdout_contains: None,
                            timeout_ms: 5000,
                        },
                    ],
                }
            } else {
                bail!("provide `--suite <file.json>` or `--demo`");
            };

            let exe = std::env::current_exe()?;
            let summary = run_suite_parallel(&cfg, parallel, &exe)?;

            if let Some(ref junit_path) = junit {
                write_junit_xml(junit_path, &summary.suite_name, summary.total_ms, &summary.cases)?;
            }
            if let Some(ref json_path) = json {
                fs::write(json_path, serde_json::to_vec_pretty(&summary)?)?;
            }

            println!("=== OrdoVM Stage 1 CI/CD Summary ===");
            println!("Suite               : {}", summary.suite_name);
            println!("Parallel Workers    : {} isolated WHPX MicroVMs", summary.workers);
            println!(
                "Results             : {} passed / {} failed / {} skipped (total {})",
                summary.passed,
                summary.failed,
                summary.skipped,
                summary.cases.len()
            );
            println!("Cold Boot (max)     : {} ms", summary.boot_ms);
            println!(
                "Dirty-Page Reset    : {} resets, avg {} us ({:.2} ms)",
                summary.reset_count,
                summary.avg_reset_us,
                summary.avg_reset_us as f64 / 1000.0
            );
            println!(
                "Guest RAM Used      : {:.1} MiB (snapshot {:.1} MiB)",
                summary.guest_ram_used_kb as f64 / 1024.0,
                summary.snapshot_resident_mib
            );
            println!("Total Wall Time     : {} ms", summary.total_ms);

            if !summary.all_passed() {
                bail!("CI suite had {} failing tests", summary.failed);
            }
        }

        Cmd::CiWorker { config, out } => {
            let cfg: CiSuiteConfig = serde_json::from_slice(&fs::read(&config)?)?;
            let summary = run_suite_single_vm(&cfg)?;
            fs::write(&out, serde_json::to_vec_pretty(&summary)?)?;
        }

        Cmd::AiServe {
            bind,
            token,
            insecure_no_auth,
            kernel,
            guestd,
            ram,
            target,
        } => {
            let auth = if insecure_no_auth {
                eprintln!("[ordovm] WARNING: API authentication disabled (--insecure-no-auth)");
                HttpAuth::disabled()
            } else {
                let token = token
                    .or_else(|| std::env::var("ORDOVM_API_TOKEN").ok().filter(|t| !t.is_empty()))
                    .unwrap_or_else(|| {
                        let t = generate_api_token();
                        eprintln!("[ordovm] generated API token: {t}");
                        t
                    });
                HttpAuth::with_token(token)
            };
            let session = if target.android {
                boot_android_agent(&target)?
            } else {
                let (vm, boot_ms) = boot_guestd_vm(&kernel, &guestd, ram)?;
                eprintln!("[ordovm] Linux agent VM booted in {boot_ms} ms");
                LiveAgentSession::new(vm, true)?
            };
            let listener = std::net::TcpListener::bind(&bind)
                .with_context(|| format!("bind AI API on {bind}"))?;
            let bound_port = listener.local_addr()?.port();
            let reg_dir = target.device.as_deref().map(|dev| {
                let store = DeviceStore::default_location();
                let dir = store.device_dir(dev);
                if let Some(tok) = &auth.token {
                    let _ = write_live_api(
                        &dir,
                        &LiveApiInfo {
                            device: dev.to_string(),
                            port: bound_port,
                            token: tok.clone(),
                            pid: std::process::id(),
                            instance: "default".into(),
                        },
                    );
                }
                dir
            });
            println!("OrdoVM AI Agent API listening on http://{bind}");
            let res = serve_http_listener(listener, Box::new(session), auth);
            if let Some(dir) = reg_dir {
                remove_live_api(&dir);
            }
            res?;
        }

        Cmd::Gpu => gpu::run()?,
        Cmd::Lab { cmd } => lab::run(cmd)?,

        Cmd::Agent { to, token, cmd } => {
            let token = token.or_else(|| std::env::var("ORDOVM_API_TOKEN").ok().filter(|t| !t.is_empty()));
            agent::run(cmd, &mut agent::attach(&to, token)?)?;
        }

        Cmd::Mcp {
            attach,
            token,
            auto_attach,
            kernel,
            guestd,
            ram,
            target,
        } => {
            let store = DeviceStore::default_location();
            let devices_root = store.root().to_path_buf();
            let env_token = token.or_else(|| std::env::var("ORDOVM_API_TOKEN").ok().filter(|t| !t.is_empty()));

            // Explicit `--attach`: connect immediately to a running OrdoVM GUI / ai-serve API.
            if let Some(spec) = attach {
                let mut remote = if spec.eq_ignore_ascii_case("auto") {
                    let info = find_live_api(&devices_root, None).ok_or_else(|| {
                        anyhow::anyhow!(
                            "no live OrdoVM AI API found under {} (start a device and enable its AI agent API first)",
                            devices_root.display()
                        )
                    })?;
                    eprintln!(
                        "[ordovm-mcp] attached to live device `{}` at {}",
                        info.device,
                        info.url()
                    );
                    RemoteHttpRuntime::from_live_info(&info)
                } else if spec.contains("://") || spec.contains(':') {
                    eprintln!("[ordovm-mcp] attached to live API at {spec}");
                    RemoteHttpRuntime::new(&spec, env_token)?
                } else {
                    let info = find_live_api(&devices_root, Some(&spec)).ok_or_else(|| {
                        anyhow::anyhow!(
                            "live device `{spec}` has no active AI API (enable AI agent API in OrdoVM Manager or run `ordovm ai-serve --android --device {spec}`)"
                        )
                    })?;
                    eprintln!(
                        "[ordovm-mcp] attached to live device `{}` at {}",
                        info.device,
                        info.url()
                    );
                    RemoteHttpRuntime::from_live_info(&info)
                };
                let stdin = io::stdin();
                let stdout = io::stdout();
                let mut r = stdin.lock();
                let mut w = stdout.lock();
                serve_mcp_stdio(&mut r, &mut w, &mut remote)?;
                return Ok(());
            }

            // MCP clients expect the handshake within seconds, while a guest (Android in
            // particular) takes much longer to boot: boot/attach in the background and let
            // the first tool call wait for it.
            let mut session: DeferredRuntime<Box<dyn AgentRuntime>> = DeferredRuntime::spawn(move || {
                if auto_attach {
                    let wanted = target.device.as_deref();
                    if let Some(info) = find_live_api(&devices_root, wanted) {
                        eprintln!(
                            "[ordovm-mcp] auto-attached to live device `{}` at {} (0 duplicate VM RAM)",
                            info.device,
                            info.url()
                        );
                        return Ok(Box::new(RemoteHttpRuntime::from_live_info(&info)) as Box<dyn AgentRuntime>);
                    }
                }
                if target.android {
                    let s = boot_android_agent(&target).map_err(|e| format!("{e:#}"))?;
                    Ok(Box::new(s) as Box<dyn AgentRuntime>)
                } else {
                    let (vm, _) = boot_guestd_vm(&kernel, &guestd, ram).map_err(|e| format!("{e:#}"))?;
                    let s = LiveAgentSession::new(vm, true).map_err(|e| e.to_string())?;
                    Ok(Box::new(s) as Box<dyn AgentRuntime>)
                }
            });
            let stdin = io::stdin();
            let stdout = io::stdout();
            let mut r = stdin.lock();
            let mut w = stdout.lock();
            serve_mcp_stdio(&mut r, &mut w, &mut session)?;
        }

        Cmd::Bench {
            kernel,
            guestd,
            ram,
            reset_iters,
        } => {
            let (mut vm, boot_ms) = boot_guestd_vm(&kernel, &guestd, ram)?;

            // 1. VirtIO-Console RPC Ping latency
            let ping_t0 = Instant::now();
            let pong = vm.rpc_call(GuestRequest::Ping { seq: 1 }, Duration::from_secs(3))?;
            let rpc_ping_us = ping_t0.elapsed().as_micros();

            // 2. Guest /proc/meminfo RAM
            let guest_ram_kb = match vm.rpc_call(GuestRequest::GuestMetrics, Duration::from_secs(3))? {
                GuestResponse::Metrics(m) => m.mem_used_kb,
                _ => 0,
            };

            // 3. VirtIO-Blk read
            let blk_t0 = Instant::now();
            let blk = vm.rpc_call(
                GuestRequest::Exec {
                    program: "builtin:blkread".into(),
                    args: vec!["/dev/vda".into()],
                    timeout_ms: 3000,
                },
                Duration::from_secs(3),
            )?;
            let blk_us = blk_t0.elapsed().as_micros();

            // 4. Live Snapshot + N Hardware Dirty-Page Resets
            let snap = vm.capture_snapshot()?;
            let mut reset_times_us = Vec::with_capacity(reset_iters);
            for i in 0..reset_iters {
                let _ = vm.rpc_call(
                    GuestRequest::Exec {
                        program: "builtin:write".into(),
                        args: vec![format!("/tmp/bench_{i}.txt"), "DIRTY-PAYLOAD".into()],
                        timeout_ms: 3000,
                    },
                    Duration::from_secs(3),
                )?;
                let rm = vm.restore_snapshot_dirty(&snap)?;
                reset_times_us.push(rm.elapsed_us);
            }
            let avg_reset_us =
                reset_times_us.iter().sum::<u64>() / (reset_times_us.len().max(1) as u64);

            // 5. Stage 2 Semantic UI Tree + 0-FPS WebP Screenshot benchmark
            let sample_xml = r#"<hierarchy rotation="0"><node class="android.widget.FrameLayout" package="com.bench" bounds="[0,0][720,1280]"><node class="android.widget.EditText" content-desc="Search" clickable="true" focusable="true" enabled="true" bounds="[40,100][680,180]"/><node class="android.widget.Button" text="Go" clickable="true" enabled="true" bounds="[40,220][680,300]"/></node></hierarchy>"#;
            let tree = parse_android_ui_xml(sample_xml, 720, 1280);

            let mut session = LiveAgentSession::new(vm, false)?;
            session
                .display_handle()
                .set_rgba_frame(720, 1280, vec![0x33; 720 * 1280 * 4]);
            let shot = session.screenshot(ScreenshotFormat::Webp, Some(540))?;

            println!("====================================================");
            println!("      ORDOVM PURE-RUST MICROVM BENCHMARKS         ");
            println!("====================================================");
            println!("1. Cold Boot (Linux 6.18 + PID 1) : {} ms", boot_ms);
            println!(
                "2. Guest RAM Used (/proc/meminfo) : {:.1} MiB ({} KiB)",
                guest_ram_kb as f64 / 1024.0,
                guest_ram_kb
            );
            println!(
                "3. Sparse Snapshot Resident RAM   : {:.1} MiB ({} pages)",
                snap.ram.resident_bytes() as f64 / (1024.0 * 1024.0),
                snap.ram.non_zero_page_count()
            );
            println!("4. VirtIO-Console RPC Ping        : {} us ({:?})", rpc_ping_us, pong);
            println!("5. VirtIO-Blk /dev/vda Read       : {} us ({:?})", blk_us, blk);
            println!(
                "6. Dirty-Page Snapshot Reset ({}x) : avg {} us ({:.2} ms) | samples={:?}",
                reset_iters,
                avg_reset_us,
                avg_reset_us as f64 / 1000.0,
                reset_times_us
            );
            println!(
                "7. Semantic UI Tree Parse         : {} us ({} -> {} nodes)",
                tree.parse_us,
                tree.raw_node_count,
                tree.nodes.len()
            );
            println!(
                "8. 0-FPS WebP Screenshot (540px)  : {} us ({} bytes)",
                shot.elapsed_us, shot.bytes_len
            );
            println!("====================================================");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_that_is_there_is_not_replaced() {
        let path = std::env::temp_dir().join(format!("ordovm-cli-disk-{}", std::process::id()));
        refuse_to_replace(&path).unwrap();
        fs::write(&path, "a machine").unwrap();
        let refused = refuse_to_replace(&path);
        fs::remove_file(&path).unwrap();
        assert!(refused.unwrap_err().to_string().contains("exists already"));
    }

    #[test]
    fn cli_parses_disk_modes_and_rejects_unknown() {
        assert_eq!(parse_disk_mode("persistent").unwrap(), DiskMode::Persistent);
        assert_eq!(parse_disk_mode("rw").unwrap(), DiskMode::Persistent);
        assert_eq!(parse_disk_mode("cow").unwrap(), DiskMode::CopyOnWrite);
        assert_eq!(parse_disk_mode("ro").unwrap(), DiskMode::ReadOnly);
        assert!(parse_disk_mode("invalid").is_err());
    }

    #[test]
    fn cli_parses_share_spec_and_rejects_malformed() {
        let s = parse_share_arg("hostshare=E:\\droidbox-data\\shared").unwrap();
        assert_eq!(s.tag, "hostshare");
        assert_eq!(s.host_path, PathBuf::from(r"E:\droidbox-data\shared"));
        assert!(parse_share_arg("missing_equals").is_err());
        assert!(parse_share_arg("=onlypath").is_err());
        assert!(parse_share_arg("onlytag=").is_err());
    }

    #[test]
    fn cli_parses_port_forwards_and_rejects_invalid() {
        let p = parse_port_forward("33890:3389").unwrap();
        assert_eq!(p.host_port, 33890);
        assert_eq!(p.guest_port, 3389);
        assert_eq!(format_port_forwards(&[p]), "RDP:33890");
        assert!(parse_port_forward("0:80").is_err());
        assert!(parse_port_forward("8080").is_err());
        assert!(parse_port_forward("abc:80").is_err());
    }

    #[test]
    fn cli_subcommands_parse_vm_disk_run_and_netsim_flags() {
        let c1 = Cli::try_parse_from([
            "ordovm",
            "run",
            "--cpus",
            "4",
            "--ram",
            "512",
            "--disk-mode",
            "persistent",
            "--share",
            "hostshare=E:\\tmp",
            "--port",
            "33890:3389",
            "--port",
            "2222:22",
            "--net-latency-ms",
            "25",
            "--net-loss-pct",
            "1.5",
            "--net-kbps",
            "1000",
        ]);
        assert!(c1.is_ok());
        assert!(Cli::try_parse_from(["ordovm", "vm", "list"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "vm", "create", "box1", "--cpus", "2", "--port", "33890:3389"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "vm", "start", "box1", "--interactive", "--rdp"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "vm", "exec", "box1", "uname -a"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "vm", "clone", "box1", "box2"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "disk", "create", "a.img", "--size-mib", "32"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "image", "catalog"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "image", "install", "debian-12"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "image", "inspect-iso", "test.iso"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "vm", "import", "myos", "--file", "myos.tar.gz", "--rootfs-disk"]).is_ok());
        // Zero-arg double-click invocation parses cleanly to `cmd: None` (opens interactive launcher menu)
        let empty = Cli::try_parse_from(["ordovm"]).unwrap();
        assert!(empty.cmd.is_none());

        // Universal MCP attach & auto-attach flags
        assert!(Cli::try_parse_from(["ordovm", "mcp", "--attach", "auto"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "mcp", "--attach", "android-1"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "mcp", "--attach", "http://127.0.0.1:8080", "--token", "secret"]).is_ok());
        assert!(Cli::try_parse_from(["ordovm", "mcp", "--android", "--auto-attach"]).is_ok());
    }
}
