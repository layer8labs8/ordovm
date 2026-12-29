//! Build the Android guest kernel inside an OrdoVM Debian builder VM.
//!
//! Everything is driven from Rust: the kernel tarball is fetched and SHA-256 verified on the
//! host, then each build step runs in the guest as a typed `GuestRequest::Exec` over the
//! VirtIO-Console RPC channel (no shell scripts). Files move through a VirtIO-9P share.
//!
//! Work directory layout (`<data>/android/kernel-build` by default):
//! - `builder/debian-initrd.cpio.gz` Debian rootfs packed with the current `ordovm-guestd`
//! - `builder/data.img`              persistent sparse ext4 data disk (`/build`: sources,
//!                                     objects, apt package cache); the root runs from RAM
//! - `share/`                        9P share: tarball, config fragment, build outputs
//! - `out/`                          finished kernels

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ordovm_boot::kconfig::{AndroidReadiness, KernelConfig, extract_kernel_config};
use ordovm_dev::virtio::blk::DiskMode;
use ordovm_image::http::download_bytes;
use ordovm_image::import_custom_tar_os;
use ordovm_proto::{GuestRequest, GuestResponse};
use ordovm_dev::virtio::blk::create_raw_disk_file;
use ordovm_vmm::{DiskSource, MicroVm, MicroVmConfig, SharedDirConfig};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::kernel_config::{fragment_mismatches, render_fragment};

const RELEASES_URL: &str = "https://www.kernel.org/releases.json";
pub(crate) const SHARE_TAG: &str = "hostshare";
const GUEST_SHARE: &str = "/mnt/host";
const APT_CACHE: &str = "/build/apt-cache/";
/// Written into the source tree once extraction finished and was flushed to disk.
const SOURCE_MARKER: &str = ".ordovm-source-complete";
const APT_CACHE_PARTIAL: &str = "/build/apt-cache/partial";
/// Builder boots Debian from an initramfs; the data disk is mounted at `/build` by the build.
const BUILDER_CMDLINE: &str = "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1";
/// Debian packages needed to build a defconfig-based x86_64 kernel.
const BUILD_PACKAGES: &[&str] = &[
    "build-essential",
    "bc",
    "bison",
    "flex",
    "libelf-dev",
    "libssl-dev",
    "xz-utils",
    "perl",
    "cpio",
    "kmod",
    "e2fsprogs",
];

#[derive(Debug, Error)]
pub enum KernelBuildError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("VMM error: {0}")]
    Vmm(#[from] ordovm_vmm::VmmError),
    #[error("image error: {0}")]
    Image(#[from] ordovm_image::ImageError),
    #[error("boot error: {0}")]
    Boot(#[from] ordovm_boot::BootError),
    #[error("kernel.org metadata: {0}")]
    Releases(String),
    #[error("checksum mismatch for {file}: expected {expected}, got {actual}")]
    Checksum { file: String, expected: String, actual: String },
    #[error("guest step `{step}` failed (exit {exit_code}): {detail}")]
    GuestStep { step: String, exit_code: i32, detail: String },
    #[error("kernel config did not take these fragment options: {0}")]
    ConfigDropped(String),
    #[error("{0}")]
    Other(String),
}

/// Inputs of a kernel build.
#[derive(Debug, Clone)]
pub struct KernelBuildOptions {
    pub work_dir: PathBuf,
    /// Kernel used to run the builder VM itself.
    pub builder_kernel: PathBuf,
    /// Debian rootfs tarball for the builder.
    pub debian_rootfs: PathBuf,
    /// Static musl `ordovm-guestd` injected into the builder rootfs.
    pub guestd: PathBuf,
    /// Kernel series to build, e.g. `"6.18"`.
    pub series: String,
    pub vcpus: u32,
    pub ram_mib: usize,
    pub disk_gib: u64,
    pub jobs: u32,
}

/// One kernel.org release entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelRelease {
    pub version: String,
    pub tarball_url: String,
}

impl KernelRelease {
    pub fn tarball_name(&self) -> String {
        self.tarball_url
            .rsplit('/')
            .next()
            .unwrap_or("linux.tar.xz")
            .to_string()
    }

    /// `sha256sums.asc` published next to the tarball on cdn.kernel.org.
    pub fn checksums_url(&self) -> String {
        match self.tarball_url.rsplit_once('/') {
            Some((dir, _)) => format!("{dir}/sha256sums.asc"),
            None => String::new(),
        }
    }
}

/// The release that `version` names completely, such as `6.18.70`. Only the newest ones are listed.
fn exact_release(version: &str) -> Option<KernelRelease> {
    let parts: Vec<&str> = version.split('.').collect();
    let numbers = parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    (parts.len() == 3 && numbers).then(|| KernelRelease {
        version: version.to_string(),
        tarball_url: format!("https://cdn.kernel.org/pub/linux/kernel/v{}.x/linux-{version}.tar.xz", parts[0]),
    })
}

/// Pick the newest release of `series` from kernel.org `releases.json`.
pub fn select_release(releases_json: &str, series: &str) -> Result<KernelRelease, KernelBuildError> {
    let v: serde_json::Value = serde_json::from_str(releases_json)
        .map_err(|e| KernelBuildError::Releases(format!("invalid JSON: {e}")))?;
    let releases = v["releases"]
        .as_array()
        .ok_or_else(|| KernelBuildError::Releases("missing `releases` array".into()))?;
    let prefix = format!("{series}.");
    let mut available = Vec::new();
    for r in releases {
        let (Some(version), Some(source)) = (r["version"].as_str(), r["source"].as_str()) else {
            continue;
        };
        available.push(version.to_string());
        if (version == series || version.starts_with(&prefix)) && !source.is_empty() {
            return Ok(KernelRelease {
                version: version.to_string(),
                tarball_url: source.to_string(),
            });
        }
    }
    Err(KernelBuildError::Releases(format!(
        "no {series}.x release listed; available: {}",
        available.join(", ")
    )))
}

/// Find the SHA-256 for `file_name` in a `sha256sums.asc` body.
pub fn checksum_for(sums: &str, file_name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?;
        (name == file_name && hash.len() == 64).then(|| hash.to_ascii_lowercase())
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Download with a few retries: WinHTTP occasionally times out (error 12002) on the first
/// connection even when the host is reachable.
fn download_with_retry(url: &str, log: &mut dyn FnMut(&str)) -> Result<Vec<u8>, KernelBuildError> {
    const ATTEMPTS: u32 = 4;
    let mut attempt = 1;
    loop {
        match download_bytes(url) {
            Ok(bytes) => return Ok(bytes),
            Err(e) if attempt < ATTEMPTS => {
                let wait = Duration::from_secs(2u64.pow(attempt));
                log(&format!("download of {url} failed ({e}); retrying in {} s", wait.as_secs()));
                std::thread::sleep(wait);
                attempt += 1;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Read a file that belongs to OrdoVM.
pub(crate) fn read_part(what: &str, path: &Path) -> Result<Vec<u8>, KernelBuildError> {
    fs::read(path).map_err(|e| KernelBuildError::Other(format!("no {what} at {}: {e}", path.display())))
}

/// Write `bytes` to `path` atomically (temp file + rename).
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("partial");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

/// Builds the Android guest kernel, reporting progress through `log`.
pub struct KernelBuilder<'a> {
    pub(crate) opts: KernelBuildOptions,
    log: &'a mut dyn FnMut(&str),
}

impl<'a> KernelBuilder<'a> {
    pub fn new(opts: KernelBuildOptions, log: &'a mut dyn FnMut(&str)) -> Self {
        Self { opts, log }
    }

    pub(crate) fn say(&mut self, msg: &str) {
        (self.log)(msg);
    }

    pub(crate) fn share_dir(&self) -> PathBuf {
        self.opts.work_dir.join("share")
    }

    fn builder_dir(&self) -> PathBuf {
        self.opts.work_dir.join("builder")
    }

    /// Run the whole pipeline and return the path of the finished `bzImage`.
    pub fn run(&mut self) -> Result<PathBuf, KernelBuildError> {
        let release = self.fetch_source()?;
        fs::write(self.share_dir().join("ordovm-android.config"), render_fragment())?;
        self.prepare_builder_disk()?;
        let kernel = self.build_in_guest(&release)?;
        Ok(kernel)
    }

    /// Resolve, download and verify the kernel tarball into the share directory.
    pub fn fetch_source(&mut self) -> Result<KernelRelease, KernelBuildError> {
        let share = self.share_dir();
        fs::create_dir_all(&share)?;
        let release = match exact_release(&self.opts.series) {
            Some(release) => release,
            None => {
                self.say(&format!("Resolving latest Linux {}.x from kernel.org", self.opts.series));
                let releases = download_with_retry(RELEASES_URL, &mut *self.log)?;
                select_release(&String::from_utf8_lossy(&releases), &self.opts.series)?
            }
        };
        let name = release.tarball_name();
        let tarball = share.join(&name);

        let sums = download_with_retry(&release.checksums_url(), &mut *self.log)?;
        let expected = checksum_for(&String::from_utf8_lossy(&sums), &name).ok_or_else(|| {
            KernelBuildError::Releases(format!("{name} not listed in sha256sums.asc"))
        })?;

        if tarball.exists() && sha256_hex(&fs::read(&tarball)?) == expected {
            self.say(&format!("Using cached {name} (SHA-256 verified)"));
            return Ok(release);
        }
        self.say(&format!("Downloading {}", release.tarball_url));
        let bytes = download_with_retry(&release.tarball_url, &mut *self.log)?;
        let actual = sha256_hex(&bytes);
        if actual != expected {
            return Err(KernelBuildError::Checksum { file: name, expected, actual });
        }
        write_atomic(&tarball, &bytes)?;
        self.say(&format!(
            "Saved {name} ({:.1} MiB, SHA-256 verified)",
            bytes.len() as f64 / 1048576.0
        ));
        Ok(release)
    }

    /// Create the builder's persistent ext4 root disk on first use.
    pub(crate) fn prepare_builder_disk(&mut self) -> Result<(), KernelBuildError> {
        let dir = self.builder_dir();
        fs::create_dir_all(&dir)?;
        let initrd = dir.join("debian-initrd.cpio.gz");
        // Repack whenever ordovm-guestd changed, so the builder always has its builtins.
        let guestd = fs::read(&self.opts.guestd)?;
        let guestd_sum = sha256_hex(&guestd);
        let sum_file = dir.join("debian-initrd.guestd.sha256");
        let packed_sum = fs::read_to_string(&sum_file).unwrap_or_default();
        if !initrd.exists() || packed_sum.trim() != guestd_sum {
            self.say("Packing Debian builder rootfs with the current ordovm-guestd");
            let staging = dir.join("debian-initrd.cpio.gz.partial");
            import_custom_tar_os(&self.opts.debian_rootfs, &staging, Some(&guestd))?;
            fs::rename(&staging, &initrd)?;
            fs::write(&sum_file, &guestd_sum)?;
        }
        let disk = dir.join("data.img");
        if !disk.exists() {
            // Formatted by the guest itself on first boot (the minimal Debian rootfs has no
            // mkfs, so it is installed with apt first).
            self.say(&format!("Creating {} GiB sparse builder data disk", self.opts.disk_gib));
            create_raw_disk_file(&disk, self.opts.disk_gib * 1024)?;
        }
        Ok(())
    }

    /// Boot the builder with the data disk as `/dev/vda` and the `hostshare` 9P share.
    fn boot_builder(&mut self) -> Result<MicroVm, KernelBuildError> {
        let disks = vec![DiskSource::FileMode {
            path: self.builder_dir().join("data.img"),
            mode: DiskMode::Persistent,
            id: "ordovm-kbuild".into(),
        }];
        let shared_dirs = vec![SharedDirConfig {
            tag: SHARE_TAG.into(),
            host_path: self.share_dir(),
            read_only: false,
            for_everyone: false,
        }];
        let initrd = fs::read(self.builder_dir().join("debian-initrd.cpio.gz"))?;
        self.boot_guest(&initrd, disks, shared_dirs)
    }

    /// Boot a system from memory and wait for its agent.
    pub(crate) fn boot_guest(
        &mut self,
        initrd: &[u8],
        disks: Vec<DiskSource>,
        shared_dirs: Vec<SharedDirConfig>,
    ) -> Result<MicroVm, KernelBuildError> {
        let mut vm = MicroVm::new(MicroVmConfig {
            vcpu_count: self.opts.vcpus,
            ram_mib: self.opts.ram_mib,
            enable_virtio_input: false,
            enable_virtio_gpu: false,
            disks,
            shared_dirs,
            ..Default::default()
        })?;
        let kernel = read_part("Linux kernel", &self.opts.builder_kernel)?;
        vm.load_linux(&kernel, Some(initrd), BUILDER_CMDLINE)?;
        let boot = vm.run_until(Duration::from_secs(120), Some("RPC_LISTENING"))?;
        if !boot.serial_output.contains("RPC_LISTENING") {
            return Err(KernelBuildError::Other(format!(
                "builder VM did not start ordovm-guestd (stop={}):\n{}",
                boot.stop_reason,
                tail(&boot.serial_output, 3000)
            )));
        }
        self.say(&format!("Builder VM up in {} ms", boot.elapsed_ms));
        Ok(vm)
    }

    /// Run one program in the guest; returns `(exit_code, stdout, stderr)`.
    pub(crate) fn exec(
        &mut self,
        vm: &mut MicroVm,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<(i32, String, String), KernelBuildError> {
        let req = GuestRequest::Exec {
            program: program.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            timeout_ms: timeout.as_millis() as u64,
        };
        match vm.rpc_call(req, timeout + Duration::from_secs(30))? {
            GuestResponse::ExecResult {
                exit_code,
                stdout,
                stderr,
                ..
            } => Ok((exit_code, stdout, stderr)),
            other => Err(KernelBuildError::Other(format!(
                "unexpected reply to `{program}`: {other:?}"
            ))),
        }
    }

    /// Run a required step, timing it and failing with the output tail on a non-zero exit.
    pub(crate) fn step(
        &mut self,
        vm: &mut MicroVm,
        label: &str,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<String, KernelBuildError> {
        self.say(&format!("[guest] {label}"));
        let t0 = Instant::now();
        let (exit_code, stdout, stderr) = self.exec(vm, program, args, timeout)?;
        if exit_code != 0 {
            return Err(KernelBuildError::GuestStep {
                step: label.to_string(),
                exit_code,
                detail: tail(&format!("{stdout}\n{stderr}"), 4000),
            });
        }
        self.say(&format!("[guest] {label}: done in {:.0} s", t0.elapsed().as_secs_f64()));
        Ok(stdout)
    }

    pub(crate) fn guest_path_exists(&mut self, vm: &mut MicroVm, path: &str) -> Result<bool, KernelBuildError> {
        Ok(self.exec(vm, "test", &["-e", path], Duration::from_secs(10))?.0 == 0)
    }

    /// Boot the builder with `/build` mounted and tools installed, then run each command
    /// (`program`, args...) in order, returning `(exit_code, stdout, stderr)` per command.
    /// Intended for diagnosing build failures.
    pub fn exec_in_builder(
        &mut self,
        commands: &[Vec<String>],
    ) -> Result<Vec<(i32, String, String)>, KernelBuildError> {
        self.prepare_builder_disk()?;
        let mut vm = self.boot_builder()?;
        let result = (|| {
            self.prepare_guest(&mut vm)?;
            let mut results = Vec::new();
            for cmd in commands {
                let Some((program, args)) = cmd.split_first() else {
                    continue;
                };
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                results.push(self.exec(&mut vm, program, &args, Duration::from_secs(30 * 60))?);
            }
            Ok(results)
        })();
        self.shutdown_builder(&mut vm);
        result
    }

    fn build_in_guest(&mut self, release: &KernelRelease) -> Result<PathBuf, KernelBuildError> {
        let mut vm = self.boot_builder()?;
        let result = self.build_session(&mut vm, release);
        // Always flush the data disk, also on failure: dropping the VM is a power cut, and
        // ext4 delayed allocation then leaves recently written files empty.
        self.shutdown_builder(&mut vm);
        result
    }

    fn build_session(
        &mut self,
        vm: &mut MicroVm,
        release: &KernelRelease,
    ) -> Result<PathBuf, KernelBuildError> {
        self.prepare_guest(vm)?;
        let min = |m: u64| Duration::from_secs(m * 60);
        let src = format!("/build/linux-{}", release.version);
        let out = "/build/out-android";
        // Only trust a source tree whose extraction finished and reached the disk.
        let marker = format!("{src}/{SOURCE_MARKER}");
        if !self.guest_path_exists(vm, &marker)? {
            self.step(vm, "remove incomplete source", "rm", &["-rf", &src], min(10))?;
            let tarball = format!("{GUEST_SHARE}/{}", release.tarball_name());
            self.step(vm, "extract kernel source", "tar", &["-xf", &tarball, "-C", "/build"], min(30))?;
            self.step(vm, "flush source to disk", "sync", &[], min(10))?;
            self.step(vm, "mark source complete", "touch", &[&marker], min(1))?;
        }
        self.patch_source(vm, &src)?;
        self.configure_and_build(vm, release, &src, out)
    }

    /// Best-effort clean stop: flush and unmount `/build` so no written data is lost when the
    /// VM is torn down.
    pub(crate) fn shutdown_builder(&mut self, vm: &mut MicroVm) {
        let min = |m: u64| Duration::from_secs(m * 60);
        match self.exec(vm, "sync", &[], min(10)) {
            Ok((0, _, _)) => {}
            other => self.say(&format!("warning: guest sync failed: {other:?}")),
        }
        let _ = self.exec(vm, "umount", &["/build"], min(2));
    }

    /// Mount the data disk at `/build` (formatting it on first use) and install build tools.
    pub(crate) fn prepare_guest(&mut self, vm: &mut MicroVm) -> Result<(), KernelBuildError> {
        let min = |m: u64| Duration::from_secs(m * 60);

        // The builder root lives in RAM; the persistent data disk holds sources, build output
        // and the apt package cache, so later runs do not download packages again.
        self.step(vm, "create /build", "mkdir", &["-p", "/build"], min(1))?;
        let mounted = self.exec(vm, "mount", &["-t", "ext4", "/dev/vda", "/build"], min(2))?.0 == 0;
        if !mounted {
            self.step(vm, "apt-get update", "env", &["DEBIAN_FRONTEND=noninteractive", "apt-get", "update"], min(15))?;
            self.step(vm, "install e2fsprogs", "env", &["DEBIAN_FRONTEND=noninteractive", "apt-get", "install", "-y", "--no-install-recommends", "e2fsprogs"], min(15))?;
            self.step(vm, "format data disk", "mkfs.ext4", &["-q", "-F", "-E", "nodiscard,lazy_itable_init=1,lazy_journal_init=1", "/dev/vda"], min(15))?;
            self.step(vm, "mount data disk", "mount", &["-t", "ext4", "/dev/vda", "/build"], min(2))?;
        } else {
            self.say("[guest] data disk mounted");
            self.step(vm, "apt-get update", "env", &["DEBIAN_FRONTEND=noninteractive", "apt-get", "update"], min(15))?;
        }
        self.step(vm, "prepare apt cache", "mkdir", &["-p", APT_CACHE_PARTIAL], min(1))?;
        let cache_opt = format!("Dir::Cache::Archives={APT_CACHE}");
        let mut args = vec![
            "DEBIAN_FRONTEND=noninteractive",
            "apt-get",
            "-o",
            &cache_opt,
            "install",
            "-y",
            "--no-install-recommends",
        ];
        args.extend(BUILD_PACKAGES);
        self.step(vm, "install build tools", "env", &args, min(60))?;
        Ok(())
    }

    /// Apply [`LINUX_PATCH`]. Files that already have them stay untouched, so `make` does not
    /// build them again.
    fn patch_source(&mut self, vm: &mut MicroVm, src: &str) -> Result<(), KernelBuildError> {
        for patch in &source_patches(LINUX_PATCH) {
            let file = format!("{src}/{}", patch.file);
            let shared = format!("{GUEST_SHARE}/patched-source");
            let minute = Duration::from_secs(60);
            self.step(vm, &format!("read {}", patch.file), "cp", &[&file, &shared], minute)?;
            let on_host = self.share_dir().join("patched-source");
            if let Some(patched) = apply_patch(&fs::read_to_string(&on_host)?, patch)? {
                fs::write(&on_host, patched)?;
                self.step(vm, &format!("patch {}", patch.file), "cp", &[&shared, &file], minute)?;
            }
            fs::remove_file(&on_host)?;
        }
        Ok(())
    }

    fn configure_and_build(
        &mut self,
        vm: &mut MicroVm,
        release: &KernelRelease,
        src: &str,
        out: &str,
    ) -> Result<PathBuf, KernelBuildError> {
        let min = |m: u64| Duration::from_secs(m * 60);
        self.step(vm, "create build dir", "mkdir", &["-p", out], min(1))?;
        let o_arg = format!("O={out}");
        self.step(vm, "x86_64_defconfig", "make", &["-C", &src, &o_arg, "x86_64_defconfig"], min(10))?;
        let merge = format!("{src}/scripts/kconfig/merge_config.sh");
        let dot_config = format!("{out}/.config");
        let fragment = format!("{GUEST_SHARE}/ordovm-android.config");
        self.step(vm, "merge Android fragment", "sh", &[&merge, "-m", "-O", out, &dot_config, &fragment], min(10))?;
        self.step(vm, "olddefconfig", "make", &["-C", &src, &o_arg, "olddefconfig"], min(10))?;

        // Verify on the host before spending time on the build.
        let config_copy = format!("{GUEST_SHARE}/android.config");
        self.step(vm, "export .config", "cp", &[&dot_config, &config_copy], min(1))?;
        let resolved = KernelConfig::parse(&fs::read_to_string(self.share_dir().join("android.config"))?);
        let dropped = fragment_mismatches(&resolved);
        if !dropped.is_empty() {
            let list: Vec<String> = dropped
                .iter()
                .map(|(n, w, g)| format!("{n} (want {w}, got {g})"))
                .collect();
            return Err(KernelBuildError::ConfigDropped(list.join(", ")));
        }
        self.say("Kernel config verified: every fragment option is set");

        let jobs = format!("-j{}", self.opts.jobs.max(1));
        self.step(vm, "build bzImage (long)", "make", &["-C", &src, &o_arg, &jobs, "-s", "bzImage"], min(300))?;
        let image_in_guest = format!("{out}/arch/x86/boot/bzImage");
        let image_share = format!("{GUEST_SHARE}/bzImage");
        self.step(vm, "export bzImage", "cp", &[&image_in_guest, &image_share], min(2))?;

        let out_dir = self.opts.work_dir.join("out");
        fs::create_dir_all(&out_dir)?;
        let final_path = out_dir.join(format!("bzImage-{}-ordovm-android", release.version));
        fs::copy(self.share_dir().join("bzImage"), &final_path)?;

        // Final check straight from the produced image.
        let image = fs::read(&final_path)?;
        let cfg = extract_kernel_config(&image)?
            .ok_or_else(|| KernelBuildError::Other("built kernel has no embedded config".into()))?;
        let report = AndroidReadiness::check(&cfg);
        if !report.is_ready() {
            let missing: Vec<_> = report.missing_required().iter().map(|r| r.option).collect();
            return Err(KernelBuildError::Other(format!(
                "built kernel is not Android-ready, missing {}",
                missing.join(", ")
            )));
        }
        // Stable name for tools that default to "the current Android kernel".
        fs::copy(&final_path, out_dir.join(ordovm_vmm::paths::ANDROID_KERNEL_LATEST))?;
        self.say(&format!(
            "Android kernel ready: {} ({:.1} MiB)",
            final_path.display(),
            image.len() as f64 / 1048576.0
        ));
        Ok(final_path)
    }
}

/// The changes to the kernel source, as a patch that `patch -p1` takes, too.
const LINUX_PATCH: &str = include_str!("linux.patch");

/// A change to the kernel source: in `file`, `old` becomes `new`.
struct SourcePatch {
    file: String,
    old: String,
    new: String,
}

/// The changes in a patch. Where they are is found by the lines around them.
fn source_patches(patch: &str) -> Vec<SourcePatch> {
    let mut patches: Vec<SourcePatch> = Vec::new();
    let mut file = "";
    // Lines of the present change that are still to come, before and after it.
    let (mut before, mut after) = (0, 0);
    for line in patch.lines() {
        if before == 0 && after == 0 {
            if let Some(name) = line.strip_prefix("+++ b/") {
                file = name;
            } else if let Some(ranges) = line.strip_prefix("@@ ") {
                let mut counts = ranges.split(' ').map(|r| r.split_once(',').map_or(1, |(_, n)| n.parse().unwrap_or(0)));
                (before, after) = (counts.next().unwrap_or(0), counts.next().unwrap_or(0));
                patches.push(SourcePatch { file: file.into(), old: String::new(), new: String::new() });
            }
            continue;
        }
        let Some(change) = patches.last_mut() else { continue };
        let (sign, text) = line.split_at_checked(1).unwrap_or((" ", ""));
        if sign != "+" {
            change.old = format!("{}{text}\n", change.old);
            before -= 1;
        }
        if sign != "-" {
            change.new = format!("{}{text}\n", change.new);
            after -= 1;
        }
    }
    patches
}

/// `source` with the patch applied, `None` if it already is.
fn apply_patch(source: &str, patch: &SourcePatch) -> Result<Option<String>, KernelBuildError> {
    let SourcePatch { file, old, new } = patch;
    match source.matches(old.as_str()).count() {
        1 => Ok(Some(source.replacen(old.as_str(), new, 1))),
        0 if source.contains(new.as_str()) => Ok(None),
        n => Err(KernelBuildError::Other(format!("cannot patch {file}: found {n} times: {old}"))),
    }
}

fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("...{}", &s[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_version_is_taken_as_it_is() {
        let release = exact_release("6.18.70").unwrap();
        assert_eq!(release.tarball_url, "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.70.tar.xz");
        for series in ["6.18", "6.18.", "6.20-rc5", "6.18.70/../x"] {
            assert_eq!(exact_release(series), None);
        }
    }

    const RELEASES: &str = r#"{
        "latest_stable": {"version": "6.19.3"},
        "releases": [
            {"moniker": "mainline", "version": "6.20-rc5", "source": "https://git.kernel.org/torvalds/t/linux-6.20-rc5.tar.gz"},
            {"moniker": "stable", "version": "6.19.3", "source": "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.19.3.tar.xz"},
            {"moniker": "longterm", "version": "6.18.21", "source": "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.21.tar.xz"},
            {"moniker": "longterm", "version": "6.12.80", "source": "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.12.80.tar.xz"},
            {"moniker": "linux-next", "version": "next-20261120", "source": null}
        ]
    }"#;

    #[test]
    fn selects_newest_release_of_series_and_derives_urls() {
        let r = select_release(RELEASES, "6.18").unwrap();
        assert_eq!(r.version, "6.18.21");
        assert_eq!(r.tarball_name(), "linux-6.18.21.tar.xz");
        assert_eq!(
            r.checksums_url(),
            "https://cdn.kernel.org/pub/linux/kernel/v6.x/sha256sums.asc"
        );
        // "6.1" must not match "6.12.x" or "6.18.x".
        assert!(select_release(RELEASES, "6.1").is_err());
    }

    #[test]
    fn finds_checksum_lines_in_signed_sums_file() {
        let sums = "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\n\
            0000000000000000000000000000000000000000000000000000000000000001  linux-6.18.20.tar.xz\n\
            ABCDEF0000000000000000000000000000000000000000000000000000000002  linux-6.18.21.tar.xz\n\
            -----BEGIN PGP SIGNATURE-----\n";
        assert_eq!(
            checksum_for(sums, "linux-6.18.21.tar.xz").unwrap(),
            "abcdef0000000000000000000000000000000000000000000000000000000002"
        );
        assert!(checksum_for(sums, "linux-6.18.22.tar.xz").is_none());
    }

    #[test]
    fn tail_keeps_the_end_on_char_boundaries() {
        assert_eq!(tail("abc", 10), "abc");
        assert_eq!(tail("abcdef", 3), "...def");
        assert!(tail("€€€€", 4).starts_with("..."));
    }

    #[test]
    fn source_patches_apply_once_and_refuse_unknown_code() {
        let patches = source_patches(LINUX_PATCH);
        let files: Vec<&str> = patches.iter().map(|p| p.file.as_str()).collect();
        assert_eq!(files, ["fs/pidfs.c", "drivers/gpu/drm/virtio/virtgpu_plane.c"]);
        let patch = &patches[0];
        assert!(patch.old.starts_with("\tguard(rcu)();\n") && patch.old.ends_with("EPOLLRDNORM;\n\n"));
        let patched = apply_patch(&format!("{{\n{}}}\n", patch.old), patch).unwrap().unwrap();
        assert_eq!(patched, format!("{{\n{}}}\n", patch.new));
        assert!(patched.contains("\tif (!task)\n\t\tpoll_flags = EPOLLIN | EPOLLRDNORM;\n\telse if"));
        assert!(apply_patch(&patched, patch).unwrap().is_none());
        assert!(apply_patch("something else", patch).is_err());
    }
}
