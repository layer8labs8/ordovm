//! A disk in layers. The lowest one is an ordinary disk image. Each one above it holds only the
//! blocks that were written since it was added, with a map that tells which ones those are. Only
//! the top layer is ever written to, so what a disk held before can be found again.

use crate::virtio::blk::mark_sparse;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const BLOCK: u64 = 4096;
/// Parts of a map that are written at once.
const MAP_PAGE: usize = 4096;
const COPY_SIZE: usize = 1 << 20;

/// Where a layer is stored; the lowest one has no map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerFiles {
    pub image: PathBuf,
    pub map: Option<PathBuf>,
}

impl LayerFiles {
    /// An empty layer for a disk of `len` bytes.
    pub fn create(&self, len: u64) -> io::Result<()> {
        let image = File::create(&self.image)?;
        mark_sparse(&image)?;
        image.set_len(len)?;
        image.sync_all()?;
        if let Some(map) = &self.map {
            let mut map = File::create(map)?;
            map.write_all(&vec![0; map_len(len)])?;
            map.sync_all()?;
        }
        Ok(())
    }

    fn open(&self, writable: bool) -> io::Result<Layer> {
        let open = |path| OpenOptions::new().read(true).write(writable).open(path);
        let image = open(&self.image)?;
        let map = match &self.map {
            None => None,
            Some(path) => {
                let file = open(path)?;
                let mut bits = vec![0; map_len(image.metadata()?.len())];
                read_at(&file, &mut bits, 0)?;
                Some(Map { file, bits, changed: BTreeSet::new(), unsynced: false })
            }
        };
        Ok(Layer { image, path: self.image.clone(), map })
    }
}

fn map_len(disk: u64) -> usize {
    disk.div_ceil(BLOCK).div_ceil(8) as usize
}

struct Map {
    file: File,
    /// One bit for each block that is in the layer.
    bits: Vec<u8>,
    /// Pages of the map that are not in its file yet.
    changed: BTreeSet<usize>,
    /// The file has something that a power failure would still undo.
    unsynced: bool,
}

struct Layer {
    image: File,
    path: PathBuf,
    map: Option<Map>,
}

impl Layer {
    fn has(&self, block: u64) -> bool {
        self.map.as_ref().is_none_or(|map| map.bits[(block / 8) as usize] & (1 << (block % 8)) != 0)
    }

    fn is_empty(&self) -> bool {
        self.map.as_ref().is_some_and(|map| map.bits.iter().all(|&b| b == 0))
    }

    fn add(&mut self, blocks: Range<u64>) {
        let Some(map) = &mut self.map else { return };
        for block in blocks {
            let (byte, bit) = ((block / 8) as usize, 1 << (block % 8));
            if map.bits[byte] & bit == 0 {
                map.bits[byte] |= bit;
                map.changed.insert(byte / MAP_PAGE);
            }
        }
    }

    /// The map must never tell of blocks that did not reach the disk: then what was there before
    /// would be lost too. So it is written after them.
    fn sync(&mut self) -> io::Result<()> {
        self.image.sync_data()?;
        self.write_map(true)
    }

    fn write_map(&mut self, sync: bool) -> io::Result<()> {
        let Some(map) = &mut self.map else { return Ok(()) };
        map.unsynced |= !map.changed.is_empty();
        for &page in &map.changed {
            let start = page * MAP_PAGE;
            let end = (start + MAP_PAGE).min(map.bits.len());
            write_at(&map.file, &map.bits[start..end], start as u64)?;
        }
        map.changed.clear();
        if sync && map.unsynced {
            map.file.sync_data()?;
            map.unsynced = false;
        }
        Ok(())
    }
}

pub struct LayeredDisk {
    /// The top one first.
    layers: Vec<Layer>,
    len: u64,
    /// See [`LayeredDisk::sync_at_the_end`].
    at_the_end: bool,
}

impl LayeredDisk {
    /// Open the disk made of `files`, the top layer first. The others are only read.
    pub fn open(files: &[LayerFiles], writable: bool) -> io::Result<Self> {
        let layers = files.iter().enumerate().map(|(i, files)| files.open(writable && i == 0));
        let layers = layers.collect::<io::Result<Vec<_>>>()?;
        let len = layers.first().ok_or(io::ErrorKind::InvalidInput)?.image.metadata()?.len();
        for layer in &layers {
            if layer.image.metadata()?.len() != len {
                return Err(io::Error::other(format!("{} does not have the size of the disk", layer.path.display())));
            }
        }
        if layers.last().is_some_and(|lowest| lowest.map.is_some()) {
            return Err(io::Error::other("the lowest layer of the disk is missing"));
        }
        Ok(Self { layers, len, at_the_end: false })
    }

    /// An ordinary disk image.
    pub fn open_image(image: &Path, writable: bool) -> io::Result<Self> {
        Self::open(&[LayerFiles { image: image.into(), map: None }], writable)
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn check(&self, offset: u64, len: usize) -> io::Result<u64> {
        let end = offset.checked_add(len as u64).filter(|&end| end <= self.len);
        end.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "outside of the disk"))
    }

    /// The uppermost layer that has `block`.
    fn holder(&self, block: u64) -> usize {
        self.layers.iter().position(|layer| layer.has(block)).unwrap_or(self.layers.len() - 1)
    }

    pub fn read(&self, mut offset: u64, mut out: &mut [u8]) -> io::Result<()> {
        let end = self.check(offset, out.len())?;
        while offset < end {
            let block = offset / BLOCK;
            let holder = self.holder(block);
            let next = (block + 1..).find(|&b| b * BLOCK >= end || self.holder(b) != holder).unwrap_or(block + 1);
            let (part, rest) = out.split_at_mut(((next * BLOCK).min(end) - offset) as usize);
            read_at(&self.layers[holder].image, part, offset)?;
            offset += part.len() as u64;
            out = rest;
        }
        Ok(())
    }

    pub fn write(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        let end = self.check(offset, data.len())?;
        if data.is_empty() {
            return Ok(());
        }
        let blocks = offset / BLOCK..end.div_ceil(BLOCK);
        // What stays of the first and the last block has to come along into the layer.
        let (mut from, mut to) = (offset, end);
        if !self.layers[0].has(blocks.start) {
            from = blocks.start * BLOCK;
        }
        if !self.layers[0].has(blocks.end - 1) {
            to = (blocks.end * BLOCK).min(self.len);
        }
        if (from, to) == (offset, end) {
            write_at(&self.layers[0].image, data, offset)?;
        } else {
            let mut whole = vec![0; (to - from) as usize];
            let (before, after) = ((offset - from) as usize, (end - from) as usize);
            self.read(from, &mut whole[..before])?;
            whole[before..after].copy_from_slice(data);
            self.read(end, &mut whole[after..])?;
            write_at(&self.layers[0].image, &whole, from)?;
        }
        self.layers[0].add(blocks);
        Ok(())
    }

    /// Returns when everything written so far would survive a power failure.
    pub fn sync(&mut self) -> io::Result<()> {
        self.layers[0].sync()
    }

    /// From now on, [`LayeredDisk::flush`] does not wait for the disk of this computer: an installer
    /// asks for that after every file, and would begin again after a power failure anyway.
    /// Everything is synced when the disk is closed.
    pub fn sync_at_the_end(&mut self) {
        self.at_the_end = true;
    }

    /// What a guest asks for to be safe from a power failure.
    pub fn flush(&mut self) -> io::Result<()> {
        // Windows knows of all that is written, also if this program ends in the middle of it.
        if self.at_the_end { self.layers[0].write_map(false) } else { self.sync() }
    }

    /// When the content was last changed. A new layer does not change it until it is written to.
    pub fn modified(&self) -> io::Result<SystemTime> {
        let written = self.layers.iter().find(|layer| !layer.is_empty());
        written.or(self.layers.last()).ok_or(io::ErrorKind::InvalidData)?.image.metadata()?.modified()
    }

    /// Write the content to `to`, as an ordinary disk image without its empty parts.
    /// `progress` gets how many bytes are done, and all.
    pub fn copy_to(&self, to: &Path, progress: &mut dyn FnMut(u64, u64)) -> io::Result<()> {
        LayerFiles { image: to.into(), map: None }.create(self.len)?;
        let output = OpenOptions::new().write(true).open(to)?;
        let mut buffer = vec![0; COPY_SIZE];
        let lowest = &self.layers[self.layers.len() - 1];
        // What is written, but still on its way to the disk, may look like a hole.
        if let Ok(file) = OpenOptions::new().write(true).open(&lowest.path) {
            file.sync_all()?;
        }
        let mut written = 0..0;
        for offset in (0..self.len).step_by(COPY_SIZE) {
            let part = &mut buffer[..COPY_SIZE.min((self.len - offset) as usize)];
            let end = offset + part.len() as u64;
            if written.end <= offset {
                written = next_written(&lowest.image, offset..self.len);
            }
            let above = &self.layers[..self.layers.len() - 1];
            if written.start >= end && !above.iter().any(|layer| (offset / BLOCK..end.div_ceil(BLOCK)).any(|b| layer.has(b))) {
                progress(end, self.len);
                continue;
            }
            self.read(offset, part)?;
            if part.iter().any(|&b| b != 0) {
                write_at(&output, part, offset)?;
            }
            progress(end, self.len);
        }
        output.sync_all()?;
        output.set_modified(self.modified()?)
    }
}

impl Drop for LayeredDisk {
    fn drop(&mut self) {
        if self.layers[0].map.as_ref().is_some_and(|map| !map.changed.is_empty()) {
            if let Err(e) = self.sync() {
                tracing::warn!("the last changes of a disk are lost: {e}");
            }
        } else if self.at_the_end {
            // That may take a while, and nobody has to wait for it.
            let top = &self.layers[0];
            let files = [Some(&top.image), top.map.as_ref().map(|map| &map.file)].into_iter().flatten().map(File::try_clone);
            let files: Vec<_> = files.flatten().collect();
            std::thread::spawn(move || files.iter().for_each(|file| drop(file.sync_data())));
        }
    }
}

/// The first part of `within` that is not a hole in the file; all of it if the system does not tell.
#[cfg(windows)]
fn next_written(file: &File, within: Range<u64>) -> Range<u64> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    const FSCTL_QUERY_ALLOCATED_RANGES: u32 = 0x0009_40CF;
    const ERROR_MORE_DATA: i32 = 234;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            device: *mut c_void,
            code: u32,
            input: *const c_void,
            input_len: u32,
            output: *mut c_void,
            output_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }
    // Start and length.
    let asked = [within.start, within.end - within.start];
    let (mut found, mut returned) = ([0u64; 2], 0u32);
    let size = size_of_val(&asked) as u32;
    // SAFETY: a valid file, and buffers of the lengths that are given.
    let ok = unsafe {
        let (input, output) = (asked.as_ptr().cast(), found.as_mut_ptr().cast());
        DeviceIoControl(file.as_raw_handle().cast(), FSCTL_QUERY_ALLOCATED_RANGES, input, size, output, size, &mut returned, std::ptr::null_mut())
    };
    match (ok != 0 || io::Error::last_os_error().raw_os_error() == Some(ERROR_MORE_DATA), returned) {
        (true, 0) => within.end..within.end,
        (true, _) => found[0]..found[0] + found[1],
        (false, _) => within,
    }
}

#[cfg(not(windows))]
fn next_written(_file: &File, within: Range<u64>) -> Range<u64> {
    within
}

/// Put everything that `upper` holds into `lower`, which is right below it. The disk looks the
/// same at any moment meanwhile, and afterwards without `upper` as well.
pub fn merge_down(upper: &LayerFiles, lower: &LayerFiles) -> io::Result<()> {
    let upper = upper.open(false)?;
    let mut lower = lower.open(true)?;
    if upper.is_empty() {
        return Ok(());
    }
    let len = upper.image.metadata()?.len();
    let (count, most) = (len.div_ceil(BLOCK), COPY_SIZE as u64 / BLOCK);
    let mut buffer = vec![0; COPY_SIZE];
    let mut block = 0;
    while block < count {
        if !upper.has(block) {
            block += 1;
            continue;
        }
        let end = (block + 1..count.min(block + most)).find(|&b| !upper.has(b)).unwrap_or(count.min(block + most));
        let part = &mut buffer[..((end * BLOCK).min(len) - block * BLOCK) as usize];
        read_at(&upper.image, part, block * BLOCK)?;
        write_at(&lower.image, part, block * BLOCK)?;
        lower.add(block..end);
        block = end;
    }
    lower.sync()?;
    // Saved states know their disk by this time.
    lower.image.set_modified(upper.image.metadata()?.modified()?)
}

#[cfg(windows)]
fn read_at(file: &File, mut out: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !out.is_empty() {
        match file.seek_read(out, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => (out, offset) = (&mut out[n..], offset + n as u64),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_at(file: &File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        match file.seek_write(data, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => (data, offset) = (&data[n..], offset + n as u64),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn read_at(file: &File, out: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, out, offset)
}

#[cfg(not(windows))]
fn write_at(file: &File, data: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: usize = 10 * 4096 + 512;

    struct Setup(PathBuf);

    impl Setup {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ordovm-layers-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn layer(&self, id: u32) -> LayerFiles {
            let map = (id > 0).then(|| self.0.join(format!("{id}.map")));
            let files = LayerFiles { image: self.0.join(format!("{id}.img")), map };
            if !files.image.exists() {
                files.create(LEN as u64).unwrap();
            }
            files
        }

        /// The layers `ids`, the top one first.
        fn open(&self, ids: &[u32]) -> LayeredDisk {
            LayeredDisk::open(&ids.iter().map(|&id| self.layer(id)).collect::<Vec<_>>(), true).unwrap()
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn content(disk: &LayeredDisk) -> Vec<u8> {
        let mut all = vec![0; LEN];
        disk.read(0, &mut all).unwrap();
        all
    }

    /// Writes of all kinds, the same ones into `disk` and `expected`.
    fn write_some(disk: &mut LayeredDisk, expected: &mut [u8], seed: usize) {
        for i in 0..12 {
            let n = seed * 31 + i * 17;
            let (start, len) = (n * 7919 % 80 * 512, (n % 21 + 1) * 512);
            let end = (start + len).min(LEN);
            let data: Vec<u8> = (start..end).map(|at| (at / 512 + n) as u8 | 1).collect();
            disk.write(start as u64, &data).unwrap();
            expected[start..end].copy_from_slice(&data);
        }
    }

    #[test]
    fn every_layer_keeps_what_the_disk_was() {
        let t = Setup::new("keep");
        let mut now = vec![0; LEN];
        let mut before = Vec::new();
        for top in 0..5u32 {
            let ids: Vec<u32> = (0..=top).rev().collect();
            let mut disk = t.open(&ids);
            assert_eq!(content(&disk), now);
            write_some(&mut disk, &mut now, top as usize + 1);
            assert_eq!(content(&disk), now);
            before.push(now.clone());
        }
        for top in 0..5u32 {
            let ids: Vec<u32> = (0..=top).rev().collect();
            assert_eq!(content(&t.open(&ids)), before[top as usize], "layer {top}");
        }
        // Without the third one, the others are as they were.
        merge_down(&t.layer(3), &t.layer(2)).unwrap();
        assert_eq!(content(&t.open(&[2, 1, 0])), before[3]);
        assert_eq!(content(&t.open(&[4, 2, 1, 0])), before[4]);
        merge_down(&t.layer(1), &t.layer(0)).unwrap();
        assert_eq!(content(&t.open(&[4, 2, 0])), before[4]);
        assert_eq!(content(&t.open(&[0])), before[1]);

        let copy = t.0.join("copy.img");
        t.open(&[4, 2, 0]).copy_to(&copy, &mut |_, _| {}).unwrap();
        assert_eq!(std::fs::read(copy).unwrap(), before[4]);
    }

    #[test]
    fn an_installer_does_not_wait_for_the_disk() {
        let t = Setup::new("at-the-end");
        let mut now = vec![0; LEN];
        write_some(&mut t.open(&[0]), &mut now, 1);
        let mut disk = t.open(&[1, 0]);
        disk.sync_at_the_end();
        write_some(&mut disk, &mut now, 2);
        disk.flush().unwrap();
        // As if this program had ended here.
        assert_eq!(content(&t.open(&[1, 0])), now);
        write_some(&mut disk, &mut now, 3);
        drop(disk);
        assert_eq!(content(&t.open(&[1, 0])), now);
    }

    #[test]
    fn a_copy_has_everything_between_the_holes() {
        const MIB: u64 = 1 << 20;
        let t = Setup::new("holes");
        let (image, copy) = (t.0.join("large.img"), t.0.join("large-copy.img"));
        LayerFiles { image: image.clone(), map: None }.create(300 * MIB + 4096).unwrap();
        let top = LayerFiles { image: t.0.join("large-top.img"), map: Some(t.0.join("large-top.map")) };
        top.create(300 * MIB + 4096).unwrap();
        let places = [5 * MIB - 512, 70 * MIB, 70 * MIB + 4096, 200 * MIB, 300 * MIB + 3584];
        let mut disk = LayeredDisk::open_image(&image, true).unwrap();
        for at in places {
            disk.write(at, &[7; 512]).unwrap();
        }
        drop(disk);
        let mut disk = LayeredDisk::open(&[top, LayerFiles { image, map: None }], true).unwrap();
        disk.write(120 * MIB, &[8; 512]).unwrap();
        let mut last = 0;
        disk.copy_to(&copy, &mut |done, _| last = done).unwrap();
        assert_eq!(last, disk.len());
        let copy = std::fs::read(copy).unwrap();
        assert_eq!(copy.len() as u64, disk.len());
        for at in places {
            assert_eq!(copy[at as usize..][..512], [7; 512], "at {at}");
        }
        assert_eq!(copy[120 * MIB as usize..][..512], [8; 512]);
        assert_eq!(copy.iter().filter(|&&b| b != 0).count(), (places.len() + 1) * 512);
    }

    #[test]
    fn writes_that_were_not_synced_do_not_hide_what_was_there() {
        let t = Setup::new("power");
        t.open(&[0]).write(0, &[1; LEN]).unwrap();
        let mut disk = t.open(&[1, 0]);
        disk.write(4096, &[2; 4096]).unwrap();
        disk.sync().unwrap();
        disk.write(8192, &[3; 4096]).unwrap();
        let after = content(&t.open(&[1, 0]));
        assert_eq!((after[4096], after[8192]), (2, 1));
        drop(disk);
        assert_eq!(content(&t.open(&[1, 0]))[8192], 3);
    }

    #[test]
    fn the_time_of_the_last_change_belongs_to_the_content() {
        let t = Setup::new("time");
        t.open(&[0]).write(0, &[1; 512]).unwrap();
        let first = t.open(&[0]).modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        let mut disk = t.open(&[1, 0]);
        assert_eq!(disk.modified().unwrap(), first);
        disk.write(0, &[2; 512]).unwrap();
        disk.sync().unwrap();
        let second = disk.modified().unwrap();
        assert!(second > first);
        drop(disk);
        assert_eq!(t.open(&[2, 1, 0]).modified().unwrap(), second);
        std::thread::sleep(std::time::Duration::from_millis(30));
        merge_down(&t.layer(1), &t.layer(0)).unwrap();
        assert_eq!(t.open(&[2, 0]).modified().unwrap(), second);
    }

    #[test]
    fn nothing_is_read_or_written_outside_of_the_disk() {
        let t = Setup::new("outside");
        let mut disk = t.open(&[1, 0]);
        assert!(disk.read(LEN as u64 - 512, &mut [0; 1024]).is_err());
        assert!(disk.write(LEN as u64, &[0; 512]).is_err());
        assert!(disk.write(u64::MAX, &[0; 512]).is_err());
        disk.write(LEN as u64 - 512, &[7; 512]).unwrap();
        assert_eq!(content(&disk)[LEN - 1], 7);
        assert!(LayeredDisk::open(&[t.layer(1)], false).is_err());
    }
}
