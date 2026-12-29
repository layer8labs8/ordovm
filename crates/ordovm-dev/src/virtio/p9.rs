//! VirtIO-9P (`DeviceID = 9`) — Pure-Rust `9P2000.L` Host <-> Guest Shared Folder server.
//!
//! Works directly with Linux's built-in `CONFIG_NET_9P_VIRTIO=y` + `CONFIG_9P_FS=y`:
//! ```sh
//! mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt/host
//! ```
//! Provides VMware HGFS / Cloud Hypervisor `virtio-fs`-equivalent real-time host folder
//! sharing with strict path-traversal jail enforcement so guests can never escape `root_dir`.

use crate::virtio::mmio::{DeviceState, P9FidState, VirtioDevice};
use crate::virtio::queue::VirtQueue;
use ordovm_mem::GuestMemory;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const VIRTIO_ID_9P: u32 = 9;
const VIRTIO_9P_MOUNT_TAG: u64 = 1 << 0;

// Linux 9P2000.L message types (include/net/9p/9p.h)
const P9_RLERROR: u8 = 7;
const P9_TSTATFS: u8 = 8;
const P9_TLOPEN: u8 = 12;
const P9_TLCREATE: u8 = 14;
const P9_TGETATTR: u8 = 24;
const P9_TSETATTR: u8 = 26;
const P9_TXATTRWALK: u8 = 30;
const P9_TREADDIR: u8 = 40;
const P9_TFSYNC: u8 = 50;
const P9_TLOCK: u8 = 52;
const P9_TGETLOCK: u8 = 54;
const P9_TMKDIR: u8 = 72;
const P9_TRENAMEAT: u8 = 74;
const P9_TUNLINKAT: u8 = 76;
const P9_TVERSION: u8 = 100;
const P9_TATTACH: u8 = 104;
const P9_TFLUSH: u8 = 108;
const P9_TWALK: u8 = 110;
const P9_TREAD: u8 = 116;
const P9_TWRITE: u8 = 118;
const P9_TCLUNK: u8 = 120;

// Linux errno values for Rlerror
const ENOENT: u32 = 2;
const EIO: u32 = 5;
const EBADF: u32 = 9;
const EACCES: u32 = 13;
const EEXIST: u32 = 17;
const ENOTDIR: u32 = 20;
const EISDIR: u32 = 21;
const EINVAL: u32 = 22;
const ENOSYS: u32 = 38;
const ENOTEMPTY: u32 = 39;
const EOPNOTSUPP: u32 = 95;

// Linux open / unlink / setattr flags
const O_WRONLY: u32 = 0o1;
const O_RDWR: u32 = 0o2;
const O_TRUNC: u32 = 0o1000;
const O_APPEND: u32 = 0o2000;
const AT_REMOVEDIR: u32 = 0x200;
const P9_SETATTR_SIZE: u32 = 0x0000_0008;

const QID_DIR: u8 = 0x80;
const QID_FILE: u8 = 0x00;

struct FidEntry {
    /// Relative components inside `root_dir` (empty = root itself).
    rel: PathBuf,
    open_file: Option<File>,
    /// Whether `open_file` was opened for writing (needed to reopen after snapshot restore).
    writable: bool,
}

impl FidEntry {
    fn new(rel: PathBuf) -> Self {
        Self {
            rel,
            open_file: None,
            writable: false,
        }
    }
}

/// VirtIO-9P device exposing a single host directory under a mount `tag`.
pub struct Virtio9p {
    tag: String,
    root_dir: PathBuf,
    read_only: bool,
    for_everyone: bool,
    msize: u32,
    fids: HashMap<u32, FidEntry>,
    queue_sizes: [u16; 1],
}

impl Virtio9p {
    pub fn new(tag: impl Into<String>, root_dir: PathBuf, read_only: bool) -> std::io::Result<Self> {
        fs::create_dir_all(&root_dir)?;
        let canonical = fs::canonicalize(&root_dir).unwrap_or(root_dir);
        Ok(Self {
            tag: tag.into(),
            root_dir: canonical,
            read_only,
            for_everyone: false,
            msize: 65536,
            fids: HashMap::new(),
            queue_sizes: [128],
        })
    }

    /// Let all users inside write, not only root.
    pub fn for_everyone(mut self, yes: bool) -> Self {
        self.for_everyone = yes;
        self
    }

    pub fn tag(&self) -> &str {
        &self.tag
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Resolve a relative path to a host path strictly inside `self.root_dir`.
    ///
    /// `step_rel` already rejects `..` escapes lexically; this additionally follows host
    /// symlinks / NTFS junctions placed inside the share and refuses (`EACCES`) any path
    /// whose real location lies outside the share root.
    fn host_path(&self, rel: &Path) -> Result<PathBuf, u32> {
        let full = if rel.as_os_str().is_empty() {
            self.root_dir.clone()
        } else {
            self.root_dir.join(rel)
        };
        // The target may not exist yet (create/mkdir), so check its deepest existing ancestor.
        let mut probe = full.as_path();
        loop {
            match fs::canonicalize(probe) {
                Ok(real) if real.starts_with(&self.root_dir) => return Ok(full),
                Ok(_) => return Err(EACCES),
                Err(_) => match probe.parent() {
                    Some(parent) => probe = parent,
                    None => return Err(EACCES),
                },
            }
        }
    }

    /// Validate a single 9P path component and return updated jailed relative path.
    fn step_rel(cur: &Path, comp: &str) -> Result<PathBuf, u32> {
        if comp.is_empty() || comp.contains('/') || comp.contains('\\') || comp.contains('\0') {
            return Err(EINVAL);
        }
        if comp == "." {
            return Ok(cur.to_path_buf());
        }
        if comp == ".." {
            let mut next = cur.to_path_buf();
            next.pop(); // At root, pop() is a no-op -> safely jailed inside root_dir!
            return Ok(next);
        }
        // Reject drive prefixes or weird OS components.
        let p = Path::new(comp);
        let mut comps = p.components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(name)), None) => Ok(cur.join(name)),
            _ => Err(EINVAL),
        }
    }

    /// Stable 64-bit Qid path derived from relative path via FNV-1a.
    fn qid_for(&self, rel: &Path) -> Result<[u8; 13], u32> {
        let full = self.host_path(rel)?;
        let meta = fs::metadata(&full).map_err(io_to_errno)?;
        let qtype = if meta.is_dir() { QID_DIR } else { QID_FILE };
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in rel.to_string_lossy().as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        let mut qid = [0u8; 13];
        qid[0] = qtype;
        qid[1..5].copy_from_slice(&0u32.to_le_bytes()); // version
        qid[5..13].copy_from_slice(&hash.to_le_bytes()); // path
        Ok(qid)
    }

    /// Process a single raw 9P2000.L request message and return the framed response.
    pub fn handle_message(&mut self, req: &[u8]) -> Vec<u8> {
        if req.len() < 7 {
            return encode_lerror(0, EINVAL);
        }
        let size = u32::from_le_bytes(req[0..4].try_into().unwrap()) as usize;
        let msg_type = req[4];
        let tag = u16::from_le_bytes(req[5..7].try_into().unwrap());
        let body = &req[7..size.min(req.len())];

        let mut r = Reader::new(body);
        let result = match msg_type {
            P9_TVERSION => self.on_version(&mut r),
            P9_TATTACH => self.on_attach(&mut r),
            P9_TWALK => self.on_walk(&mut r),
            P9_TLOPEN => self.on_lopen(&mut r),
            P9_TLCREATE => self.on_lcreate(&mut r),
            P9_TREAD => self.on_read(&mut r),
            P9_TWRITE => self.on_write(&mut r),
            P9_TCLUNK => self.on_clunk(&mut r),
            P9_TGETATTR => self.on_getattr(&mut r),
            P9_TSETATTR => self.on_setattr(&mut r),
            P9_TREADDIR => self.on_readdir(&mut r),
            P9_TMKDIR => self.on_mkdir(&mut r),
            P9_TUNLINKAT => self.on_unlinkat(&mut r),
            P9_TRENAMEAT => self.on_renameat(&mut r),
            P9_TSTATFS => self.on_statfs(&mut r),
            P9_TFSYNC => self.on_fsync(&mut r),
            P9_TFLUSH => Ok(Vec::new()),
            P9_TLOCK => Ok(vec![0u8]), // P9_LOCK_SUCCESS
            P9_TGETLOCK => {
                let mut w = Writer::new();
                w.u8(2); // F_UNLCK
                w.u64(0);
                w.u64(0);
                w.u32(0);
                w.str("");
                Ok(w.into_inner())
            }
            P9_TXATTRWALK => Err(EOPNOTSUPP),
            _ => Err(ENOSYS),
        };

        match result {
            Ok(payload) => encode_reply(msg_type + 1, tag, &payload),
            Err(errno) => encode_lerror(tag, errno),
        }
    }

    fn on_version(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        let msize = r.u32()?;
        let _ver = r.str()?;
        self.msize = msize.clamp(4096, 131_072);
        self.fids.clear();
        let mut w = Writer::new();
        w.u32(self.msize);
        w.str("9P2000.L");
        Ok(w.into_inner())
    }

    fn on_attach(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        let fid = r.u32()?;
        let _afid = r.u32()?;
        let _uname = r.str()?;
        let _aname = r.str()?;
        let _n_uname = r.u32().unwrap_or(0);
        let rel = PathBuf::new();
        let qid = self.qid_for(&rel)?;
        self.fids.insert(fid, FidEntry::new(rel));
        Ok(qid.to_vec())
    }

    fn on_walk(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        let fid = r.u32()?;
        let newfid = r.u32()?;
        let nwname = r.u16()? as usize;
        let base_rel = self.fids.get(&fid).ok_or(EBADF)?.rel.clone();

        let mut cur = base_rel;
        let mut qids = Vec::with_capacity(nwname);
        for i in 0..nwname {
            let name = r.str()?;
            let next = Self::step_rel(&cur, name)?;
            match self.qid_for(&next) {
                Ok(qid) => {
                    cur = next;
                    qids.push(qid);
                }
                Err(e) => {
                    if i == 0 {
                        return Err(e);
                    }
                    break;
                }
            }
        }

        if qids.len() == nwname {
            self.fids.insert(newfid, FidEntry::new(cur));
        }

        let mut w = Writer::new();
        w.u16(qids.len() as u16);
        for q in qids {
            w.bytes(&q);
        }
        Ok(w.into_inner())
    }

    fn on_lopen(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        let fid = r.u32()?;
        let flags = r.u32()?;
        let rel = self.fids.get(&fid).ok_or(EBADF)?.rel.clone();
        let full = self.host_path(&rel)?;
        let meta = fs::metadata(&full).map_err(io_to_errno)?;
        let qid = self.qid_for(&rel)?;

        let want_write = (flags & (O_WRONLY | O_RDWR | O_TRUNC | O_APPEND)) != 0;
        if want_write && self.read_only {
            return Err(EACCES);
        }

        if !meta.is_dir() {
            let mut opts = OpenOptions::new();
            opts.read(true);
            if want_write {
                opts.write(true);
            }
            if (flags & O_TRUNC) != 0 {
                opts.truncate(true);
            }
            let file = opts.open(&full).map_err(io_to_errno)?;
            if let Some(entry) = self.fids.get_mut(&fid) {
                entry.open_file = Some(file);
                entry.writable = want_write;
            }
        }

        let mut w = Writer::new();
        w.bytes(&qid);
        w.u32(self.msize.saturating_sub(24)); // iounit
        Ok(w.into_inner())
    }

    fn on_lcreate(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        if self.read_only {
            return Err(EACCES);
        }
        let fid = r.u32()?;
        let name = r.str()?;
        let flags = r.u32()?;
        let _mode = r.u32()?;
        let _gid = r.u32()?;

        let dir_rel = self.fids.get(&fid).ok_or(EBADF)?.rel.clone();
        let file_rel = Self::step_rel(&dir_rel, name)?;
        let full = self.host_path(&file_rel)?;

        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        if (flags & O_TRUNC) != 0 {
            opts.truncate(true);
        }
        let file = opts.open(&full).map_err(io_to_errno)?;
        let qid = self.qid_for(&file_rel)?;
        if let Some(entry) = self.fids.get_mut(&fid) {
            entry.rel = file_rel;
            entry.open_file = Some(file);
            entry.writable = true;
        }

        let mut w = Writer::new();
        w.bytes(&qid);
        w.u32(self.msize.saturating_sub(24));
        Ok(w.into_inner())
    }

    fn on_read(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        let fid = r.u32()?;
        let offset = r.u64()?;
        let count = (r.u32()? as usize).min(self.msize.saturating_sub(24) as usize);

        let full = {
            let entry = self.fids.get(&fid).ok_or(EBADF)?;
            self.host_path(&entry.rel)?
        };
        let entry = self.fids.get_mut(&fid).ok_or(EBADF)?;
        if entry.open_file.is_none() {
            let f = File::open(&full).map_err(io_to_errno)?;
            entry.open_file = Some(f);
            entry.writable = false;
        }
        let f = entry.open_file.as_mut().unwrap();
        f.seek(SeekFrom::Start(offset)).map_err(io_to_errno)?;
        let mut buf = vec![0u8; count];
        let n = f.read(&mut buf).map_err(io_to_errno)?;
        buf.truncate(n);

        let mut w = Writer::new();
        w.u32(buf.len() as u32);
        w.bytes(&buf);
        Ok(w.into_inner())
    }

    fn on_write(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        if self.read_only {
            return Err(EACCES);
        }
        let fid = r.u32()?;
        let offset = r.u64()?;
        let count = r.u32()? as usize;
        let data = r.take(count)?;

        let full = {
            let entry = self.fids.get(&fid).ok_or(EBADF)?;
            self.host_path(&entry.rel)?
        };
        let entry = self.fids.get_mut(&fid).ok_or(EBADF)?;
        if entry.open_file.is_none() {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&full)
                .map_err(io_to_errno)?;
            entry.open_file = Some(f);
            entry.writable = true;
        }
        let f = entry.open_file.as_mut().unwrap();
        f.seek(SeekFrom::Start(offset)).map_err(io_to_errno)?;
        let n = f.write(data).map_err(io_to_errno)?;

        let mut w = Writer::new();
        w.u32(n as u32);
        Ok(w.into_inner())
    }

    fn on_clunk(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        let fid = r.u32()?;
        self.fids.remove(&fid);
        Ok(Vec::new())
    }

    fn on_getattr(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        let fid = r.u32()?;
        let mask = r.u64()?;
        let rel = self.fids.get(&fid).ok_or(EBADF)?.rel.clone();
        let full = self.host_path(&rel)?;
        let meta = fs::metadata(&full).map_err(io_to_errno)?;
        let qid = self.qid_for(&rel)?;

        // Host files have no Unix permission bits (Windows has no exec bit), so regular files
        // are reported executable, like WSL does for Windows drives. Without it guests could
        // not run binaries placed on a share (EACCES).
        let allowed = match (self.for_everyone, self.read_only) {
            (true, false) => 0o777,
            (_, true) if meta.is_file() => 0o555,
            _ => 0o755,
        };
        let mode: u32 = if meta.is_dir() { 0o040000 } else { 0o100000 } | allowed;
        let size = if meta.is_dir() { 4096 } else { meta.len() };
        let blocks = size.div_ceil(512);
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| (d.as_secs(), d.subsec_nanos() as u64))
            .unwrap_or((0, 0));

        let mut w = Writer::new();
        w.u64(mask & 0x07FF); // valid mask
        w.bytes(&qid);
        w.u32(mode);
        w.u32(0); // uid = root
        w.u32(0); // gid = root
        w.u64(if meta.is_dir() { 2 } else { 1 }); // nlink
        w.u64(0); // rdev
        w.u64(size);
        w.u64(4096); // blksize
        w.u64(blocks);
        w.u64(mtime.0);
        w.u64(mtime.1);
        w.u64(mtime.0);
        w.u64(mtime.1);
        w.u64(mtime.0);
        w.u64(mtime.1);
        w.u64(0); // btime_sec
        w.u64(0); // btime_nsec
        w.u64(0); // gen
        w.u64(0); // data_version
        Ok(w.into_inner())
    }

    fn on_setattr(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        if self.read_only {
            return Err(EACCES);
        }
        let fid = r.u32()?;
        let valid = r.u32()?;
        let _mode = r.u32()?;
        let _uid = r.u32()?;
        let _gid = r.u32()?;
        let size = r.u64()?;
        let _atime_sec = r.u64()?;
        let _atime_nsec = r.u64()?;
        let _mtime_sec = r.u64()?;
        let _mtime_nsec = r.u64()?;

        if (valid & P9_SETATTR_SIZE) != 0 {
            let rel = self.fids.get(&fid).ok_or(EBADF)?.rel.clone();
            let full = self.host_path(&rel)?;
            let f = OpenOptions::new()
                .write(true)
                .open(&full)
                .map_err(io_to_errno)?;
            f.set_len(size).map_err(io_to_errno)?;
        }
        Ok(Vec::new())
    }

    fn on_readdir(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        let fid = r.u32()?;
        let offset = r.u64()? as usize;
        let count = (r.u32()? as usize).min(self.msize.saturating_sub(24) as usize);

        let dir_rel = self.fids.get(&fid).ok_or(EBADF)?.rel.clone();
        let full = self.host_path(&dir_rel)?;
        if !full.is_dir() {
            return Err(ENOTDIR);
        }

        let mut names: Vec<(String, u8, [u8; 13])> = Vec::new();
        let dot_qid = self.qid_for(&dir_rel)?;
        names.push((".".into(), 4, dot_qid)); // DT_DIR = 4
        let parent_rel = dir_rel.parent().unwrap_or(Path::new("")).to_path_buf();
        let dotdot_qid = self.qid_for(&parent_rel).unwrap_or(dot_qid);
        names.push(("..".into(), 4, dotdot_qid));

        let mut dir_entries: Vec<_> = fs::read_dir(&full)
            .map_err(io_to_errno)?
            .flatten()
            .collect();
        dir_entries.sort_by_key(|e| e.file_name());

        for de in dir_entries {
            let name = de.file_name().to_string_lossy().into_owned();
            let child_rel = dir_rel.join(&name);
            if let Ok(qid) = self.qid_for(&child_rel) {
                let dtype = if qid[0] == QID_DIR { 4u8 } else { 8u8 }; // DT_DIR=4, DT_REG=8
                names.push((name, dtype, qid));
            }
        }

        let mut data = Writer::new();
        for (idx, (name, dtype, qid)) in names.iter().enumerate().skip(offset) {
            let entry_len = 13 + 8 + 1 + 2 + name.len();
            if data.len() + entry_len > count {
                break;
            }
            data.bytes(qid);
            data.u64((idx + 1) as u64); // next offset cookie
            data.u8(*dtype);
            data.str(name);
        }

        let payload = data.into_inner();
        let mut w = Writer::new();
        w.u32(payload.len() as u32);
        w.bytes(&payload);
        Ok(w.into_inner())
    }

    fn on_mkdir(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        if self.read_only {
            return Err(EACCES);
        }
        let dfid = r.u32()?;
        let name = r.str()?;
        let _mode = r.u32()?;
        let _gid = r.u32()?;
        let dir_rel = self.fids.get(&dfid).ok_or(EBADF)?.rel.clone();
        let target_rel = Self::step_rel(&dir_rel, name)?;
        let full = self.host_path(&target_rel)?;
        fs::create_dir(&full).map_err(io_to_errno)?;
        let qid = self.qid_for(&target_rel)?;
        Ok(qid.to_vec())
    }

    fn on_unlinkat(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        if self.read_only {
            return Err(EACCES);
        }
        let dfid = r.u32()?;
        let name = r.str()?;
        let flags = r.u32()?;
        let dir_rel = self.fids.get(&dfid).ok_or(EBADF)?.rel.clone();
        let target_rel = Self::step_rel(&dir_rel, name)?;
        let full = self.host_path(&target_rel)?;
        if (flags & AT_REMOVEDIR) != 0 {
            fs::remove_dir(&full).map_err(io_to_errno)?;
        } else {
            fs::remove_file(&full).map_err(io_to_errno)?;
        }
        Ok(Vec::new())
    }

    fn on_renameat(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        if self.read_only {
            return Err(EACCES);
        }
        let old_dfid = r.u32()?;
        let old_name = r.str()?;
        let new_dfid = r.u32()?;
        let new_name = r.str()?;
        let old_dir = self.fids.get(&old_dfid).ok_or(EBADF)?.rel.clone();
        let new_dir = self.fids.get(&new_dfid).ok_or(EBADF)?.rel.clone();
        let old_rel = Self::step_rel(&old_dir, old_name)?;
        let new_rel = Self::step_rel(&new_dir, new_name)?;
        fs::rename(self.host_path(&old_rel)?, self.host_path(&new_rel)?).map_err(io_to_errno)?;
        Ok(Vec::new())
    }

    fn on_statfs(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        let _fid = r.u32()?;
        let mut w = Writer::new();
        w.u32(0x0102_1997); // V9FS_MAGIC
        w.u32(4096); // bsize
        w.u64(1_048_576); // blocks (4 GiB virtual view)
        w.u64(524_288); // bfree
        w.u64(524_288); // bavail
        w.u64(65536); // files
        w.u64(32768); // ffree
        w.u64(0xD01D_9000); // fsid
        w.u32(255); // namelen
        Ok(w.into_inner())
    }

    fn on_fsync(&mut self, r: &mut Reader<'_>) -> Result<Vec<u8>, u32> {
        let fid = r.u32()?;
        let _datasync = r.u32()?;
        if let Some(entry) = self.fids.get_mut(&fid) {
            if let Some(f) = &entry.open_file {
                let _ = f.sync_data();
            }
        }
        Ok(Vec::new())
    }
}

impl VirtioDevice for Virtio9p {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_9P
    }

    fn features(&self) -> u64 {
        VIRTIO_9P_MOUNT_TAG
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let tag_bytes = self.tag.as_bytes();
        let mut cfg = Vec::with_capacity(2 + tag_bytes.len());
        cfg.extend_from_slice(&(tag_bytes.len() as u16).to_le_bytes());
        cfg.extend_from_slice(tag_bytes);
        let off = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn save_state(&self) -> DeviceState {
        let mut fids: Vec<P9FidState> = self
            .fids
            .iter()
            .map(|(&fid, e)| P9FidState {
                fid,
                rel: e
                    .rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/"),
                open: e.open_file.as_ref().map(|_| e.writable),
            })
            .collect();
        fids.sort_by_key(|f| f.fid);
        DeviceState::P9 { fids }
    }

    fn restore_state(&mut self, state: &DeviceState, _mem: &GuestMemory) {
        // Fids opened after the snapshot are unknown to the restored guest; drop them all and
        // rebuild the table the guest remembers.
        self.fids.clear();
        let DeviceState::P9 { fids } = state else {
            return;
        };
        for saved in fids {
            let mut rel = PathBuf::new();
            let mut valid = true;
            for comp in saved.rel.split('/').filter(|c| !c.is_empty()) {
                match Self::step_rel(&rel, comp) {
                    Ok(next) => rel = next,
                    Err(_) => {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid {
                continue;
            }
            let mut entry = FidEntry::new(rel);
            if let Some(writable) = saved.open {
                let reopened = self.host_path(&entry.rel).ok().and_then(|full| {
                    OpenOptions::new()
                        .read(true)
                        .write(writable && !self.read_only)
                        .open(&full)
                        .ok()
                });
                // A file deleted on the host since the snapshot stays unopened; later
                // I/O on this fid reports ENOENT to the guest.
                if let Some(f) = reopened {
                    entry.open_file = Some(f);
                    entry.writable = writable;
                }
            }
            self.fids.insert(saved.fid, entry);
        }
    }

    fn process_queue(&mut self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        if queue_idx != 0 {
            return false;
        }
        let mut used_any = false;
        while let Some(chain) = queue.pop(mem) {
            let written = if let Some(req) = chain.read_all(mem) {
                let resp = self.handle_message(&req);
                chain.write_all(mem, &resp).unwrap_or(0)
            } else {
                0
            };
            queue.add_used(mem, chain.head_index, written);
            used_any = true;
        }
        used_any
    }
}

fn encode_reply(msg_type: u8, tag: u16, body: &[u8]) -> Vec<u8> {
    let total = (7 + body.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_le_bytes());
    out.push(msg_type);
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn encode_lerror(tag: u16, errno: u32) -> Vec<u8> {
    encode_reply(P9_RLERROR, tag, &errno.to_le_bytes())
}

fn io_to_errno(e: std::io::Error) -> u32 {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound => ENOENT,
        ErrorKind::PermissionDenied => EACCES,
        ErrorKind::AlreadyExists => EEXIST,
        ErrorKind::InvalidInput => EINVAL,
        ErrorKind::DirectoryNotEmpty => ENOTEMPTY,
        ErrorKind::IsADirectory => EISDIR,
        ErrorKind::NotADirectory => ENOTDIR,
        _ => EIO,
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], u32> {
        if self.pos.saturating_add(n) > self.buf.len() {
            return Err(EINVAL);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u16(&mut self) -> Result<u16, u32> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, u32> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn str(&mut self) -> Result<&'a str, u32> {
        let len = self.u16()? as usize;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes).map_err(|_| EINVAL)
    }
}

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn len(&self) -> usize {
        self.buf.len()
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    fn str(&mut self, s: &str) {
        let b = s.as_bytes();
        self.u16(b.len() as u16);
        self.bytes(b);
    }

    fn into_inner(self) -> Vec<u8> {
        self.buf
    }
}
