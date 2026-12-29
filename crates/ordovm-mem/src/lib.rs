//! Page-aligned Guest Physical Memory manager with sparse base snapshots and
//! hardware dirty-page bitmap restore.

pub mod layout;

use bytemuck::{Pod, bytes_of, from_bytes};
use std::fs::File;
use std::ptr::NonNull;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use thiserror::Error;

pub const PAGE_SIZE: usize = layout::PAGE_SIZE as usize;

#[derive(Debug, Error)]
pub enum MemError {
    #[error("RAM size must be non-zero and 4 KiB-aligned, got {0} bytes")]
    InvalidSize(usize),
    #[error("a machine can have at most {max} MiB of RAM, not {mib}", max = layout::MAX_RAM >> 20, mib = .0 >> 20)]
    TooLarge(usize),
    #[error("OS page-aligned memory allocation failed for {0} bytes")]
    AllocationFailed(usize),
    #[error("guest memory access out of bounds: gpa=0x{gpa:x}, len={len}, ram_size=0x{ram_size:x}")]
    OutOfBounds { gpa: u64, len: usize, ram_size: usize },
    #[error("snapshot RAM size mismatch: snapshot={snapshot} bytes, current={current} bytes")]
    SnapshotSizeMismatch { snapshot: usize, current: usize },
    #[error("reading the snapshot: {0}")]
    SnapshotRead(#[from] std::io::Error),
}

/// A part of guest RAM whose addresses follow each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RamRegion {
    /// Where the guest finds it.
    pub gpa: u64,
    /// Where it begins in the memory of the host.
    pub offset: usize,
    pub len: usize,
}

/// The parts that `ram_size` bytes of guest RAM have: up to the devices, and after them.
pub fn ram_regions(ram_size: usize) -> impl Iterator<Item = RamRegion> {
    let low = ram_size.min(layout::MMIO_HOLE_START as usize);
    let parts = [
        RamRegion { gpa: 0, offset: 0, len: low },
        RamRegion { gpa: layout::HIGH_RAM_START, offset: low, len: ram_size - low },
    ];
    parts.into_iter().filter(|r| r.len > 0)
}

/// 4 KiB page-aligned guest physical RAM starting at GPA `0x0`, in one piece in the host. The
/// guest finds what is beyond 3 GiB after the devices, from 4 GiB on; page numbers here, in
/// snapshots and in dirty bitmaps count the pages of RAM and know nothing of that gap.
///
/// Backed by `VirtualAlloc` on Windows and `mmap` on Linux so WHPX (`WHvMapGpaRange`)
/// and KVM (`KVM_SET_USER_MEMORY_REGION`) can map the backing pages directly.
pub struct GuestMemory {
    base: NonNull<u8>,
    size: usize,
    /// Software dirty-page bitmap tracking host-side VirtIO DMA writes into guest RAM
    /// (unioned with WHPX/KVM hardware EPT dirty pages on snapshot restore).
    host_dirty: Vec<AtomicU64>,
    /// `host_dirty` was reset at least once, so it no longer tells which pages were ever written.
    host_dirty_reset: AtomicBool,
}

// SAFETY: The backing VirtualAlloc/mmap region is owned exclusively by `GuestMemory`
// and lives until `Drop`. Guest RAM bytes may be concurrently read/written by the
// guest vCPU and emulated devices (matching real physical RAM semantics).
unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    /// Allocate `size_bytes` of zero-initialized, page-aligned guest physical memory.
    pub fn new(size_bytes: usize) -> Result<Self, MemError> {
        if size_bytes == 0 || !size_bytes.is_multiple_of(PAGE_SIZE) {
            return Err(MemError::InvalidSize(size_bytes));
        }
        if (size_bytes as u64) > layout::MAX_RAM {
            return Err(MemError::TooLarge(size_bytes));
        }

        let base = os_alloc(size_bytes)?;
        let words = (size_bytes / PAGE_SIZE).div_ceil(64);
        let host_dirty = (0..words).map(|_| AtomicU64::new(0)).collect();
        Ok(Self {
            base,
            size: size_bytes,
            host_dirty,
            host_dirty_reset: AtomicBool::new(false),
        })
    }

    #[inline]
    fn mark_host_dirty(&self, start: usize, len: usize) {
        if len == 0 {
            return;
        }
        let first_page = start / PAGE_SIZE;
        let last_page = (start + len - 1) / PAGE_SIZE;
        for page in first_page..=last_page {
            let word = page / 64;
            let bit = page % 64;
            if let Some(slot) = self.host_dirty.get(word) {
                slot.fetch_or(1u64 << bit, Ordering::Relaxed);
            }
        }
    }

    /// Clear all recorded host-side DMA dirty page bits (called at snapshot capture).
    pub fn clear_host_dirty(&self) {
        self.host_dirty_reset.store(true, Ordering::Relaxed);
        for slot in &self.host_dirty {
            slot.store(0, Ordering::Relaxed);
        }
    }

    /// Bitwise-OR all host-side DMA dirty page bits into `hw_bitmap` and reset them.
    pub fn merge_and_clear_host_dirty(&self, hw_bitmap: &mut [u64]) {
        self.host_dirty_reset.store(true, Ordering::Relaxed);
        for (dst, src) in hw_bitmap.iter_mut().zip(self.host_dirty.iter()) {
            let bits = src.swap(0, Ordering::Relaxed);
            *dst |= bits;
        }
    }

    /// Convenience constructor taking megabytes (MiB).
    pub fn with_mib(mib: usize) -> Result<Self, MemError> {
        Self::new(mib.saturating_mul(1024 * 1024))
    }

    /// Total allocated guest RAM size in bytes.
    #[inline]
    pub fn size(&self) -> usize {
        self.size
    }

    /// Total number of 4 KiB guest pages.
    #[inline]
    pub fn page_count(&self) -> usize {
        self.size / PAGE_SIZE
    }

    /// The parts to map for the guest.
    pub fn regions(&self) -> impl Iterator<Item = RamRegion> {
        ram_regions(self.size)
    }

    /// How much RAM there is below the devices, where a boot loader puts its things.
    pub fn low_size(&self) -> usize {
        self.size.min(layout::MMIO_HOLE_START as usize)
    }

    /// Raw host pointer for hypervisor mapping (`WHvMapGpaRange` / `KVM_SET_USER_MEMORY_REGION`).
    #[inline]
    pub fn host_ptr(&self) -> *mut u8 {
        self.base.as_ptr()
    }

    /// Where `[gpa, gpa + len)` is in the memory of the host, if all of it is guest RAM.
    #[inline]
    fn check_bounds(&self, gpa: u64, len: usize) -> Result<usize, MemError> {
        let outside = || MemError::OutOfBounds { gpa, len, ram_size: self.size };
        const HOLE: u64 = layout::HIGH_RAM_START - layout::MMIO_HOLE_START;
        let (start, limit) = match gpa.checked_sub(layout::HIGH_RAM_START) {
            Some(_) => (gpa - HOLE, self.size),
            None => (gpa, self.low_size()),
        };
        let start = usize::try_from(start).map_err(|_| outside())?;
        if start.checked_add(len).is_none_or(|end| end > limit) {
            return Err(outside());
        }
        Ok(start)
    }

    /// Read `buf.len()` bytes starting at `gpa`.
    pub fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<(), MemError> {
        let start = self.check_bounds(gpa, buf.len())?;
        // SAFETY: Bounds verified; backing memory is valid for `self.size` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(self.base.as_ptr().add(start), buf.as_mut_ptr(), buf.len());
        }
        Ok(())
    }

    /// Write `data` starting at `gpa`.
    pub fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<(), MemError> {
        let start = self.check_bounds(gpa, data.len())?;
        // SAFETY: Bounds verified; backing memory is writable for `self.size` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.base.as_ptr().add(start), data.len());
        }
        self.mark_host_dirty(start, data.len());
        Ok(())
    }

    /// Give whole pages back to the host. The guest still owns them, and what is in them from now
    /// on is undefined: zeros, or what was there.
    pub fn give_back(&self, gpa: u64, len: usize) -> Result<(), MemError> {
        let start = self.check_bounds(gpa, len)?;
        let first = start.next_multiple_of(PAGE_SIZE);
        let end = (start + len) / PAGE_SIZE * PAGE_SIZE;
        if first < end {
            // SAFETY: only whole pages of our own allocation, whose content nobody relies on.
            unsafe { os_give_back(self.base.as_ptr().add(first), end - first) };
            self.mark_host_dirty(first, end - first);
        }
        Ok(())
    }

    /// Zero `len` bytes starting at `gpa`.
    pub fn zero_range(&self, gpa: u64, len: usize) -> Result<(), MemError> {
        let start = self.check_bounds(gpa, len)?;
        // SAFETY: Bounds verified.
        unsafe {
            std::ptr::write_bytes(self.base.as_ptr().add(start), 0, len);
        }
        self.mark_host_dirty(start, len);
        Ok(())
    }

    /// Read a Plain-Old-Data value at `gpa`.
    pub fn read_pod<T: Pod>(&self, gpa: u64) -> Result<T, MemError> {
        let mut raw = vec![0u8; std::mem::size_of::<T>()];
        self.read_slice(gpa, &mut raw)?;
        Ok(*from_bytes::<T>(&raw))
    }

    /// Write a Plain-Old-Data value at `gpa`.
    pub fn write_pod<T: Pod>(&self, gpa: u64, value: &T) -> Result<(), MemError> {
        self.write_slice(gpa, bytes_of(value))
    }

    #[inline]
    pub fn read_u8(&self, gpa: u64) -> Result<u8, MemError> {
        let mut b = [0u8; 1];
        self.read_slice(gpa, &mut b)?;
        Ok(b[0])
    }

    #[inline]
    pub fn read_u16(&self, gpa: u64) -> Result<u16, MemError> {
        let mut b = [0u8; 2];
        self.read_slice(gpa, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    #[inline]
    pub fn read_u32(&self, gpa: u64) -> Result<u32, MemError> {
        let mut b = [0u8; 4];
        self.read_slice(gpa, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    #[inline]
    pub fn read_u64(&self, gpa: u64) -> Result<u64, MemError> {
        let mut b = [0u8; 8];
        self.read_slice(gpa, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    #[inline]
    pub fn write_u8(&self, gpa: u64, v: u8) -> Result<(), MemError> {
        self.write_slice(gpa, &[v])
    }

    #[inline]
    pub fn write_u16(&self, gpa: u64, v: u16) -> Result<(), MemError> {
        self.write_slice(gpa, &v.to_le_bytes())
    }

    #[inline]
    pub fn write_u32(&self, gpa: u64, v: u32) -> Result<(), MemError> {
        self.write_slice(gpa, &v.to_le_bytes())
    }

    #[inline]
    pub fn write_u64(&self, gpa: u64, v: u64) -> Result<(), MemError> {
        self.write_slice(gpa, &v.to_le_bytes())
    }

    /// Borrow a single 4 KiB page slice by page index (must only be called while vCPUs are paused).
    #[inline]
    unsafe fn page_slice(&self, page_idx: usize) -> &[u8] {
        debug_assert!(page_idx < self.page_count());
        unsafe { slice::from_raw_parts(self.base.as_ptr().add(page_idx * PAGE_SIZE), PAGE_SIZE) }
    }

    /// Mutably borrow a single 4 KiB page slice by page index (vCPUs must be paused).
    #[inline]
    unsafe fn page_slice_mut(&self, page_idx: usize) -> &mut [u8] {
        debug_assert!(page_idx < self.page_count());
        unsafe { slice::from_raw_parts_mut(self.base.as_ptr().add(page_idx * PAGE_SIZE), PAGE_SIZE) }
    }

    /// Capture a snapshot of all non-zero 4 KiB guest pages, LZ4-compressed.
    ///
    /// Must be called while vCPUs are paused. Zero pages are not stored at all and the rest
    /// is compressed in parallel, so the snapshot costs a fraction of the guest RAM size.
    pub fn capture_sparse_snapshot(&self) -> RamSnapshot {
        let pages = self.page_count();
        let chunk = pages.div_ceil(worker_threads()).max(1);
        let parts: Vec<(usize, Vec<PageEntry>, Vec<u8>, usize)> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..pages)
                .step_by(chunk)
                .map(|first| {
                    let last = (first + chunk).min(pages);
                    scope.spawn(move || {
                        let mut entries = vec![PageEntry::ZERO; last - first];
                        let mut data = Vec::new();
                        let mut scratch = vec![0u8; lz4_flex::block::get_maximum_output_size(PAGE_SIZE)];
                        let mut non_zero = 0;
                        for page_idx in first..last {
                            // SAFETY: Caller pauses vCPUs during snapshot capture.
                            let page = unsafe { self.page_slice(page_idx) };
                            if is_all_zero(page) {
                                continue;
                            }
                            entries[page_idx - first] = encode_page(page, &mut scratch, &mut data);
                            non_zero += 1;
                        }
                        (first, entries, data, non_zero)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("snapshot worker panicked")).collect()
        });

        let mut snapshot = RamSnapshot::empty(self.size);
        let mut all = Vec::with_capacity(parts.iter().map(|p| p.2.len()).sum());
        for (first, entries, data, non_zero) in parts {
            let base = all.len() as u64;
            for (i, entry) in entries.into_iter().enumerate() {
                if !entry.is_zero() {
                    snapshot.entries[first + i] = PageEntry { offset: entry.offset + base, len: entry.len };
                }
            }
            all.extend_from_slice(&data);
            snapshot.non_zero += non_zero;
        }
        snapshot.data = PageData::Memory(all);
        snapshot
    }

    /// Indices of the pages that hold anything, in order (vCPUs must be paused).
    pub fn non_zero_pages(&self) -> Vec<u32> {
        let pages = self.page_count();
        let chunk = pages.div_ceil(worker_threads()).max(1);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..pages)
                .step_by(chunk)
                .map(|first| {
                    let range = first..(first + chunk).min(pages);
                    // SAFETY: the caller has paused the vCPUs.
                    scope.spawn(move || {
                        range.filter(|&p| !is_all_zero(unsafe { self.page_slice(p) })).map(|p| p as u32).collect::<Vec<_>>()
                    })
                })
                .collect();
            workers.into_iter().flat_map(|w| w.join().expect("snapshot worker panicked")).collect()
        })
    }

    /// Write `pages`, which [`Self::non_zero_pages`] has found, like
    /// [`RamSnapshot::write_lz4_stream`] does, but without holding a copy of them in memory:
    /// a computer that suspends a large machine may not have room for that.
    pub fn write_lz4_stream<W: std::io::Write + std::io::Seek>(&self, pages: &[u32], w: &mut W) -> std::io::Result<()> {
        use std::io::SeekFrom;
        const AT_ONCE: usize = 1024;
        let begin = w.stream_position()?;
        let index_len = 24 + pages.len() as u64 * 16;
        w.seek(SeekFrom::Start(begin + index_len))?;
        let mut index = Vec::with_capacity(index_len as usize);
        let mut written = 0u64;
        for batch in pages.chunks(AT_ONCE * worker_threads()) {
            let parts: Vec<(Vec<PageEntry>, Vec<u8>)> = std::thread::scope(|scope| {
                let workers: Vec<_> = batch
                    .chunks(AT_ONCE)
                    .map(|pages| {
                        scope.spawn(move || {
                            let mut data = Vec::with_capacity(pages.len() * PAGE_SIZE / 2);
                            let mut scratch = vec![0u8; lz4_flex::block::get_maximum_output_size(PAGE_SIZE)];
                            // SAFETY: the caller has paused the vCPUs.
                            let page = |&p: &u32| unsafe { self.page_slice(p as usize) };
                            let entries = pages.iter().map(|p| encode_page(page(p), &mut scratch, &mut data)).collect();
                            (entries, data)
                        })
                    })
                    .collect();
                workers.into_iter().map(|w| w.join().expect("snapshot worker panicked")).collect()
            });
            for (pages, (entries, data)) in batch.chunks(AT_ONCE).zip(parts) {
                for (page, entry) in pages.iter().zip(entries) {
                    index.extend_from_slice(&page.to_le_bytes());
                    index.extend_from_slice(&(entry.offset + written).to_le_bytes());
                    index.extend_from_slice(&entry.len.to_le_bytes());
                }
                w.write_all(&data)?;
                written += data.len() as u64;
            }
        }
        w.seek(SeekFrom::Start(begin))?;
        for word in [self.size as u64, pages.len() as u64, written] {
            w.write_all(&word.to_le_bytes())?;
        }
        w.write_all(&index)?;
        w.seek(SeekFrom::Start(begin + index_len + written))?;
        Ok(())
    }

    /// Restore ONLY the pages marked dirty in `dirty_bitmap` back to `snapshot`.
    ///
    /// Returns the exact count of restored 4 KiB pages.
    /// `dirty_bitmap` follows WHPX / KVM convention: bit `i` in `dirty_bitmap[i / 64]`
    /// corresponds to guest physical page `i`.
    pub fn restore_dirty_pages(
        &self,
        snapshot: &RamSnapshot,
        dirty_bitmap: &[u64],
    ) -> Result<usize, MemError> {
        self.check_snapshot_size(snapshot)?;
        let max_pages = self.page_count();
        let mut dirty = Vec::new();
        for (word_idx, &word) in dirty_bitmap.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let page_idx = word_idx * 64 + bit;
                if page_idx < max_pages {
                    dirty.push(page_idx);
                }
            }
        }

        self.restore_pages(snapshot, &dirty)?;
        Ok(dirty.len())
    }

    /// Write the snapshot's content of `pages` (ascending) into guest RAM.
    fn restore_pages(&self, snapshot: &RamSnapshot, pages: &[usize]) -> Result<(), MemError> {
        let restore = |pages: &[usize]| {
            snapshot.read_pages(pages, |page_idx| {
                // SAFETY: Caller pauses vCPUs during snapshot restore; every page index is
                // handled by exactly one worker.
                unsafe { self.page_slice_mut(page_idx) }
            })
        };
        const PARALLEL_THRESHOLD: usize = 4096;
        const AT_ONCE: usize = 1024;
        if pages.len() < PARALLEL_THRESHOLD {
            restore(pages)?;
        } else {
            // Everybody takes what comes next, so that a file is read from its beginning to its
            // end: a hard disk is slow at several places at once.
            let next = AtomicUsize::new(0);
            let work = || {
                while let Some(pages) = pages.chunks(AT_ONCE).nth(next.fetch_add(1, Ordering::Relaxed)) {
                    restore(pages)?;
                }
                Ok::<(), MemError>(())
            };
            std::thread::scope(|scope| {
                let workers: Vec<_> = (0..worker_threads()).map(|_| scope.spawn(work)).collect();
                workers.into_iter().try_for_each(|w| w.join().expect("restore worker panicked"))
            })?;
        }
        Ok(())
    }

    /// Perform a full RAM restore from `snapshot` (used when loading a cold snapshot from disk).
    ///
    /// `never_ran` promises that no vCPU has run on this memory yet. Pages that are zero in the
    /// snapshot and were never written are then not even looked at, which would make the host
    /// back them with real memory.
    pub fn restore_full_snapshot(&self, snapshot: &RamSnapshot, never_ran: bool) -> Result<(), MemError> {
        self.check_snapshot_size(snapshot)?;
        let writes_known = never_ran && !self.host_dirty_reset.load(Ordering::Relaxed);
        let untouched = |page: usize| {
            writes_known && self.host_dirty[page / 64].load(Ordering::Relaxed) >> (page % 64) & 1 == 0
        };
        let pages: Vec<usize> = (0..self.page_count())
            .filter(|&page_idx| {
                // SAFETY: Caller pauses vCPUs during restore.
                !snapshot.is_zero_page(page_idx)
                    || !untouched(page_idx) && !is_all_zero(unsafe { self.page_slice(page_idx) })
            })
            .collect();
        self.restore_pages(snapshot, &pages)
    }

    /// Indices of pages whose current content differs from `snapshot` (vCPUs must be paused).
    /// Used to verify that a dirty-page restore really reproduced the snapshot.
    pub fn pages_differing_from(&self, snapshot: &RamSnapshot) -> Vec<usize> {
        let mut expected = [0u8; PAGE_SIZE];
        (0..self.page_count())
            .filter(|&page_idx| {
                // SAFETY: Caller pauses vCPUs.
                let cur = unsafe { self.page_slice(page_idx) };
                snapshot.read_page(page_idx, &mut expected).expect("read the snapshot");
                cur != &expected[..]
            })
            .collect()
    }

    fn check_snapshot_size(&self, snapshot: &RamSnapshot) -> Result<(), MemError> {
        if snapshot.total_size != self.size {
            return Err(MemError::SnapshotSizeMismatch {
                snapshot: snapshot.total_size,
                current: self.size,
            });
        }
        Ok(())
    }
}

/// Threads used to (de)compress snapshot pages.
fn worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 16)
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        os_free(self.base, self.size);
    }
}

/// Where one guest page lives inside a [`RamSnapshot`]'s data buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PageEntry {
    offset: u64,
    /// `0`: zero page (nothing stored). `PAGE_SIZE`: stored uncompressed.
    /// Anything else: LZ4 block of that many bytes.
    len: u32,
}

impl PageEntry {
    const ZERO: Self = Self { offset: 0, len: 0 };

    fn is_zero(&self) -> bool {
        self.len == 0
    }
}

/// Append `page` to `data` (LZ4-compressed when that saves space) and describe where it went.
fn encode_page(page: &[u8], scratch: &mut [u8], data: &mut Vec<u8>) -> PageEntry {
    let offset = data.len() as u64;
    match lz4_flex::block::compress_into(page, scratch) {
        // Keep a margin so a compressed block can never be mistaken for a raw page.
        Ok(n) if n < PAGE_SIZE - 64 => {
            data.extend_from_slice(&scratch[..n]);
            PageEntry { offset, len: n as u32 }
        }
        _ => {
            data.extend_from_slice(page);
            PageEntry { offset, len: PAGE_SIZE as u32 }
        }
    }
}

/// Compressed pages of a [`RamSnapshot`].
#[derive(Clone)]
enum PageData {
    Memory(Vec<u8>),
    /// `len` bytes at `start` of a snapshot file. The file is only read; whoever replaces it
    /// does so by renaming a new one over it.
    File { file: Arc<File>, start: u64, len: u64 },
}

impl PageData {
    fn len(&self) -> u64 {
        match self {
            Self::Memory(data) => data.len() as u64,
            Self::File { len, .. } => *len,
        }
    }

    /// The bytes at `offset`, read into `buf` when they are in a file.
    fn read<'a>(&'a self, offset: u64, len: usize, buf: &'a mut Vec<u8>) -> std::io::Result<&'a [u8]> {
        match self {
            Self::Memory(data) => Ok(&data[offset as usize..offset as usize + len]),
            Self::File { file, start, .. } => {
                buf.resize(len, 0);
                read_exact_at(file, start + offset, buf)?;
                Ok(buf)
            }
        }
    }
}

/// Read `buf.len()` bytes at `offset`, without moving a shared file position.
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_exact_at(file, buf, offset);
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < buf.len() {
            match std::os::windows::fs::FileExt::seek_read(file, &mut buf[done..], offset + done as u64)? {
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                n => done += n,
            }
        }
        Ok(())
    }
}

/// Guest RAM image that stores only non-zero 4 KiB pages, each LZ4-compressed when that
/// saves space, in one contiguous buffer.
#[derive(Clone)]
pub struct RamSnapshot {
    total_size: usize,
    entries: Vec<PageEntry>,
    data: PageData,
    non_zero: usize,
}

impl RamSnapshot {
    /// An all-zero snapshot of a `total_size`-byte guest RAM.
    pub fn empty(total_size: usize) -> Self {
        Self {
            total_size,
            entries: vec![PageEntry::ZERO; total_size / PAGE_SIZE],
            data: PageData::Memory(Vec::new()),
            non_zero: 0,
        }
    }

    /// Store `page` (exactly `PAGE_SIZE` bytes) at `page_idx`. All-zero pages are not stored;
    /// storing a page index twice keeps the latest content.
    /// Only for snapshots that are being built in memory.
    pub fn insert_page(&mut self, page_idx: usize, page: &[u8]) {
        assert_eq!(page.len(), PAGE_SIZE, "snapshot pages are {PAGE_SIZE} bytes");
        assert!(page_idx < self.entries.len(), "page {page_idx} outside the snapshot");
        let was_zero = self.entries[page_idx].is_zero();
        if is_all_zero(page) {
            self.entries[page_idx] = PageEntry::ZERO;
            if !was_zero {
                self.non_zero -= 1;
            }
            return;
        }
        let mut scratch = vec![0u8; lz4_flex::block::get_maximum_output_size(PAGE_SIZE)];
        let PageData::Memory(data) = &mut self.data else { panic!("a snapshot file is read-only") };
        self.entries[page_idx] = encode_page(page, &mut scratch, data);
        if was_zero {
            self.non_zero += 1;
        }
    }

    /// Guest RAM size this snapshot covers, in bytes.
    pub fn total_size(&self) -> usize {
        self.total_size
    }

    /// Number of non-zero 4 KiB pages retained in this snapshot.
    pub fn non_zero_page_count(&self) -> usize {
        self.non_zero
    }

    /// Host memory held by this snapshot in bytes: the page index, and the compressed pages
    /// unless they stay in a file.
    pub fn resident_bytes(&self) -> usize {
        let data = match &self.data {
            PageData::Memory(data) => data.len(),
            PageData::File { .. } => 0,
        };
        data + self.entries.len() * std::mem::size_of::<PageEntry>()
    }

    /// Size of the retained pages before compression, in bytes.
    pub fn uncompressed_bytes(&self) -> usize {
        self.non_zero * PAGE_SIZE
    }

    /// `true` when `page_idx` is an all-zero page in this snapshot.
    pub fn is_zero_page(&self, page_idx: usize) -> bool {
        self.entries.get(page_idx).is_none_or(PageEntry::is_zero)
    }

    /// Indices of the non-zero pages, ascending.
    pub fn non_zero_page_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.is_zero())
            .map(|(i, _)| i)
    }

    /// Write page `page_idx` into `out` (`PAGE_SIZE` bytes); zero pages are written as zeros.
    pub fn read_page(&self, page_idx: usize, out: &mut [u8]) -> std::io::Result<()> {
        let mut out = Some(out);
        self.read_pages(&[page_idx], |_| out.take().expect("one page"))
    }

    /// Write each of `pages` (ascending) into the place `target` gives for it. Neighbours are
    /// read from a file together.
    fn read_pages<'a>(
        &self,
        pages: &[usize],
        mut target: impl FnMut(usize) -> &'a mut [u8],
    ) -> std::io::Result<()> {
        const MAX_GAP: u64 = 16 << 10;
        const MAX_READ: u64 = 1 << 20;
        let entry = |page: usize| self.entries.get(page).copied().unwrap_or(PageEntry::ZERO);
        let mut buf = Vec::new();
        let mut rest = pages;
        while let Some(&first) = rest.first() {
            let start = entry(first).offset;
            let mut end = start + entry(first).len as u64;
            let mut count = 1;
            if !entry(first).is_zero() {
                for &page in &rest[1..] {
                    let next = entry(page);
                    let next_end = next.offset + next.len as u64;
                    if !next.is_zero() {
                        if next.offset < end || next.offset - end > MAX_GAP || next_end - start > MAX_READ {
                            break;
                        }
                        end = next_end;
                    }
                    count += 1;
                }
            }
            let data = self.data.read(start, (end - start) as usize, &mut buf)?;
            for &page in &rest[..count] {
                let PageEntry { offset, len } = entry(page);
                let out = target(page);
                if len == 0 {
                    out.fill(0);
                    continue;
                }
                let stored = &data[(offset - start) as usize..][..len as usize];
                if len as usize == PAGE_SIZE {
                    out.copy_from_slice(stored);
                } else if !matches!(lz4_flex::block::decompress_into(stored, out), Ok(PAGE_SIZE)) {
                    return Err(invalid(format!("snapshot page {page} is corrupt")));
                }
            }
            rest = &rest[count..];
        }
        Ok(())
    }

    /// Serialize this already-LZ4-compressed RAM snapshot directly to a stream without
    /// decompressing or recompressing pages (order-of-magnitude faster than gzip).
    pub fn write_lz4_stream<W: std::io::Write>(&self, w: &mut W) -> std::io::Result<()> {
        w.write_all(&(self.total_size as u64).to_le_bytes())?;
        w.write_all(&(self.non_zero as u64).to_le_bytes())?;
        w.write_all(&self.data.len().to_le_bytes())?;
        for (idx, entry) in self.entries.iter().enumerate() {
            if !entry.is_zero() {
                w.write_all(&(idx as u32).to_le_bytes())?;
                w.write_all(&entry.offset.to_le_bytes())?;
                w.write_all(&entry.len.to_le_bytes())?;
            }
        }
        let mut buf = Vec::new();
        let mut offset = 0;
        while offset < self.data.len() {
            let len = (self.data.len() - offset).min(1 << 20);
            w.write_all(self.data.read(offset, len as usize, &mut buf)?)?;
            offset += len;
        }
        Ok(())
    }

    /// Read a RAM snapshot previously written by [`Self::write_lz4_stream`], validating all
    /// page indices and slice bounds so corrupt inputs fail cleanly instead of panicking.
    pub fn read_lz4_stream<R: std::io::Read>(r: &mut R) -> std::io::Result<Self> {
        let (mut snapshot, data_len) = Self::read_index(r)?;
        let mut data = vec![0u8; data_len as usize];
        r.read_exact(&mut data)?;
        snapshot.data = PageData::Memory(data);
        Ok(snapshot)
    }

    /// Like [`Self::read_lz4_stream`], for a stream at the current position of a file. The pages
    /// stay in the file and are read when they are needed, so the snapshot takes next to no
    /// memory.
    pub fn open_lz4_stream(mut r: std::io::BufReader<File>) -> std::io::Result<Self> {
        use std::io::Seek;
        let (mut snapshot, len) = Self::read_index(&mut r)?;
        let start = r.stream_position()?;
        let file = r.into_inner();
        if start.checked_add(len).is_none_or(|end| end > file.metadata().map_or(0, |m| m.len())) {
            return Err(invalid("the snapshot file is cut short".into()));
        }
        snapshot.data = PageData::File { file: Arc::new(file), start, len };
        Ok(snapshot)
    }

    /// Everything before the page data: a snapshot still without data, and the data's length.
    fn read_index<R: std::io::Read>(r: &mut R) -> std::io::Result<(Self, u64)> {
        let mut hdr = [0u8; 24];
        r.read_exact(&mut hdr)?;
        let total_size = u64::from_le_bytes(hdr[0..8].try_into().unwrap()) as usize;
        let non_zero = u64::from_le_bytes(hdr[8..16].try_into().unwrap()) as usize;
        let data_len = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
        if total_size == 0 || !total_size.is_multiple_of(PAGE_SIZE) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid snapshot total_size {total_size}"),
            ));
        }
        let page_count = total_size / PAGE_SIZE;
        if non_zero > page_count {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("snapshot non_zero ({non_zero}) exceeds page_count ({page_count})"),
            ));
        }
        let mut entries = vec![PageEntry::ZERO; page_count];
        let mut rec = [0u8; 16];
        for _ in 0..non_zero {
            r.read_exact(&mut rec)?;
            let idx = u32::from_le_bytes(rec[0..4].try_into().unwrap()) as usize;
            let offset = u64::from_le_bytes(rec[4..12].try_into().unwrap());
            let len = u32::from_le_bytes(rec[12..16].try_into().unwrap());
            let end = offset.checked_add(len as u64);
            if idx >= page_count || len == 0 || (len as usize) > PAGE_SIZE || end.is_none_or(|e| e > data_len) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("corrupt snapshot page entry idx={idx} offset={offset} len={len}"),
                ));
            }
            entries[idx] = PageEntry { offset, len };
        }
        Ok((Self { total_size, entries, data: PageData::Memory(Vec::new()), non_zero }, data_len))
    }
}

fn invalid(what: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, what)
}

/// Fast 8-byte-stride zero check for a 4 KiB page.
#[inline]
fn is_all_zero(page: &[u8]) -> bool {
    let (prefix, aligned, suffix) = unsafe { page.align_to::<u64>() };
    prefix.iter().all(|&b| b == 0)
        && aligned.iter().all(|&w| w == 0)
        && suffix.iter().all(|&b| b == 0)
}

#[cfg(windows)]
mod win_mem {
    use std::ffi::c_void;
    pub const MEM_COMMIT: u32 = 0x0000_1000;
    pub const MEM_RESERVE: u32 = 0x0000_2000;
    pub const MEM_RELEASE: u32 = 0x0000_8000;
    pub const PAGE_READWRITE: u32 = 0x04;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn VirtualAlloc(
            lp_address: *const c_void,
            dw_size: usize,
            fl_allocation_type: u32,
            fl_protect: u32,
        ) -> *mut c_void;
        pub fn VirtualFree(lp_address: *mut c_void, dw_size: usize, dw_free_type: u32) -> i32;
        pub fn DiscardVirtualMemory(address: *mut c_void, size: usize) -> u32;
    }
}

#[cfg(windows)]
unsafe fn os_give_back(start: *mut u8, len: usize) {
    let _ = unsafe { win_mem::DiscardVirtualMemory(start.cast(), len) };
}

#[cfg(unix)]
unsafe fn os_give_back(start: *mut u8, len: usize) {
    let _ = unsafe { libc::madvise(start.cast(), len, libc::MADV_DONTNEED) };
}

#[cfg(windows)]
fn os_alloc(size: usize) -> Result<NonNull<u8>, MemError> {
    let ptr = unsafe {
        win_mem::VirtualAlloc(
            std::ptr::null(),
            size,
            win_mem::MEM_COMMIT | win_mem::MEM_RESERVE,
            win_mem::PAGE_READWRITE,
        )
    };
    NonNull::new(ptr.cast::<u8>()).ok_or(MemError::AllocationFailed(size))
}

#[cfg(windows)]
fn os_free(base: NonNull<u8>, _size: usize) {
    unsafe {
        let _ = win_mem::VirtualFree(base.as_ptr().cast(), 0, win_mem::MEM_RELEASE);
    }
}

#[cfg(unix)]
fn os_alloc(size: usize) -> Result<NonNull<u8>, MemError> {
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANONYMOUS | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(MemError::AllocationFailed(size));
    }
    NonNull::new(ptr.cast::<u8>()).ok_or(MemError::AllocationFailed(size))
}

#[cfg(unix)]
fn os_free(base: NonNull<u8>, size: usize) {
    unsafe {
        let _ = libc::munmap(base.as_ptr().cast(), size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_read_write_and_bounds() {
        let mem = GuestMemory::new(64 * PAGE_SIZE).unwrap();
        assert_eq!(mem.size(), 64 * PAGE_SIZE);
        assert_eq!((mem.host_ptr() as usize) % PAGE_SIZE, 0);

        mem.write_u64(0x1000, 0xDEAD_BEEF_CAFE_BABE).unwrap();
        assert_eq!(mem.read_u64(0x1000).unwrap(), 0xDEAD_BEEF_CAFE_BABE);

        let err = mem.read_u64(64 * PAGE_SIZE as u64).unwrap_err();
        assert!(matches!(err, MemError::OutOfBounds { .. }));
    }

    #[test]
    fn sparse_snapshot_and_dirty_bitmap_restore() {
        let mem = GuestMemory::new(128 * PAGE_SIZE).unwrap();
        mem.write_u64(2 * PAGE_SIZE as u64, 0x1111_2222_3333_4444).unwrap();
        mem.write_u64(70 * PAGE_SIZE as u64, 0xAAAA_BBBB_CCCC_DDDD).unwrap();

        let snap = mem.capture_sparse_snapshot();
        assert_eq!(snap.non_zero_page_count(), 2);

        // Mutate page 2 (previously non-zero) and page 5 (previously zero).
        mem.write_u64(2 * PAGE_SIZE as u64, 0x9999_9999_9999_9999).unwrap();
        mem.write_u64(5 * PAGE_SIZE as u64, 0x5555_5555_5555_5555).unwrap();

        // Mark pages 2 and 5 dirty in bitmap.
        let mut bitmap = vec![0u64; 2];
        bitmap[0] |= (1u64 << 2) | (1u64 << 5);

        let restored = mem.restore_dirty_pages(&snap, &bitmap).unwrap();
        assert_eq!(restored, 2);
        assert_eq!(mem.read_u64(2 * PAGE_SIZE as u64).unwrap(), 0x1111_2222_3333_4444);
        assert_eq!(mem.read_u64(5 * PAGE_SIZE as u64).unwrap(), 0);
        assert_eq!(mem.read_u64(70 * PAGE_SIZE as u64).unwrap(), 0xAAAA_BBBB_CCCC_DDDD);
    }

    #[test]
    fn rejects_zero_or_unaligned_size() {
        assert!(matches!(GuestMemory::new(0), Err(MemError::InvalidSize(_))));
        assert!(matches!(GuestMemory::new(100), Err(MemError::InvalidSize(_))));
        assert!(matches!(GuestMemory::new(PAGE_SIZE + 1), Err(MemError::InvalidSize(_))));
    }

    #[test]
    fn primitive_read_write_roundtrips_u8_u16_u32_u64() {
        let mem = GuestMemory::new(4 * PAGE_SIZE).unwrap();
        mem.write_u8(0x10, 0xAB).unwrap();
        mem.write_u16(0x20, 0xCAFE).unwrap();
        mem.write_u32(0x30, 0x1234_5678).unwrap();
        mem.write_u64(0x40, 0x0123_4567_89AB_CDEF).unwrap();
        assert_eq!(mem.read_u8(0x10).unwrap(), 0xAB);
        assert_eq!(mem.read_u16(0x20).unwrap(), 0xCAFE);
        assert_eq!(mem.read_u32(0x30).unwrap(), 0x1234_5678);
        assert_eq!(mem.read_u64(0x40).unwrap(), 0x0123_4567_89AB_CDEF);
    }

    #[test]
    fn slice_crosses_page_boundary_and_marks_both_host_dirty_pages() {
        let mem = GuestMemory::new(8 * PAGE_SIZE).unwrap();
        mem.clear_host_dirty();
        let data = [0x7Eu8; 16];
        // Straddle boundary between page 1 and page 2
        let gpa = (2 * PAGE_SIZE - 8) as u64;
        mem.write_slice(gpa, &data).unwrap();
        let mut bm = vec![0u64; 1];
        mem.merge_and_clear_host_dirty(&mut bm);
        assert_ne!(bm[0] & (1u64 << 1), 0, "page 1 should be marked host-dirty");
        assert_ne!(bm[0] & (1u64 << 2), 0, "page 2 should be marked host-dirty");
        let mut back = [0u8; 16];
        mem.read_slice(gpa, &mut back).unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn bounds_overflow_checked_against_u64_max() {
        let mem = GuestMemory::new(4 * PAGE_SIZE).unwrap();
        assert!(mem.read_slice(u64::MAX - 2, &mut [0u8; 8]).is_err());
        assert!(mem.write_slice(u64::MAX - 2, &[1u8; 8]).is_err());
        assert!(mem.read_u32((4 * PAGE_SIZE - 2) as u64).is_err());
        assert!(mem.write_u64((4 * PAGE_SIZE - 4) as u64, 1).is_err());
    }

    #[test]
    fn ram_goes_on_after_the_devices() {
        const HIGH: u64 = layout::HIGH_RAM_START;
        const LOW: usize = layout::MMIO_HOLE_START as usize;
        let mem = GuestMemory::new(LOW + 2 * PAGE_SIZE).unwrap();
        let parts: Vec<_> = mem.regions().map(|r| (r.gpa, r.offset, r.len)).collect();
        assert_eq!(parts, [(0, 0, LOW), (HIGH, LOW, 2 * PAGE_SIZE)]);
        assert_eq!(ram_regions(LOW).count(), 1);

        mem.write_u64(HIGH + 8, 7).unwrap();
        mem.write_u64(LOW as u64 - 8, 9).unwrap();
        assert_eq!((mem.read_u64(HIGH + 8).unwrap(), mem.read_u64(LOW as u64 - 8).unwrap()), (7, 9));
        let mut dirty = vec![0; mem.page_count().div_ceil(64)];
        mem.merge_and_clear_host_dirty(&mut dirty);
        assert_eq!((dirty[LOW / PAGE_SIZE / 64], dirty[LOW / PAGE_SIZE / 64 - 1]), (1, 1 << 63));

        // Nothing is where the devices are, and nothing goes across them.
        for (gpa, len) in [(LOW as u64, 1), (LOW as u64 - 4, 8), (HIGH - 4, 8), (HIGH - 1, 1), (HIGH + 2 * PAGE_SIZE as u64 - 4, 8)] {
            assert!(mem.read_slice(gpa, &mut vec![0; len]).is_err(), "{gpa:#x}");
        }
        assert!(matches!(GuestMemory::new(layout::MAX_RAM as usize + PAGE_SIZE), Err(MemError::TooLarge(_))));
    }

    #[test]
    fn full_restore_clears_untracked_mutations_and_rehydrates_pages() {
        let mem = GuestMemory::new(32 * PAGE_SIZE).unwrap();
        mem.write_u64(3 * PAGE_SIZE as u64, 0xFACE_B00C).unwrap();
        let snap = mem.capture_sparse_snapshot();
        mem.write_u64(3 * PAGE_SIZE as u64, 0).unwrap();
        mem.write_u64(15 * PAGE_SIZE as u64, 0xDEAD_C0DE).unwrap();
        mem.restore_full_snapshot(&snap, false).unwrap();
        assert_eq!(mem.read_u64(3 * PAGE_SIZE as u64).unwrap(), 0xFACE_B00C);
        assert_eq!(mem.read_u64(15 * PAGE_SIZE as u64).unwrap(), 0);
    }

    #[test]
    fn zero_page_omitted_from_sparse_snapshot() {
        let mem = GuestMemory::new(16 * PAGE_SIZE).unwrap();
        let snap = mem.capture_sparse_snapshot();
        assert_eq!(snap.non_zero_page_count(), 0);
        assert_eq!(snap.uncompressed_bytes(), 0);
        // Only the page index remains: no page data is stored.
        assert_eq!(snap.resident_bytes(), 16 * std::mem::size_of::<PageEntry>());
    }

    #[test]
    fn snapshot_compresses_pages_and_restores_them_exactly() {
        // More dirty pages than the parallel restore threshold, mixing compressible pages and
        // pseudo-random pages that LZ4 cannot shrink (stored raw).
        let pages = 6000;
        let mem = GuestMemory::new(pages * PAGE_SIZE).unwrap();
        let mut seed = 0x1234_5678_9abc_def0u64;
        for page in 0..pages {
            let gpa = (page * PAGE_SIZE) as u64;
            if page % 3 == 0 {
                continue; // zero page
            }
            if page % 3 == 1 {
                mem.write_slice(gpa, &[(page % 251) as u8 + 1; PAGE_SIZE]).unwrap();
            } else {
                let mut buf = vec![0u8; PAGE_SIZE];
                for chunk in buf.chunks_exact_mut(8) {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    chunk.copy_from_slice(&seed.to_le_bytes());
                }
                mem.write_slice(gpa, &buf).unwrap();
            }
        }
        let original: Vec<u8> = {
            let mut v = vec![0u8; pages * PAGE_SIZE];
            mem.read_slice(0, &mut v).unwrap();
            v
        };

        let snap = mem.capture_sparse_snapshot();
        assert_eq!(snap.non_zero_page_count(), pages - pages.div_ceil(3));
        assert!(
            snap.resident_bytes() < snap.uncompressed_bytes() * 6 / 10,
            "compressible pages should shrink: {} of {} bytes",
            snap.resident_bytes(),
            snap.uncompressed_bytes()
        );

        // Scribble over every page, then restore all of them through the dirty bitmap.
        for page in 0..pages {
            mem.write_u64((page * PAGE_SIZE + 8) as u64, 0xFFFF_0000_FFFF_0000).unwrap();
        }
        let bitmap = vec![u64::MAX; pages.div_ceil(64)];
        assert_eq!(mem.restore_dirty_pages(&snap, &bitmap).unwrap(), pages);
        let mut restored = vec![0u8; pages * PAGE_SIZE];
        mem.read_slice(0, &mut restored).unwrap();
        assert!(restored == original, "restored RAM differs from the snapshot");
        assert!(mem.pages_differing_from(&snap).is_empty());
    }

    #[test]
    fn inserted_pages_round_trip_and_zero_pages_are_dropped() {
        let mut snap = RamSnapshot::empty(8 * PAGE_SIZE);
        snap.insert_page(2, &[7u8; PAGE_SIZE]);
        snap.insert_page(5, &[0u8; PAGE_SIZE]);
        assert_eq!(snap.non_zero_page_count(), 1);
        assert_eq!(snap.non_zero_page_indices().collect::<Vec<_>>(), vec![2]);
        let mut out = [1u8; PAGE_SIZE];
        snap.read_page(2, &mut out).unwrap();
        assert!(out.iter().all(|&b| b == 7));
        snap.read_page(5, &mut out).unwrap();
        assert!(out.iter().all(|&b| b == 0));
        snap.insert_page(2, &[0u8; PAGE_SIZE]);
        assert_eq!(snap.non_zero_page_count(), 0);
    }

    #[test]
    fn multi_word_dirty_bitmap_restores_high_page_indices() {
        let mem = GuestMemory::new(200 * PAGE_SIZE).unwrap();
        mem.write_u32(150 * PAGE_SIZE as u64, 0xAABB_CCDD).unwrap();
        let snap = mem.capture_sparse_snapshot();
        mem.write_u32(150 * PAGE_SIZE as u64, 0x1111_1111).unwrap();
        mem.write_u32(199 * PAGE_SIZE as u64, 0x2222_2222).unwrap();
        let mut bm = vec![0u64; 4];
        bm[150 / 64] |= 1u64 << (150 % 64);
        bm[199 / 64] |= 1u64 << (199 % 64);
        let n = mem.restore_dirty_pages(&snap, &bm).unwrap();
        assert_eq!(n, 2);
        assert_eq!(mem.read_u32(150 * PAGE_SIZE as u64).unwrap(), 0xAABB_CCDD);
        assert_eq!(mem.read_u32(199 * PAGE_SIZE as u64).unwrap(), 0);
    }

    #[test]
    fn zero_fill_slice_clears_range_and_tracks_dirty_pages() {
        let mem = GuestMemory::new(8 * PAGE_SIZE).unwrap();
        mem.write_slice(PAGE_SIZE as u64, &[0xFFu8; PAGE_SIZE]).unwrap();
        mem.clear_host_dirty();
        mem.write_slice(PAGE_SIZE as u64, &[0u8; PAGE_SIZE]).unwrap();
        let mut bm = vec![0u64; 1];
        mem.merge_and_clear_host_dirty(&mut bm);
        assert_ne!(bm[0] & (1u64 << 1), 0);
        assert_eq!(mem.read_u64(PAGE_SIZE as u64).unwrap(), 0);
    }

    #[test]
    fn layout_virtio_slots_and_irqs_are_monotonic_and_aligned() {
        for slot in 0..16u32 {
            let addr = layout::virtio_mmio_addr(slot);
            assert_eq!(addr % layout::VIRTIO_MMIO_STRIDE, 0);
            assert!(addr >= layout::VIRTIO_MMIO_BASE);
            let irq = layout::virtio_mmio_irq(slot);
            assert_eq!(irq, layout::VIRTIO_MMIO_IRQ_BASE + slot);
        }
    }

    #[test]
    fn host_dirty_bitmap_clears_on_merge() {
        let mem = GuestMemory::new(8 * PAGE_SIZE).unwrap();
        mem.clear_host_dirty();
        mem.write_u8(3 * PAGE_SIZE as u64, 42).unwrap();
        let mut b1 = vec![0u64; 1];
        mem.merge_and_clear_host_dirty(&mut b1);
        assert_ne!(b1[0] & (1u64 << 3), 0);
        let mut b2 = vec![0u64; 1];
        mem.merge_and_clear_host_dirty(&mut b2);
        assert_eq!(b2[0], 0);
    }

    #[test]
    fn memory_is_written_as_a_snapshot_without_a_copy() {
        let mem = GuestMemory::with_mib(32).unwrap();
        // More pages than one worker takes, some that cannot be compressed.
        for page in (0..mem.page_count()).filter(|p| p % 3 != 0) {
            let noise: Vec<u8> = (0..PAGE_SIZE as u32).map(|i| (i.wrapping_mul(page as u32 + 7919) >> 5) as u8).collect();
            let bytes = if page % 2 == 0 { noise } else { vec![page as u8 | 1; PAGE_SIZE] };
            mem.write_slice((page * PAGE_SIZE) as u64, &bytes).unwrap();
        }
        let mut file = std::io::Cursor::new(b"before".to_vec());
        file.set_position(6);
        mem.write_lz4_stream(&mem.non_zero_pages(), &mut file).unwrap();
        assert_eq!(file.position(), file.get_ref().len() as u64);
        let snapshot = RamSnapshot::read_lz4_stream(&mut &file.get_ref()[6..]).unwrap();
        assert!(mem.pages_differing_from(&snapshot).is_empty());
        assert_eq!(snapshot.non_zero_page_count(), mem.capture_sparse_snapshot().non_zero_page_count());

        let empty = GuestMemory::with_mib(1).unwrap();
        let mut file = std::io::Cursor::new(Vec::new());
        empty.write_lz4_stream(&empty.non_zero_pages(), &mut file).unwrap();
        assert_eq!(RamSnapshot::read_lz4_stream(&mut file.get_ref().as_slice()).unwrap().non_zero_page_count(), 0);
    }

    #[test]
    fn ram_snapshot_lz4_stream_roundtrips_and_rejects_corrupt_entries() {
        let mem = GuestMemory::new(32 * PAGE_SIZE).unwrap();
        mem.write_slice(PAGE_SIZE as u64, &[0xAB; PAGE_SIZE]).unwrap();
        let mut pseudo = [0u8; PAGE_SIZE];
        for (i, b) in pseudo.iter_mut().enumerate() {
            *b = ((i * 73 + 19) & 0xFF) as u8;
        }
        mem.write_slice(17 * PAGE_SIZE as u64, &pseudo).unwrap();

        let snap = mem.capture_sparse_snapshot();
        let mut wire = Vec::new();
        snap.write_lz4_stream(&mut wire).unwrap();

        let restored = RamSnapshot::read_lz4_stream(&mut wire.as_slice()).unwrap();
        assert_eq!(restored.total_size(), snap.total_size());
        assert_eq!(restored.non_zero_page_count(), 2);
        let mut out = [0u8; PAGE_SIZE];
        restored.read_page(1, &mut out).unwrap();
        assert_eq!(out, [0xAB; PAGE_SIZE]);
        restored.read_page(17, &mut out).unwrap();
        assert_eq!(out, pseudo);
        restored.read_page(0, &mut out).unwrap();
        assert_eq!(out, [0u8; PAGE_SIZE]);

        // Corrupt the first page entry's index beyond total_size / PAGE_SIZE -> must error cleanly.
        let mut corrupt = wire.clone();
        corrupt[24..28].copy_from_slice(&999u32.to_le_bytes());
        assert!(RamSnapshot::read_lz4_stream(&mut corrupt.as_slice()).is_err());

        // Corrupt entry length > PAGE_SIZE -> must error cleanly.
        let mut bad_len = wire;
        bad_len[36..40].copy_from_slice(&((PAGE_SIZE as u32) + 1).to_le_bytes());
        assert!(RamSnapshot::read_lz4_stream(&mut bad_len.as_slice()).is_err());
    }

    #[test]
    fn snapshots_in_a_file_restore_without_being_loaded() {
        let pages = 5000;
        let mem = GuestMemory::new(pages * PAGE_SIZE).unwrap();
        for page in (0..pages).filter(|p| p % 3 != 0) {
            // Half of the pages compress badly.
            let noise = |i: usize| if page % 2 == 0 { (i * i * page >> 7) as u8 } else { page as u8 | 1 };
            let data: Vec<u8> = (0..PAGE_SIZE).map(noise).collect();
            mem.write_slice((page * PAGE_SIZE) as u64, &data).unwrap();
        }
        let path = std::env::temp_dir().join(format!("ordovm-mem-{}.snap", std::process::id()));
        let mut bytes = b"other data first".to_vec();
        mem.capture_sparse_snapshot().write_lz4_stream(&mut bytes).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let open = || {
            let mut file = std::io::BufReader::new(File::open(&path).unwrap());
            std::io::Read::read_exact(&mut file, &mut [0; 16]).unwrap();
            RamSnapshot::open_lz4_stream(file)
        };

        let snap = open().unwrap();
        assert_eq!(snap.resident_bytes(), pages * std::mem::size_of::<PageEntry>());
        assert!(mem.pages_differing_from(&snap).is_empty());
        // Another memory that was written to, but never by a guest.
        let other = GuestMemory::new(pages * PAGE_SIZE).unwrap();
        other.write_u64(0, 1).unwrap();
        other.restore_full_snapshot(&snap, true).unwrap();
        assert!(other.pages_differing_from(&snap).is_empty());
        for page in 0..pages {
            other.write_u64((page * PAGE_SIZE) as u64, 7).unwrap();
        }
        assert_eq!(other.restore_dirty_pages(&snap, &vec![u64::MAX; pages.div_ceil(64)]).unwrap(), pages);
        assert!(other.pages_differing_from(&snap).is_empty());
        let mut again = b"other data first".to_vec();
        snap.write_lz4_stream(&mut again).unwrap();
        assert!(again == bytes);

        // Once the record of host writes was dropped, every page is checked.
        other.write_u64(0, 9).unwrap();
        other.clear_host_dirty();
        other.restore_full_snapshot(&snap, true).unwrap();
        assert!(other.pages_differing_from(&snap).is_empty());

        drop(snap);
        std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(open().is_err());
        std::fs::remove_file(&path).unwrap();
    }
}
