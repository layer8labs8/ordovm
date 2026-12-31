//! VirtIO-Blk (`DeviceID = 2`) supporting **Read-Only**, **Copy-on-Write** (instant `<4 ms`
//! snapshot resets with optional `commit_overlay`), and **Persistent Read-Write** disk modes
//! with real `sync_data()` flush semantics.

use crate::virtio::layers::LayeredDisk;
use crate::virtio::mmio::{DeviceState, VirtioDevice};
use crate::virtio::queue::VirtQueue;
use ordovm_mem::GuestMemory;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const VIRTIO_ID_BLOCK: u32 = 2;
pub const SECTOR_SIZE: usize = 512;

const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

/// Write persistence mode for a VirtIO block disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiskMode {
    /// Immutable disk — writes return `VIRTIO_BLK_S_IOERR` and advertise `VIRTIO_BLK_F_RO`.
    ReadOnly,
    /// Copy-on-Write RAM sector overlay — base image is never modified unless `commit_overlay()` is called.
    CopyOnWrite,
    /// Persistent Read-Write — sector writes persist directly to the backing file (`sync_data` on flush).
    Persistent,
}

/// Create a sparse raw disk image file of `size_mib` MiB (aligned to 512-byte sectors).
pub fn create_raw_disk_file(path: &Path, size_mib: u64) -> std::io::Result<u64> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let bytes = size_mib.max(1) * 1024 * 1024;
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(path)?;
    mark_sparse(&file)?;
    file.set_len(bytes)?;
    file.sync_all()?;
    Ok(bytes)
}

/// Mark `file` sparse so unwritten regions take no space and writing near the end of a large
/// image does not force NTFS to zero-fill everything before it. No-op on other platforms,
/// where `set_len` already creates a hole.
#[cfg(windows)]
pub(crate) fn mark_sparse(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use std::ffi::c_void;

    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            device: *mut c_void,
            code: u32,
            in_buf: *const c_void,
            in_len: u32,
            out_buf: *mut c_void,
            out_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }
    let mut returned = 0u32;
    // SAFETY: valid open file handle; no input/output buffers; synchronous call.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle().cast(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        // Filesystems without sparse support (e.g. FAT) still work, just without holes.
        let err = std::io::Error::last_os_error();
        tracing::debug!("FSCTL_SET_SPARSE failed ({err}); continuing with a non-sparse image");
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn mark_sparse(_file: &File) -> std::io::Result<()> {
    Ok(())
}

enum BlkBacking {
    Memory(Vec<u8>),
    /// The lock is only for [`VirtioBlk::disk_signature`], which has to write what is left.
    File(Mutex<LayeredDisk>),
}

fn lock(disk: &Mutex<LayeredDisk>) -> MutexGuard<'_, LayeredDisk> {
    disk.lock().unwrap_or_else(|e| e.into_inner())
}

impl BlkBacking {
    fn len(&self) -> u64 {
        match self {
            Self::Memory(v) => v.len() as u64,
            Self::File(disk) => lock(disk).len(),
        }
    }

    /// The caller has checked that `out` is inside of the disk, as for [`Self::write`].
    fn read(&self, sector: u64, out: &mut [u8]) -> bool {
        let start = sector * SECTOR_SIZE as u64;
        match self {
            Self::Memory(v) => {
                out.copy_from_slice(&v[start as usize..start as usize + out.len()]);
                true
            }
            Self::File(disk) => lock(disk).read(start, out).is_ok(),
        }
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> std::io::Result<()> {
        let start = sector * SECTOR_SIZE as u64;
        match self {
            Self::Memory(v) => {
                v[start as usize..start as usize + data.len()].copy_from_slice(data);
                Ok(())
            }
            Self::File(disk) => lock(disk).write(start, data),
        }
    }

    fn sync(&mut self) -> bool {
        match self {
            Self::Memory(_) => true,
            Self::File(disk) => lock(disk).sync().is_ok(),
        }
    }

    fn flush(&mut self) -> bool {
        match self {
            Self::Memory(_) => true,
            Self::File(disk) => lock(disk).flush().is_ok(),
        }
    }
}

/// VirtIO Block Device with `ReadOnly`, `CopyOnWrite`, or `Persistent` storage semantics.
pub struct VirtioBlk {
    backing: BlkBacking,
    cow_overlay: HashMap<u64, [u8; SECTOR_SIZE]>,
    mode: DiskMode,
    disk_id: [u8; 20],
    queue_sizes: [u16; 1],
    sectors_read: u64,
    sectors_written: u64,
    persistent_writes: u64,
    instance: u64,
    /// When a write was last tried that found no room on the disk of this computer.
    no_room: Option<Instant>,
    /// There may be requests that nobody told this device about.
    look: bool,
    #[cfg(test)]
    host_is_full: bool,
}

/// So often a write is tried again that found no room.
const NEXT_TRY: Duration = Duration::from_secs(1);

impl VirtioBlk {
    pub fn from_bytes(mut data: Vec<u8>, read_only: bool, id: &str) -> Self {
        let rem = data.len() % SECTOR_SIZE;
        if rem != 0 {
            data.resize(data.len() + (SECTOR_SIZE - rem), 0);
        }
        let mode = if read_only {
            DiskMode::ReadOnly
        } else {
            DiskMode::CopyOnWrite
        };
        Self::build(BlkBacking::Memory(data), mode, id)
    }

    pub fn from_file(path: &Path, read_only: bool, id: &str) -> std::io::Result<Self> {
        let mode = if read_only {
            DiskMode::ReadOnly
        } else {
            DiskMode::CopyOnWrite
        };
        Self::from_file_with_mode(path, mode, id)
    }

    pub fn from_file_with_mode(path: &Path, mode: DiskMode, id: &str) -> std::io::Result<Self> {
        Ok(Self::from_layers(LayeredDisk::open_image(path, mode == DiskMode::Persistent)?, mode, id))
    }

    pub fn from_layers(disk: LayeredDisk, mode: DiskMode, id: &str) -> Self {
        Self::build(BlkBacking::File(Mutex::new(disk)), mode, id)
    }

    /// Go on with `disk`, which has the same content. Everything written so far has to be synced.
    pub fn switch_disk(&mut self, disk: LayeredDisk) {
        self.backing = BlkBacking::File(Mutex::new(disk));
    }

    /// See [`LayeredDisk::sync_at_the_end`].
    pub fn sync_at_the_end(&mut self) {
        if let BlkBacking::File(disk) = &self.backing {
            lock(disk).sync_at_the_end();
        }
    }

    fn build(backing: BlkBacking, mode: DiskMode, id: &str) -> Self {
        let mut disk_id = [0u8; 20];
        let n = id.len().min(20);
        disk_id[..n].copy_from_slice(&id.as_bytes()[..n]);
        Self {
            backing,
            cow_overlay: HashMap::new(),
            mode,
            disk_id,
            queue_sizes: [128],
            sectors_read: 0,
            sectors_written: 0,
            persistent_writes: 0,
            instance: next_instance_id(),
            no_room: None,
            look: false,
            #[cfg(test)]
            host_is_full: false,
        }
    }

    pub fn mode(&self) -> DiskMode {
        self.mode
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.backing.len() / (SECTOR_SIZE as u64)
    }

    pub fn sectors_read(&self) -> u64 {
        self.sectors_read
    }

    pub fn sectors_written(&self) -> u64 {
        self.sectors_written
    }

    /// Number of dirty 512-byte sectors written to the CoW overlay.
    pub fn dirty_sector_count(&self) -> usize {
        self.cow_overlay.len()
    }

    /// Snapshot the CoW sector overlay for fast snapshot/restore.
    pub fn snapshot_overlay(&self) -> HashMap<u64, [u8; SECTOR_SIZE]> {
        self.cow_overlay.clone()
    }

    /// Restore the CoW sector overlay (instant disk reset!).
    pub fn restore_overlay(&mut self, overlay: HashMap<u64, [u8; SECTOR_SIZE]>) {
        self.cow_overlay = overlay;
    }

    /// Clear all CoW writes, returning the block device to its pristine base image.
    pub fn discard_writes(&mut self) {
        self.cow_overlay.clear();
    }

    /// Commit all CoW overlay sectors permanently into the underlying backing store.
    pub fn commit_overlay(&mut self) -> Result<usize, std::io::Error> {
        let mut sectors: Vec<(u64, [u8; SECTOR_SIZE])> = self.cow_overlay.drain().collect();
        sectors.sort_by_key(|(s, _)| *s);
        let count = sectors.len();
        for (sec, data) in sectors {
            self.backing.write(sec, &data)?;
        }
        let _ = self.backing.sync();
        Ok(count)
    }

    /// Whether `len` bytes from `sector` on are whole sectors of this disk.
    fn contains(&self, sector: u64, len: usize) -> bool {
        let count = (len / SECTOR_SIZE) as u64;
        len % SECTOR_SIZE == 0 && sector.checked_add(count).is_some_and(|end| end <= self.capacity_sectors())
    }

    /// Read whole sectors.
    fn read(&mut self, sector: u64, out: &mut [u8]) -> bool {
        if !self.contains(sector, out.len()) || !self.backing.read(sector, out) {
            return false;
        }
        if !self.cow_overlay.is_empty() {
            for (sector, out) in (sector..).zip(out.chunks_exact_mut(SECTOR_SIZE)) {
                if let Some(written) = self.cow_overlay.get(&sector) {
                    out.copy_from_slice(written);
                }
            }
        }
        self.sectors_read += (out.len() / SECTOR_SIZE) as u64;
        true
    }

    /// Write whole sectors.
    fn write(&mut self, sector: u64, data: &[u8]) -> bool {
        if self.mode == DiskMode::ReadOnly || !self.contains(sector, data.len()) {
            return false;
        }
        let count = (data.len() / SECTOR_SIZE) as u64;
        match self.mode {
            DiskMode::ReadOnly => return false,
            DiskMode::CopyOnWrite => {
                let sectors = data.chunks_exact(SECTOR_SIZE).map(|s| s.try_into().unwrap());
                self.cow_overlay.extend((sector..).zip(sectors));
            }
            DiskMode::Persistent => {
                // Even a write that fails may have changed something.
                self.persistent_writes += count;
                let written = self.backing.write(sector, data);
                #[cfg(test)]
                let written = if self.host_is_full { Err(ErrorKind::StorageFull.into()) } else { written };
                if let Err(e) = written {
                    if e.kind() == ErrorKind::StorageFull {
                        if self.no_room.is_none() {
                            tracing::warn!("no room is left for what the machine writes to its disk; it waits for some");
                        }
                        self.no_room = Some(Instant::now());
                    } else {
                        tracing::warn!("writing to the disk of the machine: {e}");
                    }
                    return false;
                }
            }
        }
        self.sectors_written += count;
        true
    }

    /// Identity of the backing disk used to decide whether a snapshot can be restored.
    pub fn disk_signature(&self) -> DiskSignature {
        let mtime_ns = match &self.backing {
            BlkBacking::Memory(_) => 0,
            BlkBacking::File(disk) => {
                let mut disk = lock(disk);
                // Flush first so the reported modification time covers every write so far.
                let _ = disk.sync();
                disk.modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0)
            }
        };
        DiskSignature {
            mode: self.mode,
            capacity_bytes: self.backing.len(),
            mtime_ns,
            instance: self.instance,
            persistent_writes: self.persistent_writes,
        }
    }
}

/// Move the `len` bytes of a descriptor through `buffer` in pieces: `piece` gets the offset of each.
fn transfer(buffer: &mut Vec<u8>, len: u32, mut piece: impl FnMut(u64, &mut [u8]) -> bool) -> bool {
    const LARGEST: usize = 256 << 10;
    let len = len as usize;
    if len % SECTOR_SIZE != 0 {
        return false;
    }
    buffer.resize(buffer.len().max(len.min(LARGEST)), 0);
    (0..len).step_by(LARGEST).all(|at| piece(at as u64, &mut buffer[..LARGEST.min(len - at)]))
}

/// Process-unique nonce so `VirtioBlk` instance ids from different processes never collide.
fn instance_nonce() -> u64 {
    use std::sync::OnceLock;
    static NONCE: OnceLock<u64> = OnceLock::new();
    *NONCE.get_or_init(|| {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        t ^ ((std::process::id() as u64) << 40)
    })
}

fn next_instance_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    instance_nonce().wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// Backing-disk identity recorded in snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSignature {
    pub mode: DiskMode,
    pub capacity_bytes: u64,
    /// Backing file modification time (ns since epoch); `0` for in-memory disks.
    pub mtime_ns: u64,
    /// Identity of the `VirtioBlk` instance that produced this signature.
    pub instance: u64,
    /// Sectors written straight to the backing store by that instance.
    pub persistent_writes: u64,
}

impl DiskSignature {
    /// Fail if restoring guest RAM captured with `self` on top of disk state `now` would
    /// desynchronize the guest's page cache from the disk (i.e. corrupt its filesystem).
    pub fn check_unchanged(&self, now: &DiskSignature) -> Result<(), String> {
        // A copy-on-write view over an unchanged persistent disk shows the guest exactly the
        // snapshot-time contents, so Persistent -> CopyOnWrite is the one safe mode change.
        let cow_over_persistent =
            self.mode == DiskMode::Persistent && now.mode == DiskMode::CopyOnWrite;
        if self.mode != now.mode && !cow_over_persistent {
            return Err(format!("disk mode changed ({:?} -> {:?})", self.mode, now.mode));
        }
        if self.capacity_bytes != now.capacity_bytes {
            return Err(format!(
                "disk size changed ({} -> {} bytes)",
                self.capacity_bytes, now.capacity_bytes
            ));
        }
        if self.instance == now.instance {
            if self.mode == DiskMode::Persistent && self.persistent_writes != now.persistent_writes {
                return Err(format!(
                    "persistent disk received {} sector writes after the snapshot; restoring \
                     RAM would corrupt the guest filesystem (use CopyOnWrite disks for resets)",
                    now.persistent_writes - self.persistent_writes.min(now.persistent_writes)
                ));
            }
            return Ok(());
        }
        if self.mtime_ns != now.mtime_ns {
            return Err(
                "backing disk image was modified after the snapshot was taken".to_string()
            );
        }
        Ok(())
    }
}

impl VirtioDevice for VirtioBlk {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn features(&self) -> u64 {
        let mut f = VIRTIO_BLK_F_FLUSH;
        if self.mode == DiskMode::ReadOnly {
            f |= VIRTIO_BLK_F_RO;
        }
        f
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // VirtIO Blk config layout: [0..8] capacity (u64 LE sectors), [20..24] blk_size
        let mut cfg = [0u8; 64];
        cfg[0..8].copy_from_slice(&self.capacity_sectors().to_le_bytes());
        cfg[20..24].copy_from_slice(&(SECTOR_SIZE as u32).to_le_bytes());
        let off = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn process_queue(&mut self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        if queue_idx != 0 || self.no_room.is_some_and(|tried| tried.elapsed() < NEXT_TRY) {
            return false;
        }
        let waited = self.no_room.take().is_some();
        let mut used_any = false;
        let mut buffer = Vec::new();
        while let Some(chain) = queue.pop(mem) {
            if chain.descriptors.len() < 2 {
                queue.add_used(mem, chain.head_index, 0);
                used_any = true;
                continue;
            }
            let hdr_desc = chain.descriptors[0];
            let status_desc = *chain.descriptors.last().unwrap();
            let data_descs = &chain.descriptors[1..chain.descriptors.len() - 1];

            let mut hdr = [0u8; 16];
            if hdr_desc.len < 16 || mem.read_slice(hdr_desc.addr, &mut hdr).is_err() {
                let _ = mem.write_u8(status_desc.addr, VIRTIO_BLK_S_IOERR);
                queue.add_used(mem, chain.head_index, 1);
                used_any = true;
                continue;
            }

            let req_type = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let mut sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
            let mut written_len: u32 = 1; // status byte
            let mut status = VIRTIO_BLK_S_OK;

            match req_type {
                VIRTIO_BLK_T_IN => {
                    for d in data_descs {
                        let ok = d.is_write_only()
                            && transfer(&mut buffer, d.len, |offset, part| {
                                self.read(sector + offset / SECTOR_SIZE as u64, part)
                                    && mem.write_slice(d.addr + offset, part).is_ok()
                            });
                        if !ok {
                            status = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        sector += u64::from(d.len) / SECTOR_SIZE as u64;
                        written_len += d.len;
                    }
                }
                VIRTIO_BLK_T_OUT => {
                    for d in data_descs {
                        let ok = !d.is_write_only()
                            && transfer(&mut buffer, d.len, |offset, part| {
                                mem.read_slice(d.addr + offset, part).is_ok()
                                    && self.write(sector + offset / SECTOR_SIZE as u64, part)
                            });
                        if !ok {
                            status = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        sector += u64::from(d.len) / SECTOR_SIZE as u64;
                    }
                }
                VIRTIO_BLK_T_FLUSH => {
                    if self.mode == DiskMode::Persistent && !self.backing.flush() {
                        status = VIRTIO_BLK_S_IOERR;
                    } else {
                        status = VIRTIO_BLK_S_OK;
                    }
                }
                VIRTIO_BLK_T_GET_ID => {
                    if let Some(d) = data_descs.first() {
                        let n = (d.len as usize).min(self.disk_id.len());
                        if mem.write_slice(d.addr, &self.disk_id[..n]).is_ok() {
                            written_len += n as u32;
                        } else {
                            status = VIRTIO_BLK_S_IOERR;
                        }
                    }
                }
                _ => {
                    status = VIRTIO_BLK_S_UNSUPP;
                }
            }

            if self.no_room.is_some() {
                // An error would make the system give up its disk. So it gets no answer yet, and
                // this and everything after it is done when there is room again.
                queue.put_back();
                return used_any;
            }
            let _ = mem.write_u8(status_desc.addr, status);
            queue.add_used(mem, chain.head_index, written_len);
            used_any = true;
        }
        if waited {
            tracing::info!("there is room again for what the machine writes");
        }
        used_any
    }

    fn poll_host_events(&mut self, queues: &mut [VirtQueue], mem: &GuestMemory) -> bool {
        let look = std::mem::take(&mut self.look) || self.no_room.is_some();
        look && queues.first_mut().is_some_and(|queue| self.process_queue(0, queue, mem))
    }

    fn reset(&mut self) {
        self.no_room = None;
    }

    fn restore_state(&mut self, _state: &DeviceState, _mem: &GuestMemory) {
        // The machine may have been waiting when it was saved.
        (self.no_room, self.look) = (None, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_disk(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("ordovm_blk_{name}_{}.img", std::process::id()));
        let _ = std::fs::remove_file(&p);
        create_raw_disk_file(&p, 1).unwrap();
        p
    }

    /// On NTFS a large image whose last sector was written must still occupy almost no space.
    #[cfg(windows)]
    #[test]
    fn large_disk_images_are_sparse_on_ntfs() {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCompressedFileSizeW(name: *const u16, high: *mut u32) -> u32;
        }
        let p = std::env::temp_dir().join(format!("ordovm_blk_sparse_{}.img", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let bytes = create_raw_disk_file(&p, 4096).unwrap(); // 4 GiB
        {
            let mut blk = VirtioBlk::from_file_with_mode(&p, DiskMode::Persistent, "s").unwrap();
            let last = blk.capacity_sectors() - 1;
            assert!(blk.write(last, &[0x5A; SECTOR_SIZE]));
        }
        let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut high = 0u32;
        // SAFETY: NUL-terminated wide path and a valid out pointer.
        let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
        let allocated = ((high as u64) << 32) | low as u64;
        let _ = std::fs::remove_file(&p);
        assert_eq!(bytes, 4096 * 1024 * 1024);
        assert!(
            allocated < 64 * 1024 * 1024,
            "4 GiB image with one written sector allocates {allocated} bytes"
        );
    }

    #[test]
    fn persistent_writes_after_snapshot_block_in_process_restore() {
        let path = temp_disk("inproc");
        let mut blk = VirtioBlk::from_file_with_mode(&path, DiskMode::Persistent, "t").unwrap();
        let at_snapshot = blk.disk_signature();
        assert!(at_snapshot.check_unchanged(&blk.disk_signature()).is_ok());

        assert!(blk.write(3, &[0xAB; SECTOR_SIZE]));
        let err = at_snapshot.check_unchanged(&blk.disk_signature()).unwrap_err();
        assert!(err.contains("corrupt"), "{err}");
        drop(blk);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cold_restore_accepts_untouched_disk_and_rejects_modified_one() {
        let path = temp_disk("cold");
        let snap_sig = {
            let mut blk =
                VirtioBlk::from_file_with_mode(&path, DiskMode::Persistent, "t").unwrap();
            assert!(blk.write(1, &[0x11; SECTOR_SIZE]));
            blk.disk_signature()
        };

        // New process/instance, disk untouched since the snapshot -> OK.
        let reopened = VirtioBlk::from_file_with_mode(&path, DiskMode::Persistent, "t").unwrap();
        assert!(snap_sig.check_unchanged(&reopened.disk_signature()).is_ok());
        drop(reopened);

        // Disk modified by a later run -> refused.
        std::thread::sleep(std::time::Duration::from_millis(20));
        {
            let mut later =
                VirtioBlk::from_file_with_mode(&path, DiskMode::Persistent, "t").unwrap();
            assert!(later.write(2, &[0x22; SECTOR_SIZE]));
            let _ = later.disk_signature();
        }
        let now = VirtioBlk::from_file_with_mode(&path, DiskMode::Persistent, "t").unwrap();
        assert!(snap_sig.check_unchanged(&now.disk_signature()).is_err());
        drop(now);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_write_waits_until_the_computer_has_room_for_it() {
        let path = temp_disk("room");
        let mut blk = VirtioBlk::from_file_with_mode(&path, DiskMode::Persistent, "t").unwrap();
        let mem = GuestMemory::with_mib(1).unwrap();
        let mut queues = [VirtQueue::new(8)];
        (queues[0].ready, queues[0].desc_addr, queues[0].driver_addr, queues[0].device_addr) = (true, 0x1000, 0x2000, 0x3000);
        // Two requests: write a sector to 5, and to 6. Each has a head, data and a status.
        for n in 0..2u16 {
            let base = 0x4000 + u64::from(n) * 0x1000;
            mem.write_u32(base, VIRTIO_BLK_T_OUT).unwrap();
            mem.write_u64(base + 8, 5 + u64::from(n)).unwrap();
            mem.write_slice(base + 0x100, &[0xA0 + n as u8; SECTOR_SIZE]).unwrap();
            mem.write_u8(base + 0x400, 0xFF).unwrap();
            for (i, (at, len, flags)) in [(base, 16, 1), (base + 0x100, 512, 1), (base + 0x400, 1, 2)].into_iter().enumerate() {
                let index = n * 3 + i as u16;
                let desc = 0x1000 + u64::from(index) * 16;
                mem.write_u64(desc, at).unwrap();
                mem.write_u32(desc + 8, len).unwrap();
                mem.write_u16(desc + 12, flags).unwrap();
                mem.write_u16(desc + 14, index + 1).unwrap();
            }
            mem.write_u16(0x2004 + u64::from(n) * 2, n * 3).unwrap();
        }
        mem.write_u16(0x2002, 2).unwrap();
        let status = |n: u64| {
            let mut byte = [0];
            mem.read_slice(0x4400 + n * 0x1000, &mut byte).unwrap();
            byte[0]
        };
        blk.host_is_full = true;
        assert!(!blk.process_queue(0, &mut queues[0], &mem));
        assert!(!blk.poll_host_events(&mut queues, &mem));
        blk.no_room = Some(Instant::now() - NEXT_TRY);
        assert!(!blk.poll_host_events(&mut queues, &mem));
        assert_eq!((status(0), status(1), queues[0].next_avail, queues[0].next_used), (0xFF, 0xFF, 0, 0));
        // A machine that goes on from its saved state knows nothing of the wait.
        blk.no_room = None;
        blk.host_is_full = false;
        assert!(!blk.poll_host_events(&mut queues, &mem));
        blk.restore_state(&DeviceState::None, &mem);
        assert!(blk.poll_host_events(&mut queues, &mem));
        assert_eq!((status(0), status(1), queues[0].next_used), (0, 0, 2));
        let mut data = [0; 2 * SECTOR_SIZE];
        assert!(blk.read(5, &mut data));
        assert_eq!((data[0], data[SECTOR_SIZE]), (0xA0, 0xA1));
        assert!(blk.no_room.is_none() && !blk.poll_host_events(&mut queues, &mem));
        drop(blk);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cow_disk_resets_are_always_compatible() {
        let mut blk = VirtioBlk::from_bytes(vec![0u8; 4096], false, "m");
        let sig = blk.disk_signature();
        assert!(blk.write(0, &[1; SECTOR_SIZE]));
        assert!(sig.check_unchanged(&blk.disk_signature()).is_ok());
    }
}
