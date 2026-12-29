//! Compressed swap in RAM. Android lives well with much less memory when it can push out the
//! idle parts of its many processes, which compress to about a third.

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::time::Duration;

const PAGE: usize = 4096;

/// Swap area header of the kernel (`union swap_header`, version 1) for `pages` pages.
fn swap_header(pages: u32) -> Vec<u8> {
    let mut page = vec![0u8; PAGE];
    page[1024..1028].copy_from_slice(&1u32.to_le_bytes());
    page[1028..1032].copy_from_slice(&(pages - 1).to_le_bytes());
    page[PAGE - 10..].copy_from_slice(b"SWAPSPACE2");
    page
}

/// Size for a machine with `mem_kib` of memory: three quarters of it, in whole MiB, and room for
/// what an idle Android pushes out however small the machine is. Unused room costs nothing.
fn disk_size(mem_kib: u64) -> u64 {
    (mem_kib * 3 / 4 / 1024).max(768) << 20
}

/// Turn on compressed swap, once. Does nothing on kernels without zram.
pub fn enable(mem_kib: u64) -> io::Result<()> {
    let sys = "/sys/block/zram0";
    if !fs::exists(sys)? || fs::read_to_string("/proc/swaps")?.contains("zram") {
        return Ok(());
    }
    let _ = fs::write(format!("{sys}/comp_algorithm"), "lz4");
    let size = disk_size(mem_kib);
    fs::write(format!("{sys}/disksize"), size.to_string())?;

    // A node of our own: Android's ueventd may not have made one yet.
    let dev = fs::read_to_string(format!("{sys}/dev"))?;
    let numbers: Vec<u32> = dev.trim().split(':').filter_map(|n| n.parse().ok()).collect();
    let [major, minor] = numbers[..] else { return Err(io::Error::other(format!("zram device {dev:?}"))) };
    let node = "/dev/.ordovm-zram0";
    let path = CString::new(node).expect("no zero byte");
    let _ = fs::remove_file(node);
    // SAFETY: plain system calls with a valid path.
    if unsafe { libc::mknod(path.as_ptr(), libc::S_IFBLK | 0o600, libc::makedev(major, minor)) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let result = (|| {
        let mut device = OpenOptions::new().write(true).open(node)?;
        device.write_all(&swap_header((size as usize / PAGE) as u32))?;
        device.sync_all()?;
        drop(device);
        // SAFETY: as above.
        match unsafe { libc::swapon(path.as_ptr(), 0) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    })();
    let _ = fs::remove_file(node);
    result?;
    // Swapping to RAM is cheaper than reading files again, and gains nothing from read-ahead.
    let _ = fs::write("/proc/sys/vm/swappiness", "100");
    let _ = fs::write("/proc/sys/vm/page-cluster", "0");
    Ok(())
}

/// [`enable`], tolerating that `/sys` is still being set up.
pub fn enable_soon(mem_kib: u64, log: fn(&str)) {
    std::thread::spawn(move || {
        for attempt in 1.. {
            match enable(mem_kib) {
                Ok(()) => return,
                Err(e) if attempt == 10 => return log(&format!("[ordovm-guestd] zram: {e}")),
                Err(_) => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_is_what_the_kernel_expects() {
        let page = swap_header(1000);
        assert_eq!(page.len(), PAGE);
        assert_eq!(&page[1024..1036], [1, 0, 0, 0, 231, 3, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&page[4086..], b"SWAPSPACE2");
        assert_eq!(disk_size(2_000_000), 1464 << 20);
        assert_eq!(disk_size(500_000), 768 << 20);
    }
}
