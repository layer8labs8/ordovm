//! Persistent Android devices: a profile (`device.json`) and a private system disk per
//! device under `<data>/android/devices/<name>/`.
//!
//! A device runs in one of two modes:
//! - normal: the disk is opened `Persistent`, so installed apps and settings survive a
//!   restart and no reset snapshot is kept;
//! - AI testing: the disk is opened `CopyOnWrite` and a reset snapshot is taken after boot,
//!   so every reset (and every shutdown) returns to the state the device was started in.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ordovm_dev::virtio::blk::DiskMode;
use ordovm_dev::virtio::layers::LayeredDisk;
use ordovm_proto::{GuestRequest, GuestResponse};
use ordovm_snap::VmSnapshot;
use ordovm_vmm::points::{DiskPoints, Point, PointList};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::boot::{
    AndroidBootOptions, AndroidReady, DEFAULT_RAM_MIB, PcFolder, boot_android_ready, default_vcpus,
    new_android_vm_empty,
};

#[derive(Debug, Error)]
pub enum DeviceError {
    #[error("{0}")]
    Invalid(String),
    #[error("device `{0}` does not exist")]
    NotFound(String),
    #[error("device `{0}` already exists")]
    Exists(String),
    #[error("device `{0}` is running")]
    Running(String),
    #[error("device `{0}` is suspended; let it go on, or discard its saved state first")]
    Suspended(String),
    #[error("{0}")]
    Point(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("boot failed: {0}")]
    Boot(String),
    #[error("device.json: {0}")]
    Json(#[from] serde_json::Error),
}

/// Screen sizes offered for new devices: `(width, height, dpi)`.
pub const SCREEN_PRESETS: &[(u32, u32, u32)] = &[(720, 1280, 320), (1080, 1920, 480), (1280, 800, 213)];

/// First host ports handed out to new devices.
pub const FIRST_ADB_PORT: u16 = 5555;
pub const FIRST_API_PORT: u16 = 8080;

/// User-editable settings of one Android device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSpec {
    pub name: String,
    pub ram_mib: usize,
    pub vcpus: u32,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    /// Host port forwarded to adbd (`0`: no adb from the host).
    pub adb_port: u16,
    /// Host port for the AI agent HTTP API when it is switched on.
    pub api_port: u16,
    /// AI testing mode: copy-on-write disk plus a reset snapshot.
    pub ai_testing: bool,
    /// Draw on the graphics card of this computer instead of the virtual CPUs.
    #[serde(default)]
    pub host_graphics: bool,
    /// A folder of this computer that is `PC` in Android's storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pc_folder: Option<PcFolder>,
    pub created_unix_secs: u64,
    #[serde(default)]
    pub last_started_unix_secs: Option<u64>,
}

impl DeviceSpec {
    /// Defaults for a new device called `name`.
    pub fn new(name: &str) -> Self {
        let (width, height, dpi) = SCREEN_PRESETS[0];
        Self {
            name: name.into(),
            ram_mib: DEFAULT_RAM_MIB,
            vcpus: default_vcpus(),
            width,
            height,
            dpi,
            adb_port: FIRST_ADB_PORT,
            api_port: FIRST_API_PORT,
            ai_testing: false,
            host_graphics: false,
            pc_folder: None,
            created_unix_secs: now_unix(),
            last_started_unix_secs: None,
        }
    }

    /// Boot options for this device. `kernel`, `entrypoint` and `guestd` come from the
    /// OrdoVM installation.
    pub fn boot_options(
        &self,
        store: &DeviceStore,
        kernel: PathBuf,
        entrypoint: Vec<String>,
        guestd: Option<PathBuf>,
    ) -> AndroidBootOptions {
        let mut opts = AndroidBootOptions::new(kernel, store.disk_path(&self.name), entrypoint);
        opts.ram_mib = self.ram_mib;
        opts.vcpus = self.vcpus;
        opts.width = self.width;
        opts.height = self.height;
        opts.extra_args.push(format!("androidboot.redroid_dpi={}", self.dpi));
        opts.share_dir = Some(store.share_dir(&self.name));
        opts.guestd = guestd;
        opts.adb_port = (self.adb_port != 0).then_some(self.adb_port);
        opts.compact_snapshot = self.ai_testing;
        opts.disk_mode = if self.ai_testing { DiskMode::CopyOnWrite } else { DiskMode::Persistent };
        opts.instance = Some(format!("android-{}", self.name));
        opts.host_graphics = self.host_graphics;
        opts.pc_folder = self.pc_folder.clone();
        opts
    }

    /// Settings that make sense on their own (ports, sizes, resources).
    pub fn validate(&self) -> Result<(), DeviceError> {
        validate_name(&self.name)?;
        if self.width < 320 || self.height < 320 || self.width > 4096 || self.height > 4096 {
            return Err(DeviceError::Invalid(format!(
                "screen {}x{} is outside 320..=4096 pixels",
                self.width, self.height
            )));
        }
        if !(120..=640).contains(&self.dpi) {
            return Err(DeviceError::Invalid(format!("dpi {} is outside 120..=640", self.dpi)));
        }
        if self.api_port == 0 {
            return Err(DeviceError::Invalid("the AI API port must not be 0".into()));
        }
        if self.adb_port != 0 && self.adb_port == self.api_port {
            return Err(DeviceError::Invalid("adb and AI API ports must differ".into()));
        }
        let mut probe = AndroidBootOptions::new(PathBuf::new(), PathBuf::new(), Vec::new());
        probe.ram_mib = self.ram_mib;
        probe.vcpus = self.vcpus;
        probe.validate().map_err(|e| DeviceError::Invalid(e.to_string()))
    }
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Device names become directory names and MAC seeds: keep them simple.
pub fn validate_name(name: &str) -> Result<(), DeviceError> {
    if name.is_empty() || name.len() > 40 {
        return Err(DeviceError::Invalid("device name must be 1..=40 characters".into()));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(DeviceError::Invalid(
            "device name may only contain ASCII letters, digits, '-' and '_'".into(),
        ));
    }
    Ok(())
}

/// Registry of devices under one directory, created from one base system disk.
#[derive(Debug, Clone)]
pub struct DeviceStore {
    root: PathBuf,
    base_disk: PathBuf,
}

/// Held while a device runs; a second start of the same device fails while it exists.
pub struct DeviceLock {
    _file: File,
}

impl DeviceStore {
    pub fn new(root: impl Into<PathBuf>, base_disk: impl Into<PathBuf>) -> Self {
        Self { root: root.into(), base_disk: base_disk.into() }
    }

    /// `<data>/android/devices`, created from `<data>/android/redroid12.img`.
    pub fn default_location() -> Self {
        let android = ordovm_vmm::paths::data_dir().join("android");
        Self::new(android.join("devices"), android.join("redroid12.img"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn base_disk(&self) -> &Path {
        &self.base_disk
    }

    pub fn device_dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub fn disk_path(&self, name: &str) -> PathBuf {
        self.device_dir(name).join("disk.img")
    }

    pub fn share_dir(&self, name: &str) -> PathBuf {
        self.device_dir(name).join("share")
    }

    fn spec_path(&self, name: &str) -> PathBuf {
        self.device_dir(name).join("device.json")
    }

    pub fn quickboot_snapshot_path(&self, name: &str) -> PathBuf {
        self.device_dir(name).join("quickboot.dbsnap")
    }

    pub fn quickboot_key_path(&self, name: &str) -> PathBuf {
        self.device_dir(name).join("quickboot.json")
    }

    /// The file of a device that was suspended.
    pub fn suspend_path(&self, name: &str) -> PathBuf {
        self.device_dir(name).join(ordovm_vmm::SUSPENDED_FILE)
    }

    pub fn is_suspended(&self, name: &str) -> bool {
        self.suspend_path(name).is_file()
    }

    /// Forget the state of a suspended device, as if its power had been cut.
    pub fn discard_suspended(&self, name: &str) -> Result<(), DeviceError> {
        validate_name(name)?;
        let _lock = self.lock(name)?;
        Ok(fs::remove_file(self.suspend_path(name))?)
    }

    fn points(&self, name: &str) -> Result<(DeviceSpec, DiskPoints), DeviceError> {
        Ok((self.get(name)?, DiskPoints::new(&self.disk_path(name))))
    }

    /// The restore points of a device, and the settings that a new one keeps.
    pub fn points_to_add(&self, name: &str) -> Result<(DiskPoints, serde_json::Value), DeviceError> {
        let (spec, points) = self.points(name)?;
        if spec.ai_testing {
            return Err(DeviceError::Point("a device in testing mode forgets its changes anyway".into()));
        }
        Ok((points, serde_json::to_value(&spec)?))
    }

    pub fn list_points(&self, name: &str) -> Result<PointList, DeviceError> {
        self.points(name)?.1.list().map_err(DeviceError::Point)
    }

    /// Make a restore point of a device that is off or suspended. A running one does it itself,
    /// see [`ordovm_vmm::MicroVm::add_point`].
    pub fn add_point(&self, name: &str, called: &str) -> Result<Point, DeviceError> {
        let (points, settings) = self.points_to_add(name)?;
        let _lock = self.lock(name)?;
        points.add_stopped(called, settings, &self.suspend_path(name)).map_err(DeviceError::Point)
    }

    /// Make the device what it was at a restore point; it is suspended if it was running then.
    pub fn go_back(&self, name: &str, point: u32) -> Result<Point, DeviceError> {
        let (now, points) = self.points(name)?;
        let _lock = self.lock(name)?;
        let (point, settings) = points.go_back(point, &self.suspend_path(name)).map_err(DeviceError::Point)?;
        self.clear_quickboot(name);
        // Another device may have got the ports of that time.
        self.write_spec(&DeviceSpec {
            name: now.name,
            adb_port: now.adb_port,
            api_port: now.api_port,
            last_started_unix_secs: now.last_started_unix_secs,
            ..serde_json::from_value(settings)?
        })?;
        Ok(point)
    }

    /// Its disk space is only free after [`Self::tidy_points`].
    pub fn remove_point(&self, name: &str, point: u32) -> Result<(), DeviceError> {
        self.points(name)?.1.remove(point).map_err(DeviceError::Point)
    }

    /// Free the disk space of removed restore points; does nothing while the device runs.
    pub fn tidy_points(&self, name: &str) -> Result<(), DeviceError> {
        let (_, points) = self.points(name)?;
        if !points.is_untidy() {
            return Ok(());
        }
        let Ok(_lock) = self.lock(name) else { return Ok(()) };
        points.tidy().map_err(DeviceError::Point)
    }

    /// `true` when a cached Quick-Boot snapshot exists on disk for `name`.
    pub fn has_quickboot(&self, name: &str) -> bool {
        self.quickboot_snapshot_path(name).is_file() && self.quickboot_key_path(name).is_file()
    }

    /// Delete any cached Quick-Boot snapshot so the next start performs a fresh cold boot.
    pub fn clear_quickboot(&self, name: &str) {
        let _ = fs::remove_file(self.quickboot_snapshot_path(name));
        let _ = fs::remove_file(self.quickboot_key_path(name));
    }

    /// All devices, sorted by name. Directories without a readable `device.json` are skipped.
    pub fn list(&self) -> Result<Vec<DeviceSpec>, DeviceError> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if validate_name(&name).is_ok() {
                if let Ok(spec) = self.get(&name) {
                    out.push(spec);
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    pub fn get(&self, name: &str) -> Result<DeviceSpec, DeviceError> {
        validate_name(name)?;
        let text = match fs::read_to_string(self.spec_path(name)) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(DeviceError::NotFound(name.into()));
            }
            Err(e) => return Err(e.into()),
        };
        Ok(serde_json::from_str(&text)?)
    }

    /// Change the settings of a device that is off. They are read when nobody else can write them.
    pub fn change(&self, name: &str, change: impl FnOnce(&mut DeviceSpec)) -> Result<(), DeviceError> {
        // Without this device there is nothing to lock.
        self.get(name)?;
        let _lock = self.lock(name)?;
        let mut spec = self.get(name)?;
        change(&mut spec);
        self.save(&spec)
    }

    /// Save changed settings of an existing device.
    pub fn save(&self, spec: &DeviceSpec) -> Result<(), DeviceError> {
        spec.validate()?;
        if !self.spec_path(&spec.name).exists() {
            return Err(DeviceError::NotFound(spec.name.clone()));
        }
        if self.is_suspended(&spec.name) {
            return Err(DeviceError::Suspended(spec.name.clone()));
        }
        self.check_ports(spec)?;
        if let Ok(prev) = self.get(&spec.name) {
            if prev.ram_mib != spec.ram_mib
                || prev.vcpus != spec.vcpus
                || prev.width != spec.width
                || prev.height != spec.height
                || prev.dpi != spec.dpi
                || prev.adb_port != spec.adb_port
            {
                self.clear_quickboot(&spec.name);
            }
        }
        self.write_spec(spec)
    }

    fn write_spec(&self, spec: &DeviceSpec) -> Result<(), DeviceError> {
        let path = self.spec_path(&spec.name);
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(spec)?;
        {
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Ports must not collide with another device's ports.
    fn check_ports(&self, spec: &DeviceSpec) -> Result<(), DeviceError> {
        for other in self.list()?.iter().filter(|o| o.name != spec.name) {
            let theirs = [other.adb_port, other.api_port];
            for (what, port) in [("adb", spec.adb_port), ("AI API", spec.api_port)] {
                if port != 0 && theirs.contains(&port) {
                    return Err(DeviceError::Invalid(format!(
                        "{what} port {port} is already used by device `{}`",
                        other.name
                    )));
                }
            }
        }
        Ok(())
    }

    /// Ports for a new device that no existing device uses.
    pub fn free_ports(&self) -> Result<(u16, u16), DeviceError> {
        let used: Vec<u16> = self.list()?.iter().flat_map(|d| [d.adb_port, d.api_port]).collect();
        let next = |mut p: u16| {
            while used.contains(&p) {
                p += 1;
            }
            p
        };
        let adb = next(FIRST_ADB_PORT);
        let mut api = next(FIRST_API_PORT);
        if api == adb {
            api = next(api + 1);
        }
        Ok((adb, api))
    }

    /// Create a device: its directory, a private sparse copy of the base disk and
    /// `device.json`. `progress(done, total)` reports the disk copy in bytes.
    pub fn create(
        &self,
        spec: &DeviceSpec,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), DeviceError> {
        spec.validate()?;
        if self.device_dir(&spec.name).exists() {
            return Err(DeviceError::Exists(spec.name.clone()));
        }
        self.check_ports(spec)?;
        if !self.base_disk.is_file() {
            return Err(DeviceError::Invalid(format!(
                "base Android disk {} is missing (run `ordovm android prepare`)",
                self.base_disk.display()
            )));
        }
        let dir = self.device_dir(&spec.name);
        fs::create_dir_all(self.share_dir(&spec.name))?;
        let result = (|| {
            let partial = dir.join("disk.img.partial");
            LayeredDisk::open_image(&self.base_disk, false)?.copy_to(&partial, progress)?;
            fs::rename(&partial, self.disk_path(&spec.name))?;
            self.write_spec(spec)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&dir);
        }
        result
    }

    /// Make a device `to` that is what `from` is now, without its restore points. It gets ports
    /// and a network card of its own; Android and its apps take it for the same phone.
    pub fn clone_device(&self, from: &str, to: &str, progress: &mut dyn FnMut(u64, u64)) -> Result<DeviceSpec, DeviceError> {
        let mut spec = self.get(from)?;
        validate_name(to)?;
        let dir = self.device_dir(to);
        if dir.exists() {
            return Err(DeviceError::Exists(to.into()));
        }
        let _lock = self.lock(from)?;
        if self.is_suspended(from) {
            return Err(DeviceError::Suspended(from.into()));
        }
        let (adb, api) = self.free_ports()?;
        spec.name = to.into();
        // Without adb it stays so.
        spec.adb_port = if spec.adb_port == 0 { 0 } else { adb };
        spec.api_port = if spec.api_port == 0 { 0 } else { api };
        spec.created_unix_secs = now_unix();
        spec.last_started_unix_secs = None;
        fs::create_dir_all(self.share_dir(to))?;
        let copied = DiskPoints::new(&self.disk_path(from))
            .open(DiskMode::ReadOnly)
            .and_then(|disk| disk.copy_to(&self.disk_path(to), progress))
            .map_err(DeviceError::from)
            .and_then(|()| self.write_spec(&spec));
        if let Err(e) = copied {
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
        Ok(spec)
    }

    /// Let Android find `folder` in its storage from the next start on; `None`: nothing.
    pub fn share_folder(&self, name: &str, folder: Option<PcFolder>) -> Result<(), DeviceError> {
        self.change(name, |spec| spec.pc_folder = folder)
    }

    /// The size of the device's disk in bytes.
    pub fn disk_size(&self, name: &str) -> Option<u64> {
        fs::metadata(self.disk_path(name)).ok().map(|m| m.len())
    }

    /// Give a device that is off a larger disk, which Android can use at once.
    pub fn grow_disk(&self, name: &str, gib: u64) -> Result<(), DeviceError> {
        self.get(name)?;
        let _lock = self.lock(name)?;
        if self.is_suspended(name) {
            return Err(DeviceError::Suspended(name.into()));
        }
        self.clear_quickboot(name);
        let kernel = ordovm_vmm::paths::android_kernel();
        ordovm_vmm::service_system::grow(&kernel, &self.disk_path(name), gib << 30, true).map_err(DeviceError::Invalid)
    }

    /// Delete a device and its disk. Fails while it runs.
    pub fn delete(&self, name: &str) -> Result<(), DeviceError> {
        validate_name(name)?;
        let dir = self.device_dir(name);
        if !dir.exists() {
            return Err(DeviceError::NotFound(name.into()));
        }
        let lock = self.lock(name)?;
        drop(lock);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    /// Record a start time.
    pub fn touch_started(&self, name: &str) -> Result<(), DeviceError> {
        let mut spec = self.get(name)?;
        spec.last_started_unix_secs = Some(now_unix());
        self.write_spec(&spec)
    }

    /// Take the device's run lock (an OS file lock, released when the process exits).
    pub fn lock(&self, name: &str) -> Result<DeviceLock, DeviceError> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.device_dir(name).join("run.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(DeviceLock { _file: file }),
            Err(fs::TryLockError::WouldBlock) => Err(DeviceError::Running(name.into())),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// `true` while some process holds the device's run lock.
    pub fn is_running(&self, name: &str) -> bool {
        matches!(self.lock(name), Err(DeviceError::Running(_)))
    }
}

/// Fingerprint verifying that a cached Quick-Boot `.dbsnap` matches the current device spec,
/// kernel, system disk, and guest agent binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct QuickBootKey {
    format_version: u32,
    ram_mib: usize,
    vcpus: u32,
    width: u32,
    height: u32,
    dpi: u32,
    adb_port: u16,
    kernel_sig: (u64, u64),
    disk_sig: (u64, u64),
    guestd_sig: Option<(u64, u64)>,
    #[serde(default)]
    host_graphics: bool,
    #[serde(default)]
    pc_folder: Option<PcFolder>,
}

fn file_sig(path: &Path) -> Option<(u64, u64)> {
    let m = fs::metadata(path).ok()?;
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((m.len(), mtime))
}

impl QuickBootKey {
    fn compute(
        spec: &DeviceSpec,
        kernel: &Path,
        disk: &Path,
        guestd: Option<&Path>,
    ) -> Option<Self> {
        Some(Self {
            format_version: 4,
            ram_mib: spec.ram_mib,
            vcpus: spec.vcpus,
            width: spec.width,
            height: spec.height,
            dpi: spec.dpi,
            adb_port: spec.adb_port,
            kernel_sig: file_sig(kernel)?,
            disk_sig: file_sig(disk)?,
            guestd_sig: guestd.and_then(file_sig),
            host_graphics: spec.host_graphics,
            pc_folder: spec.pc_folder.clone(),
        })
    }
}

/// A booted device: the VM (Android has finished booting) and the run lock, which must be
/// kept for as long as the VM runs.
pub struct RunningDevice {
    pub vm: ordovm_vmm::MicroVm,
    pub ready: AndroidReady,
    pub spec: DeviceSpec,
    pub lock: DeviceLock,
    /// Pre-captured (or Quick-Boot-loaded) base reset snapshot for `ai_testing` mode.
    pub base_snapshot: Option<VmSnapshot>,
    /// `true` when hydrated directly from a cached `quickboot.dbsnap` on disk.
    pub restored_from_quickboot: bool,
}

/// Continue a suspended device. Its file is gone once it runs, as the disk changes from then on.
fn go_on(opts: &AndroidBootOptions, suspended: &Path) -> Result<(ordovm_vmm::MicroVm, AndroidReady), String> {
    let started = Instant::now();
    let mut vm = new_android_vm_empty(opts).map_err(|e| e.to_string())?;
    vm.go_on_from(suspended).map_err(|e| format!("cannot go on from the saved state: {e}"))?;
    fs::remove_file(suspended).map_err(|e| format!("{}: {e}", suspended.display()))?;
    vm.start();
    if let Err(e) = vm.set_guest_clock() {
        tracing::warn!("{e}");
    }
    let elapsed = started.elapsed().as_millis() as u64;
    Ok((vm, AndroidReady { agent_ms: elapsed, boot_completed_ms: elapsed }))
}

fn try_quickboot(
    opts: &AndroidBootOptions,
    snap_path: &Path,
    key_path: &Path,
    expected: &QuickBootKey,
) -> Result<(ordovm_vmm::MicroVm, VmSnapshot, AndroidReady), String> {
    let raw_key = fs::read_to_string(key_path).map_err(|e| format!("read quickboot key: {e}"))?;
    let stored: QuickBootKey =
        serde_json::from_str(&raw_key).map_err(|e| format!("parse quickboot key: {e}"))?;
    if &stored != expected {
        return Err("quickboot snapshot is stale (settings, kernel, disk or guestd changed)".into());
    }
    let started = Instant::now();
    let snap = VmSnapshot::load_from_file(snap_path).map_err(|e| format!("load quickboot: {e}"))?;
    let mut vm = new_android_vm_empty(opts).map_err(|e| format!("create VM: {e}"))?;
    vm.restore_snapshot_full(&snap)
        .map_err(|e| format!("restore quickboot snapshot: {e}"))?;
    vm.start();
    // Verify the guest agent answers cleanly after cold restore.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Ok(GuestResponse::Pong { .. }) =
            vm.rpc_call(GuestRequest::Ping { seq: 0 }, Duration::from_secs(2))
        {
            let elapsed = started.elapsed().as_millis() as u64;
            return Ok((
                vm,
                snap,
                AndroidReady {
                    agent_ms: elapsed,
                    boot_completed_ms: elapsed,
                },
            ));
        }
        if Instant::now() >= deadline {
            return Err("guestd did not respond after quickboot restore".into());
        }
    }
}

/// Lock and boot device `name` until Android is ready (see [`boot_android_ready`]).
/// In `ai_testing` mode (`CopyOnWrite` disk), hydrates a cached LZ4 Quick-Boot snapshot from disk
/// (~1–3 s) when valid, or saves one automatically after the first cold boot.
pub fn boot_device(
    store: &DeviceStore,
    name: &str,
    kernel: PathBuf,
    image_dir: &Path,
    guestd: Option<PathBuf>,
) -> Result<RunningDevice, DeviceError> {
    store.get(name)?;
    let lock = store.lock(name)?;
    let spec = store.get(name)?;
    let entrypoint = ordovm_image::oci::PulledImage::open_config(image_dir)
        .and_then(|image| image.entrypoint())
        .map_err(|e| DeviceError::Invalid(format!("Android image {}: {e}", image_dir.display())))?;
    let mut opts = spec.boot_options(store, kernel.clone(), entrypoint, guestd.clone());
    opts.timeout = Duration::from_secs(180);

    let qb_key = if spec.ai_testing {
        QuickBootKey::compute(&spec, &kernel, &store.disk_path(name), guestd.as_deref())
    } else {
        None
    };
    // The device runs by then, and what it had saved is gone: this is no reason to end it.
    let note_start = || {
        if let Err(e) = store.touch_started(name) {
            tracing::warn!("cannot note when `{name}` was started: {e}");
        }
    };
    let suspended = store.suspend_path(name);
    if suspended.is_file() {
        let (vm, ready) = go_on(&opts, &suspended).map_err(DeviceError::Boot)?;
        note_start();
        return Ok(RunningDevice { vm, ready, spec, lock, base_snapshot: None, restored_from_quickboot: false });
    }

    let snap_path = store.quickboot_snapshot_path(name);
    let key_path = store.quickboot_key_path(name);

    if let Some(ref key) = qb_key {
        if snap_path.is_file() && key_path.is_file() {
            match try_quickboot(&opts, &snap_path, &key_path, key) {
                Ok((vm, snap, ready)) => {
                    note_start();
                    return Ok(RunningDevice {
                        vm,
                        ready,
                        spec,
                        lock,
                        base_snapshot: Some(snap),
                        restored_from_quickboot: true,
                    });
                }
                Err(reason) => {
                    tracing::info!("quickboot skipped for `{name}` ({reason}); cold booting");
                    store.clear_quickboot(name);
                }
            }
        }
    }

    let (vm, ready) = boot_android_ready(&opts).map_err(|e| DeviceError::Boot(e.to_string()))?;
    let base_snapshot = if spec.ai_testing {
        let mut snap = vm
            .capture_snapshot()
            .map_err(|e| DeviceError::Boot(format!("capture reset snapshot: {e}")))?;
        if let Some(ref key) = qb_key {
            if let Ok(bytes) = snap.save_to_file(&snap_path) {
                if let Ok(key_json) = serde_json::to_vec_pretty(key) {
                    let _ = fs::write(&key_path, key_json);
                }
                tracing::info!(
                    "saved Quick-Boot snapshot for `{name}` ({:.1} MiB)",
                    bytes as f64 / (1024.0 * 1024.0)
                );
                // Resets read the pages from the file; no need to keep them in memory too.
                match VmSnapshot::load_from_file(&snap_path) {
                    Ok(on_disk) => snap = on_disk,
                    Err(e) => tracing::warn!("reset snapshot of `{name}` stays in memory: {e}"),
                }
            }
        }
        Some(snap)
    } else {
        None
    };
    note_start();
    Ok(RunningDevice {
        vm,
        ready,
        spec,
        lock,
        base_snapshot,
        restored_from_quickboot: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};

    fn temp_store(tag: &str) -> (DeviceStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ordovm-devices-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base = dir.join("base.img");
        let mut f = File::create(&base).unwrap();
        f.set_len(5 << 20).unwrap();
        f.seek(SeekFrom::Start(3 << 20)).unwrap();
        f.write_all(b"android system block").unwrap();
        (DeviceStore::new(dir.join("devices"), base), dir)
    }

    #[test]
    fn create_list_get_save_delete_round_trip() {
        let (store, dir) = temp_store("crud");
        let mut spec = DeviceSpec::new("pixel-1");
        spec.ram_mib = 2048;
        spec.vcpus = 1;
        let mut last = (0, 0);
        store.create(&spec, &mut |done, total| last = (done, total)).unwrap();
        assert_eq!(last, (5 << 20, 5 << 20));
        assert_eq!(store.list().unwrap(), vec![spec.clone()]);

        // The private disk has the same content as the base.
        assert_eq!(fs::read(store.disk_path("pixel-1")).unwrap(), fs::read(store.base_disk()).unwrap());

        spec.ai_testing = true;
        store.save(&spec).unwrap();
        assert!(store.get("pixel-1").unwrap().ai_testing);

        assert!(matches!(store.create(&spec, &mut |_, _| {}), Err(DeviceError::Exists(_))));
        store.delete("pixel-1").unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(matches!(store.get("pixel-1"), Err(DeviceError::NotFound(_))));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ports_names_and_resources_are_validated() {
        let (store, dir) = temp_store("validate");
        let mut a = DeviceSpec::new("a");
        a.vcpus = 1;
        store.create(&a, &mut |_, _| {}).unwrap();

        let mut b = DeviceSpec::new("b");
        b.vcpus = 1;
        assert!(store.create(&b, &mut |_, _| {}).is_err(), "same adb port as `a`");
        let (adb, api) = store.free_ports().unwrap();
        assert_eq!((adb, api), (FIRST_ADB_PORT + 1, FIRST_API_PORT + 1));
        b.adb_port = adb;
        b.api_port = api;
        store.create(&b, &mut |_, _| {}).unwrap();

        for bad in ["", "has space", "x/y", &"n".repeat(41)] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        let mut c = DeviceSpec::new("c");
        c.ram_mib = 512;
        assert!(c.validate().is_err());
        c.ram_mib = 640;
        c.vcpus = 1;
        c.api_port = c.adb_port;
        assert!(c.validate().is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_suspended_device_stays_as_it_is() {
        let (store, dir) = temp_store("suspended");
        let mut spec = DeviceSpec::new("later");
        spec.vcpus = 1;
        store.create(&spec, &mut |_, _| {}).unwrap();
        assert!(store.discard_suspended("later").is_err());
        fs::write(store.suspend_path("later"), "state").unwrap();
        assert!(matches!(store.save(&spec), Err(DeviceError::Suspended(_))));
        store.discard_suspended("later").unwrap();
        store.save(&spec).unwrap();
        fs::write(store.suspend_path("later"), "state").unwrap();
        store.delete("later").unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_clone_is_a_device_of_its_own() {
        let (store, dir) = temp_store("clone");
        let mut spec = DeviceSpec::new("a");
        spec.ram_mib = 1024;
        store.create(&spec, &mut |_, _| {}).unwrap();
        fs::write(store.quickboot_snapshot_path("a"), "for a").unwrap();
        store.add_point("a", "before").unwrap();
        let mut copied = 0;
        let clone = store.clone_device("a", "b", &mut |done, _| copied = done).unwrap();
        assert_eq!(clone, store.get("b").unwrap());
        assert_eq!((clone.ram_mib, Some(copied)), (1024, store.disk_size("b")));
        assert!(clone.adb_port != spec.adb_port && clone.api_port != spec.api_port);
        assert_eq!(fs::read(store.disk_path("b")).unwrap(), fs::read(store.base_disk()).unwrap());
        assert!(store.list_points("b").unwrap().points.is_empty() && !store.has_quickboot("b"));

        assert!(matches!(store.clone_device("a", "b", &mut |_, _| {}), Err(DeviceError::Exists(_))));
        assert!(store.clone_device("a", "../b", &mut |_, _| {}).is_err());
        let running = store.lock("a").unwrap();
        assert!(matches!(store.clone_device("a", "c", &mut |_, _| {}), Err(DeviceError::Running(_))));
        assert!(matches!(store.grow_disk("a", 99), Err(DeviceError::Running(_))));
        drop(running);
        assert!(store.grow_disk("a", 99).unwrap_err().to_string().contains("restore points"));
        fs::write(store.suspend_path("b"), "state").unwrap();
        assert!(matches!(store.clone_device("b", "c", &mut |_, _| {}), Err(DeviceError::Suspended(_))));
        assert!(matches!(store.grow_disk("b", 99), Err(DeviceError::Suspended(_))));
        assert!(!store.device_dir("c").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn run_lock_is_exclusive() {
        let (store, dir) = temp_store("lock");
        let mut spec = DeviceSpec::new("locked");
        spec.vcpus = 1;
        store.create(&spec, &mut |_, _| {}).unwrap();
        let held = store.lock("locked").unwrap();
        assert!(store.is_running("locked"));
        assert!(matches!(store.delete("locked"), Err(DeviceError::Running(_))));
        assert!(matches!(store.change("locked", |spec| spec.vcpus = 2), Err(DeviceError::Running(_))));
        store.touch_started("locked").unwrap();
        drop(held);
        store.change("locked", |spec| spec.vcpus = 2).unwrap();
        let now = store.get("locked").unwrap();
        assert!(now.vcpus == 2 && now.last_started_unix_secs.is_some());
        assert!(!store.is_running("locked"));
        store.delete("locked").unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn boot_options_follow_the_mode() {
        let store = DeviceStore::new("devices", "base.img");
        let mut spec = DeviceSpec::new("tab");
        let opts = spec.boot_options(&store, "k".into(), vec!["/init".into()], None);
        assert_eq!(opts.disk_mode, DiskMode::Persistent);
        assert!(!opts.compact_snapshot);
        assert_eq!(opts.disk, store.disk_path("tab"));
        assert!(opts.extra_args.contains(&"androidboot.redroid_dpi=320".to_string()));
        spec.ai_testing = true;
        let opts = spec.boot_options(&store, "k".into(), vec![], None);
        assert_eq!(opts.disk_mode, DiskMode::CopyOnWrite);
        assert!(opts.compact_snapshot);
    }

    #[test]
    fn saving_device_settings_invalidates_quickboot_cache() {
        let (store, dir) = temp_store("qb-invalidate");
        let mut spec = DeviceSpec::new("qb-phone");
        spec.vcpus = 1;
        spec.ai_testing = true;
        store.create(&spec, &mut |_, _| {}).unwrap();

        fs::write(store.quickboot_snapshot_path("qb-phone"), b"DBXSNAP2dummy").unwrap();
        fs::write(store.quickboot_key_path("qb-phone"), b"{}").unwrap();
        assert!(store.has_quickboot("qb-phone"));

        spec.ram_mib = 3072;
        store.save(&spec).unwrap();
        assert!(!store.has_quickboot("qb-phone"));
        assert!(!store.quickboot_key_path("qb-phone").exists());

        let _ = fs::remove_dir_all(dir);
    }
}
