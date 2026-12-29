//! Build a bootable ext4 Android system disk from a pulled OCI image (e.g. Redroid).
//!
//! The disk is assembled in a small VM that runs from memory: the OCI blob store is exposed read-only
//! over VirtIO-9P, the new disk is attached as `/dev/vda`, and every layer is applied with
//! `ordovm-guestd`'s Rust OCI layer applier (ownership, modes, xattrs, whiteouts),
//! chrooted into the Android root.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ordovm_dev::virtio::blk::{DiskMode, create_raw_disk_file};
use ordovm_image::oci::PulledImage;
use ordovm_image::{GENERIC_LINUX_INIT_SCRIPT, tar_gz_to_cpio_initramfs};
use ordovm_vmm::{DiskSource, MicroVm, SharedDirConfig};

use crate::kernel_build::{KernelBuildError, KernelBuilder, SHARE_TAG, read_part};

const OCI_TAG: &str = "oci";
const GUEST_OCI: &str = "/mnt/oci";
const GUEST_ANDROID: &str = "/android";
const ANDROID_DEV: &str = "/dev/vda";
const GUEST_SHARE: &str = "/mnt/host";

/// Android init service for the host RPC agent. Started early (`class core`) as root in the
/// `su` domain (present in userdebug images; SELinux runs permissive).
///
/// The OrdoVM 9P share (tag `droidbox`) is mounted at `/mnt/droidbox` after Android has put
/// its tmpfs on `/mnt`; the on-disk guestd re-executes a newer build found at
/// `/mnt/droidbox/bin/droidbox-guestd`, so the agent can be updated without rebuilding the disk.
/// The share also carries APKs to install.
pub const GUESTD_RC: &str = "\
on post-fs
    mkdir /mnt/droidbox 0755 root root
    mount 9p droidbox /mnt/droidbox nodev nosuid trans=virtio,version=9p2000.L

service ordovm-guestd /system/bin/ordovm-guestd
    class core
    user root
    group root system shell log
    seclabel u:r:su:s0
";

/// 9P tag of the OrdoVM share inside Android. It, the mount point and the name of the agent on
/// the share are written on the disks of existing devices, so they keep their first name.
pub const ANDROID_SHARE_TAG: &str = "droidbox";

/// What `disk` is called until it is complete.
pub(crate) fn partial_disk(disk: &Path) -> PathBuf {
    disk.with_extension("img.partial")
}

impl KernelBuilder<'_> {
    /// Create `disk` (`size_gib`, sparse) holding the image's root filesystem.
    /// `rootfs` is the packed Linux that does it; it must have `mkfs.ext4`.
    /// The file only appears under its final name once the build succeeded.
    pub fn build_android_disk(
        &mut self,
        image: &PulledImage,
        rootfs: &[u8],
        disk: &Path,
        size_gib: u64,
    ) -> Result<(), KernelBuildError> {
        let guestd = read_part("guest agent", &self.opts.guestd)?;
        let (initrd, _) = tar_gz_to_cpio_initramfs(rootfs, GENERIC_LINUX_INIT_SCRIPT.as_bytes(), Some(&guestd))?;
        fs::create_dir_all(self.share_dir())?;
        // Files injected into the Android root, staged in the builder's host share.
        fs::write(self.share_dir().join("ordovm-guestd.rc"), GUESTD_RC)?;
        fs::write(self.share_dir().join("ordovm-guestd"), &guestd)?;
        let staging = partial_disk(disk);
        let _ = fs::remove_file(&staging);
        if let Some(parent) = disk.parent() {
            fs::create_dir_all(parent)?;
        }
        create_raw_disk_file(&staging, size_gib * 1024)?;

        let mut vm = self.boot_guest(
            &initrd,
            vec![DiskSource::FileMode {
                path: staging.clone(),
                mode: DiskMode::Persistent,
                id: "ordovm-android".into(),
            }],
            vec![
                SharedDirConfig { tag: SHARE_TAG.into(), host_path: self.share_dir(), read_only: false, for_everyone: false },
                SharedDirConfig { tag: OCI_TAG.into(), host_path: image.dir.clone(), read_only: true, for_everyone: false },
            ],
        )?;
        drop(initrd);
        let result = self.assemble_android_root(&mut vm, image);
        if result.is_ok() {
            // Unmount the Android root first so the image is consistent on disk.
            let _ = self.exec(&mut vm, "umount", &[GUEST_ANDROID], Duration::from_secs(120));
        }
        self.shutdown_builder(&mut vm);
        drop(vm);
        result?;
        fs::rename(&staging, disk)?;
        Ok(())
    }

    fn assemble_android_root(
        &mut self,
        vm: &mut MicroVm,
        image: &PulledImage,
    ) -> Result<(), KernelBuildError> {
        let min = |m: u64| Duration::from_secs(m * 60);
        self.step(vm, "format Android disk", "mkfs.ext4", &["-q", "-F", "-L", "android", "-E", "nodiscard,lazy_itable_init=1,lazy_journal_init=1", ANDROID_DEV], min(15))?;
        self.step(vm, "mount Android disk", "builtin:mount", &["ext4", ANDROID_DEV, GUEST_ANDROID], min(2))?;
        self.step(vm, "mount OCI blob store", "builtin:mount", &["9p", OCI_TAG, GUEST_OCI, "trans=virtio,version=9p2000.L,ro"], min(2))?;

        for (i, layer) in image.layers.iter().enumerate() {
            let hex = layer.sha256_hex().unwrap_or_default();
            let blob = format!("{GUEST_OCI}/blobs/sha256/{hex}");
            let label = format!(
                "apply layer {}/{} {} ({:.0} MiB)",
                i + 1,
                image.layers.len(),
                &layer.digest[..19],
                layer.size as f64 / 1048576.0
            );
            let t0 = Instant::now();
            let stats = self.step(vm, &label, "builtin:oci-apply", &[&blob, GUEST_ANDROID], min(90))?;
            self.say(&format!("    {} ({:.0} s)", stats.trim(), t0.elapsed().as_secs_f64()));
        }

        // `/init` is usually an absolute symlink (e.g. to /system/bin/init); resolve it inside
        // the Android root, not the builder's own root.
        let init = format!("{GUEST_ANDROID}/init");
        let (code, target, _) = self.exec(vm, "readlink", &[&init], min(1))?;
        let resolved = match (code, target.trim()) {
            (0, t) if t.starts_with('/') => format!("{GUEST_ANDROID}{t}"),
            (0, t) => format!("{GUEST_ANDROID}/{t}"),
            _ => init.clone(),
        };
        if !self.guest_path_exists(vm, &resolved)? {
            return Err(KernelBuildError::Other(format!(
                "image has no usable /init ({resolved} missing); not a bootable Android root"
            )));
        }
        self.say(&format!("    /init -> {}", resolved.trim_start_matches(GUEST_ANDROID)));

        // Install ordovm-guestd as a root service so the host can drive Android over the
        // VirtIO-Console RPC channel (logcat, shell commands, input, ...).
        let guestd_dst = format!("{GUEST_ANDROID}/system/bin/ordovm-guestd");
        let rc_dst = format!("{GUEST_ANDROID}/system/etc/init/ordovm-guestd.rc");
        let guestd_src = format!("{GUEST_SHARE}/ordovm-guestd");
        let rc_src = format!("{GUEST_SHARE}/ordovm-guestd.rc");
        self.step(vm, "install ordovm-guestd", "cp", &[&guestd_src, &guestd_dst], min(2))?;
        self.step(vm, "chmod ordovm-guestd", "chmod", &["0755", &guestd_dst], min(1))?;
        self.step(vm, "install ordovm-guestd.rc", "cp", &[&rc_src, &rc_dst], min(1))?;
        self.step(vm, "chmod ordovm-guestd.rc", "chmod", &["0644", &rc_dst], min(1))?;
        self.step(vm, "flush Android disk", "sync", &[], min(10))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn android_mounts_the_shared_folder_where_everyone_looks_for_it() {
        let mount = format!("mount 9p {} {} ", super::ANDROID_SHARE_TAG, ordovm_proto::ANDROID_SHARE);
        assert!(super::GUESTD_RC.contains(&mount), "{mount}");
    }
}
