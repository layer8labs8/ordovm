//! Pure-Rust SVR4 `newc` (`070701`) CPIO initramfs builder for Linux & Mini-Android guests.

use flate2::Compression;
use flate2::write::GzEncoder;
use std::io::Write;

const CPIO_NEWC_MAGIC: &str = "070701";

/// Pure-Rust builder producing Linux-kernel-compatible `initramfs` CPIO archives.
pub struct CpioBuilder {
    buf: Vec<u8>,
    next_ino: u32,
    owner: (u32, u32),
}

impl Default for CpioBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl CpioBuilder {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            next_ino: 1,
            owner: (0, 0),
        }
    }

    fn pad4(&mut self) {
        while !self.buf.len().is_multiple_of(4) {
            self.buf.push(0);
        }
    }

    fn write_entry(&mut self, name: &str, mode: u32, data: &[u8]) {
        let clean = name.trim_start_matches('/');
        let namesize = clean.len() + 1; // includes trailing NUL
        let filesize = data.len();
        let ino = self.next_ino;
        self.next_ino += 1;
        let (uid, gid) = std::mem::take(&mut self.owner);
        let nlink = if (mode & 0o170000) == 0o040000 { 2 } else { 1 };

        let hdr = format!(
            "{CPIO_NEWC_MAGIC}{ino:08x}{mode:08x}{uid:08x}{gid:08x}{nlink:08x}{mtime:08x}{filesize:08x}{devmaj:08x}{devmin:08x}{rdevmaj:08x}{rdevmin:08x}{namesize:08x}{check:08x}",
            mtime = 0u32,
            devmaj = 0u32,
            devmin = 0u32,
            rdevmaj = 0u32,
            rdevmin = 0u32,
            check = 0u32,
        );
        debug_assert_eq!(hdr.len(), 110);
        self.buf.extend_from_slice(hdr.as_bytes());
        self.buf.extend_from_slice(clean.as_bytes());
        self.buf.push(0);
        self.pad4();
        self.buf.extend_from_slice(data);
        self.pad4();
    }

    /// User and group that own the next entry; without this it is root.
    pub fn owned_by(&mut self, user: u32, group: u32) -> &mut Self {
        self.owner = (user, group);
        self
    }

    /// Add a directory (e.g., `"dev"`, `"proc"`, `"sys"`).
    pub fn add_dir(&mut self, path: &str, perms: u32) -> &mut Self {
        self.write_entry(path, 0o040000 | (perms & 0o7777), &[]);
        self
    }

    /// Add a regular file (e.g., `"/init"` with `0o755`).
    pub fn add_file(&mut self, path: &str, perms: u32, content: &[u8]) -> &mut Self {
        self.write_entry(path, 0o100000 | (perms & 0o7777), content);
        self
    }

    /// Add a symbolic link.
    pub fn add_symlink(&mut self, path: &str, target: &str) -> &mut Self {
        self.write_entry(path, 0o120777, target.as_bytes());
        self
    }

    /// Finalize and return the raw uncompressed CPIO archive bytes.
    pub fn finish(mut self) -> Vec<u8> {
        self.write_entry("TRAILER!!!", 0, &[]);
        // Pad final archive to 512-byte block boundary for maximum kernel compatibility.
        while !self.buf.len().is_multiple_of(512) {
            self.buf.push(0);
        }
        self.buf
    }

    /// Finalize and return a gzip-compressed `initramfs.cpio.gz` ready for Linux boot.
    pub fn finish_gzip(self) -> std::io::Result<Vec<u8>> {
        let raw = self.finish();
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&raw)?;
        enc.finish()
    }
}
