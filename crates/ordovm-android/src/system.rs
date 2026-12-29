//! Gets the Android system that every device starts as a copy of: downloads it once and puts
//! it on a disk.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use ordovm_image::oci::{ImageRef, OciPuller, PulledImage};
use ordovm_vmm::paths;

use crate::android_disk::partial_disk;
use crate::kernel_build::{KernelBuildError, KernelBuildOptions, KernelBuilder};

/// Android 12 made to run without a phone, from Docker Hub.
const IMAGE: &str = "redroid/redroid:12.0.0_64only-latest";
/// What preparing it downloads, with the small Linux that writes the disk.
pub const DOWNLOAD_MIB: u32 = 650;
/// Space on the disk while it is prepared; afterwards it is about 1.6 GB.
const NEEDED_MIB: u64 = 3 * 1024;
const DISK_GIB: u64 = 8;
/// The system in whose memory the disk is written; it has `mkfs.ext4`.
const HELPER: &str = "ubuntu-24";

/// Where the image is kept; devices read from it how Android is started.
pub fn image_dir() -> PathBuf {
    paths::data_dir().join("oci").join("redroid_redroid_12.0.0_64only-latest")
}

/// The disk that devices are copied from.
pub fn base_disk() -> PathBuf {
    paths::data_dir().join("android").join("redroid12.img")
}

pub fn is_prepared() -> bool {
    base_disk().is_file() && PulledImage::open_config(&image_dir()).is_ok()
}

/// Download Android and write its disk. `progress` gets what happens and how much of the
/// whole is done, in percent. What was downloaded completely is used again after a failure.
pub fn prepare(progress: &mut dyn FnMut(&str, u32)) -> Result<(), KernelBuildError> {
    const DOWNLOADED: u64 = 70;
    let dir = image_dir();
    fs::create_dir_all(&dir)?;
    check_space(&dir)?;

    let image = match PulledImage::open(&dir) {
        Ok(image) => image,
        Err(_) => {
            progress("Downloading Android", 0);
            let mut last = 0;
            let mut log = |line: &str| tracing::info!("{line}");
            OciPuller::new(ImageRef::parse(IMAGE)?, &mut log)
                .with_progress(|done, total| {
                    let percent = (done * DOWNLOADED / total.max(1)) as u32;
                    if percent != last {
                        last = percent;
                        progress("Downloading Android", percent);
                    }
                })
                .pull(&dir, "linux", "amd64")?
        }
    };

    let disk = base_disk();
    // The size that the packed files have on the disk, for this image.
    let expected_mib = (image.layers.iter().map(|l| l.size).sum::<u64>() * 5 / 2 >> 20).max(1);
    let built = std::thread::scope(|scope| {
        let builder = scope.spawn(|| build_disk(&image, &disk, DISK_GIB, &mut |line: &str| tracing::info!("{line}")));
        while !builder.is_finished() {
            let written = ordovm_vmm::disk_space::used_mib(&partial_disk(&disk)).unwrap_or(0);
            let part = written.min(expected_mib) * (99 - DOWNLOADED) / expected_mib;
            progress("Preparing Android, which takes some minutes", (DOWNLOADED + part) as u32);
            std::thread::sleep(Duration::from_millis(500));
        }
        builder.join()
    });
    built.unwrap_or_else(|_| Err(KernelBuildError::Other("the program that writes the disk has failed".into())))?;
    // Only its description is needed from now on.
    if let Err(e) = image.delete_layers() {
        tracing::warn!("the downloaded Android stays in {}: {e}", dir.display());
    }
    progress("Android is ready", 100);
    Ok(())
}

fn check_space(dir: &std::path::Path) -> Result<(), KernelBuildError> {
    match ordovm_vmm::disk_space::free_mib(dir) {
        Some(free) if free < NEEDED_MIB => Err(KernelBuildError::Other(format!(
            "Android needs {} GB of free disk space, but only {:.1} GB are left in {}",
            NEEDED_MIB / 1024,
            free as f64 / 1024.0,
            paths::data_dir().display()
        ))),
        _ => Ok(()),
    }
}

/// Write `image` to the new file `disk`.
pub fn build_disk(
    image: &PulledImage,
    disk: &std::path::Path,
    size_gib: u64,
    log: &mut dyn FnMut(&str),
) -> Result<(), KernelBuildError> {
    let helper = ordovm_image::find_catalog_entry(HELPER).expect("in the catalog");
    let rootfs = ordovm_image::catalog_rootfs(helper, &paths::data_dir())?;
    let options = KernelBuildOptions {
        work_dir: paths::data_dir().join("android").join("disk-build"),
        builder_kernel: paths::kernel(),
        debian_rootfs: PathBuf::new(),
        guestd: paths::guestd(),
        series: String::new(),
        vcpus: 2,
        ram_mib: 1024,
        disk_gib: 0,
        jobs: 1,
    };
    let work_dir = options.work_dir.clone();
    let built = KernelBuilder::new(options, log).build_android_disk(image, &rootfs, disk, size_gib);
    let _ = fs::remove_dir_all(work_dir);
    built
}
