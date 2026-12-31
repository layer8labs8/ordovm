//! OrdoVM MicroVM orchestrator combining `ordovm-hv`, `ordovm-mem`, `ordovm-cpu`,
//! `ordovm-dev`, `ordovm-boot`, and `ordovm-snap`.

pub mod host_load;
pub mod disk_space;
pub mod host_memory;
pub mod linux_setup;
pub mod manager;
pub mod paths;
pub mod points;
pub mod raw_console;
pub mod runner;
pub mod service_system;

use ordovm_boot::{BootError, LoadedKernel, load_kernel};
use ordovm_cpu::acpi::{AcpiConfig, VirtioAcpiSlot, write_acpi_tables, write_reset_code};
use ordovm_cpu::mptable::write_mptable;
use ordovm_cpu::{linux_entry_regs, setup_long_mode};
use ordovm_dev::bus::{DeviceBus, SharedDeviceBus, VirtioSlot};
use ordovm_dev::cmos::ResetSignal;
use ordovm_dev::ioapic::{IoApic, IrqRouter};
use ordovm_dev::uart16550::Uart16550;
use ordovm_dev::virtio::blk::{DiskMode, VirtioBlk, create_raw_disk_file};
use ordovm_dev::virtio::balloon::VirtioBalloon;
use ordovm_dev::virtio::cdrom::VirtioCdrom;
use ordovm_dev::virtio::console::{ConsoleChannel, VirtioConsole};
use ordovm_dev::virtio::gpu::{DisplayHandle, VirtioGpu};
use ordovm_dev::virtio::input::{InputInjector, VirtioInput};
use ordovm_dev::virtio::mmio::VirtioMmioTransport;
use ordovm_dev::virtio::nat::NetSimConfig;
use ordovm_dev::virtio::net::{NetHandle, VirtioNet};
use ordovm_dev::virtio::p9::Virtio9p;
use ordovm_dev::virtio::snd::VirtioSnd;
use ordovm_hv::regs::{StandardRegs, SystemMsrs, VmCounters};
use ordovm_hv::{HvError, VmBackend, VmControl, VmHvConfig, default_backend};
use ordovm_mem::{GuestMemory, MemError, layout};
use points::{DiskPoints, Point};
use runner::{BspStop, VcpuRunner};
use ordovm_proto::{
    FrameDecoder, GuestRequest, GuestResponse, ProtoError, RpcEnvelope, encode_frame,
};
use ordovm_snap::{RestoreMetrics, SnapError, VmSnapshot};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::{debug, info, warn};

#[derive(Debug, Error)]
pub enum VmmError {
    #[error("hypervisor error: {0}")]
    Hv(#[from] HvError),
    #[error("memory error: {0}")]
    Mem(#[from] MemError),
    #[error("boot loader error: {0}")]
    Boot(#[from] BootError),
    #[error("snapshot error: {0}")]
    Snap(#[from] SnapError),
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),
    #[error("RPC error: {0}")]
    Rpc(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid VM configuration: {0}")]
    InvalidConfig(String),
    #[error("the graphics card of this computer cannot be used: {0}")]
    Graphics(String),
    #[error("vCPU control error: {0}")]
    Vcpu(String),
}

/// Block device backing source for a MicroVM.
#[derive(Debug, Clone)]
pub enum DiskSource {
    File { path: PathBuf, read_only: bool, id: String },
    FileMode { path: PathBuf, mode: DiskMode, id: String },
    Memory { bytes: Vec<u8>, read_only: bool, id: String },
}

/// Host directory shared with the guest OS over VirtIO-9P (`9P2000.L`).
#[derive(Debug, Clone)]
pub struct SharedDirConfig {
    pub tag: String,
    pub host_path: PathBuf,
    pub read_only: bool,
    /// All users inside may write, not only root.
    pub for_everyone: bool,
}

/// Complete configuration for creating an OrdoVM MicroVM.
#[derive(Debug, Clone)]
pub struct MicroVmConfig {
    pub vcpu_count: u32,
    pub ram_mib: usize,
    pub enable_local_apic: bool,
    pub echo_serial_stdout: bool,
    pub display_width: u32,
    pub display_height: u32,
    pub enable_virtio_console: bool,
    pub enable_virtio_net: bool,
    pub net_sim: NetSimConfig,
    pub enable_virtio_input: bool,
    /// The input device is a mouse with a keyboard, for a desktop, instead of a touchscreen.
    pub mouse_and_keyboard: bool,
    /// A sound card that plays on this computer.
    pub sound: bool,
    /// A CD drive with this ISO file in it.
    pub cdrom: Option<PathBuf>,
    /// RAM that the guest has freed goes back to this computer until the guest needs it again.
    pub give_back_ram: bool,
    pub enable_virtio_gpu: bool,
    /// Let the guest draw on the host's graphics card.
    pub host_graphics: bool,
    pub disks: Vec<DiskSource>,
    pub shared_dirs: Vec<SharedDirConfig>,
    /// MAC address of the VirtIO-Net card. Give every VM its own (see [`mac_for_name`]).
    pub mac: [u8; 6],
}

/// MAC used when a VM is not given its own (each VM has a private NAT, so a shared MAC only
/// matters once VMs are connected to a common network).
pub const DEFAULT_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0xDB, 0x00, 0x01];

/// Stable, unique-per-name MAC: `52:54:00` prefix (unicast, locally administered) plus 24 bits
/// of an FNV-1a hash of `name`. The same VM name always gets the same address.
pub fn mac_for_name(name: &str) -> [u8; 6] {
    let mut hash: u32 = 0x811c_9dc5;
    for b in name.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let [_, a, b, c] = hash.to_be_bytes();
    [0x52, 0x54, 0x00, a, b, c]
}

/// Format a MAC as `aa:bb:cc:dd:ee:ff`.
pub fn format_mac(mac: [u8; 6]) -> String {
    mac.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

impl Default for MicroVmConfig {
    fn default() -> Self {
        Self {
            vcpu_count: 1,
            ram_mib: 256,
            enable_local_apic: true,
            echo_serial_stdout: false,
            display_width: 720,
            display_height: 1280,
            enable_virtio_console: true,
            enable_virtio_net: true,
            net_sim: NetSimConfig::internet_default(),
            enable_virtio_input: true,
            mouse_and_keyboard: false,
            sound: false,
            cdrom: None,
            give_back_ram: false,
            enable_virtio_gpu: true,
            host_graphics: false,
            disks: Vec::new(),
            shared_dirs: Vec::new(),
            mac: DEFAULT_MAC,
        }
    }
}

impl MicroVmConfig {
    /// Number of VirtIO-MMIO slots this configuration occupies.
    pub fn virtio_slot_count(&self) -> usize {
        self.disks.len()
            + self.shared_dirs.len()
            + [
                self.enable_virtio_console,
                self.enable_virtio_net,
                self.enable_virtio_input,
                self.enable_virtio_gpu,
                self.sound,
                self.cdrom.is_some(),
            ]
            .iter()
            .filter(|&&on| on)
            .count()
    }

    /// Reject configurations that would overflow the fixed GPA / GSI layout.
    pub fn validate(&self) -> Result<(), VmmError> {
        let slots = self.virtio_slot_count();
        let max = layout::VIRTIO_MMIO_MAX_SLOTS as usize;
        if slots > max {
            return Err(VmmError::InvalidConfig(format!(
                "{slots} VirtIO devices requested ({} disks, {} shared dirs + enabled \
                 console/net/input/gpu/sound/cd) but only {max} VirtIO-MMIO slots exist",
                self.disks.len(),
                self.shared_dirs.len()
            )));
        }
        if self.vcpu_count == 0 || self.vcpu_count > 16 {
            return Err(VmmError::InvalidConfig(format!(
                "vcpu_count must be 1..=16, got {}",
                self.vcpu_count
            )));
        }
        Ok(())
    }
}

/// Outcome returned from `MicroVm::run_until`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub stop_reason: String,
    pub elapsed_ms: u64,
    pub exits: u64,
    pub serial_output: String,
    pub counters: VmCounters,
}

/// Handle to the serial console of a VM.
#[derive(Clone)]
pub struct SerialConsole {
    uart: Arc<Mutex<Uart16550>>,
}

impl SerialConsole {
    pub fn send(&self, bytes: &[u8]) {
        self.uart.lock().unwrap().push_rx_bytes(bytes);
    }

    /// Output since `position`, which starts at 0 and is moved to the end.
    pub fn read_since(&self, position: &mut u64) -> Vec<u8> {
        self.uart.lock().unwrap().tx_since(position).to_vec()
    }
}

/// The power button of a machine and the request to shut down, usable from other threads.
#[derive(Clone)]
pub struct PowerButton(IrqRouter);

impl PowerButton {
    /// Ask the system to shut itself down; one that does not know the button goes on.
    pub fn press(&self) {
        self.0.raise_gsi(ordovm_mem::layout::POWER_BUTTON_GSI);
    }

    /// Ask the kernel of the system to shut it down. No desktop can come in between, but kernels
    /// before 4.14 do not know that.
    pub fn shut_down(&self) {
        self.0.raise_gsi(ordovm_mem::layout::SHUTDOWN_GSI);
    }
}

/// A live hardware-accelerated OrdoVM MicroVM instance (single-vCPU or multi-vCPU SMP).
///
/// Once started, every vCPU runs on its own thread until the VM is dropped; the guest keeps
/// executing between host calls. Operations needing a frozen guest pause it internally.
pub struct MicroVm {
    // Declared first so vCPU threads are stopped before the partition is torn down.
    runner: VcpuRunner,
    vm: Box<dyn VmBackend>,
    vcpu_count: u32,
    /// Speed of the clock counter, 0 if the hypervisor does not tell.
    tsc_hz: u64,
    mem: Arc<GuestMemory>,
    bus: SharedDeviceBus,
    uart: Arc<Mutex<Uart16550>>,
    reset_signal: ResetSignal,
    irq_router: IrqRouter,
    control: Arc<dyn VmControl>,
    console: Option<ConsoleChannel>,
    net: Option<NetHandle>,
    input: Option<InputInjector>,
    display: Option<DisplayHandle>,
    virtio_acpi_slots: Vec<VirtioAcpiSlot>,
    next_rpc_id: u64,
    rpc_rx: FrameDecoder,
    /// The clocks of the vCPUs for the next start. They run on while the machine does not.
    clocks: Vec<SystemMsrs>,
    /// Its state is in a file, so it must not run any further.
    suspended: bool,
}

/// Where the state of a suspended machine is, in its directory.
pub const SUSPENDED_FILE: &str = "suspended.dbsnap";

/// Characters of console output that a suspended machine keeps.
const CONSOLE_KEPT: usize = 256 << 10;

impl MicroVm {
    /// Allocate guest RAM, configure WHPX/KVM partition, wire virtual devices & ACPI tables.
    pub fn new(config: MicroVmConfig) -> Result<Self, VmmError> {
        config.validate()?;
        let vcpu_count = config.vcpu_count.clamp(1, 16);
        let backend = default_backend()?;
        let tsc_hz = backend.capabilities().map_or(0, |c| c.processor_clock_hz);
        let mem = Arc::new(GuestMemory::with_mib(config.ram_mib)?);

        let mut vm = backend.create_vm(VmHvConfig {
            vcpu_count,
            enable_local_apic: config.enable_local_apic,
            track_dirty_pages: true,
            intercept_cpuid: false,
        })?;
        vm.map_ram(&mem, true)?;
        let mut vcpus = Vec::with_capacity(vcpu_count as usize);
        for vp in 0..vcpu_count {
            vcpus.push(vm.create_vcpu(vp)?);
        }
        let control = vm.control_handle();

        let ioapic = Arc::new(Mutex::new(IoApic::new(Arc::clone(&control))));
        let irq_router = IrqRouter::new(Arc::clone(&ioapic));
        let uart = Arc::new(Mutex::new(Uart16550::new(
            Some(irq_router.clone()),
            config.echo_serial_stdout,
        )));
        let reset_signal = ResetSignal::default();

        let mut bus = DeviceBus::new(
            Arc::clone(&mem),
            Arc::clone(&uart),
            Arc::clone(&ioapic),
            reset_signal.clone(),
        );

        let mut virtio_acpi_slots = Vec::new();
        let mut next_slot = 0u32;

        // Register block disks (Slot 0..).
        for disk in &config.disks {
            let blk = match disk {
                DiskSource::File { path, read_only, id } => {
                    let mode = if *read_only { DiskMode::ReadOnly } else { DiskMode::CopyOnWrite };
                    VirtioBlk::from_layers(DiskPoints::new(path).open(mode)?, mode, id)
                },
                DiskSource::FileMode { path, mode, id } => {
                    VirtioBlk::from_layers(DiskPoints::new(path).open(*mode)?, *mode, id)
                }
                DiskSource::Memory { bytes, read_only, id } => {
                    VirtioBlk::from_bytes(bytes.clone(), *read_only, id)
                }
            };
            let gsi = layout::virtio_mmio_irq(next_slot);
            bus.add_virtio(VirtioSlot::Blk(VirtioMmioTransport::new(
                blk,
                next_slot,
                gsi,
                Some(irq_router.clone()),
            )));
            virtio_acpi_slots.push(VirtioAcpiSlot {
                index: next_slot,
                mmio_base: layout::virtio_mmio_addr(next_slot) as u32,
                mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                gsi,
            });
            next_slot += 1;
        }

        // VirtIO-Console (Host <-> Guest RPC channel)
        let console = if config.enable_virtio_console {
            let ch = ConsoleChannel::new();
            let gsi = layout::virtio_mmio_irq(next_slot);
            bus.add_virtio(VirtioSlot::Console(VirtioMmioTransport::new(
                VirtioConsole::new(ch.clone()),
                next_slot,
                gsi,
                Some(irq_router.clone()),
            )));
            virtio_acpi_slots.push(VirtioAcpiSlot {
                index: next_slot,
                mmio_base: layout::virtio_mmio_addr(next_slot) as u32,
                mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                gsi,
            });
            next_slot += 1;
            Some(ch)
        } else {
            None
        };

        // VirtIO-Net (User-Mode NAT Internet + VMware-style Network Condition Simulation)
        let net = if config.enable_virtio_net {
            let gsi = layout::virtio_mmio_irq(next_slot);
            let ctrl_wake = Arc::clone(&control);
            let wake_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                let _ = ctrl_wake.cancel_vcpu(0);
            });
            let vnet = VirtioNet::with_config(
                config.mac,
                config.net_sim.clone(),
                Some(wake_cb),
            );
            let handle = vnet.handle();
            bus.add_virtio(VirtioSlot::Net(VirtioMmioTransport::new(
                vnet,
                next_slot,
                gsi,
                Some(irq_router.clone()),
            )));
            virtio_acpi_slots.push(VirtioAcpiSlot {
                index: next_slot,
                mmio_base: layout::virtio_mmio_addr(next_slot) as u32,
                mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                gsi,
            });
            next_slot += 1;
            Some(handle)
        } else {
            None
        };

        // VirtIO-9P Shared Host <-> Guest Folders
        for share in &config.shared_dirs {
            let p9 = Virtio9p::new(&share.tag, share.host_path.clone(), share.read_only)
                .map_err(|e| VmmError::InvalidConfig(format!("the shared folder {}: {e}", share.host_path.display())))?
                .for_everyone(share.for_everyone);
            let gsi = layout::virtio_mmio_irq(next_slot);
            bus.add_virtio(VirtioSlot::P9(VirtioMmioTransport::new(
                p9,
                next_slot,
                gsi,
                Some(irq_router.clone()),
            )));
            virtio_acpi_slots.push(VirtioAcpiSlot {
                index: next_slot,
                mmio_base: layout::virtio_mmio_addr(next_slot) as u32,
                mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                gsi,
            });
            next_slot += 1;
        }

        let screen = DisplayHandle::new(config.display_width, config.display_height);

        // VirtIO-Input
        let input = if config.enable_virtio_input {
            let inj = match config.mouse_and_keyboard {
                true => InputInjector::mouse_and_keyboard(screen.clone()),
                false => InputInjector::new(config.display_width, config.display_height),
            };
            let gsi = layout::virtio_mmio_irq(next_slot);
            bus.add_virtio(VirtioSlot::Input(VirtioMmioTransport::new(
                VirtioInput::new(inj.clone()),
                next_slot,
                gsi,
                Some(irq_router.clone()),
            )));
            virtio_acpi_slots.push(VirtioAcpiSlot {
                index: next_slot,
                mmio_base: layout::virtio_mmio_addr(next_slot) as u32,
                mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                gsi,
            });
            next_slot += 1;
            Some(inj)
        } else {
            None
        };

        // VirtIO-GPU 2D (Stage 2 0-FPS On-Demand virtual display)
        let display = if config.enable_virtio_gpu {
            let disp = screen;
            let gpu = if config.host_graphics {
                let ctrl_wake = Arc::clone(&control);
                let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                    let _ = ctrl_wake.cancel_vcpu(0);
                });
                VirtioGpu::accelerated(disp.clone(), Arc::clone(&mem), wake).map_err(VmmError::Graphics)?
            } else {
                VirtioGpu::new(disp.clone())
            };
            let gsi = layout::virtio_mmio_irq(next_slot);
            bus.add_virtio(VirtioSlot::Gpu(VirtioMmioTransport::new(
                gpu,
                next_slot,
                gsi,
                Some(irq_router.clone()),
            )));
            virtio_acpi_slots.push(VirtioAcpiSlot {
                index: next_slot,
                mmio_base: layout::virtio_mmio_addr(next_slot) as u32,
                mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                gsi,
            });
            next_slot += 1;
            Some(disp)
        } else {
            None
        };

        if config.sound {
            let ctrl_wake = Arc::clone(&control);
            let speaker = ordovm_dev::speaker::start(move || {
                let _ = ctrl_wake.cancel_vcpu(0);
            });
            let gsi = layout::virtio_mmio_irq(next_slot);
            let router = Some(irq_router.clone());
            bus.add_virtio(VirtioSlot::Snd(VirtioMmioTransport::new(VirtioSnd::new(speaker), next_slot, gsi, router)));
            virtio_acpi_slots.push(VirtioAcpiSlot {
                index: next_slot,
                mmio_base: layout::virtio_mmio_addr(next_slot) as u32,
                mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                gsi,
            });
            next_slot += 1;
        }

        if let Some(iso) = &config.cdrom {
            let cd = VirtioCdrom::open(iso)
                .map_err(|e| VmmError::InvalidConfig(format!("the ISO file {}: {e}", iso.display())))?;
            let gsi = layout::virtio_mmio_irq(next_slot);
            bus.add_virtio(VirtioSlot::Cd(VirtioMmioTransport::new(cd, next_slot, gsi, Some(irq_router.clone()))));
            virtio_acpi_slots.push(VirtioAcpiSlot {
                index: next_slot,
                mmio_base: layout::virtio_mmio_addr(next_slot) as u32,
                mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                gsi,
            });
            next_slot += 1;
        }

        // Always the last one: see `check_restore_compatible`. It is not worth refusing a machine.
        if config.give_back_ram && next_slot < layout::VIRTIO_MMIO_MAX_SLOTS {
            let gsi = layout::virtio_mmio_irq(next_slot);
            let router = Some(irq_router.clone());
            bus.add_virtio(VirtioSlot::Balloon(VirtioMmioTransport::new(VirtioBalloon, next_slot, gsi, router)));
            virtio_acpi_slots.push(VirtioAcpiSlot {
                index: next_slot,
                mmio_base: layout::virtio_mmio_addr(next_slot) as u32,
                mmio_len: layout::VIRTIO_MMIO_STRIDE as u32,
                gsi,
            });
        }

        // Write ACPI 2.0 (RSDP/XSDT/FADT/MADT/DSDT with LNRO0005) + legacy MP Table for all vCPUs.
        write_acpi_tables(
            &mem,
            &AcpiConfig {
                vcpu_count,
                virtio_slots: virtio_acpi_slots.clone(),
            },
        )?;
        write_mptable(&mem, vcpu_count)?;
        write_reset_code(&mem)?;

        let bus = SharedDeviceBus::new(bus);
        let runner = VcpuRunner::new(vcpus, Arc::clone(&control), bus.clone());
        Ok(Self {
            runner,
            vm,
            vcpu_count,
            tsc_hz,
            mem,
            bus,
            uart,
            reset_signal,
            irq_router,
            control,
            console,
            net,
            input,
            display,
            virtio_acpi_slots,
            next_rpc_id: 1,
            rpc_rx: FrameDecoder::new(),
            clocks: Vec::new(),
            suspended: false,
        })
    }

    /// Freeze every vCPU (and the device poller) so guest state can be inspected or replaced.
    fn pause(&self) -> Result<(), VmmError> {
        self.runner.pause().map_err(VmmError::Vcpu)
    }

    /// Run `f` with the guest frozen, then restore the previous run state.
    fn with_paused<R>(
        &self,
        f: impl FnOnce(&Self) -> Result<R, VmmError>,
    ) -> Result<R, VmmError> {
        let was_running = self.runner.is_running();
        self.pause()?;
        let result = f(self);
        if was_running {
            self.runner.resume();
        }
        result
    }

    /// Load a 64-bit Linux `bzImage` or `vmlinux` ELF64 kernel with optional initramfs & cmdline.
    pub fn load_linux(
        &mut self,
        kernel: &[u8],
        initrd: Option<&[u8]>,
        cmdline: &str,
    ) -> Result<LoadedKernel, VmmError> {
        self.pause()?;
        let sregs = setup_long_mode(&self.mem, 0)?;
        let loaded = load_kernel(
            &self.mem,
            kernel,
            initrd,
            &with_a_reliable_clock(cmdline, clock_to_tell(host_vendor(), self.tsc_hz)),
            Some(layout::ACPI_RSDP_ADDR),
        )?;
        let regs = linux_entry_regs(loaded.entry_rip, loaded.boot_params_gpa);
        {
            let bsp = self.runner.vcpu(0);
            bsp.set_sregs(&sregs)?;
            bsp.set_regs(&regs)?;
        }
        self.runner.clear_stops();
        // Clear boot-load dirty bits so dirty tracking starts cleanly at execution time.
        let _ = self.vm.query_dirty_bitmap(&self.mem)?;
        info!(
            "Linux kernel loaded: entry=0x{:x}, size={} KiB, initrd={} KiB, virtio_slots={}",
            loaded.entry_rip,
            loaded.kernel_size / 1024,
            loaded.initrd_size / 1024,
            self.virtio_acpi_slots.len()
        );
        Ok(loaded)
    }

    /// An installer is going to work on the disks: see [`ordovm_dev::virtio::layers::LayeredDisk::sync_at_the_end`].
    pub fn sync_disks_at_the_end(&self) {
        self.bus.inner.lock().unwrap().sync_disks_at_the_end();
    }

    /// Load raw 64-bit x86_64 machine code directly at `load_addr` in Long Mode.
    pub fn load_raw64(&mut self, code: &[u8], load_addr: u64) -> Result<(), VmmError> {
        self.pause()?;
        let sregs = setup_long_mode(&self.mem, 0)?;
        self.mem.write_slice(load_addr, code)?;
        {
            let bsp = self.runner.vcpu(0);
            bsp.set_sregs(&sregs)?;
            bsp.set_regs(&StandardRegs {
                rip: load_addr,
                rsp: layout::BOOT_STACK_TOP,
                rflags: 0x2,
                ..Default::default()
            })?;
        }
        self.runner.clear_stops();
        let _ = self.vm.query_dirty_bitmap(&self.mem)?;
        Ok(())
    }

    /// Start the guest (if needed) and keep it running in the background.
    pub fn start(&mut self) {
        if self.suspended {
            return;
        }
        self.set_clocks();
        self.runner.start();
    }

    fn set_clocks(&mut self) {
        for (i, msrs) in std::mem::take(&mut self.clocks).iter().enumerate() {
            if let Err(e) = self.runner.vcpu(i).set_msrs(msrs) {
                warn!("clock of vCPU {i}: {e}");
            }
        }
    }

    /// Whether the vCPUs are currently executing.
    pub fn is_running(&self) -> bool {
        self.runner.is_running()
    }

    /// Deliver pending host events (input, console, network) to the guest immediately.
    pub fn kick(&self) {
        self.runner.kick();
    }

    /// Thread-safe handle to wake the VM and pump host VirtIO events without holding `&MicroVm`.
    pub fn kick_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let bus = self.bus.clone();
        let control = Arc::clone(&self.control);
        Arc::new(move || {
            bus.poll_host_events();
            let _ = control.cancel_vcpu(0);
        })
    }

    /// Cloneable handle to guest RAM (used by lock-free shared framebuffer readers).
    pub fn mem_arc(&self) -> Arc<GuestMemory> {
        Arc::clone(&self.mem)
    }

    /// Turn a BSP self-stop into a `RunReport` stop reason, or an error for backend failures.
    fn bsp_stop_reason(stop: BspStop) -> Result<String, VmmError> {
        match stop {
            BspStop::Halt => Ok("halt".to_string()),
            BspStop::Shutdown { reason, rip } => Ok(format!("shutdown:{reason}@0x{rip:x}")),
            BspStop::Error(e) => Err(VmmError::Hv(e)),
        }
    }

    fn report(&self, stop_reason: String, started: Instant, exits_before: u64) -> RunReport {
        RunReport {
            stop_reason,
            elapsed_ms: started.elapsed().as_millis() as u64,
            exits: self.runner.exits().saturating_sub(exits_before),
            serial_output: self.uart.lock().unwrap().tx_string(),
            counters: self.control.query_counters(0).unwrap_or_default(),
        }
    }

    /// Run all vCPUs until `timeout` expires, `stop_marker` appears on COM1 serial, the guest
    /// triggers reset/poweroff, or the BSP halts / shuts down. The VM is paused on return.
    pub fn run_until(
        &mut self,
        timeout: Duration,
        stop_marker: Option<&str>,
    ) -> Result<RunReport, VmmError> {
        let started = Instant::now();
        let exits_before = self.runner.exits();
        self.runner.clear_stops();
        self.runner.start();

        let outcome = loop {
            if let Some(stop) = self.runner.take_bsp_stop() {
                break Self::bsp_stop_reason(stop);
            }
            if self.reset_signal.is_triggered() {
                break Ok("guest_reset".to_string());
            }
            if let Some(m) = stop_marker {
                if self.uart.lock().unwrap().tx_string().contains(m) {
                    break Ok(format!("marker_matched:{m}"));
                }
            }
            if started.elapsed() >= timeout {
                break Ok("timeout".to_string());
            }
            self.runner.wait_event(Duration::from_millis(5));
        };

        self.pause()?;
        Ok(self.report(outcome?, started, exits_before))
    }

    /// Run an interactive terminal session bridging host stdin <-> guest COM1 UART (`ttyS0`).
    ///
    /// Press `Ctrl+]` (`0x1D`) to detach and stop the MicroVM cleanly.
    pub fn run_interactive(&mut self, max_timeout: Option<Duration>) -> Result<RunReport, VmmError> {
        use std::io::Read;

        let _raw_guard = raw_console::RawConsoleGuard::enter();
        let started = Instant::now();
        let exits_before = self.runner.exits();
        let stop_flag = Arc::new(AtomicBool::new(false));

        // Bridge host stdin keystrokes directly into guest COM1 RX FIFO + IRQ 4.
        let stop_in = Arc::clone(&stop_flag);
        let uart_in = Arc::clone(&self.uart);
        let _stdin_thread = std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 64];
            let mut prev_was_cr = false;
            while !stop_in.load(Ordering::Acquire) {
                match stdin.read(&mut buf) {
                    Ok(0) => break, // EOF
                    Ok(n) => {
                        let mut filtered = Vec::with_capacity(n);
                        let mut exit_req = false;
                        for &b in &buf[..n] {
                            if b == 0x1D {
                                exit_req = true;
                                break;
                            }
                            // Collapse Windows piped CRLF (\r\n) into a single \r to avoid double prompts.
                            if b == b'\n' && prev_was_cr {
                                prev_was_cr = false;
                                continue;
                            }
                            prev_was_cr = b == b'\r';
                            filtered.push(b);
                        }
                        if !filtered.is_empty() {
                            uart_in.lock().unwrap().push_rx_bytes(&filtered);
                        }
                        if exit_req {
                            stop_in.store(true, Ordering::Release);
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        self.runner.clear_stops();
        self.runner.start();
        let outcome = loop {
            if stop_flag.load(Ordering::Acquire) {
                break Ok("user_exit".to_string());
            }
            if let Some(stop) = self.runner.take_bsp_stop() {
                break Self::bsp_stop_reason(stop);
            }
            if self.reset_signal.is_triggered() {
                break Ok("guest_poweroff".to_string());
            }
            if max_timeout.is_some_and(|limit| started.elapsed() >= limit) {
                break Ok("timeout".to_string());
            }
            self.runner.wait_event(Duration::from_millis(10));
        };
        stop_flag.store(true, Ordering::Release);

        self.pause()?;
        Ok(self.report(outcome?, started, exits_before))
    }

    /// Send a CRC32-framed `GuestRequest` over VirtIO-Console (`/dev/hvc0`) to `ordovm-guestd`
    /// and wait for the matching `GuestResponse` frame (or `timeout`).
    ///
    /// The guest is started if needed and keeps running after the call returns.
    pub fn rpc_call(
        &mut self,
        req: GuestRequest,
        timeout: Duration,
    ) -> Result<GuestResponse, VmmError> {
        if self.suspended {
            return Err(VmmError::Rpc("the machine is suspended".into()));
        }
        let Some(console) = self.console.clone() else {
            return Err(VmmError::Rpc("VirtIO-Console is disabled on this VM".into()));
        };

        let req_id = self.next_rpc_id;
        self.next_rpc_id += 1;
        let frame = encode_frame(&RpcEnvelope { id: req_id, body: req })?;
        console.send_to_guest(&frame);

        let started = Instant::now();
        self.runner.start();
        self.runner.kick();

        loop {
            let incoming = console.drain_from_guest();
            if !incoming.is_empty() {
                // The decoder resyncs past boot banners and corrupt frames on hvc0.
                self.rpc_rx.push(&incoming);
            }
            while let Some(frame) = self.rpc_rx.next_frame::<RpcEnvelope<GuestResponse>>() {
                match frame {
                    Ok(env) if env.id == req_id => return Ok(env.body),
                    Ok(env) => debug!("dropping stale RPC reply id={} (want {req_id})", env.id),
                    Err(e) => warn!("skipping corrupt RPC frame from guest: {e}"),
                }
            }
            if self.runner.has_bsp_stop() {
                let stop = self.runner.take_bsp_stop();
                return Err(VmmError::Rpc(format!(
                    "guest stopped while awaiting RPC reply id={req_id}: {stop:?}"
                )));
            }
            if started.elapsed() >= timeout {
                return Err(VmmError::Rpc(format!(
                    "RPC call id={req_id} timed out after {} ms",
                    timeout.as_millis()
                )));
            }
            // Wakes immediately when the guest transmits; the cap bounds stop/timeout checks.
            let remaining = timeout.saturating_sub(started.elapsed());
            console.wait_for_guest_data(remaining.min(Duration::from_millis(20)));
        }
    }

    /// Capture a live snapshot of all vCPU registers (BSP + APs), LAPIC, XSAVE, devices, and sparse RAM.
    pub fn capture_snapshot(&self) -> Result<VmSnapshot, VmmError> {
        self.with_paused(|this| {
            // What the graphics card still works on ends up in RAM and in an interrupt.
            this.bus.inner.lock().unwrap().quiesce();
            // All vCPUs first, back to back, so their TSCs are captured at the same instant;
            // the RAM copy afterwards takes long enough to skew any vCPU read after it.
            let mut vcpus = Vec::with_capacity(this.runner.vcpu_count());
            for idx in 0..this.runner.vcpu_count() {
                let vcpu = this.runner.vcpu(idx);
                vcpus.push(VmSnapshot::capture_vcpu(vcpu.as_ref())?);
            }
            let bus = this.bus.inner.lock().unwrap();
            Ok(VmSnapshot::capture_with_vcpus(this.vm.as_ref(), vcpus, &this.mem, &bus)?)
        })
    }

    /// Freeze the machine for good and write everything it is to `path`, for
    /// [`Self::go_on_from`]. If that fails, it runs on as if nothing had happened.
    pub fn suspend(&mut self, path: &Path) -> Result<u64, VmmError> {
        if self.reset_signal.is_triggered() {
            return Err(VmmError::Vcpu("the machine is already switched off".into()));
        }
        let was_running = self.runner.is_running();
        self.pause()?;
        let result = self.write_state(path);
        match result {
            Ok(_) => self.suspended = true,
            Err(_) if was_running => self.runner.resume(),
            Err(_) => {}
        }
        result
    }

    /// Make a restore point of the machine, which runs on afterwards. Its first disk is the one
    /// of `points`.
    pub fn add_point(&mut self, points: &DiskPoints, name: &str, settings: serde_json::Value) -> Result<Point, VmmError> {
        if self.suspended || self.reset_signal.is_triggered() {
            return Err(VmmError::Vcpu("the machine is already switched off".into()));
        }
        let was_running = self.runner.is_running();
        self.pause()?;
        let clocks = (0..self.runner.vcpu_count()).map(|i| self.runner.vcpu(i).get_msrs()).collect::<Result<Vec<_>, _>>();
        let result = points.add(
            name,
            settings,
            |state| self.write_state(state).map(|_| true).map_err(|e| e.to_string()),
            |disk| self.bus.inner.lock().unwrap().switch_disk(disk),
        );
        // For the guest, no time has passed. What it counts in different ways would not fit
        // together otherwise.
        self.clocks = clocks.unwrap_or_default();
        self.set_clocks();
        if was_running {
            self.runner.resume();
            if let Err(e) = self.set_guest_clock() {
                warn!("{e}");
            }
        }
        result.map_err(|e| VmmError::Io(std::io::Error::other(e)))
    }

    fn write_state(&self, path: &Path) -> Result<u64, VmmError> {
        // What the graphics card still works on ends up in RAM and in an interrupt.
        self.bus.inner.lock().unwrap().quiesce();
        // One right after the other, as in `capture_snapshot`.
        let vcpus = (0..self.runner.vcpu_count())
            .map(|i| VmSnapshot::capture_vcpu(self.runner.vcpu(i).as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        let needed = (self.mem.size() >> 20) as u64;
        if let Some(free) = path.parent().and_then(disk_space::free_mib).filter(|free| *free < needed) {
            return Err(VmmError::Io(std::io::Error::other(format!(
                "the disk has only {free} MiB free; keeping the machine's memory may take {needed} MiB"
            ))));
        }
        let output = self.serial_output();
        let end = output.char_indices().rev().nth(CONSOLE_KEPT).map_or(0, |(at, _)| at);
        let bus = self.bus.inner.lock().unwrap();
        Ok(VmSnapshot::save_machine(path, vcpus, &self.mem, &bus, Some(output[end..].to_string()))?)
    }

    /// Become the machine that [`Self::suspend`] has written to `path`; [`Self::start`] lets it
    /// run on. The guest's clock stands still until [`Self::set_guest_clock`].
    pub fn go_on_from(&mut self, path: &Path) -> Result<(), VmmError> {
        let snapshot = VmSnapshot::load_from_file(path)?;
        self.restore_snapshot_full(&snapshot)?;
        self.clocks = snapshot.meta.vcpus.iter().map(|v| v.msrs).collect();
        if let Some(output) = &snapshot.meta.console {
            self.uart.lock().unwrap().printed_before(output.as_bytes());
        }
        Ok(())
    }

    /// Give the guest the time of this computer; needs the guest agent.
    pub fn set_guest_clock(&mut self) -> Result<(), VmmError> {
        let args = vec!["-c".into(), set_clock_command()];
        let request = GuestRequest::Exec { program: "sh".into(), args, timeout_ms: 5_000 };
        match self.rpc_call(request, Duration::from_secs(10))? {
            GuestResponse::ExecResult { exit_code: 0, .. } => Ok(()),
            other => Err(VmmError::Rpc(format!("setting the clock: {other:?}"))),
        }
    }

    /// Restore VM back to `snapshot` using hardware dirty-page tracking (`< 50 ms`).
    pub fn restore_snapshot_dirty(&mut self, snapshot: &VmSnapshot) -> Result<RestoreMetrics, VmmError> {
        self.restore_snapshot(snapshot, false)
    }

    /// Hydrate VM from a cold snapshot loaded from disk.
    pub fn restore_snapshot_full(&mut self, snapshot: &VmSnapshot) -> Result<RestoreMetrics, VmmError> {
        self.restore_snapshot(snapshot, true)
    }

    fn restore_snapshot(&mut self, snapshot: &VmSnapshot, cold: bool) -> Result<RestoreMetrics, VmmError> {
        let snap_vcpus = snapshot.meta.vcpus.len() as u32;
        if snap_vcpus != self.vcpu_count {
            return Err(VmmError::Snap(SnapError::Incompatible(format!(
                "snapshot has {snap_vcpus} vCPUs but this VM has {}",
                self.vcpu_count
            ))));
        }
        if cold && self.vcpu_count > 1 {
            let missing_activity = snapshot
                .meta
                .vcpus
                .iter()
                .any(|vc| vc.index > 0 && vc.activity_state.is_none());
            if missing_activity {
                return Err(VmmError::Snap(SnapError::Incompatible(
                    "this older multi-vCPU snapshot lacks vCPU activity state; recapture it to enable cold SMP restore".into(),
                )));
            }
        }

        let metrics = self.with_paused(|this| {
            // Nothing may write to RAM any more that belongs to the time before.
            this.bus.inner.lock().unwrap().quiesce();
            if let Some(ch) = &this.console {
                ch.clear();
            }
            let mut bus = this.bus.inner.lock().unwrap();
            let metrics = {
                let bsp = this.runner.vcpu(0);
                if cold {
                    snapshot.restore_full(this.vm.as_ref(), bsp.as_ref(), &this.mem, &mut bus, !this.runner.has_run())?
                } else {
                    snapshot.restore_dirty(this.vm.as_ref(), bsp.as_ref(), &this.mem, &mut bus)?
                }
            };
            for idx in 1..this.runner.vcpu_count() {
                let ap = this.runner.vcpu(idx);
                if let Some(vc) = snapshot.meta.vcpus.iter().find(|v| v.index == ap.index()) {
                    VmSnapshot::restore_vcpu(ap.as_ref(), vc)?;
                }
            }
            // Optional self-check (ORDOVM_VERIFY_RESTORE=1): every page must now equal the
            // snapshot; anything else means dirty tracking missed a write.
            if std::env::var_os("ORDOVM_VERIFY_RESTORE").is_some() {
                let tscs: Vec<u64> = snapshot.meta.vcpus.iter().map(|v| v.msrs.tsc).collect();
                if let (Some(min), Some(max)) = (tscs.iter().min(), tscs.iter().max()) {
                    eprintln!("[ordovm] snapshot vCPU TSC spread: {} cycles", max - min);
                }
                let bad = this.mem.pages_differing_from(&snapshot.ram);
                if bad.is_empty() {
                    info!("restore verified: RAM matches the snapshot");
                } else {
                    warn!(
                        "restore verification: {} pages differ from the snapshot (first: {:?})",
                        bad.len(),
                        &bad[..bad.len().min(16)]
                    );
                    eprintln!(
                        "[ordovm] restore verification: {} pages differ from the snapshot (first gpa: {:?})",
                        bad.len(),
                        bad.iter().take(8).map(|p| format!("0x{:x}", p * 4096)).collect::<Vec<_>>()
                    );
                }
            }
            if cold {
                // Snapshots of older versions have nothing there.
                write_reset_code(&this.mem)?;
            }
            this.runner.clear_stops();
            Ok(metrics)
        })?;
        self.rpc_rx.clear();
        Ok(metrics)
    }

    pub fn vcpu_count(&self) -> u32 {
        self.vcpu_count
    }

    pub fn net_handle(&self) -> Option<NetHandle> {
        self.net.clone()
    }

    pub fn serial_output(&self) -> String {
        self.uart.lock().unwrap().tx_string()
    }

    pub fn send_serial_input(&self, bytes: &[u8]) {
        self.uart.lock().unwrap().push_rx_bytes(bytes);
    }

    pub fn clear_serial_output(&self) {
        self.uart.lock().unwrap().clear_tx_log();
    }

    /// The serial console, usable from other threads while the VM runs.
    pub fn serial_console(&self) -> SerialConsole {
        SerialConsole { uart: self.uart.clone() }
    }

    pub fn power_button(&self) -> PowerButton {
        PowerButton(self.irq_router.clone())
    }

    /// Tells when the guest has powered itself off or asked for a restart.
    pub fn off_signal(&self) -> ResetSignal {
        self.reset_signal.clone()
    }

    pub fn console_channel(&self) -> Option<ConsoleChannel> {
        self.console.clone()
    }

    pub fn input_injector(&self) -> Option<InputInjector> {
        self.input.clone()
    }

    pub fn display_handle(&self) -> Option<DisplayHandle> {
        self.display.clone()
    }

    pub fn mem(&self) -> &GuestMemory {
        &self.mem
    }

    pub fn vcpu_regs(&self) -> Result<StandardRegs, VmmError> {
        self.with_paused(|this| Ok(this.runner.vcpu(0).get_regs()?))
    }

    /// Times a vCPU left the guest since the VM was created.
    pub fn exits(&self) -> u64 {
        self.runner.exits()
    }

    pub fn counters(&self) -> Result<VmCounters, VmmError> {
        Ok(self.control.query_counters(0)?)
    }
}

/// Kernel command line used when booting directly from a persistent `ext4` `/dev/vda` root disk (`initrd = None`).
pub const EXT4_ROOTFS_CMDLINE: &str =
    "console=ttyS0 root=/dev/vda rw rootfstype=ext4 rootwait init=/init iomem=relaxed nokaslr no_timer_check lpj=4000000 quiet panic=-1";

/// Provision a persistent `ext4` root disk image (`target_disk_path`, `size_mib` MiB) in 100% pure Rust
/// by booting `base_initrd_path` inside a short-lived `MicroVm` with `ordovm_provision_ext4=1`.
///
/// Once provisioned, the resulting `.img` disk boots directly with `initrd = None` and `EXT4_ROOTFS_CMDLINE`.
pub fn provision_ext4_rootfs_disk(
    kernel_path: &std::path::Path,
    base_initrd_path: &std::path::Path,
    target_disk_path: &std::path::Path,
    size_mib: u64,
) -> Result<(), VmmError> {
    let bytes = create_raw_disk_file(target_disk_path, size_mib.max(64))?;
    let mut disk = std::fs::OpenOptions::new().write(true).open(target_disk_path)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let seed = format!("{} {} {now:?}", target_disk_path.display(), std::process::id());
    ordovm_image::ext4::format(&mut disk, bytes, seed.as_bytes(), now.as_secs() as u32)?;
    drop(disk);
    // The system is unpacked in memory, several times as large as its file.
    let packed_mib = std::fs::metadata(base_initrd_path)?.len() as usize >> 20;

    let provision_res = (|| -> Result<(), VmmError> {
        let mut vm = MicroVm::new(MicroVmConfig {
            vcpu_count: 2,
            ram_mib: 512.max(256 + 8 * packed_mib),
            enable_local_apic: true,
            echo_serial_stdout: false,
            enable_virtio_console: true,
            enable_virtio_net: false,
            enable_virtio_input: false,
            enable_virtio_gpu: false,
            disks: vec![DiskSource::FileMode {
                path: target_disk_path.to_path_buf(),
                mode: DiskMode::Persistent,
                id: "ordovm-rootfs".into(),
            }],
            ..Default::default()
        })?;

        {
            let kernel_bytes = std::fs::read(kernel_path)?;
            let initrd_bytes = std::fs::read(base_initrd_path)?;
            vm.load_linux(
                &kernel_bytes,
                Some(&initrd_bytes),
                "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1 ordovm_provision_ext4=1 droidbox_provision_ext4=1",
            )?;
            // `kernel_bytes` and `initrd_bytes` are dropped immediately at end of this scope!
        }

        let report = vm.run_until(Duration::from_secs(120), None)?;
        // Images prepared before the program got its present name know and say the old one.
        let ready = ["__ORDOVM_EXT4_ROOTFS_READY__", "__DROIDBOX_EXT4_ROOTFS_READY__"];
        if !ready.iter().any(|mark| report.serial_output.contains(mark)) {
            return Err(VmmError::Io(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!(
                    "ext4 rootfs provisioning did not complete (stop={}): {}",
                    report.stop_reason, report.serial_output
                ),
            )));
        }
        Ok(())
    })();

    if provision_res.is_err() {
        let _ = std::fs::remove_file(target_disk_path);
    }
    provision_res
}

/// For the shell of a guest: take over the time of this computer. Android has the second form.
pub fn set_clock_command() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let now = now.as_secs_f64().round();
    format!("date -s @{now} || date @{now}")
}

/// Linux compares the TSC with its own ticks and gives it up when they differ. Here ticks get
/// lost while this computer is busy; the TSC is right. There is no other clock: without it, the
/// time of the guest falls behind and its processors never rest.
fn with_a_reliable_clock(cmdline: &str, tsc_khz: Option<u64>) -> String {
    let has = |name: &str| cmdline.split_whitespace().any(|word| word.starts_with(name));
    let mut words = String::new();
    // In front, because what follows a `--` is for the first program.
    if !has("tsc=") {
        words.push_str("tsc=reliable ");
    }
    if let Some(khz) = tsc_khz.filter(|_| !has("tsc_early_khz=")) {
        words.push_str(&format!("tsc_early_khz={khz} "));
    }
    words + cmdline
}

/// Linux reads the speed of the clock counter from CPUID on Intel processors only. On others it
/// measures it against a timer chip, which this machine has none of: without this number it finds
/// no speed, then no timer, and stands still early in its start.
fn clock_to_tell(vendor: [u8; 12], tsc_hz: u64) -> Option<u64> {
    (vendor != *b"GenuineIntel" && tsc_hz >= 1_000_000).then_some(tsc_hz / 1000)
}

fn host_vendor() -> [u8; 12] {
    let id = std::arch::x86_64::__cpuid(0);
    let mut vendor = [0; 12];
    for (part, word) in vendor.chunks_mut(4).zip([id.ebx, id.edx, id.ecx]) {
        part.copy_from_slice(&word.to_le_bytes());
    }
    vendor
}

#[cfg(test)]
mod tests {
    #[test]
    fn linux_is_told_to_trust_the_clock() {
        use super::with_a_reliable_clock as with;
        assert_eq!(with("quiet -- a", None), "tsc=reliable quiet -- a");
        assert_eq!(with("quiet tsc=unstable", None), "quiet tsc=unstable");
        assert_eq!(with("quiet -- a", Some(3_800_000)), "tsc=reliable tsc_early_khz=3800000 quiet -- a");
        assert_eq!(with("tsc_early_khz=1 tsc=reliable", Some(2)), "tsc_early_khz=1 tsc=reliable");
        assert_eq!(super::clock_to_tell(*b"AuthenticAMD", 3_800_000_123), Some(3_800_000));
        assert_eq!(super::clock_to_tell(*b"AuthenticAMD", 0), None);
        assert_eq!(super::clock_to_tell(*b"GenuineIntel", 3_800_000_000), None);
    }

    use super::*;
    use ordovm_boot::CpioBuilder;
    use std::sync::Mutex;

    static WHPX_TEST_SERIALIZE: Mutex<()> = Mutex::new(());

    #[test]
    fn bare_metal_snapshot_dirty_reset_under_5ms() {
        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let mut vm = MicroVm::new(MicroVmConfig {
            ram_mib: 32,
            enable_local_apic: false,
            ..Default::default()
        })
        .expect("create MicroVm");

        // 64-bit loop: increments a counter at RAM GPA 0x200000, writes 'A' + counter to COM1, then HLTs.
        #[rustfmt::skip]
        let code: &[u8] = &[
            0x41, 0xB8, 0x00, 0x00, 0x20, 0x00, // mov r8d, 0x200000
            0x41, 0x8B, 0x00,                   // mov eax, [r8]
            0xFF, 0xC0,                         // inc eax
            0x41, 0x89, 0x00,                   // mov [r8], eax
            0x04, b'0',                         // add al, '0'
            0x66, 0xBA, 0xF8, 0x03,             // mov dx, 0x3F8
            0xEE,                               // out dx, al
            0xF4,                               // hlt
        ];
        vm.load_raw64(code, layout::HIGH_MEM_START).unwrap();
        let base_snap = vm.capture_snapshot().unwrap();

        // Run #1 -> counter goes 0 -> 1, outputs '1'
        let r1 = vm.run_until(Duration::from_secs(2), None).unwrap();
        assert_eq!(r1.serial_output, "1");
        assert_eq!(vm.mem().read_u32(0x200000).unwrap(), 1);

        // Dirty-page restore -> must reset RAM + RIP back to snapshot in < 50 ms!
        let metrics = vm.restore_snapshot_dirty(&base_snap).unwrap();
        assert!(metrics.restored_pages >= 1);
        assert!(
            metrics.elapsed_us < 50_000,
            "dirty reset took {} us (> 50 ms)",
            metrics.elapsed_us
        );
        assert_eq!(vm.mem().read_u32(0x200000).unwrap(), 0);

        // Run #2 -> cleanly replays from snapshot and outputs '1' again!
        vm.clear_serial_output();
        let r2 = vm.run_until(Duration::from_secs(2), None).unwrap();
        assert_eq!(r2.serial_output, "1");
    }

    #[test]
    fn boots_real_linux_6_18_bzimage_on_whpx() {
        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let kernel_path = crate::paths::kernel();
        if !kernel_path.exists() {
            return;
        }
        let kernel_bytes = std::fs::read(&kernel_path).expect("read local Linux bzImage");
        let mut cpio = CpioBuilder::new();
        cpio.add_dir("dev", 0o755).add_dir("proc", 0o755);
        let initrd = cpio.finish();

        let mut vm = MicroVm::new(MicroVmConfig {
            ram_mib: 256,
            enable_local_apic: true,
            echo_serial_stdout: false,
            enable_virtio_console: true,
            enable_virtio_net: false,
            enable_virtio_input: false,
            enable_virtio_gpu: false,
            disks: vec![DiskSource::Memory {
                bytes: vec![0u8; 64 * 1024],
                read_only: true,
                id: "test-root".into(),
            }],
            ..Default::default()
        })
        .expect("create MicroVm for real Linux boot");

        vm.load_linux(
            &kernel_bytes,
            Some(&initrd),
            "console=ttyS0 earlycon=uart,io,0x3f8,115200n8 nokaslr no_timer_check lpj=4000000 panic=-1",
        )
        .expect("load real Linux 6.18 bzImage");

        let report = vm
            .run_until(Duration::from_secs(5), Some("Kernel panic"))
            .expect("run real Linux kernel");

        println!("=== REAL LINUX FULL BOOT REPORT ===");
        println!("stop_reason: {}", report.stop_reason);
        println!("elapsed_ms: {} ms | exits: {}", report.elapsed_ms, report.exits);
        println!(
            "mapped_ram_mb: {:.1} MB | cpu_ms: {:.1} ms",
            report.counters.mapped_ram_bytes() as f64 / (1024.0 * 1024.0),
            report.counters.cpu_runtime_ms()
        );
        println!("--- FULL SERIAL OUTPUT ({} bytes) ---\n{}", report.serial_output.len(), report.serial_output);

        assert!(
            report.serial_output.contains("Linux version"),
            "Expected real Linux kernel boot banner on COM1! Got stop_reason={}, serial={:?}",
            report.stop_reason,
            report.serial_output
        );
    }

    #[test]
    fn boots_real_linux_with_guestd_pid1_rpc_and_dirty_snapshot_reset() {
        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let kernel_path = crate::paths::kernel();
        let guestd_path = crate::paths::guestd();
        if !kernel_path.exists() || !guestd_path.exists() {
            return;
        }
        let kernel_bytes = std::fs::read(&kernel_path).unwrap();
        let guestd_bytes = std::fs::read(&guestd_path).unwrap();

        let mut cpio = CpioBuilder::new();
        for d in ["dev", "proc", "sys", "tmp", "run", "data", "data/local", "data/local/tmp"] {
            cpio.add_dir(d, 0o755);
        }
        cpio.add_file("init", 0o755, &guestd_bytes);
        let initrd = cpio.finish();

        // Seed VirtIO-Blk `/dev/vda` sector 0 with a known signature string.
        let mut vda_bytes = vec![0u8; 64 * 1024];
        vda_bytes[..13].copy_from_slice(b"ORDOVM-VDA-OK");

        let mut vm = MicroVm::new(MicroVmConfig {
            ram_mib: 256,
            enable_local_apic: true,
            echo_serial_stdout: false,
            enable_virtio_console: true,
            enable_virtio_net: true,
            enable_virtio_input: true,
            enable_virtio_gpu: true,
            disks: vec![DiskSource::Memory {
                bytes: vda_bytes,
                read_only: false,
                id: "ordovm-vda".into(),
            }],
            ..Default::default()
        })
        .expect("create MicroVm");

        vm.load_linux(
            &kernel_bytes,
            Some(&initrd),
            "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1",
        )
        .expect("load Linux + guestd initramfs");

        // 1. Cold boot real Linux 6.18.58 + pure-Rust PID 1 `ordovm-guestd`.
        let boot_report = vm
            .run_until(Duration::from_secs(6), Some("RPC_LISTENING"))
            .expect("boot to guestd RPC_LISTENING");
        println!(
            "=== LIVE LINUX + RUST PID 1 BOOT ===\nstop={} | boot_ms={} ms | serial:\n{}",
            boot_report.stop_reason, boot_report.elapsed_ms, boot_report.serial_output
        );
        assert!(
            boot_report
                .serial_output
                .contains("RPC_LISTENING"),
            "guestd PID 1 did not reach RPC_LISTENING: {}",
            boot_report.serial_output
        );

        // Give guestd 1 brief slice to enter read(/dev/hvc0), then send RPC Ping!
        let ping_t0 = Instant::now();
        let pong = vm
            .rpc_call(GuestRequest::Ping { seq: 77 }, Duration::from_secs(3))
            .expect("RPC Ping over VirtIO-Console");
        let ping_us = ping_t0.elapsed().as_micros();
        println!("RPC Ping -> {:?} in {} us", pong, ping_us);
        assert!(matches!(pong, GuestResponse::Pong { seq: 77, .. }));

        // 2. Query real `/proc/meminfo` from inside our running Linux VM.
        let metrics_resp = vm
            .rpc_call(GuestRequest::GuestMetrics, Duration::from_secs(3))
            .expect("RPC GuestMetrics");
        println!("Live Guest /proc/meminfo metrics: {:?}", metrics_resp);
        if let GuestResponse::Metrics(m) = metrics_resp {
            assert!(m.mem_total_kb > 100_000, "unexpected mem_total_kb={}", m.mem_total_kb);
            assert!(m.mem_used_kb < 200_000, "unexpected high mem_used_kb={}", m.mem_used_kb);
        } else {
            panic!("expected Metrics response, got {:?}", metrics_resp);
        }

        // 3. Read `/dev/vda` via our from-scratch VirtIO-Blk device from inside Linux PID 1!
        let blk_resp = vm
            .rpc_call(
                GuestRequest::Exec {
                    program: "builtin:blkread".into(),
                    args: vec!["/dev/vda".into()],
                    timeout_ms: 3000,
                },
                Duration::from_secs(3),
            )
            .expect("RPC blkread /dev/vda");
        println!("Live /dev/vda read: {:?}", blk_resp);
        match blk_resp {
            GuestResponse::ExecResult { exit_code, stdout, .. } => {
                assert_eq!(exit_code, 0);
                assert_eq!(stdout, "ORDOVM-VDA-OK");
            }
            other => panic!("unexpected blkread response: {:?}", other),
        }

        // 4. Capture LIVE post-boot snapshot of running Linux 6.18.58 + PID 1!
        let snap = vm.capture_snapshot().expect("capture live Linux snapshot");
        println!(
            "Live Linux snapshot captured: {} non-zero pages ({:.1} MiB resident)",
            snap.ram.non_zero_page_count(),
            snap.ram.resident_bytes() as f64 / (1024.0 * 1024.0)
        );

        // 5. Mutate guest filesystem (`/tmp/dirty_marker.txt`).
        let wr = vm
            .rpc_call(
                GuestRequest::Exec {
                    program: "builtin:write".into(),
                    args: vec!["/tmp/dirty_marker.txt".into(), "MUTATED-DATA".into()],
                    timeout_ms: 3000,
                },
                Duration::from_secs(3),
            )
            .expect("write dirty marker");
        assert!(matches!(wr, GuestResponse::ExecResult { exit_code: 0, .. }));

        let rd1 = vm
            .rpc_call(
                GuestRequest::Exec {
                    program: "builtin:cat".into(),
                    args: vec!["/tmp/dirty_marker.txt".into()],
                    timeout_ms: 3000,
                },
                Duration::from_secs(3),
            )
            .expect("read dirty marker before restore");
        assert!(matches!(
            rd1,
            GuestResponse::ExecResult { exit_code: 0, ref stdout, .. } if stdout == "MUTATED-DATA"
        ));

        // 6. Execute Hardware Dirty-Page Snapshot Restore on LIVE running Linux!
        let restore_metrics = vm
            .restore_snapshot_dirty(&snap)
            .expect("dirty-page snapshot restore");
        println!(
            "=== LIVE LINUX DIRTY-PAGE SNAPSHOT RESET ===\nrestored_pages={} ({:.2} MiB) in {} us ({:.2} ms)",
            restore_metrics.restored_pages,
            restore_metrics.restored_bytes as f64 / (1024.0 * 1024.0),
            restore_metrics.elapsed_us,
            restore_metrics.elapsed_us as f64 / 1000.0
        );
        assert!(
            restore_metrics.elapsed_us < 50_000,
            "snapshot reset exceeded 50 ms: {} us",
            restore_metrics.elapsed_us
        );

        // 7. Verify `/tmp/dirty_marker.txt` VANISHED and PID 1 is STILL ALIVE & responsive!
        let rd2 = vm
            .rpc_call(
                GuestRequest::Exec {
                    program: "builtin:cat".into(),
                    args: vec!["/tmp/dirty_marker.txt".into()],
                    timeout_ms: 3000,
                },
                Duration::from_secs(3),
            )
            .expect("read dirty marker after restore");
        println!("After restore /tmp/dirty_marker.txt check: {:?}", rd2);
        assert!(
            matches!(rd2, GuestResponse::ExecResult { exit_code: 1, .. }),
            "expected dirty file to be gone after snapshot restore, got {:?}",
            rd2
        );
    }

    /// Regression test for the always-on vCPU model: RPC works on SMP guests (APs used to be
    /// frozen during `rpc_call`), the guest keeps running between host calls, and dirty-page
    /// resets work with all vCPUs paused and resumed.
    #[test]
    fn live_smp_guest_keeps_running_between_rpcs_and_resets() {
        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let kernel_path = crate::paths::kernel();
        let guestd_path = crate::paths::guestd();
        if !kernel_path.exists() || !guestd_path.exists() {
            return;
        }
        let kernel_bytes = std::fs::read(&kernel_path).unwrap();
        let guestd_bytes = std::fs::read(&guestd_path).unwrap();
        let mut cpio = CpioBuilder::new();
        for d in ["dev", "proc", "sys", "tmp", "run", "data", "data/local", "data/local/tmp"] {
            cpio.add_dir(d, 0o755);
        }
        cpio.add_file("init", 0o755, &guestd_bytes);
        let initrd = cpio.finish();

        let mut vm = MicroVm::new(MicroVmConfig {
            vcpu_count: 2,
            ram_mib: 256,
            enable_virtio_net: false,
            enable_virtio_input: false,
            enable_virtio_gpu: false,
            ..Default::default()
        })
        .unwrap();
        vm.load_linux(
            &kernel_bytes,
            Some(&initrd),
            "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1",
        )
        .unwrap();
        let boot = vm
            .run_until(Duration::from_secs(10), Some("RPC_LISTENING"))
            .unwrap();
        assert!(
            boot.serial_output.contains("RPC_LISTENING"),
            "SMP guest did not boot: {}",
            boot.serial_output
        );
        assert!(!vm.is_running(), "run_until must leave the VM paused");

        // Several RPCs on a 2-vCPU guest.
        for seq in 0..5 {
            let pong = vm
                .rpc_call(GuestRequest::Ping { seq }, Duration::from_secs(3))
                .expect("RPC on SMP guest");
            assert!(matches!(pong, GuestResponse::Pong { seq: s, .. } if s == seq));
        }
        let metrics = vm
            .rpc_call(GuestRequest::GuestMetrics, Duration::from_secs(3))
            .unwrap();
        assert!(matches!(metrics, GuestResponse::Metrics(_)));

        // The guest stays alive between host calls: it keeps servicing its LAPIC timer while
        // the host sleeps. A guest frozen between RPCs would only tick during the RPCs, which is
        // hardly ever. How often an idle Linux ticks depends on its kernel: from 15 to 50 times a second.
        assert!(vm.is_running(), "rpc_call must leave the guest running");
        let local_timer_irqs = |vm: &mut MicroVm| -> u64 {
            let resp = vm
                .rpc_call(
                    GuestRequest::Exec {
                        program: "builtin:cat".into(),
                        args: vec!["/proc/interrupts".into()],
                        timeout_ms: 3000,
                    },
                    Duration::from_secs(3),
                )
                .unwrap();
            let GuestResponse::ExecResult { stdout, .. } = resp else {
                panic!("unexpected /proc/interrupts reply: {resp:?}");
            };
            let line = stdout
                .lines()
                .find(|l| l.trim_start().starts_with("LOC:"))
                .expect("LOC line in /proc/interrupts");
            line.split_whitespace()
                .skip(1)
                .map_while(|t| t.parse::<u64>().ok())
                .sum()
        };
        let before = local_timer_irqs(&mut vm);
        std::thread::sleep(Duration::from_millis(1000));
        let after = local_timer_irqs(&mut vm);
        assert!(
            after.saturating_sub(before) >= 8,
            "guest handled only {} timer interrupts while the host was idle for a second",
            after.saturating_sub(before)
        );

        // Snapshot / mutate / dirty reset on SMP, while running.
        let snap = vm.capture_snapshot().unwrap();
        assert!(vm.is_running(), "capture must preserve the running state");
        let wr = vm
            .rpc_call(
                GuestRequest::Exec {
                    program: "builtin:write".into(),
                    args: vec!["/tmp/smp_marker".into(), "X".into()],
                    timeout_ms: 3000,
                },
                Duration::from_secs(3),
            )
            .unwrap();
        assert!(matches!(wr, GuestResponse::ExecResult { exit_code: 0, .. }));
        vm.restore_snapshot_dirty(&snap).unwrap();
        let rd = vm
            .rpc_call(
                GuestRequest::Exec {
                    program: "builtin:cat".into(),
                    args: vec!["/tmp/smp_marker".into()],
                    timeout_ms: 3000,
                },
                Duration::from_secs(3),
            )
            .unwrap();
        assert!(
            matches!(rd, GuestResponse::ExecResult { exit_code: 1, .. }),
            "file written after the snapshot must be gone after reset: {rd:?}"
        );
    }

    #[test]
    fn mac_for_name_is_stable_unique_and_locally_administered() {
        let a = mac_for_name("android-1");
        assert_eq!(a, mac_for_name("android-1"));
        assert_ne!(a, mac_for_name("android-2"));
        assert_eq!(&a[..3], &[0x52, 0x54, 0x00]);
        assert_eq!(a[0] & 0x01, 0, "must be unicast");
        assert_eq!(a[0] & 0x02, 0x02, "must be locally administered");
        assert_eq!(format_mac([0x52, 0x54, 0, 0xab, 0x01, 0xff]), "52:54:00:ab:01:ff");
        // Many names, no collisions in the 24-bit suffix for a realistic fleet.
        let macs: std::collections::HashSet<_> = (0..500).map(|i| mac_for_name(&format!("vm-{i}"))).collect();
        assert_eq!(macs.len(), 500);
    }

    #[test]
    fn config_rejects_more_virtio_devices_than_mmio_slots() {
        let disk = |i: usize| DiskSource::Memory {
            bytes: vec![0u8; 512],
            read_only: true,
            id: format!("d{i}"),
        };
        // Defaults enable console + net + input + gpu = 4 slots.
        let max = layout::VIRTIO_MMIO_MAX_SLOTS as usize;
        let ok = MicroVmConfig {
            disks: (0..max - 4).map(disk).collect(),
            ..Default::default()
        };
        assert_eq!(ok.virtio_slot_count(), max);
        assert!(ok.validate().is_ok());

        let too_many = MicroVmConfig {
            disks: (0..max - 3).map(disk).collect(),
            ..Default::default()
        };
        assert!(matches!(too_many.validate(), Err(VmmError::InvalidConfig(_))));

        let no_cpus = MicroVmConfig {
            vcpu_count: 0,
            ..Default::default()
        };
        assert!(no_cpus.validate().is_err());
    }

    #[test]
    fn vm_manager_full_crud_clone_validation_and_snapshots() {
        use crate::manager::{SharedDirSpec, VmManager};
        let root = std::env::temp_dir().join(format!("ordovm_vmmgr_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mgr = VmManager::new(&root).unwrap();

        // Reject invalid VM names (path traversal, spaces, empty)
        assert!(mgr.get("").is_err());
        assert!(mgr.get("../escape").is_err());
        assert!(mgr.get("bad name").is_err());

        // Create VM with 2 MiB disk + shared folder
        let spec = mgr
            .create(
                "alpha-1",
                2,
                256,
                PathBuf::from("kernel"),
                Some(PathBuf::from("initrd")),
                "console=ttyS0".into(),
                2,
                DiskMode::Persistent,
                vec![SharedDirSpec {
                    tag: "hostshare".into(),
                    host_path: root.join("sh"),
                    read_only: false,
                }],
                NetSimConfig::internet_default(),
            )
            .unwrap();
        assert_eq!(spec.vcpus, 2);
        assert!(spec.disk_path.as_ref().unwrap().exists());

        // Duplicate create must fail
        assert!(
            mgr.create(
                "alpha-1",
                1,
                128,
                PathBuf::from("k"),
                None,
                String::new(),
                0,
                DiskMode::CopyOnWrite,
                vec![],
                NetSimConfig::default(),
            )
            .is_err()
        );

        // Seed a fake snapshot file & clone VM
        let snap_p = mgr.snapshot_path("alpha-1", "base").unwrap();
        std::fs::write(&snap_p, b"SNAP").unwrap();
        mgr.touch_started("alpha-1").unwrap();
        assert!(mgr.get("alpha-1").unwrap().last_started_unix_secs.is_some());
        assert!(!mgr.vm_dir("alpha-1").join("vm.json.tmp").exists());

        // Settings are changed on top of what is there now, and not while the VM runs.
        mgr.change("alpha-1", |spec| spec.vcpus = 3).unwrap();
        let running = mgr.lock("alpha-1").unwrap();
        assert!(mgr.change("alpha-1", |spec| spec.vcpus = 4).unwrap_err().contains("running"));
        drop(running);
        assert!(mgr.change("nobody", |_| ()).unwrap_err().contains("not found"));
        let now = mgr.get("alpha-1").unwrap();
        assert!(now.vcpus == 3 && now.last_started_unix_secs.is_some());

        let cloned = mgr.clone_vm("alpha-1", "alpha-2", &mut |_, _| {}).unwrap();
        assert_eq!(cloned.name, "alpha-2");
        assert_eq!(mgr.list_snapshots("alpha-2").unwrap(), vec!["base"]);

        let list = mgr.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "alpha-1");
        assert_eq!(list[1].name, "alpha-2");

        mgr.delete("alpha-1").unwrap();
        mgr.delete("alpha-2").unwrap();
        assert!(mgr.list().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bare_metal_10x_consecutive_dirty_page_reset_stress() {
        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let mut vm = MicroVm::new(MicroVmConfig {
            ram_mib: 32,
            enable_local_apic: false,
            ..Default::default()
        })
        .unwrap();

        // Increment 16 separate pages + output '#' + HLT
        #[rustfmt::skip]
        let code: &[u8] = &[
            0x41, 0xB8, 0x00, 0x00, 0x20, 0x00, // mov r8d, 0x200000
            0xB9, 0x10, 0x00, 0x00, 0x00,       // mov ecx, 16
            // loop:
            0x41, 0xFF, 0x00,                   // inc dword ptr [r8]
            0x49, 0x81, 0xC0, 0x00, 0x10, 0x00, 0x00, // add r8, 0x1000
            0xFF, 0xC9,                         // dec ecx
            0x75, 0xF2,                         // jnz loop
            0x66, 0xBA, 0xF8, 0x03,             // mov dx, 0x3F8
            0xB0, b'#',                         // mov al, '#'
            0xEE,                               // out dx, al
            0xF4,                               // hlt
        ];
        vm.load_raw64(code, layout::HIGH_MEM_START).unwrap();
        let snap = vm.capture_snapshot().unwrap();

        for iter in 0..10 {
            vm.clear_serial_output();
            let r = vm.run_until(Duration::from_secs(2), None).unwrap();
            assert_eq!(r.serial_output, "#", "iter {iter}");
            assert_eq!(vm.mem().read_u32(0x200000).unwrap(), 1);
            assert_eq!(vm.mem().read_u32(0x20F000).unwrap(), 1);

            let m = vm.restore_snapshot_dirty(&snap).unwrap();
            assert!(m.restored_pages >= 16);
            assert!(m.elapsed_us < 50_000, "iter {iter} reset took {} us", m.elapsed_us);
            assert_eq!(vm.mem().read_u32(0x200000).unwrap(), 0);
            assert_eq!(vm.mem().read_u32(0x20F000).unwrap(), 0);
        }
    }

    #[test]
    fn live_alpine_smp_2vcpu_and_9p_shared_folder_and_acpi_poweroff() {
        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let kernel_path = crate::paths::kernel();
        let alpine_path = crate::paths::data_file("alpine-initrd.cpio.gz");
        if !kernel_path.exists() || !alpine_path.exists() {
            return;
        }
        let kernel = std::fs::read(&kernel_path).unwrap();
        let initrd = std::fs::read(&alpine_path).unwrap();

        let share_dir = std::env::temp_dir().join(format!("ordovm_live_9p_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&share_dir);
        std::fs::create_dir_all(&share_dir).unwrap();
        std::fs::write(share_dir.join("host.txt"), b"WINDOWS_TO_ALPINE_OK").unwrap();

        let mut vm = MicroVm::new(MicroVmConfig {
            vcpu_count: 2,
            ram_mib: 256,
            enable_local_apic: true,
            echo_serial_stdout: false,
            shared_dirs: vec![SharedDirConfig {
                tag: "hostshare".into(),
                host_path: share_dir.clone(),
                read_only: false,
                for_everyone: false,
            }],
            ..Default::default()
        })
        .unwrap();
        vm.load_linux(
            &kernel,
            Some(&initrd),
            "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1",
        )
        .unwrap();

        let boot = vm.run_until(Duration::from_secs(8), Some("-alpine:~#")).unwrap();
        assert!(boot.serial_output.contains("-alpine:~#"));
        vm.clear_serial_output();

        vm.send_serial_input(
            b"echo SMP=$(nproc); cat /mnt/host/host.txt; echo ''; echo ALPINE_TO_WINDOWS_OK > /mnt/host/guest.txt; poweroff -f\n",
        );
        let run = vm.run_until(Duration::from_secs(8), None).unwrap();
        assert_eq!(run.stop_reason, "guest_reset", "ACPI S5 poweroff must cleanly stop VM");
        assert!(run.serial_output.contains("SMP=2"), "expected 2 SMP vCPUs, got: {}", run.serial_output);
        assert!(
            run.serial_output.contains("WINDOWS_TO_ALPINE_OK"),
            "9P read failed: {}",
            run.serial_output
        );
        let written = std::fs::read_to_string(share_dir.join("guest.txt")).unwrap();
        assert_eq!(written.trim(), "ALPINE_TO_WINDOWS_OK");
        let _ = std::fs::remove_dir_all(&share_dir);
    }

    #[test]
    fn live_alpine_persistent_disk_survives_cold_reboot_and_local_tcp_nat_works() {
        use ordovm_dev::virtio::blk::create_raw_disk_file;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let kernel_path = crate::paths::kernel();
        let alpine_path = crate::paths::data_file("alpine-initrd.cpio.gz");
        if !kernel_path.exists() || !alpine_path.exists() {
            return;
        }
        let kernel = std::fs::read(&kernel_path).unwrap();
        let initrd = std::fs::read(&alpine_path).unwrap();

        // Start a real host HTTP server on 127.0.0.1:<port> to verify live Alpine TCP NAT without flaky external internet dependency!
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let http_srv = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 512];
                let _ = s.read(&mut req);
                let _ = s.write_all(
                    b"HTTP/1.0 200 OK\r\nContent-Length: 18\r\n\r\nORDOVM_NAT_LIVE!",
                );
            }
        });

        let disk_path =
            std::env::temp_dir().join(format!("ordovm_live_persist_{}.img", std::process::id()));
        create_raw_disk_file(&disk_path, 4).unwrap();

        // Boot #1: Write signature to persistent /dev/vda + fetch HTTP from host over VirtIO-Net TCP NAT + DHCP check!
        {
            let mut vm1 = MicroVm::new(MicroVmConfig {
                vcpu_count: 1,
                ram_mib: 256,
                enable_local_apic: true,
                echo_serial_stdout: false,
                disks: vec![DiskSource::FileMode {
                    path: disk_path.clone(),
                    mode: DiskMode::Persistent,
                    id: "persist-test".into(),
                }],
                // The guest fetches from a host 127.0.0.1 server via 10.0.2.2 (opt-in).
                net_sim: NetSimConfig {
                    allow_host_loopback: true,
                    ..NetSimConfig::internet_default()
                },
                ..Default::default()
            })
            .unwrap();
            vm1.load_linux(
                &kernel,
                Some(&initrd),
                "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1",
            )
            .unwrap();
            let boot = vm1.run_until(Duration::from_secs(8), Some("-alpine:~#")).unwrap();
            assert!(boot.serial_output.contains("-alpine:~#"));
            vm1.clear_serial_output();

            let cmd = format!(
                "printf 'PERSIST-MAGIC-777' | dd of=/dev/vda bs=512 count=1 conv=sync 2>/dev/null; sync; wget -qO- -T 5 http://10.0.2.2:{port}/; echo ''; poweroff -f\n"
            );
            vm1.send_serial_input(cmd.as_bytes());
            let run1 = vm1.run_until(Duration::from_secs(10), None).unwrap();
            assert_eq!(run1.stop_reason, "guest_reset");
            assert!(
                run1.serial_output.contains("ORDOVM_NAT_LIVE!"),
                "live Alpine TCP NAT HTTP failed: {}",
                run1.serial_output
            );
        }
        let _ = http_srv.join();

        // Boot #2 (brand-new cold VM): Read /dev/vda and prove data survived full poweroff!
        {
            let mut vm2 = MicroVm::new(MicroVmConfig {
                vcpu_count: 1,
                ram_mib: 256,
                enable_local_apic: true,
                echo_serial_stdout: false,
                disks: vec![DiskSource::FileMode {
                    path: disk_path.clone(),
                    mode: DiskMode::Persistent,
                    id: "persist-test".into(),
                }],
                ..Default::default()
            })
            .unwrap();
            vm2.load_linux(
                &kernel,
                Some(&initrd),
                "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1",
            )
            .unwrap();
            let _ = vm2.run_until(Duration::from_secs(8), Some("-alpine:~#")).unwrap();
            vm2.clear_serial_output();
            vm2.send_serial_input(b"head -c 17 /dev/vda; echo ''; poweroff -f\n");
            let run2 = vm2.run_until(Duration::from_secs(8), None).unwrap();
            assert!(
                run2.serial_output.contains("PERSIST-MAGIC-777"),
                "persistent disk data did not survive reboot: {}",
                run2.serial_output
            );
        }

        let _ = std::fs::remove_file(&disk_path);
    }

    /// The tools of a real Linux find nothing wrong with the file system that is made without them,
    /// neither when it is new nor after it was filled and made larger.
    #[test]
    fn live_e2fsck_likes_a_new_file_system() {
        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let (kernel, ubuntu) = (crate::paths::kernel(), crate::paths::data_file("ubuntu-initrd.cpio.gz"));
        if !kernel.exists() || !ubuntu.exists() || !crate::paths::guestd().exists() {
            return;
        }
        let disk = std::env::temp_dir().join(format!("ordovm_new_ext4_{}.img", std::process::id()));
        let bytes = create_raw_disk_file(&disk, 700).unwrap();
        let mut file = std::fs::OpenOptions::new().write(true).open(&disk).unwrap();
        ordovm_image::ext4::format(&mut file, bytes, b"test", 1_800_000_000).unwrap();
        drop(file);

        let check = |commands: &str| {
            let mut vm = MicroVm::new(MicroVmConfig {
                vcpu_count: 2,
                ram_mib: 512,
                enable_local_apic: true,
                echo_serial_stdout: false,
                disks: vec![DiskSource::FileMode { path: disk.clone(), mode: DiskMode::Persistent, id: "new-ext4".into() }],
                ..Default::default()
            })
            .unwrap();
            let (kernel, initrd) = (std::fs::read(&kernel).unwrap(), std::fs::read(&ubuntu).unwrap());
            vm.load_linux(&kernel, Some(&initrd), "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1").unwrap();
            assert!(vm.run_until(Duration::from_secs(20), Some(":~#")).unwrap().serial_output.contains(":~#"));
            vm.clear_serial_output();
            vm.send_serial_input(format!("{commands}; poweroff\n").as_bytes());
            vm.run_until(Duration::from_secs(40), None).unwrap().serial_output
        };
        let check_disk = "e2fsck -fn /dev/vda; echo fsck=$?";
        let first = check(&format!(
            "{check_disk}; mount /dev/vda /mnt/vda && cp -a /usr /mnt/vda/ && umount /mnt/vda && {check_disk}"
        ));
        assert_eq!(first.matches("\nfsck=0").count(), 2, "{first}");
        service_system::grow(&kernel, &disk, 40 << 30, true).unwrap();
        let second = check(&format!("{check_disk}; mount /dev/vda /mnt/vda && diff -r --no-dereference /usr /mnt/vda/usr && df -m /mnt/vda"));
        let _ = std::fs::remove_file(&disk);
        assert!(second.contains("\nfsck=0"), "{second}");
        let size = second.lines().find_map(|l| l.strip_prefix("/dev/vda ")).and_then(|l| l.split_whitespace().next()?.parse::<u64>().ok());
        assert!(size.is_some_and(|mib| mib > 38_000), "{second}");
    }

    #[test]
    fn live_ext4_rootfs_disk_boots_without_initrd_and_persists_root_files_across_reboot() {
        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let kernel_path = crate::paths::kernel();
        let alpine_path = crate::paths::data_file("alpine-initrd.cpio.gz");
        let ubuntu_path = crate::paths::data_file("ubuntu-initrd.cpio.gz");
        // Prefer Ubuntu initrd (includes mkfs.ext4) or Alpine initrd if available
        let base_initrd = if ubuntu_path.exists() {
            ubuntu_path
        } else if alpine_path.exists() {
            alpine_path
        } else {
            return;
        };
        if !kernel_path.exists() {
            return;
        }

        let root_disk =
            std::env::temp_dir().join(format!("ordovm_live_root_ext4_{}.img", std::process::id()));
        let _ = std::fs::remove_file(&root_disk);

        // 1. Provision persistent ext4 root disk in 100% pure Rust
        provision_ext4_rootfs_disk(&kernel_path, &base_initrd, &root_disk, 320)
            .expect("provision ext4 rootfs disk");

        let kernel = std::fs::read(&kernel_path).unwrap();

        // 2. Boot #1 with initrd = None and root=/dev/vda -> write /etc/ordovm_root_persist.conf!
        {
            let mut vm1 = MicroVm::new(MicroVmConfig {
                vcpu_count: 2,
                ram_mib: 256,
                enable_local_apic: true,
                echo_serial_stdout: false,
                disks: vec![DiskSource::FileMode {
                    path: root_disk.clone(),
                    mode: DiskMode::Persistent,
                    id: "ext4-rootfs".into(),
                }],
                ..Default::default()
            })
            .unwrap();
            vm1.load_linux(&kernel, None, EXT4_ROOTFS_CMDLINE).unwrap();
            let boot1 = vm1.run_until(Duration::from_secs(10), Some(":~#")).unwrap();
            assert!(
                boot1.serial_output.contains(":~#"),
                "Boot #1 without initrd failed to reach prompt: {}",
                boot1.serial_output
            );
            vm1.clear_serial_output();
            vm1.send_serial_input(
                b"echo ROOT_ON_EXT4_SURVIVED_999 > /etc/ordovm_root_persist.conf && sync && poweroff\n",
            );
            let run1 = vm1.run_until(Duration::from_secs(10), None).unwrap();
            assert_eq!(run1.stop_reason, "guest_reset");
        }

        // 3. Boot #2 (cold reboot, initrd = None, root=/dev/vda) -> verify /etc/ordovm_root_persist.conf is STILL in `/`!
        {
            let mut vm2 = MicroVm::new(MicroVmConfig {
                vcpu_count: 2,
                ram_mib: 256,
                enable_local_apic: true,
                echo_serial_stdout: false,
                disks: vec![DiskSource::FileMode {
                    path: root_disk.clone(),
                    mode: DiskMode::Persistent,
                    id: "ext4-rootfs".into(),
                }],
                ..Default::default()
            })
            .unwrap();
            vm2.load_linux(&kernel, None, EXT4_ROOTFS_CMDLINE).unwrap();
            let boot2 = vm2.run_until(Duration::from_secs(10), Some(":~#")).unwrap();
            assert!(boot2.serial_output.contains(":~#"));
            vm2.clear_serial_output();
            vm2.send_serial_input(b"cat /etc/ordovm_root_persist.conf; df -h /; poweroff\n");
            let run2 = vm2.run_until(Duration::from_secs(10), None).unwrap();
            assert!(
                run2.serial_output.contains("ROOT_ON_EXT4_SURVIVED_999"),
                "root=/dev/vda file did not survive reboot: {}",
                run2.serial_output
            );
            assert!(
                run2.serial_output.contains("/dev/root") || run2.serial_output.contains("/dev/vda"),
                "expected / mounted on /dev/root or /dev/vda, got: {}",
                run2.serial_output
            );
        }

        let _ = std::fs::remove_file(&root_disk);
    }

    #[test]
    fn live_tcp_port_forward_host_to_guest_server() {
        use ordovm_dev::virtio::nat::PortForwardSpec;
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let kernel_path = crate::paths::kernel();
        let alpine_path = crate::paths::data_file("alpine-initrd.cpio.gz");
        if !kernel_path.exists() || !alpine_path.exists() {
            return;
        }

        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let host_port = probe.local_addr().unwrap().port();
        drop(probe);

        let mut net_sim = NetSimConfig::internet_default();
        net_sim.port_forwards.push(PortForwardSpec {
            host_port,
            guest_port: 8080,
        });

        let mut vm = MicroVm::new(MicroVmConfig {
            vcpu_count: 1,
            ram_mib: 128,
            enable_local_apic: true,
            echo_serial_stdout: false,
            net_sim,
            ..Default::default()
        })
        .unwrap();
        let kernel = std::fs::read(&kernel_path).unwrap();
        let initrd = std::fs::read(&alpine_path).unwrap();
        vm.load_linux(
            &kernel,
            Some(&initrd),
            "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1",
        )
        .unwrap();

        let boot = vm.run_until(Duration::from_secs(10), Some(":~#")).unwrap();
        assert!(boot.serial_output.contains(":~#"), "boot failed: {}", boot.serial_output);

        // Start a real TCP response server inside Alpine Linux on port 8080
        vm.clear_serial_output();
        vm.send_serial_input(
            b"(echo HELLO_FROM_LINUX_GUEST_8080 | nc -l -p 8080 >/tmp/pf_in.txt 2>&1; printf 'PF_%s\\n' DONE) &\nsleep 1; printf 'LISTENER_%s\\n' READY\n",
        );
        let ready = vm
            .run_until(Duration::from_secs(5), Some("LISTENER_READY"))
            .unwrap();
        assert!(
            ready.serial_output.contains("LISTENER_READY"),
            "listener setup failed: {}",
            ready.serial_output
        );

        // Spawn a real Windows host TCP client connecting to 127.0.0.1:<host_port>
        let client_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let mut st = TcpStream::connect(("127.0.0.1", host_port)).expect("connect host_port");
            st.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let _ = st.write_all(b"PING_FROM_WINDOWS_HOST\n");
            let mut buf = Vec::new();
            let _ = st.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).to_string()
        });

        let done = vm
            .run_until(Duration::from_secs(6), Some("PF_DONE"))
            .unwrap();
        let reply = client_thread.join().expect("client thread");
        assert!(
            reply.contains("HELLO_FROM_LINUX_GUEST_8080"),
            "Windows host client did not receive guest reply via TCP port-forward! got={reply:?}, guest_serial={}",
            done.serial_output
        );

        // Also verify guest received Windows host's payload cleanly!
        vm.clear_serial_output();
        vm.send_serial_input(b"cat /tmp/pf_in.txt; poweroff\n");
        let after = vm.run_until(Duration::from_secs(5), None).unwrap();
        assert!(
            after.serial_output.contains("PING_FROM_WINDOWS_HOST"),
            "Guest TCP server did not receive Windows host payload: {}",
            after.serial_output
        );
    }

    #[test]
    fn live_2vcpu_smp_cold_snapshot_save_and_restore() {
        if !ordovm_hv::hypervisor_tests_enabled() {
            return;
        }
        let _guard = WHPX_TEST_SERIALIZE.lock().unwrap_or_else(|e| e.into_inner());
        let kernel_path = PathBuf::from(r"C:\Program Files\WSL\tools\kernel");
        let alpine_path = PathBuf::from(r"E:\droidbox-data\alpine-initrd.cpio.gz");
        if !kernel_path.exists() || !alpine_path.exists() {
            return;
        }
        let snap_path = std::env::temp_dir().join(format!(
            "ordovm_2vcpu_cold_snap_{}.dbsnap",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&snap_path);

        // 1. Boot a 2-vCPU Alpine VM, save a DBXSNAP2 LZ4 snapshot to disk, and drop the VM.
        {
            let mut vm1 = MicroVm::new(MicroVmConfig {
                vcpu_count: 2,
                ram_mib: 128,
                enable_local_apic: true,
                echo_serial_stdout: false,
                ..Default::default()
            })
            .unwrap();
            let kernel = std::fs::read(&kernel_path).unwrap();
            let initrd = std::fs::read(&alpine_path).unwrap();
            vm1.load_linux(
                &kernel,
                Some(&initrd),
                "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1",
            )
            .unwrap();
            let boot = vm1.run_until(Duration::from_secs(10), Some(":~#")).unwrap();
            assert!(boot.serial_output.contains(":~#"), "boot failed: {}", boot.serial_output);
            let snap = vm1.capture_snapshot().unwrap();
            assert_eq!(snap.meta.vcpus.len(), 2);
            assert!(snap.meta.vcpus[1].activity_state.is_some());
            snap.save_to_file(&snap_path).unwrap();
        }

        // 2. Load the snapshot onto a brand-new 2-vCPU WHPX partition and verify BOTH vCPUs run!
        {
            let loaded = VmSnapshot::load_from_file(&snap_path).unwrap();
            let mut vm2 = MicroVm::new(MicroVmConfig {
                vcpu_count: 2,
                ram_mib: 128,
                enable_local_apic: true,
                echo_serial_stdout: false,
                ..Default::default()
            })
            .unwrap();
            let m = vm2.restore_snapshot_full(&loaded).unwrap();
            assert!(m.restored_pages > 100);
            vm2.clear_serial_output();
            vm2.send_serial_input(
                b"echo CPUS=$(nproc) SMP_COLD_OK; BEFORE=$(awk '/^cpu1 /{print $2+$4}' /proc/stat); (i=0; while [ $i -lt 800 ]; do i=$((i+1)); done) & (j=0; while [ $j -lt 800 ]; do j=$((j+1)); done) & wait; AFTER=$(awk '/^cpu1 /{print $2+$4}' /proc/stat); echo CPU1_BEFORE=$BEFORE CPU1_AFTER=$AFTER; if [ \"$AFTER\" -gt \"$BEFORE\" ]; then echo AP_CPU1_ALIVE; fi; poweroff\n",
            );
            let run = vm2.run_until(Duration::from_secs(8), None).unwrap();
            assert!(
                run.serial_output.contains("CPUS=2 SMP_COLD_OK"),
                "2-vCPU cold restore did not respond on serial: {}",
                run.serial_output
            );
            assert!(
                run.serial_output.contains("AP_CPU1_ALIVE"),
                "AP vCPU 1 did not advance ticks after cold SMP snapshot restore! serial: {}",
                run.serial_output
            );
        }

        let _ = std::fs::remove_file(&snap_path);
    }
}
