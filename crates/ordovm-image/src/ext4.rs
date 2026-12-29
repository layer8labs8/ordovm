//! An empty ext4 file system, for systems that bring no `mkfs.ext4` of their own.
//!
//! Everything else is left to Linux, which can also make it larger while it is in use: the
//! descriptors of the groups are spread over the disk (`meta_bg`), so there is room for more.

use sha2::{Digest, Sha256};
use std::io::{self, Seek, SeekFrom, Write};

const BLOCK: u64 = 4096;
const BLOCKS_PER_GROUP: u64 = 8 * BLOCK;
const INODE_SIZE: u64 = 256;
/// One file for every 16 KB, as `mkfs.ext4` does it.
const INODES_PER_GROUP: u64 = 8192;
const INODE_TABLE: u64 = INODES_PER_GROUP * INODE_SIZE / BLOCK;
const DESCRIPTOR: usize = 32;
/// Groups whose descriptors fill a block.
const META_GROUP: u64 = BLOCK / DESCRIPTOR as u64;
/// A last group that is smaller than this is left out.
const SMALLEST_GROUP: u64 = INODE_TABLE + 256;
pub const SMALLEST_DISK: u64 = 16 << 20;

const ROOT: u32 = 2;
const JOURNAL: u32 = 8;
/// The first one that does not belong to the file system itself.
const LOST_FOUND: u32 = 11;

const DIRECTORY: u16 = 0o040_000;
const FILE: u16 = 0o100_000;

struct Layout {
    blocks: u64,
    groups: u64,
}

impl Layout {
    fn new(bytes: u64) -> Self {
        let mut blocks = (bytes / BLOCK).min(u32::MAX.into());
        if blocks > BLOCKS_PER_GROUP && blocks % BLOCKS_PER_GROUP < SMALLEST_GROUP {
            blocks -= blocks % BLOCKS_PER_GROUP;
        }
        Self { blocks, groups: blocks.div_ceil(BLOCKS_PER_GROUP) }
    }

    fn blocks_in(&self, group: u64) -> u64 {
        (self.blocks - group * BLOCKS_PER_GROUP).min(BLOCKS_PER_GROUP)
    }

    /// The first two groups and the last one of every meta group have its descriptors.
    fn has_descriptors(group: u64) -> bool {
        matches!(group % META_GROUP, 0 | 1) || group % META_GROUP == META_GROUP - 1
    }

    /// The bitmap of the blocks; that of the inodes and their table follow.
    fn block_bitmap(group: u64) -> u64 {
        let copies = u64::from(has_superblock(group)) + u64::from(Self::has_descriptors(group));
        group * BLOCKS_PER_GROUP + copies
    }

    /// What follows the tables of a group.
    fn data(group: u64) -> u64 {
        Self::block_bitmap(group) + 2 + INODE_TABLE
    }

    fn journal(&self) -> u64 {
        match self.blocks {
            0..32_768 => 1024,
            32_768..262_144 => 4096,
            262_144..524_288 => 8192,
            _ => 16_384,
        }
    }
}

/// The first group, the second one, and powers of 3, 5 and 7 have a copy of the superblock.
pub(crate) fn has_superblock(group: u64) -> bool {
    let power_of = |base: u64| {
        let mut power = base;
        while power < group {
            power *= base;
        }
        power == group
    };
    group <= 1 || [3, 5, 7].into_iter().any(power_of)
}

fn put16(to: &mut [u8], at: usize, value: u16) {
    to[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(to: &mut [u8], at: usize, value: u32) {
    to[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// Write an empty file system of `bytes` to `disk`, which must read as zeros so far. `seed` is
/// something that no other disk has.
pub fn format(disk: &mut (impl Write + Seek), bytes: u64, seed: &[u8], now: u32) -> io::Result<()> {
    if bytes < SMALLEST_DISK {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the disk is too small for a file system"));
    }
    let layout = Layout::new(bytes);
    let journal = layout.journal();
    // The first group also has a block for each of the two directories, and the journal.
    let root_block = Layout::data(0);
    let journal_block = root_block + 2;
    let used_in = |group: u64| {
        let files = if group == 0 { 2 + journal } else { 0 };
        Layout::data(group) - group * BLOCKS_PER_GROUP + files
    };
    let free: u64 = (0..layout.groups).map(|g| layout.blocks_in(g) - used_in(g)).sum();
    let mut write = |block: u64, data: &[u8]| {
        disk.seek(SeekFrom::Start(block * BLOCK))?;
        disk.write_all(data)
    };
    let block = || vec![0u8; BLOCK as usize];

    let mut descriptors = vec![0u8; (layout.groups.div_ceil(META_GROUP) * BLOCK) as usize];
    for group in 0..layout.groups {
        let (bitmap, inodes_used) = (Layout::block_bitmap(group), if group == 0 { LOST_FOUND } else { 0 });
        let d = &mut descriptors[group as usize * DESCRIPTOR..][..DESCRIPTOR];
        put32(d, 0, bitmap as u32);
        put32(d, 4, bitmap as u32 + 1);
        put32(d, 8, bitmap as u32 + 2);
        put16(d, 12, (layout.blocks_in(group) - used_in(group)) as u16);
        put16(d, 14, INODES_PER_GROUP as u16 - inodes_used as u16);
        put16(d, 16, if group == 0 { 2 } else { 0 });

        // What lies beyond the end counts as used.
        let mut used = block();
        set_bits(&mut used, 0, used_in(group));
        set_bits(&mut used, layout.blocks_in(group), BLOCKS_PER_GROUP);
        write(bitmap, &used)?;
        let mut used = block();
        set_bits(&mut used, 0, inodes_used.into());
        set_bits(&mut used, INODES_PER_GROUP, BLOCKS_PER_GROUP);
        write(bitmap + 1, &used)?;
    }

    let id: [u8; 32] = Sha256::digest(seed).into();
    let mut uuid: [u8; 16] = id[..16].try_into().expect("16 bytes");
    // A random one, in the words of the standard.
    uuid[6] = uuid[6] & 0x0F | 0x40;
    uuid[8] = uuid[8] & 0x3F | 0x80;

    let mut inodes = block();
    let mut inode = |number: u32, mode: u16, links: u16, first: u64, blocks: u64| {
        let i = &mut inodes[(number as usize - 1) * INODE_SIZE as usize..][..INODE_SIZE as usize];
        put16(i, 0, mode);
        put32(i, 4, (blocks * BLOCK) as u32);
        for time in [8, 12, 16, 144] {
            put32(i, time, now);
        }
        put16(i, 26, links);
        put32(i, 28, (blocks * BLOCK / 512) as u32);
        // One extent, in the inode itself.
        put32(i, 32, 0x8_0000);
        put16(i, 40, 0xF30A);
        put16(i, 42, 1);
        put16(i, 44, 4);
        put16(i, 56, blocks as u16);
        put32(i, 60, first as u32);
        put16(i, 128, 32);
        i[40..100].to_vec()
    };
    inode(ROOT, DIRECTORY | 0o755, 3, root_block, 1);
    inode(LOST_FOUND, DIRECTORY | 0o700, 2, root_block + 1, 1);
    let journal_map = inode(JOURNAL, FILE | 0o600, 1, journal_block, journal);
    write(Layout::block_bitmap(0) + 2, &inodes)?;
    write(root_block, &directory(&[(ROOT, "."), (ROOT, ".."), (LOST_FOUND, "lost+found")]))?;
    write(root_block + 1, &directory(&[(LOST_FOUND, "."), (ROOT, "..")]))?;

    let mut log = block();
    // The journal is the only part with the highest byte first.
    for (at, value) in [(0, 0xC03B_3998), (4, 4), (12, BLOCK as u32), (16, journal as u32), (20, 1), (24, 1), (64, 1)] {
        log[at..at + 4].copy_from_slice(&u32::to_be_bytes(value));
    }
    log[48..64].copy_from_slice(&uuid);
    write(journal_block, &log)?;

    let mut s = vec![0u8; 1024];
    let inodes = layout.groups * INODES_PER_GROUP;
    for (at, value) in [
        (0, inodes as u32),
        (4, layout.blocks as u32),
        // Kept for root, so that a full disk does not stop the system.
        (8, (layout.blocks / 50) as u32),
        (12, free as u32),
        (16, inodes as u32 - LOST_FOUND),
        (24, 2),
        (28, 2),
        (32, BLOCKS_PER_GROUP as u32),
        (36, BLOCKS_PER_GROUP as u32),
        (40, INODES_PER_GROUP as u32),
        (48, now),
        (64, now),
        (76, 1),
        (84, LOST_FOUND),
        // has_journal, ext_attr, dir_index
        (92, 0x2C),
        // filetype, meta_bg, extents
        (96, 0x52),
        // sparse_super, large_file, huge_file, dir_nlink, extra_isize
        (100, 0x6B),
        (224, JOURNAL),
        // user_xattr, acl
        (256, 0x0C),
        (264, now),
        // Names are hashed as on every PC.
        (352, 1),
    ] {
        put32(&mut s, at, value);
    }
    for (at, value) in [(54, u16::MAX), (56, 0xEF53), (58, 1), (60, 1), (88, INODE_SIZE as u16), (348, 32), (350, 32)] {
        put16(&mut s, at, value);
    }
    s[104..120].copy_from_slice(&uuid);
    s[236..252].copy_from_slice(&id[16..]);
    // Hashes of names are `half_md4`, and there is a copy of where the journal is.
    s[252..254].copy_from_slice(&[1, 1]);
    s[268..328].copy_from_slice(&journal_map);
    put32(&mut s, 332, (journal * BLOCK) as u32);

    for group in 0..layout.groups {
        let start = group * BLOCKS_PER_GROUP;
        if has_superblock(group) {
            put16(&mut s, 90, group as u16);
            let mut first = block();
            let at = if group == 0 { 1024 } else { 0 };
            first[at..at + s.len()].copy_from_slice(&s);
            write(start, &first)?;
        }
        if Layout::has_descriptors(group) {
            let part = &descriptors[(group / META_GROUP * BLOCK) as usize..][..BLOCK as usize];
            write(start + u64::from(has_superblock(group)), part)?;
        }
    }
    disk.flush()
}

fn set_bits(map: &mut [u8], from: u64, to: u64) {
    for bit in from..to {
        map[bit as usize / 8] |= 1 << (bit % 8);
    }
}

/// The block of a directory with these entries, which are directories, too.
fn directory(entries: &[(u32, &str)]) -> Vec<u8> {
    let mut block = vec![0u8; BLOCK as usize];
    let mut at = 0;
    for (n, (inode, name)) in entries.iter().enumerate() {
        let last = n + 1 == entries.len();
        let length = if last { block.len() - at } else { (8 + name.len()).next_multiple_of(4) };
        put32(&mut block, at, *inode);
        put16(&mut block, at + 4, length as u16);
        block[at + 6] = name.len() as u8;
        block[at + 7] = 2;
        block[at + 8..][..name.len()].copy_from_slice(name.as_bytes());
        at += length;
    }
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn le32(data: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn every_block_is_free_or_used_once() {
        // One group; several with a cut last one; one whose last group is too small to be used.
        for bytes in [SMALLEST_DISK, 700 << 20, (256 << 20) + (1 << 20)] {
            let mut disk = Cursor::new(vec![0u8; bytes as usize]);
            format(&mut disk, bytes, b"a", 1).unwrap();
            let disk = disk.into_inner();
            let s = &disk[1024..2048];
            assert_eq!(u16::from_le_bytes([s[56], s[57]]), 0xEF53);
            let blocks = u64::from(le32(s, 4));
            assert!(blocks * BLOCK <= bytes);
            let groups = blocks.div_ceil(BLOCKS_PER_GROUP);
            let mut free = 0;
            for group in 0..groups {
                let d = &disk[BLOCK as usize + group as usize * DESCRIPTOR..];
                let bitmap = le32(d, 0) as usize * BLOCK as usize;
                let zeros: u32 = disk[bitmap..][..BLOCK as usize].iter().map(|b| b.count_zeros()).sum();
                assert_eq!(zeros, u32::from(u16::from_le_bytes([d[12], d[13]])), "group {group} of {bytes}");
                free += zeros;
            }
            assert_eq!(free, le32(s, 12));
        }
    }

    #[test]
    fn two_disks_have_different_names_and_a_tiny_one_is_refused() {
        let name = |seed: &[u8]| {
            let mut disk = Cursor::new(vec![0u8; SMALLEST_DISK as usize]);
            format(&mut disk, SMALLEST_DISK, seed, 1).unwrap();
            disk.into_inner()[1024 + 104..][..16].to_vec()
        };
        assert_ne!(name(b"a"), name(b"b"));
        assert!(format(&mut Cursor::new(vec![]), 1 << 20, b"a", 1).is_err());
    }
}
