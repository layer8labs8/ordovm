//! Changes to the disk of another system, which is mounted somewhere and does not run: OrdoVM
//! starts this agent alone for them, so they need no tools of that system.

use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;

/// Let the ext4 file system of `device`, which is mounted at `dir`, use all of it.
pub fn grow(device: &str, dir: &str) -> io::Result<()> {
    // `_IOR(0x12, 114, size_t)` and `_IOW('f', 16, u64)`; musl and glibc differ in the type.
    const BLKGETSIZE64: u32 = 0x8008_1272;
    const EXT4_IOC_RESIZE_FS: u32 = 0x4008_6610;
    let (disk, root) = (File::open(device)?, File::open(dir)?);
    let mut size = 0u64;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: valid files, and pointers to values of the size that the calls write or read.
    unsafe {
        if libc::ioctl(disk.as_raw_fd(), BLKGETSIZE64 as _, &mut size) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fstatvfs(root.as_raw_fd(), stat.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        let blocks: u64 = size / stat.assume_init().f_bsize as u64;
        // The kernel does nothing if it is as large already.
        if libc::ioctl(root.as_raw_fd(), EXT4_IOC_RESIZE_FS as _, &blocks) != 0 {
            return Err(io::Error::last_os_error());
        }
        libc::syncfs(root.as_raw_fd());
    }
    Ok(())
}

/// Make the Linux at `root` another computer than the one that it is a copy of: with a name, an
/// identity and SSH keys of its own. Changes the root directory of this process.
pub fn rename_system(root: &str, name: &str) -> io::Result<()> {
    std::os::unix::fs::chroot(root)?;
    std::env::set_current_dir("/")?;
    // Programs expect at least `/dev/null`.
    crate::mount_fs("devtmpfs", "devtmpfs", "/dev", None)?;
    let result = rename_inside(name);
    crate::unmount("/dev").and(result)
}

fn rename_inside(name: &str) -> io::Result<()> {
    let old = fs::read_to_string("/etc/hostname").unwrap_or_default();
    if !old.trim().is_empty() {
        fs::write("/etc/hostname", format!("{name}\n"))?;
        if let Ok(hosts) = fs::read_to_string("/etc/hosts") {
            fs::write("/etc/hosts", rename_in_hosts(&hosts, old.trim(), name))?;
        }
    }
    for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        // The second one is usually a link to the first one.
        let ours = fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0);
        if ours {
            fs::write(path, format!("{}\n", new_id()?))?;
        }
    }
    let keys = fs::read_dir("/etc/ssh").into_iter().flatten().flatten().map(|file| file.path());
    let keys: Vec<_> = keys.filter(|path| is_host_key(path)).collect();
    if !keys.is_empty() && Path::new("/usr/bin/ssh-keygen").exists() {
        for key in &keys {
            fs::remove_file(key)?;
        }
        let made = Command::new("/usr/bin/ssh-keygen").arg("-A").output()?;
        if !made.status.success() {
            return Err(io::Error::other(String::from_utf8_lossy(&made.stderr).into_owned()));
        }
    }
    // SAFETY: a plain system call.
    unsafe { libc::sync() };
    Ok(())
}

fn is_host_key(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with("ssh_host_"))
}

fn new_id() -> io::Result<String> {
    let mut random = [0u8; 16];
    // SAFETY: a buffer of this length.
    match unsafe { libc::getrandom(random.as_mut_ptr().cast(), random.len(), 0) } {
        16 => Ok(random.iter().map(|b| format!("{b:02x}")).collect()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn rename_in_hosts(hosts: &str, old: &str, new: &str) -> String {
    let line = |line: &str| match line.split_whitespace().skip(1).any(|word| word == old) {
        true => line.split_whitespace().map(|word| if word == old { new } else { word }).collect::<Vec<_>>().join(" "),
        false => line.to_string(),
    };
    hosts.lines().map(|l| line(l) + "\n").collect()
}
