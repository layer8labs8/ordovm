//! Free space on the disks of the host computer.

use std::path::Path;

/// What this user can still write to the disk that holds the folder `dir`, in MiB. `None` if
/// the system does not tell.
pub fn free_mib(dir: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(dir: *const u16, for_user: *mut u64, total: *mut u64, free: *mut u64) -> i32;
        }
        let dir: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        let mut free = 0;
        // SAFETY: the path ends with 0, and the numbers that are not wanted may be left out.
        let ok = unsafe {
            GetDiskFreeSpaceExW(dir.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
        };
        (ok != 0).then_some(free >> 20)
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        None
    }
}

/// What the file `path` takes on the disk, in MiB; less than its size if it has holes.
pub fn used_mib(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCompressedFileSizeW(path: *const u16, high: *mut u32) -> u32;
        }
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut high = 0;
        // SAFETY: the path ends with 0.
        let low = unsafe { GetCompressedFileSizeW(path.as_ptr(), &mut high) };
        // Such a low half is possible, but more likely an error; both do not matter here.
        (low != u32::MAX).then_some((u64::from(high) << 32 | u64::from(low)) >> 20)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        Some(path.metadata().ok()?.blocks() * 512 >> 20)
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn a_written_file_uses_the_disk() {
        let file = std::env::temp_dir().join(format!("ordovm-used-{}", std::process::id()));
        std::fs::write(&file, vec![1; 3 << 20]).unwrap();
        assert_eq!(super::used_mib(&file), Some(3));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(super::used_mib(&file), None);
    }

    #[test]
    fn a_folder_has_free_space_and_a_missing_one_does_not() {
        assert!(super::free_mib(&std::env::temp_dir()).is_some_and(|free| free > 0));
        assert_eq!(super::free_mib(std::path::Path::new(r"C:\no such folder\at all")), None);
    }
}
