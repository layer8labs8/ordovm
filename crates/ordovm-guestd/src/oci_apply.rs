//! Apply an OCI / Docker image layer (`.tar` or `.tar.gz`) onto a root directory.
//!
//! Supports ustar, GNU long names/links and PAX headers (path, linkpath, size, uid, gid,
//! `SCHILY.xattr.*`), regular files, directories, symlinks, hardlinks, device nodes, FIFOs,
//! ownership, modes (incl. setuid) and extended attributes, plus OCI whiteouts
//! (`.wh.<name>` deletes, `.wh..wh..opq` makes a directory opaque).
//!
//! The parser is platform independent; applying entries needs Linux and is meant to run
//! inside a `chroot` of the target root so absolute symlinks in the image resolve inside it.

use std::io::{self, BufReader, Read};
use std::path::{Component, Path, PathBuf};

const BLOCK: usize = 512;

/// Kind of a tar entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    HardLink,
    Symlink,
    CharDevice,
    BlockDevice,
    Directory,
    Fifo,
}

/// One fully resolved tar entry header (long names and PAX records already applied).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryHeader {
    pub path: String,
    pub link: String,
    pub kind: EntryKind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub dev_major: u32,
    pub dev_minor: u32,
    pub xattrs: Vec<(String, Vec<u8>)>,
}

/// What an entry means for an OCI layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerAction {
    /// Remove `path` (and everything below it) from lower layers.
    Whiteout(PathBuf),
    /// Hide every lower-layer child of directory `path`.
    Opaque(PathBuf),
    /// Create the entry.
    Create(PathBuf),
}

/// Normalize an archive path to a relative path without `.`/`..`; `None` if it escapes.
pub fn normalize(path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in Path::new(path).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Classify an entry path as whiteout, opaque marker or regular content.
pub fn classify(path: &str) -> Option<LayerAction> {
    let p = normalize(path)?;
    let name = p.file_name()?.to_str()?.to_string();
    let parent = p.parent().map(Path::to_path_buf).unwrap_or_default();
    if name == ".wh..wh..opq" {
        Some(LayerAction::Opaque(parent))
    } else if let Some(target) = name.strip_prefix(".wh.") {
        Some(LayerAction::Whiteout(parent.join(target)))
    } else {
        Some(LayerAction::Create(p))
    }
}

fn parse_octal(field: &[u8]) -> u64 {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        // GNU base-256: big-endian binary, top bit of the first byte is the marker.
        let mut v: u64 = (field[0] & 0x7f) as u64;
        for &b in &field[1..] {
            v = (v << 8) | b as u64;
        }
        return v;
    }
    let s: String = field
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as char)
        .collect();
    u64::from_str_radix(s.trim(), 8).unwrap_or(0)
}

fn cstr(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// Parse PAX extended header records `<len> <key>=<value>\n` (values may be binary).
pub fn parse_pax(data: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some(sp) = data[pos..].iter().position(|&b| b == b' ') else {
            break;
        };
        let Ok(len) = std::str::from_utf8(&data[pos..pos + sp]).unwrap_or("").parse::<usize>() else {
            break;
        };
        if len == 0 || pos + len > data.len() {
            break;
        }
        let record = &data[pos + sp + 1..pos + len];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(eq) = record.iter().position(|&b| b == b'=') {
            let key = String::from_utf8_lossy(&record[..eq]).into_owned();
            out.push((key, record[eq + 1..].to_vec()));
        }
        pos += len;
    }
    out
}

/// Streaming tar reader yielding resolved headers; callers read or skip entry data.
pub struct TarReader<R: Read> {
    inner: R,
    /// Bytes of the current entry's data (plus padding) not yet consumed.
    pending: u64,
    pending_pad: u64,
}

impl<R: Read> TarReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            pending: 0,
            pending_pad: 0,
        }
    }

    fn read_block(&mut self, buf: &mut [u8; BLOCK]) -> io::Result<bool> {
        let mut got = 0;
        while got < BLOCK {
            let n = self.inner.read(&mut buf[got..])?;
            if n == 0 {
                return if got == 0 {
                    Ok(false)
                } else {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated tar header"))
                };
            }
            got += n;
        }
        Ok(true)
    }

    fn read_exact_vec(&mut self, size: u64) -> io::Result<Vec<u8>> {
        let mut v = vec![0u8; size as usize];
        self.inner.read_exact(&mut v)?;
        let pad = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
        io::copy(&mut (&mut self.inner).take(pad), &mut io::sink())?;
        Ok(v)
    }

    /// Discard whatever is left of the current entry's data.
    pub fn skip_data(&mut self) -> io::Result<()> {
        let n = self.pending + self.pending_pad;
        io::copy(&mut (&mut self.inner).take(n), &mut io::sink())?;
        self.pending = 0;
        self.pending_pad = 0;
        Ok(())
    }

    /// Reader over the current entry's data.
    pub fn data(&mut self) -> DataReader<'_, R> {
        DataReader { tar: self }
    }

    /// Advance to the next real entry, applying GNU long-name and PAX records.
    pub fn next_entry(&mut self) -> io::Result<Option<EntryHeader>> {
        self.skip_data()?;
        let mut long_name: Option<String> = None;
        let mut long_link: Option<String> = None;
        let mut pax: Vec<(String, Vec<u8>)> = Vec::new();
        let mut buf = [0u8; BLOCK];
        loop {
            if !self.read_block(&mut buf)? {
                return Ok(None);
            }
            if buf.iter().all(|&b| b == 0) {
                return Ok(None);
            }
            let size = parse_octal(&buf[124..136]);
            let typeflag = buf[156];
            match typeflag {
                b'L' => {
                    long_name = Some(cstr(&self.read_exact_vec(size)?));
                    continue;
                }
                b'K' => {
                    long_link = Some(cstr(&self.read_exact_vec(size)?));
                    continue;
                }
                b'x' => {
                    pax.extend(parse_pax(&self.read_exact_vec(size)?));
                    continue;
                }
                b'g' => {
                    // Global headers carry defaults we do not need; skip them.
                    self.read_exact_vec(size)?;
                    continue;
                }
                _ => {}
            }

            let ustar = &buf[257..262] == b"ustar";
            let mut path = cstr(&buf[0..100]);
            if ustar {
                let prefix = cstr(&buf[345..500]);
                if !prefix.is_empty() {
                    path = format!("{prefix}/{path}");
                }
            }
            let mut header = EntryHeader {
                path: long_name.take().unwrap_or(path),
                link: long_link.take().unwrap_or_else(|| cstr(&buf[157..257])),
                kind: match typeflag {
                    b'1' => EntryKind::HardLink,
                    b'2' => EntryKind::Symlink,
                    b'3' => EntryKind::CharDevice,
                    b'4' => EntryKind::BlockDevice,
                    b'5' => EntryKind::Directory,
                    b'6' => EntryKind::Fifo,
                    _ => EntryKind::File,
                },
                mode: (parse_octal(&buf[100..108]) & 0o7777) as u32,
                uid: parse_octal(&buf[108..116]) as u32,
                gid: parse_octal(&buf[116..124]) as u32,
                size,
                dev_major: parse_octal(&buf[329..337]) as u32,
                dev_minor: parse_octal(&buf[337..345]) as u32,
                xattrs: Vec::new(),
            };
            for (k, v) in pax.drain(..) {
                let text = || String::from_utf8_lossy(&v).into_owned();
                match k.as_str() {
                    "path" => header.path = text(),
                    "linkpath" => header.link = text(),
                    "size" => header.size = text().parse().unwrap_or(header.size),
                    "uid" => header.uid = text().parse().unwrap_or(header.uid),
                    "gid" => header.gid = text().parse().unwrap_or(header.gid),
                    _ => {
                        if let Some(name) = k.strip_prefix("SCHILY.xattr.") {
                            header.xattrs.push((name.to_string(), v));
                        }
                    }
                }
            }
            if header.kind == EntryKind::File && header.path.ends_with('/') {
                header.kind = EntryKind::Directory;
            }
            let data_len = if header.kind == EntryKind::File { header.size } else { 0 };
            self.pending = data_len;
            self.pending_pad = (BLOCK as u64 - data_len % BLOCK as u64) % BLOCK as u64;
            return Ok(Some(header));
        }
    }
}

/// Reads exactly the current entry's data.
pub struct DataReader<'a, R: Read> {
    tar: &'a mut TarReader<R>,
}

impl<R: Read> Read for DataReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.tar.pending == 0 {
            return Ok(0);
        }
        let max = buf.len().min(self.tar.pending as usize);
        let n = self.tar.inner.read(&mut buf[..max])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated tar entry"));
        }
        self.tar.pending -= n as u64;
        Ok(n)
    }
}

/// Read a layer from the start of an already open file, transparently gunzipping
/// `.tar.gz` content. The file stays usable after `chroot`, unlike its path.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn open_layer(file: &std::fs::File) -> io::Result<Box<dyn Read>> {
    use std::io::Seek;
    let mut file = file.try_clone()?;
    file.seek(io::SeekFrom::Start(0))?;
    let mut f = BufReader::with_capacity(1 << 20, file);
    let mut magic = [0u8; 2];
    let n = f.read(&mut magic)?;
    let head = io::Cursor::new(magic[..n].to_vec()).chain(f);
    if n == 2 && magic == [0x1f, 0x8b] {
        Ok(Box::new(flate2::read::MultiGzDecoder::new(head)))
    } else {
        Ok(Box::new(head))
    }
}

/// Counters reported after applying a layer.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct ApplyStats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub hardlinks: u64,
    pub devices: u64,
    pub whiteouts: u64,
    pub opaque_dirs: u64,
    pub xattrs: u64,
    pub xattr_failures: u64,
    pub bytes: u64,
}

#[cfg(target_os = "linux")]
pub use linux::apply_layer;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn c_path(p: &Path) -> io::Result<CString> {
        CString::new(p.as_os_str().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
    }

    fn check(rc: i32) -> io::Result<()> {
        if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// Remove whatever exists at `p` (file, symlink or whole directory tree).
    fn remove_any(p: &Path) -> io::Result<()> {
        match fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(p),
            Ok(_) => fs::remove_file(p),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Make room for a non-directory entry at `p`.
    fn clear_for_file(p: &Path) -> io::Result<()> {
        remove_any(p)
    }

    fn set_owner(p: &Path, uid: u32, gid: u32) -> io::Result<()> {
        let c = c_path(p)?;
        check(unsafe { libc::lchown(c.as_ptr(), uid, gid) })
    }

    fn set_xattrs(p: &Path, xattrs: &[(String, Vec<u8>)], stats: &mut ApplyStats) -> io::Result<()> {
        let c = c_path(p)?;
        for (name, value) in xattrs {
            let n = CString::new(name.as_str())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let rc = unsafe {
                libc::lsetxattr(c.as_ptr(), n.as_ptr(), value.as_ptr().cast(), value.len(), 0)
            };
            if rc == 0 {
                stats.xattrs += 1;
            } else {
                stats.xattr_failures += 1;
            }
        }
        Ok(())
    }

    fn create(root: &Path, rel: &Path, h: &EntryHeader, data: &mut dyn Read, stats: &mut ApplyStats) -> io::Result<()> {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        match h.kind {
            EntryKind::Directory => {
                match fs::symlink_metadata(&p) {
                    Ok(m) if m.is_dir() => {}
                    Ok(_) => {
                        fs::remove_file(&p)?;
                        fs::create_dir(&p)?;
                    }
                    Err(_) => fs::create_dir(&p)?,
                }
                set_owner(&p, h.uid, h.gid)?;
                fs::set_permissions(&p, fs::Permissions::from_mode(h.mode))?;
                stats.dirs += 1;
            }
            EntryKind::File => {
                clear_for_file(&p)?;
                let mut f = fs::File::create(&p)?;
                stats.bytes += io::copy(data, &mut f)?;
                drop(f);
                // chown clears setuid/setgid, so set the mode afterwards.
                set_owner(&p, h.uid, h.gid)?;
                fs::set_permissions(&p, fs::Permissions::from_mode(h.mode))?;
                stats.files += 1;
            }
            EntryKind::Symlink => {
                clear_for_file(&p)?;
                symlink(&h.link, &p)?;
                set_owner(&p, h.uid, h.gid)?;
                stats.symlinks += 1;
            }
            EntryKind::HardLink => {
                let target = super::normalize(&h.link)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "hardlink escapes root"))?;
                clear_for_file(&p)?;
                fs::hard_link(root.join(target), &p)?;
                stats.hardlinks += 1;
                return Ok(());
            }
            EntryKind::CharDevice | EntryKind::BlockDevice | EntryKind::Fifo => {
                clear_for_file(&p)?;
                let kind = match h.kind {
                    EntryKind::CharDevice => libc::S_IFCHR,
                    EntryKind::BlockDevice => libc::S_IFBLK,
                    _ => libc::S_IFIFO,
                };
                let dev = libc::makedev(h.dev_major, h.dev_minor);
                let c = c_path(&p)?;
                check(unsafe { libc::mknod(c.as_ptr(), kind | h.mode, dev) })?;
                set_owner(&p, h.uid, h.gid)?;
                stats.devices += 1;
            }
        }
        set_xattrs(&p, &h.xattrs, stats)
    }

    /// Apply `layer` onto `root`. Run this inside `chroot(root)` with `root = "/"` so that
    /// absolute symlinks already in the tree resolve inside the image.
    pub fn apply_layer(layer: &fs::File, root: &Path) -> io::Result<ApplyStats> {
        let mut stats = ApplyStats::default();

        // Pass 1: whiteouts must remove lower-layer content before this layer is written.
        let mut tar = TarReader::new(open_layer(layer)?);
        while let Some(h) = tar.next_entry()? {
            match classify(&h.path) {
                Some(LayerAction::Whiteout(target)) => {
                    remove_any(&root.join(target))?;
                    stats.whiteouts += 1;
                }
                Some(LayerAction::Opaque(dir)) => {
                    let d = root.join(dir);
                    if let Ok(entries) = fs::read_dir(&d) {
                        for e in entries.flatten() {
                            remove_any(&e.path())?;
                        }
                    }
                    stats.opaque_dirs += 1;
                }
                _ => {}
            }
        }

        // Pass 2: create every regular entry.
        let mut tar = TarReader::new(open_layer(layer)?);
        while let Some(h) = tar.next_entry()? {
            let Some(LayerAction::Create(rel)) = classify(&h.path) else {
                continue;
            };
            if rel.as_os_str().is_empty() {
                continue;
            }
            let mut data = tar.data();
            create(root, &rel, &h, &mut data, &mut stats).map_err(|e| {
                io::Error::new(e.kind(), format!("{}: {e}", rel.display()))
            })?;
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, typeflag: u8, size: usize, link: &str) -> [u8; BLOCK] {
        let mut h = [0u8; BLOCK];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000755");
        h[108..115].copy_from_slice(b"0001750"); // uid 1000
        h[116..123].copy_from_slice(b"0001750");
        let sz = format!("{size:011o}");
        h[124..135].copy_from_slice(sz.as_bytes());
        h[156] = typeflag;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h
    }

    fn push_entry(out: &mut Vec<u8>, h: [u8; BLOCK], data: &[u8]) {
        out.extend_from_slice(&h);
        out.extend_from_slice(data);
        while out.len() % BLOCK != 0 {
            out.push(0);
        }
    }

    #[test]
    fn reads_ustar_gnu_long_names_pax_xattrs_and_skips_data() {
        let mut tar = Vec::new();
        push_entry(&mut tar, header("system/bin/sh", b'0', 5, ""), b"#!foo");
        let long = format!("{}/file.so", "d".repeat(150));
        push_entry(&mut tar, header("././@LongLink", b'L', long.len() + 1, ""), format!("{long}\0").as_bytes());
        push_entry(&mut tar, header("short", b'0', 3, ""), b"abc");
        let cap = b"\x01\x00\x00\x02";
        let mut rec = b"SCHILY.xattr.security.capability=".to_vec();
        rec.extend_from_slice(cap);
        rec.push(b'\n');
        let total = rec.len() + 3; // "NN " prefix
        let mut pax = format!("{total} ").into_bytes();
        pax.extend_from_slice(&rec);
        push_entry(&mut tar, header("PaxHeaders/x", b'x', pax.len(), ""), &pax);
        push_entry(&mut tar, header("system/bin/ping", b'0', 0, ""), b"");
        push_entry(&mut tar, header("etc", b'2', 0, "/system/etc"), b"");
        tar.extend_from_slice(&[0u8; BLOCK * 2]);

        let mut r = TarReader::new(io::Cursor::new(tar));
        let a = r.next_entry().unwrap().unwrap();
        assert_eq!((a.path.as_str(), a.size, a.uid, a.mode), ("system/bin/sh", 5, 1000, 0o755));
        let mut data = Vec::new();
        r.data().read_to_end(&mut data).unwrap();
        assert_eq!(data, b"#!foo");

        let b = r.next_entry().unwrap().unwrap(); // data left unread: must be skipped
        assert_eq!(b.path, long);
        let c = r.next_entry().unwrap().unwrap();
        assert_eq!(c.path, "system/bin/ping");
        assert_eq!(c.xattrs, vec![("security.capability".to_string(), cap.to_vec())]);
        let d = r.next_entry().unwrap().unwrap();
        assert_eq!((d.kind, d.link.as_str()), (EntryKind::Symlink, "/system/etc"));
        assert!(r.next_entry().unwrap().is_none());
    }

    #[test]
    fn classifies_whiteouts_and_rejects_escapes() {
        assert_eq!(classify("a/b/.wh.c"), Some(LayerAction::Whiteout("a/b/c".into())));
        assert_eq!(classify("a/.wh..wh..opq"), Some(LayerAction::Opaque("a".into())));
        assert_eq!(classify("./x/y"), Some(LayerAction::Create("x/y".into())));
        assert_eq!(classify("/abs/z"), Some(LayerAction::Create("abs/z".into())));
        assert_eq!(classify("../../etc/passwd"), None);
        assert_eq!(normalize("a/../b"), None);
    }

    #[test]
    fn parses_base256_sizes() {
        let mut f = [0u8; 12];
        f[0] = 0x80;
        f[8..].copy_from_slice(&5u32.to_be_bytes());
        assert_eq!(parse_octal(&f), 5);
        assert_eq!(parse_octal(b"00000000017\0"), 15);
    }
}
