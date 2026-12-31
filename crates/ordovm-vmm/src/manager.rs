//! VMware-style Persistent VM Lifecycle Manager (`ordovm vm create/list/info/start/exec/snapshot/clone/delete`).
//!
//! Stores each managed VM cleanly under `<store_root>/<name>/`:
//! - `vm.json` — declarative VM hardware & OS specification + lifecycle timestamps
//! - `disk.img` — persistent raw VirtIO-Blk disk image
//! - `disk.img.points/` — its restore points (see [`crate::points`])
//! - `snapshots/<snap>.dbsnap` — named compressed VM snapshots

use crate::linux_setup::NewVm;
use crate::points::{DiskPoints, Point, PointList};
use crate::{DiskSource, MicroVm, MicroVmConfig, SharedDirConfig, linux_setup, mac_for_name, service_system};
use ordovm_dev::virtio::blk::{DiskMode, create_raw_disk_file};
use ordovm_dev::virtio::layers::LayeredDisk;
use ordovm_dev::virtio::nat::{NetSimConfig, PortForwardSpec};
use ordovm_image::installed::{self, BootFiles};
use ordovm_image::iso9660::IsoImage;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The tag of the folder that Linux mounts at `/mnt/host`.
pub const SHARE_TAG: &str = "hostshare";

/// Shared host directory attached to a managed VM via VirtIO-9P (`9P2000.L`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedDirSpec {
    pub tag: String,
    pub host_path: PathBuf,
    pub read_only: bool,
}

/// The screen of a VM with a graphical desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopSpec {
    /// The size it starts with; a window gives it its own.
    pub width: u32,
    pub height: u32,
    /// Text copied inside can be pasted outside, and the other way round.
    #[serde(default = "yes")]
    pub shared_clipboard: bool,
    /// It draws on the graphics card of this computer.
    #[serde(default)]
    pub host_graphics: bool,
}

fn yes() -> bool {
    true
}

impl Default for DesktopSpec {
    fn default() -> Self {
        Self { width: 1280, height: 800, shared_clipboard: true, host_graphics: false }
    }
}

/// Declarative configuration of a managed OrdoVM VM (analogous to VMware `.vmx`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedVmSpec {
    pub name: String,
    pub vcpus: u32,
    pub ram_mib: usize,
    pub kernel: PathBuf,
    pub initrd: Option<PathBuf>,
    pub cmdline: String,
    pub disk_path: Option<PathBuf>,
    pub disk_mode: DiskMode,
    #[serde(default)]
    pub root_on_disk: bool,
    pub shared_dirs: Vec<SharedDirSpec>,
    pub net_sim: NetSimConfig,
    /// An installer has put a system on the disk, or is to do so: with a kernel of its own, and
    /// without the agent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub installed: bool,
    /// The ISO file in its drive. The machine starts from it as long as there is no system on its disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso: Option<PathBuf>,
    /// `None`: a text console only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<DesktopSpec>,
    pub created_unix_secs: u64,
    pub last_started_unix_secs: Option<u64>,
}

impl ManagedVmSpec {
    /// The virtual hardware described by `vm.json`, so everything that starts this VM starts
    /// the same one.
    pub fn vm_config(&self, disk_mode: DiskMode) -> MicroVmConfig {
        let DesktopSpec { width, height, host_graphics, .. } = self.desktop.unwrap_or_default();
        MicroVmConfig {
            display_width: width,
            display_height: height,
            mouse_and_keyboard: self.desktop.is_some(),
            sound: self.desktop.is_some(),
            host_graphics,
            // The file may be gone when the system is long installed.
            cdrom: self.iso.clone().filter(|iso| iso.is_file()),
            give_back_ram: true,
            vcpu_count: self.vcpus,
            ram_mib: self.ram_mib,
            enable_local_apic: true,
            net_sim: self.net_sim.clone(),
            mac: mac_for_name(&self.name),
            disks: self
                .disk_path
                .iter()
                .map(|path| DiskSource::FileMode {
                    path: path.clone(),
                    mode: disk_mode,
                    id: format!("dbx-{}", self.name),
                })
                .collect(),
            shared_dirs: self
                .shared_dirs
                .iter()
                .map(|s| SharedDirConfig {
                    tag: s.tag.clone(),
                    host_path: s.host_path.clone(),
                    read_only: s.read_only,
                    for_everyone: true,
                })
                .collect(),
            ..Default::default()
        }
    }

    /// The folder that Linux finds at `/mnt/host`, and whether it can only read there.
    pub fn shared_folder(&self) -> Option<(&Path, bool)> {
        self.shared_dirs.iter().find(|dir| dir.tag == SHARE_TAG).map(|dir| (dir.host_path.as_path(), dir.read_only))
    }

    pub fn share_folder(&mut self, folder: Option<(PathBuf, bool)>) {
        self.shared_dirs.retain(|dir| dir.tag != SHARE_TAG);
        let dir = folder.map(|(host_path, read_only)| SharedDirSpec { tag: SHARE_TAG.into(), host_path, read_only });
        self.shared_dirs.extend(dir);
    }

    /// Load the kernel, and the initrd unless the VM boots from its root disk. Says whether that
    /// is an installer, or whatever else is on the ISO file.
    pub fn load_kernel(&self, vm: &mut MicroVm) -> Result<bool, String> {
        if self.installed {
            let (files, installer) = self.files_of_its_own()?;
            if installer {
                vm.sync_disks_at_the_end();
            }
            let cmdline = match self.desktop {
                Some(_) => installed::on_screen(&files.cmdline),
                None => installed::on_text_console(&files.cmdline),
            };
            return vm.load_linux(&files.kernel, files.initrd.as_deref(), &cmdline).map(|_| installer).map_err(|e| e.to_string());
        }
        let read = |path: &Path| fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()));
        let kernel = read(&self.kernel)?;
        let initrd = match &self.initrd {
            Some(path) if !self.root_on_disk => Some(read(path)?),
            _ => None,
        };
        vm.load_linux(&kernel, initrd.as_deref(), &self.cmdline).map_err(|e| e.to_string())?;
        Ok(false)
    }
}

impl ManagedVmSpec {
    /// What a system that was installed starts with; the installer as long as there is none, and
    /// whether it is that.
    fn files_of_its_own(&self) -> Result<(BootFiles, bool), String> {
        if let Some(path) = &self.disk_path {
            let disk = DiskPoints::new(path).open(DiskMode::ReadOnly);
            let mut disk = DiskReader { disk: disk.map_err(|e| format!("{}: {e}", path.display()))?, at: 0 };
            if let Some(files) = installed::boot_files(&mut disk).map_err(|e| e.to_string())? {
                return Ok((files, false));
            }
        }
        let iso = self.iso.as_ref().ok_or("there is no system on its disk, and no ISO file to install one from")?;
        installer(iso, self.desktop.is_some()).map(|files| (files, true))
    }
}

/// The most memory that a VM can have, in MiB.
pub const MAX_RAM_MIB: usize = (ordovm_mem::layout::MAX_RAM >> 20) as usize;

/// Memory and disk in MiB that an installer is comfortable with. One with a `screen` often is a
/// whole desktop.
pub const fn installer_needs(screen: bool) -> (usize, u64) {
    if screen { (3072, 25 * 1024) } else { (1024, 8 * 1024) }
}

/// Whether an ISO file has a graphical installer.
pub fn wants_a_screen(iso: &Path) -> bool {
    IsoImage::open(iso).is_ok_and(|image| installed::wants_a_screen(&image))
}

/// The installer on an ISO file, or why there is none that works here.
pub fn installer(iso: &Path, screen: bool) -> Result<BootFiles, String> {
    let failed = |e: String| format!("{}: {e}", iso.display());
    let mut image = IsoImage::open(iso).map_err(|e| failed(e.to_string()))?;
    if image.detect_boot_assets().is_windows_iso {
        return Err(failed("this is Windows; OrdoVM runs Linux".into()));
    }
    let files = installed::installer(&mut image, screen).map_err(|e| failed(e.to_string()))?;
    files.ok_or_else(|| failed("there is no Linux on it that OrdoVM can start".into()))
}

/// Reads a disk like a file.
struct DiskReader {
    disk: LayeredDisk,
    at: u64,
}

impl Read for DiskReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let length = (out.len() as u64).min(self.disk.len().saturating_sub(self.at)) as usize;
        self.disk.read(self.at, &mut out[..length])?;
        self.at += length as u64;
        Ok(length)
    }
}

impl Seek for DiskReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
            SeekFrom::End(by) => self.disk.len().checked_add_signed(by),
        };
        self.at = at.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

/// Held while a VM runs, so that no two programs write to its disk.
#[derive(Debug)]
pub struct VmLock {
    _file: File,
    _disk: Option<DiskLock>,
}

/// Held by whoever writes to a disk image. Several VMs can have the same one, and the file system
/// on it does not survive two systems at once.
#[derive(Debug)]
pub struct DiskLock {
    _file: File,
}

impl DiskLock {
    /// `None` if nothing can be written next to the image, so that nobody can be kept away.
    pub fn new(disk: &Path) -> Result<Option<Self>, String> {
        let real = fs::canonicalize(disk).map_err(|e| format!("{}: {e}", disk.display()))?;
        let mut path = real.into_os_string();
        path.push(".lock");
        let path = PathBuf::from(path);
        let mut tries = 20;
        loop {
            match Self::open(&path) {
                Ok(Some(file)) => return Ok(Some(Self { _file: file })),
                Ok(None) if tries == 0 => return Err(format!("the disk {} is in use by another machine", disk.display())),
                Err(e) if tries == 0 || e.kind() != std::io::ErrorKind::PermissionDenied => {
                    tracing::warn!("{}: {e}", path.display());
                    return Ok(None);
                }
                // Whoever had it last, or a virus scanner, may need a moment to let go of it.
                _ => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
            tries -= 1;
        }
    }

    /// `None` while somebody else has it.
    #[cfg(windows)]
    fn open(path: &Path) -> std::io::Result<Option<File>> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        // Nobody else can open it, and nothing is left of it afterwards.
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).write(true).share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
        match options.open(path) {
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
            file => file.map(Some),
        }
    }

    #[cfg(not(windows))]
    fn open(path: &Path) -> std::io::Result<Option<File>> {
        let file = OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

/// Summary row displayed by `ordovm vm list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedVmSummary {
    pub name: String,
    pub vcpus: u32,
    pub ram_mib: usize,
    pub disk_mib: u64,
    pub disk_mode: DiskMode,
    #[serde(default)]
    pub root_on_disk: bool,
    pub shared_dirs: usize,
    #[serde(default)]
    pub port_forwards: Vec<PortForwardSpec>,
    pub snapshots: Vec<String>,
    pub created_unix_secs: u64,
    pub last_started_unix_secs: Option<u64>,
}

/// Persistent VM registry manager.
#[derive(Debug, Clone)]
pub struct VmManager {
    root: PathBuf,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn validate_vm_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err("VM name must be 1..=64 characters".into());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("VM name may only contain ASCII letters, digits, '-', '_'".into());
    }
    Ok(())
}

impl VmManager {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        fs::create_dir_all(&root).map_err(|e| format!("create vm store failed: {e}"))?;
        Ok(Self { root })
    }

    /// `<data>/vms`.
    pub fn default_location() -> Result<Self, String> {
        Self::new(crate::paths::vm_store())
    }

    /// Reserve a VM for this process, to start it anew or to change its disk. What a suspended VM
    /// has in memory would no longer fit to its disk then, so that is refused.
    pub fn lock(&self, name: &str) -> Result<VmLock, String> {
        let lock = self.lock_suspended(name)?;
        match self.is_suspended(name) {
            true => Err(format!("VM '{name}' is suspended; let it go on, or discard its saved state first")),
            false => Ok(lock),
        }
    }

    /// The file of a VM that was suspended.
    pub fn suspend_path(&self, name: &str) -> PathBuf {
        self.vm_dir(name).join(crate::SUSPENDED_FILE)
    }

    pub fn is_suspended(&self, name: &str) -> bool {
        self.suspend_path(name).is_file()
    }

    /// Forget the state of a suspended VM, as if its power had been cut.
    pub fn discard_suspended(&self, name: &str) -> Result<(), String> {
        let _lock = self.lock_suspended(name)?;
        fs::remove_file(self.suspend_path(name)).map_err(|e| format!("saved state of VM '{name}': {e}"))
    }

    fn points(&self, name: &str) -> Result<(ManagedVmSpec, DiskPoints), String> {
        let spec = self.get(name)?;
        let disk = spec.disk_path.as_ref().filter(|disk| disk.starts_with(self.vm_dir(name)));
        let points = DiskPoints::new(disk.ok_or("a VM without a disk of its own has no restore points")?);
        Ok((spec, points))
    }

    /// The restore points of a VM, and the settings that a new one keeps.
    pub fn points_to_add(&self, name: &str) -> Result<(DiskPoints, serde_json::Value), String> {
        let (spec, points) = self.points(name)?;
        if spec.disk_mode != DiskMode::Persistent {
            return Err("a VM whose disk forgets its changes has no restore points".into());
        }
        Ok((points, serde_json::to_value(&spec).map_err(|e| e.to_string())?))
    }

    pub fn list_points(&self, name: &str) -> Result<PointList, String> {
        match self.points(name) {
            Ok((_, points)) => points.list(),
            Err(_) => self.get(name).map(|_| PointList::default()),
        }
    }

    /// Make a restore point of a VM that is off or suspended. A running one does it itself, see
    /// [`MicroVm::add_point`].
    pub fn add_point(&self, name: &str, called: &str) -> Result<Point, String> {
        let (points, settings) = self.points_to_add(name)?;
        let _lock = self.lock_suspended(name)?;
        points.add_stopped(called, settings, &self.suspend_path(name))
    }

    /// Make the VM what it was at a restore point; it is suspended if it was running then.
    pub fn go_back(&self, name: &str, point: u32) -> Result<Point, String> {
        let (now, points) = self.points(name)?;
        let _lock = self.lock_suspended(name)?;
        let (point, settings) = points.go_back(point, &self.suspend_path(name))?;
        let then: ManagedVmSpec = serde_json::from_value(settings).map_err(|e| format!("settings of VM '{name}': {e}"))?;
        self.save_spec(&ManagedVmSpec {
            name: now.name,
            disk_path: now.disk_path,
            last_started_unix_secs: now.last_started_unix_secs,
            // Another machine may have got the ports of that time.
            net_sim: NetSimConfig { port_forwards: now.net_sim.port_forwards, ..then.net_sim.clone() },
            ..then
        })?;
        Ok(point)
    }

    /// Its disk space is only free after [`Self::tidy_points`].
    pub fn remove_point(&self, name: &str, point: u32) -> Result<(), String> {
        self.points(name)?.1.remove(point)
    }

    /// Free the disk space of removed restore points; does nothing while the VM runs.
    pub fn tidy_points(&self, name: &str) -> Result<(), String> {
        match self.points(name) {
            Ok((_, points)) if points.is_untidy() => {
                let Ok(_lock) = self.lock_suspended(name) else { return Ok(()) };
                points.tidy()
            }
            _ => Ok(()),
        }
    }

    /// Like [`Self::lock`], for a VM that may be suspended.
    pub fn lock_suspended(&self, name: &str) -> Result<VmLock, String> {
        let mut lock = self.lock_folder(name)?;
        let spec = self.get(name).ok().filter(|spec| spec.disk_mode == DiskMode::Persistent);
        if let Some(disk) = spec.and_then(|spec| spec.disk_path).filter(|disk| disk.exists()) {
            lock._disk = DiskLock::new(&disk)?;
        }
        Ok(lock)
    }

    /// Without the disk, which may belong to others too.
    fn lock_folder(&self, name: &str) -> Result<VmLock, String> {
        validate_vm_name(name)?;
        let path = self.vm_dir(name).join("run.lock");
        let file = OpenOptions::new().create(true).truncate(false).write(true).open(&path);
        let file = file.map_err(|e| format!("{}: {e}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(VmLock { _file: file, _disk: None }),
            Err(fs::TryLockError::WouldBlock) => Err(format!("VM '{name}' is already running, or still being set up")),
            Err(fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn vm_dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub fn snapshots_dir(&self, name: &str) -> PathBuf {
        self.vm_dir(name).join("snapshots")
    }

    pub fn snapshot_path(&self, name: &str, snap_name: &str) -> Result<PathBuf, String> {
        validate_vm_name(name)?;
        validate_vm_name(snap_name)?;
        Ok(self.snapshots_dir(name).join(format!("{snap_name}.dbsnap")))
    }

    /// Create a new managed VM with an optional persistent raw disk image.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &self,
        name: &str,
        vcpus: u32,
        ram_mib: usize,
        kernel: PathBuf,
        initrd: Option<PathBuf>,
        cmdline: String,
        disk_mib: u64,
        disk_mode: DiskMode,
        shared_dirs: Vec<SharedDirSpec>,
        net_sim: NetSimConfig,
    ) -> Result<ManagedVmSpec, String> {
        validate_vm_name(name)?;
        let dir = self.vm_dir(name);
        if dir.exists() {
            return Err(format!("VM '{name}' already exists"));
        }
        fs::create_dir_all(dir.join("snapshots"))
            .map_err(|e| format!("failed to create VM dir: {e}"))?;

        let disk_path = if disk_mib > 0 {
            let dp = dir.join("disk.img");
            create_raw_disk_file(&dp, disk_mib)
                .map_err(|e| format!("failed to create disk image: {e}"))?;
            Some(dp)
        } else {
            None
        };

        let spec = ManagedVmSpec {
            name: name.to_string(),
            vcpus: vcpus.clamp(1, 16),
            ram_mib: ram_mib.clamp(64, MAX_RAM_MIB),
            kernel,
            initrd,
            cmdline,
            disk_path,
            disk_mode,
            root_on_disk: false,
            shared_dirs,
            net_sim,
            installed: false,
            iso: None,
            desktop: None,
            created_unix_secs: now_unix(),
            last_started_unix_secs: None,
        };
        self.save_spec(&spec)?;
        Ok(spec)
    }

    /// Create a VM with an empty disk, and an installer on the ISO file `iso` in its drive.
    pub fn create_from_iso(&self, vm: NewVm, iso: &Path, desktop: Option<DesktopSpec>) -> Result<ManagedVmSpec, String> {
        installer(iso, desktop.is_some())?;
        let iso = std::path::absolute(iso).map_err(|e| format!("{}: {e}", iso.display()))?;
        let NewVm { name, vcpus, ram_mib, kernel, disk_mib, shared_dirs, net } = vm;
        let mut spec = self.create(
            &name, vcpus, ram_mib, kernel, None, String::new(), disk_mib.max(1024), DiskMode::Persistent, shared_dirs, net,
        )?;
        (spec.installed, spec.iso) = (true, Some(iso));
        // Copied text is carried by the agent, which such a system does not have.
        spec.desktop = desktop.map(|d| DesktopSpec { shared_clipboard: false, ..d });
        self.save_spec(&spec)?;
        Ok(spec)
    }

    /// Create a managed VM whose root filesystem (`/`) lives permanently on `disk.img` (`ext4`, `root=/dev/vda`)
    /// and boots directly with `initrd = None` (~60–70% less host/guest RAM).
    #[allow(clippy::too_many_arguments)]
    pub fn create_rootfs_disk_vm(
        &self,
        name: &str,
        vcpus: u32,
        ram_mib: usize,
        kernel: PathBuf,
        base_initrd: &Path,
        disk_mib: u64,
        disk_mode: DiskMode,
        shared_dirs: Vec<SharedDirSpec>,
        net_sim: NetSimConfig,
    ) -> Result<ManagedVmSpec, String> {
        validate_vm_name(name)?;
        let dir = self.vm_dir(name);
        if dir.exists() {
            return Err(format!("VM '{name}' already exists"));
        }
        fs::create_dir_all(dir.join("snapshots"))
            .map_err(|e| format!("failed to create VM dir: {e}"))?;

        let dp = dir.join("disk.img");
        let size = disk_mib.max(256);
        if let Err(e) = crate::provision_ext4_rootfs_disk(&kernel, base_initrd, &dp, size) {
            let _ = fs::remove_dir_all(&dir);
            return Err(format!("provision ext4 rootfs disk failed: {e}"));
        }

        let spec = ManagedVmSpec {
            name: name.to_string(),
            vcpus: vcpus.clamp(1, 16),
            ram_mib: ram_mib.clamp(64, MAX_RAM_MIB),
            kernel,
            initrd: None,
            cmdline: crate::EXT4_ROOTFS_CMDLINE.to_string(),
            disk_path: Some(dp),
            disk_mode,
            root_on_disk: true,
            shared_dirs,
            net_sim,
            installed: false,
            iso: None,
            desktop: None,
            created_unix_secs: now_unix(),
            last_started_unix_secs: None,
        };
        self.save_spec(&spec)?;
        Ok(spec)
    }

    /// Register a managed VM backed by an existing raw/ext4 `.img` or `.iso` image.
    #[allow(clippy::too_many_arguments)]
    pub fn create_from_existing_disk(
        &self,
        name: &str,
        vcpus: u32,
        ram_mib: usize,
        kernel: PathBuf,
        initrd: Option<PathBuf>,
        cmdline: String,
        disk_path: PathBuf,
        disk_mode: DiskMode,
        root_on_disk: bool,
        shared_dirs: Vec<SharedDirSpec>,
        net_sim: NetSimConfig,
    ) -> Result<ManagedVmSpec, String> {
        validate_vm_name(name)?;
        let dir = self.vm_dir(name);
        if dir.exists() {
            return Err(format!("VM '{name}' already exists"));
        }
        if !disk_path.exists() {
            return Err(format!("disk/image not found: {}", disk_path.display()));
        }
        // It is started from other folders too.
        let disk_path = std::path::absolute(&disk_path).map_err(|e| format!("{}: {e}", disk_path.display()))?;
        // The disk of another virtual machine has partitions, and a kernel and a boot loader of its
        // own, just like one that an installer has filled here.
        let disk = DiskPoints::new(&disk_path).open(DiskMode::ReadOnly).map_err(|e| format!("{}: {e}", disk_path.display()))?;
        let installed = initrd.is_none() && installed::boot_files(&mut DiskReader { disk, at: 0 }).is_ok_and(|files| files.is_some());
        fs::create_dir_all(dir.join("snapshots"))
            .map_err(|e| format!("failed to create VM dir: {e}"))?;

        let spec = ManagedVmSpec {
            name: name.to_string(),
            vcpus: vcpus.clamp(1, 16),
            ram_mib: ram_mib.clamp(64, MAX_RAM_MIB),
            kernel,
            initrd,
            cmdline,
            disk_path: Some(disk_path),
            disk_mode,
            root_on_disk: root_on_disk && !installed,
            shared_dirs,
            net_sim,
            installed,
            iso: None,
            desktop: None,
            created_unix_secs: now_unix(),
            last_started_unix_secs: None,
        };
        self.save_spec(&spec)?;
        Ok(spec)
    }

    /// The settings of all VMs, by name.
    pub fn specs(&self) -> Result<Vec<ManagedVmSpec>, String> {
        let dirs = fs::read_dir(&self.root).map_err(|e| format!("read {}: {e}", self.root.display()))?;
        let names = dirs.flatten().filter_map(|dir| dir.file_name().into_string().ok());
        let mut specs: Vec<_> = names.filter_map(|name| self.get(&name).ok()).collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(specs)
    }

    pub fn save_spec(&self, spec: &ManagedVmSpec) -> Result<(), String> {
        let cfg_path = self.vm_dir(&spec.name).join("vm.json");
        let json = serde_json::to_vec_pretty(spec).map_err(|e| format!("serialize vm.json failed: {e}"))?;
        // Without its settings a VM cannot be started: the old ones stay until the new ones are
        // on the disk, whatever happens meanwhile.
        let new = cfg_path.with_extension("json.tmp");
        let write = || {
            let mut file = File::create(&new)?;
            file.write_all(&json)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&new, &cfg_path)
        };
        write().map_err(|e: io::Error| format!("write vm.json failed: {e}"))
    }

    pub fn get(&self, name: &str) -> Result<ManagedVmSpec, String> {
        validate_vm_name(name)?;
        let cfg_path = self.vm_dir(name).join("vm.json");
        let raw = fs::read_to_string(&cfg_path)
            .map_err(|_| format!("VM '{name}' not found at {}", cfg_path.display()))?;
        let mut spec: ManagedVmSpec = serde_json::from_str(&raw).map_err(|e| format!("corrupt vm.json for '{name}': {e}"))?;
        // The folder may have been moved or copied since: it is this machine, with the disk in it.
        spec.name = name.into();
        let own = self.vm_dir(name).join("disk.img");
        if let Some(disk) = spec.disk_path.as_mut().filter(|disk| **disk != own && own.is_file()) {
            *disk = own;
        }
        Ok(spec)
    }

    /// Change the settings of a VM that is off. They are read when nobody else can write them.
    pub fn change(&self, name: &str, change: impl FnOnce(&mut ManagedVmSpec)) -> Result<(), String> {
        // Without this VM there is nothing to lock.
        self.get(name)?;
        let _lock = self.lock(name)?;
        let mut spec = self.get(name)?;
        change(&mut spec);
        self.save_spec(&spec)
    }

    pub fn touch_started(&self, name: &str) -> Result<(), String> {
        let mut spec = self.get(name)?;
        spec.last_started_unix_secs = Some(now_unix());
        self.save_spec(&spec)
    }

    pub fn list_snapshots(&self, name: &str) -> Result<Vec<String>, String> {
        validate_vm_name(name)?;
        let sdir = self.snapshots_dir(name);
        if !sdir.exists() {
            return Ok(Vec::new());
        }
        let mut snaps = Vec::new();
        for entry in fs::read_dir(&sdir).map_err(|e| e.to_string())?.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("dbsnap") {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    snaps.push(stem.to_string());
                }
            }
        }
        snaps.sort();
        Ok(snaps)
    }

    pub fn list(&self) -> Result<Vec<ManagedVmSummary>, String> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.root).map_err(|e| e.to_string())?.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Ok(spec) = self.get(name) {
                let disk_mib = spec
                    .disk_path
                    .as_ref()
                    .and_then(|dp| fs::metadata(dp).ok())
                    .map(|m| m.len() / (1024 * 1024))
                    .unwrap_or(0);
                let snapshots = self.list_snapshots(name).unwrap_or_default();
                out.push(ManagedVmSummary {
                    name: spec.name,
                    vcpus: spec.vcpus,
                    ram_mib: spec.ram_mib,
                    disk_mib,
                    disk_mode: spec.disk_mode,
                    root_on_disk: spec.root_on_disk,
                    shared_dirs: spec.shared_dirs.len(),
                    port_forwards: spec.net_sim.port_forwards,
                    snapshots,
                    created_unix_secs: spec.created_unix_secs,
                    last_started_unix_secs: spec.last_started_unix_secs,
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Full clone of an existing VM as it is now (copies config, persistent disk, and snapshots, but
    /// no restore points).
    /// Make a VM `dst` that is what `src` is now, without its restore points. A Linux on the disk
    /// becomes another computer: with a host name, an identity and SSH keys of its own.
    pub fn clone_vm(&self, src: &str, dst: &str, progress: &mut dyn FnMut(u64, u64)) -> Result<ManagedVmSpec, String> {
        validate_vm_name(src)?;
        validate_vm_name(dst)?;
        let spec = self.get(src)?;
        let _lock = self.lock(src)?;
        let dir = self.vm_dir(dst);
        if dir.exists() {
            return Err(format!("VM '{dst}' already exists"));
        }
        let copied = self.copy_vm(spec, dst, progress);
        if copied.is_err() {
            let _ = fs::remove_dir_all(&dir);
        }
        copied
    }

    fn copy_vm(&self, mut spec: ManagedVmSpec, dst: &str, progress: &mut dyn FnMut(u64, u64)) -> Result<ManagedVmSpec, String> {
        fs::create_dir_all(self.snapshots_dir(dst)).map_err(|e| format!("create clone dir failed: {e}"))?;
        // Snapshots only fit to a disk that nothing changes.
        let snapshots = fs::read_dir(self.snapshots_dir(&spec.name)).ok().filter(|_| !spec.root_on_disk);
        for file in snapshots.into_iter().flatten().flatten() {
            let _ = fs::copy(file.path(), self.snapshots_dir(dst).join(file.file_name()));
        }
        spec.name = dst.to_string();
        spec.created_unix_secs = now_unix();
        spec.last_started_unix_secs = None;
        // Two machines cannot wait for connections at the same ports of this computer.
        spec.net_sim.port_forwards.clear();
        if let Some(disk) = spec.disk_path.as_mut().filter(|disk| disk.exists()) {
            let copy = self.vm_dir(dst).join("disk.img");
            let original = DiskPoints::new(disk).open(DiskMode::ReadOnly);
            let copied = original.and_then(|original| original.copy_to(&copy, progress));
            copied.map_err(|e| format!("copying the disk failed: {e}"))?;
            if spec.root_on_disk {
                service_system::rename_system(&spec.kernel, &copy, &linux_setup::host_name(dst))?;
            }
            *disk = copy;
        }
        self.save_spec(&spec)?;
        Ok(spec)
    }

    /// Let Linux find `folder` at `/mnt/host` from its next start on; `None`: nothing.
    pub fn share_folder(&self, name: &str, folder: Option<(PathBuf, bool)>) -> Result<(), String> {
        self.change(name, |spec| spec.share_folder(folder))
    }

    /// The ports of this computer that lead to ports inside, from the next start on.
    pub fn set_ports(&self, name: &str, ports: Vec<PortForwardSpec>) -> Result<(), String> {
        self.change(name, |spec| spec.net_sim.port_forwards = ports)
    }

    /// The size of the VM's own disk in bytes.
    pub fn disk_size(&self, spec: &ManagedVmSpec) -> Option<u64> {
        let own = spec.disk_path.as_ref().filter(|disk| disk.starts_with(self.vm_dir(&spec.name)))?;
        fs::metadata(own).ok().map(|m| m.len())
    }

    /// Give a VM that is off a larger disk, which its system can use at once.
    pub fn grow_disk(&self, name: &str, gib: u64) -> Result<(), String> {
        let spec = self.get(name)?;
        let _lock = self.lock(name)?;
        let own = spec.disk_path.as_ref().filter(|_| self.disk_size(&spec).is_some());
        let disk = own.ok_or_else(|| format!("VM '{name}' has no disk of its own"))?;
        service_system::grow(&spec.kernel, disk, gib << 30, spec.root_on_disk)
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        validate_vm_name(name)?;
        let dir = self.vm_dir(name);
        if !dir.exists() {
            return Err(format!("VM '{name}' does not exist"));
        }
        drop(self.lock_folder(name)?);
        fs::remove_dir_all(&dir).map_err(|e| format!("delete VM '{name}' failed: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_suspended_vm_is_only_continued_discarded_or_deleted() {
        let dir = std::env::temp_dir().join(format!("ordovm-suspended-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = VmManager::new(&dir).unwrap();
        let (kernel, mode) = (PathBuf::from("kernel"), DiskMode::Persistent);
        store.create("box", 1, 128, kernel, None, String::new(), 1, mode, Vec::new(), Default::default()).unwrap();
        assert!(store.discard_suspended("box").is_err());
        fs::write(store.suspend_path("box"), "state").unwrap();
        assert!(store.lock("box").unwrap_err().contains("suspended"));
        assert!(store.clone_vm("box", "copy", &mut |_, _| {}).unwrap_err().contains("suspended"));
        let held = store.lock_suspended("box").unwrap();
        assert!(store.discard_suspended("box").unwrap_err().contains("running"));
        drop(held);
        store.discard_suspended("box").unwrap();
        drop(store.lock("box").unwrap());
        fs::write(store.suspend_path("box"), "state").unwrap();
        store.delete("box").unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_vms_do_not_write_to_one_disk() {
        let dir = std::env::temp_dir().join(format!("ordovm-one-disk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = VmManager::new(dir.join("vms")).unwrap();
        let image = dir.join("system.img");
        fs::write(&image, vec![0; 1 << 20]).unwrap();
        let import = |name, mode| {
            let (kernel, disk) = (PathBuf::from("kernel"), image.clone());
            store.create_from_existing_disk(name, 1, 128, kernel, None, String::new(), disk, mode, true, Vec::new(), Default::default()).unwrap();
        };
        import("a", DiskMode::Persistent);
        import("b", DiskMode::Persistent);
        import("reader", DiskMode::CopyOnWrite);
        let running = store.lock("a").unwrap();
        assert!(store.lock("b").unwrap_err().contains("in use by another machine"));
        assert!(DiskLock::new(&image).is_err());
        drop(store.lock("reader").unwrap());
        store.delete("b").unwrap();
        import("b", DiskMode::Persistent);
        drop(running);
        drop(store.lock("b").unwrap());
        // Nothing is left next to the image.
        #[cfg(windows)]
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_copied_folder_is_a_machine_of_its_own() {
        let dir = std::env::temp_dir().join(format!("ordovm-copied-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = VmManager::new(dir.join("vms")).unwrap();
        store.create("one", 1, 128, "kernel".into(), None, String::new(), 1, DiskMode::Persistent, Vec::new(), Default::default()).unwrap();
        fs::create_dir(dir.join("vms/two")).unwrap();
        for file in ["vm.json", "disk.img"] {
            fs::copy(dir.join("vms/one").join(file), dir.join("vms/two").join(file)).unwrap();
        }
        let two = store.get("two").unwrap();
        assert_eq!((two.name.as_str(), two.disk_path.unwrap()), ("two", store.vm_dir("two").join("disk.img")));
        assert_eq!(store.get("one").unwrap().disk_path.unwrap(), store.vm_dir("one").join("disk.img"));
        let _both = (store.lock("one").unwrap(), store.lock("two").unwrap());
        drop(_both);
        fs::remove_dir_all(&dir).unwrap();
    }
}
