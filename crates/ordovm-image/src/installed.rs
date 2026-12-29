//! How a Linux that was installed from an ISO file is started: its kernel, its initrd and what
//! it is told are read from its disk, as a boot loader would do it. That takes ext4, which is
//! what installers choose for `/boot`; everything else on the disk is the business of Linux.

use crate::ImageError;
use crate::iso9660::IsoImage;
use std::io::{Read, Seek, SeekFrom};

/// More than any kernel or initrd has.
const MAX_FILE: u64 = 1 << 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootFiles {
    pub kernel: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
}

/// What to start from `disk`; `None` if there is no system on it, or none that is understood.
pub fn boot_files(disk: &mut (impl Read + Seek)) -> Result<Option<BootFiles>, ImageError> {
    for start in partitions(disk)? {
        let Ok(mut files) = Ext4::open(disk, start) else { continue };
        if let Some(entry) = files.boot_entry() {
            return files.load(&entry).map(Some);
        }
    }
    Ok(None)
}

/// Whether what starts from an ISO file wants a screen and a mouse: a graphical installer, or a
/// whole desktop with one in it.
pub fn wants_a_screen(iso: &IsoImage<impl Read + Seek>) -> bool {
    let of_one = ["casper/", "live/", "liveos/", "images/install.img"];
    iso.entries().iter().map(|e| e.path.to_ascii_lowercase()).any(|path| {
        let path = path.trim_start_matches('/');
        path.contains("/gtk/") || of_one.iter().any(|start| path.starts_with(start))
    })
}

/// For a system that runs from an ISO file. It would otherwise bring lists up to date that are
/// forgotten when it ends, and read the whole file to compare its sums; that took two minutes of
/// the time in which its desktop starts. And at its end it would ask to take the medium out, which
/// is seen in the text console only.
const FROM_AN_ISO: &str = "systemd.condition_needs_update=no systemd.mask=casper-md5check.service noprompt";

fn from_an_iso(options: &str) -> String {
    let mut words = vec![FROM_AN_ISO];
    // Unless its disk is fast, Fedora covers its desktop with a page for the login when the picture
    // that it starts with goes away. So there is what it does instead of the picture.
    let fedora = options.contains("rd.live.image");
    if fedora {
        words.push("plymouth.enable=0 systemd.show_status=1");
    }
    words.extend(options.split(' ').filter(|w| !(fedora && *w == "rhgb")));
    words.join(" ")
}

/// The installer on an ISO file: what its boot loader would start. Where there are two of them,
/// it is the graphical one if there is a `screen`.
pub fn installer(iso: &mut IsoImage<impl Read + Seek>, screen: bool) -> Result<Option<BootFiles>, ImageError> {
    let configs: Vec<String> = iso
        .entries()
        .iter()
        .filter(|e| !e.is_dir && e.size < 1 << 20)
        .map(|e| e.path.clone())
        .filter(|path| {
            let path = path.to_ascii_lowercase();
            path.ends_with("grub.cfg") || path.ends_with("syslinux.cfg") || path.ends_with("isolinux.cfg")
        })
        .collect();
    let has = |iso: &IsoImage<_>, path: &str| {
        let path = path.trim_start_matches('/');
        iso.entries().iter().any(|e| !e.is_dir && e.path.eq_ignore_ascii_case(path))
    };
    let graphical = |e: &Entry| e.initrd.as_ref().is_some_and(|initrd| initrd.contains("/gtk/"));
    let mut found = Vec::new();
    for path in configs {
        let config = String::from_utf8_lossy(&iso.read_file(&path)?).into_owned();
        let entries = if path.to_ascii_lowercase().ends_with("grub.cfg") {
            grub_entries(&config)
        } else {
            syslinux_entry(&config).into_iter().collect()
        };
        found.extend(entries.into_iter().filter(|e| has(iso, &e.kernel) && e.initrd.as_ref().is_some_and(|i| has(iso, i))));
    }
    found.retain(|e| screen || !graphical(e));
    let best = found.iter().position(graphical).unwrap_or(0);
    if let Some(entry) = found.into_iter().nth(best) {
        let cmdline = if wants_a_screen(iso) { from_an_iso(&entry.options) } else { entry.options };
        return Ok(Some(BootFiles {
            kernel: iso.read_file(&entry.kernel)?,
            initrd: entry.initrd.as_ref().map(|path| iso.read_file(path)).transpose()?,
            cmdline,
        }));
    }
    let found = iso.detect_boot_assets();
    let (Some(kernel), Some(initrd)) = (found.kernel_path, found.initrd_path) else { return Ok(None) };
    Ok(Some(BootFiles { kernel: iso.read_file(&kernel)?, initrd: Some(iso.read_file(&initrd)?), cmdline: String::new() }))
}

/// `cmdline` with the text console of the machine instead of a screen, so that everything is said
/// and asked there.
pub fn on_text_console(cmdline: &str) -> String {
    let of_a_screen = ["quiet", "rhgb", "splash", "vga=", "console=", "---"];
    let words = cmdline.split_whitespace().filter(|w| !of_a_screen.iter().any(|s| w == s || s.ends_with('=') && w.starts_with(s)));
    words.chain(["console=ttyS0,115200", "no_timer_check", "panic=-1"]).collect::<Vec<_>>().join(" ")
}

/// `cmdline` for a machine with a screen. The text console is there as well, for a login and for
/// what the kernel says.
pub fn on_screen(cmdline: &str) -> String {
    let fits = |w: &&str| !matches!(*w, "--" | "---") && !w.starts_with("vga=") && !w.starts_with("console=");
    // What comes after the line is what an installer gives to the system that it installs.
    let (first, later) = cmdline.split_once(" --- ").map_or((cmdline, None), |(first, later)| (first, Some(later)));
    // The last console is where the system itself speaks. Its picture is shown in spite of the first.
    let ours = ["console=ttyS0,115200", "console=tty0", "plymouth.ignore-serial-consoles", "no_timer_check", "panic=-1"];
    let mut words: Vec<_> = first.split_whitespace().filter(fits).chain(ours).collect();
    if let Some(later) = later {
        words.push("---");
        words.extend(later.split_whitespace().filter(fits));
    }
    words.join(" ")
}

/// Where the partitions begin, in bytes; the disk itself may be one, too.
fn partitions(disk: &mut (impl Read + Seek)) -> Result<Vec<u64>, ImageError> {
    const SECTOR: u64 = 512;
    let mut first = [0u8; 1024];
    disk.seek(SeekFrom::Start(0))?;
    disk.read_exact(&mut first)?;
    let mut starts = Vec::new();
    if &first[512..520] == b"EFI PART" {
        let (table, count, size) = (le64(&first, 512 + 72), le32(&first, 512 + 80).min(256), le32(&first, 512 + 84));
        let mut entries = vec![0u8; count as usize * size.clamp(128, 4096) as usize];
        disk.seek(SeekFrom::Start(table.saturating_mul(SECTOR)))?;
        disk.read_exact(&mut entries)?;
        let used = entries.chunks_exact(size.clamp(128, 4096) as usize).filter(|e| e[..16] != [0; 16]);
        starts.extend(used.map(|e| le64(e, 32)));
    } else if first[510..512] == [0x55, 0xAA] {
        let entry = |n: usize| &first[446 + 16 * n..][..16];
        for part in (0..4).map(entry).filter(|e| e[4] != 0) {
            let start = u64::from(le32(part, 8));
            // An extended partition is a chain of more of them.
            if !matches!(part[4], 0x05 | 0x0F | 0x85) {
                starts.push(start);
                continue;
            }
            let mut next = 0;
            for _ in 0..16 {
                let mut table = [0u8; 512];
                disk.seek(SeekFrom::Start((start + next) * SECTOR))?;
                disk.read_exact(&mut table)?;
                if table[510..512] != [0x55, 0xAA] {
                    break;
                }
                starts.push(start + next + u64::from(le32(&table, 446 + 8)));
                next = u64::from(le32(&table, 446 + 16 + 8));
                if next == 0 {
                    break;
                }
            }
        }
    }
    let mut starts: Vec<u64> = starts.into_iter().map(|sector| sector.saturating_mul(SECTOR)).collect();
    starts.push(0);
    Ok(starts)
}

/// What a boot loader offers first.
#[derive(Debug, Default, PartialEq, Eq)]
struct Entry {
    kernel: String,
    initrd: Option<String>,
    options: String,
}

/// The systems in a `grub.cfg`, the usual one first.
fn grub_entries(config: &str) -> Vec<Entry> {
    // `($root)/boot/linux` is on the disk where the file is, too.
    let path = |word: &str| word.split_once(')').filter(|(disk, _)| disk.starts_with('(')).map_or(word, |(_, path)| path).to_string();
    let mut entries: Vec<Entry> = Vec::new();
    // Between the kernel and the end of its entry.
    let mut open = false;
    for line in config.lines().map(str::trim) {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("linux" | "linux16" | "linuxefi") => {
                let Some(kernel) = words.next() else { continue };
                // What a variable of GRUB would say is about its own screen.
                let options: Vec<&str> = words.filter(|w| !w.contains('$')).collect();
                entries.push(Entry { kernel: path(kernel), initrd: None, options: options.join(" ") });
                open = true;
            }
            Some("initrd" | "initrd16" | "initrdefi") if open => {
                // More than one: the first ones are often only for the processor.
                entries.last_mut().expect("an open one").initrd = words.last().map(path);
            }
            Some("}") => open = false,
            _ => {}
        }
    }
    entries
}

fn grub_entry(config: &str) -> Option<Entry> {
    grub_entries(config).into_iter().next()
}

/// The usual system in a file of SYSLINUX.
fn syslinux_entry(config: &str) -> Option<Entry> {
    let mut entries: Vec<(String, Entry)> = Vec::new();
    let mut usual = None;
    for line in config.lines().map(str::trim) {
        let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim().to_string();
        match (word.to_ascii_uppercase().as_str(), entries.last_mut()) {
            ("DEFAULT", _) => usual = Some(rest),
            ("LABEL", _) => entries.push((rest, Entry::default())),
            ("LINUX" | "KERNEL", Some((_, e))) => e.kernel = rest,
            ("INITRD", Some((_, e))) => e.initrd = rest.split(',').next_back().map(String::from),
            ("APPEND", Some((_, e))) => {
                let initrd = rest.split_whitespace().find_map(|w| w.strip_prefix("initrd="));
                e.initrd = e.initrd.take().or_else(|| initrd.and_then(|i| i.split(',').next_back()).map(String::from));
                e.options = rest.split_whitespace().filter(|w| !w.starts_with("initrd=")).collect::<Vec<_>>().join(" ");
            }
            _ => {}
        }
    }
    entries.retain(|(_, e)| !e.kernel.is_empty() && !e.kernel.ends_with(".c32"));
    let at = entries.iter().position(|(name, _)| Some(name) == usual.as_ref()).unwrap_or(0);
    entries.into_iter().nth(at).map(|(_, entry)| entry)
}

/// One system in the words of the Boot Loader Specification, which Fedora uses.
fn loader_entry(config: &str) -> Option<Entry> {
    let mut entry = Entry::default();
    for line in config.lines() {
        let Some((word, rest)) = line.trim().split_once(char::is_whitespace) else { continue };
        match word {
            "linux" => entry.kernel = rest.trim().into(),
            "initrd" => entry.initrd = rest.split_whitespace().find(|w| !w.contains('$')).map(String::from),
            "options" => entry.options = rest.split_whitespace().filter(|w| !w.contains('$')).collect::<Vec<_>>().join(" "),
            _ => {}
        }
    }
    (!entry.kernel.is_empty()).then_some(entry)
}

/// So that 6.10 comes after 6.9.
fn version_key(name: &str) -> Vec<(u64, String)> {
    let mut parts = Vec::new();
    for part in name.split(|c: char| !c.is_ascii_alphanumeric()) {
        let digits = part.bytes().take_while(u8::is_ascii_digit).count();
        parts.push((part[..digits].parse().unwrap_or(0), part[digits..].to_string()));
    }
    parts
}

fn le16(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

fn le32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn le64(data: &[u8], at: usize) -> u64 {
    u64::from(le32(data, at)) | u64::from(le32(data, at + 4)) << 32
}

fn broken(what: &str) -> ImageError {
    ImageError::Archive(format!("the file system on the disk is damaged: {what}"))
}

const ROOT: u32 = 2;
const DIRECTORY: u16 = 0o040_000;
const LINK: u16 = 0o120_000;

/// An ext4 file system that is only read.
struct Ext4<'a, D> {
    disk: &'a mut D,
    start: u64,
    block: u64,
    first_block: u64,
    blocks_per_group: u64,
    inodes_per_group: u32,
    inode_size: u64,
    descriptor: u64,
    /// Blocks of descriptors from this one on are in the groups that they describe.
    first_meta: u64,
}

struct Inode {
    mode: u16,
    size: u64,
    flags: u32,
    map: [u8; 60],
}

impl<'a, D: Read + Seek> Ext4<'a, D> {
    fn open(disk: &'a mut D, start: u64) -> Result<Self, ImageError> {
        let mut s = [0u8; 1024];
        disk.seek(SeekFrom::Start(start + 1024))?;
        disk.read_exact(&mut s)?;
        let (log_block, incompatible) = (le32(&s, 24), le32(&s, 96));
        let per_group = (le32(&s, 32), le32(&s, 40));
        if le16(&s, 56) != 0xEF53 || log_block > 6 || per_group.0 == 0 || per_group.1 == 0 {
            return Err(broken("no ext4"));
        }
        let block = 1024 << log_block;
        let wide = incompatible & 0x80 != 0;
        let meta = incompatible & 0x10 != 0;
        Ok(Self {
            disk,
            start,
            block,
            first_block: le32(&s, 20).into(),
            blocks_per_group: per_group.0.into(),
            inodes_per_group: per_group.1,
            inode_size: u64::from(le16(&s, 88)).clamp(128, block),
            descriptor: if wide { u64::from(le16(&s, 254)).clamp(32, 1024) } else { 32 },
            first_meta: if meta { le32(&s, 260).into() } else { u64::MAX },
        })
    }

    fn read_at(&mut self, offset: u64, length: usize) -> Result<Vec<u8>, ImageError> {
        let mut data = vec![0u8; length];
        self.disk.seek(SeekFrom::Start(self.start.saturating_add(offset)))?;
        self.disk.read_exact(&mut data)?;
        Ok(data)
    }

    fn inode(&mut self, number: u32) -> Result<Inode, ImageError> {
        let number = number.checked_sub(1).ok_or_else(|| broken("inode 0"))?;
        let group = u64::from(number / self.inodes_per_group);
        let per_block = self.block / self.descriptor;
        let table = group / per_block;
        let descriptors = if table < self.first_meta {
            self.first_block + 1 + table
        } else {
            let first = table * per_block;
            self.first_block + first.saturating_mul(self.blocks_per_group).min(1 << 48) + u64::from(crate::ext4::has_superblock(first))
        };
        let descriptors = descriptors.saturating_mul(self.block).saturating_add(group % per_block * self.descriptor);
        let d = self.read_at(descriptors, self.descriptor as usize)?;
        let high = if d.len() >= 64 { u64::from(le32(&d, 40)) << 32 } else { 0 };
        let inodes = u64::from(le32(&d, 8)) | high;
        let at = inodes.saturating_mul(self.block).saturating_add(u64::from(number % self.inodes_per_group) * self.inode_size);
        let i = self.read_at(at, 128)?;
        Ok(Inode {
            mode: le16(&i, 0) & 0o170_000,
            size: u64::from(le32(&i, 4)) | u64::from(le32(&i, 108)) << 32,
            flags: le32(&i, 32),
            map: i[40..100].try_into().expect("60 bytes"),
        })
    }

    fn contents(&mut self, inode: &Inode) -> Result<Vec<u8>, ImageError> {
        // A short link is in the inode itself.
        if inode.mode == LINK && inode.size < 60 {
            return Ok(inode.map[..inode.size as usize].to_vec());
        }
        if inode.size > MAX_FILE {
            return Err(broken("a file that is far too large"));
        }
        if inode.flags & 0x8_0000 == 0 {
            return Err(ImageError::Archive("the disk has a file system older than ext4".into()));
        }
        let mut data = vec![0u8; inode.size as usize];
        self.extents(&inode.map, &mut data, 5, &mut 4096)?;
        Ok(data)
    }

    /// Read what the part `node` of a tree of extents describes, which has at most `more` parts
    /// below: a damaged one could go round in circles.
    fn extents(&mut self, node: &[u8], data: &mut [u8], levels: u32, more: &mut u32) -> Result<(), ImageError> {
        let (count, depth) = (le16(node, 2) as usize, le16(node, 6));
        if le16(node, 0) != 0xF30A || levels == 0 || node.len() < 12 * (count + 1) {
            return Err(broken("extents"));
        }
        for e in node[12..].chunks_exact(12).take(count) {
            if depth > 0 {
                *more = more.checked_sub(1).ok_or_else(|| broken("extents"))?;
                let below = u64::from(le32(e, 4)) | u64::from(le16(e, 8)) << 32;
                let below = self.read_at(below.saturating_mul(self.block), self.block as usize)?;
                self.extents(&below, data, levels - 1, more)?;
                continue;
            }
            // Longer ones are reserved, and read as zeros.
            let length = u64::from(le16(e, 4));
            if length > 32_768 {
                continue;
            }
            let to = u64::from(le32(e, 0)) * self.block;
            let from = (u64::from(le32(e, 8)) | u64::from(le16(e, 6)) << 32).saturating_mul(self.block);
            let Some(part) = data.get_mut(to as usize..) else { continue };
            let length = part.len().min((length * self.block) as usize);
            part[..length].copy_from_slice(&self.read_at(from, length)?);
        }
        Ok(())
    }

    fn entries(&mut self, dir: &Inode) -> Result<Vec<(String, u32)>, ImageError> {
        let data = self.contents(dir)?;
        let mut entries = Vec::new();
        for block in data.chunks_exact(self.block as usize) {
            let mut at = 0;
            while at + 8 <= block.len() {
                let (inode, length, name) = (le32(block, at), le16(block, at + 4) as usize, block[at + 6] as usize);
                if length < 8 || at + 8 + name > block.len() {
                    break;
                }
                if inode != 0 {
                    entries.push((String::from_utf8_lossy(&block[at + 8..][..name]).into_owned(), inode));
                }
                at += length;
            }
        }
        Ok(entries)
    }

    /// The file or directory at `path`, through links.
    fn find(&mut self, path: &str) -> Result<Option<Inode>, ImageError> {
        let mut rest: Vec<String> = path.split('/').rev().map(String::from).collect();
        let mut above = vec![ROOT];
        let mut links = 0;
        while let Some(name) = rest.pop() {
            match name.as_str() {
                "" | "." => continue,
                ".." => {
                    if above.len() > 1 {
                        above.pop();
                    }
                    continue;
                }
                _ => {}
            }
            let dir = self.inode(*above.last().expect("the root"))?;
            if dir.mode != DIRECTORY {
                return Ok(None);
            }
            let Some((_, number)) = self.entries(&dir)?.into_iter().find(|(n, _)| *n == name) else { return Ok(None) };
            let inode = self.inode(number)?;
            if inode.mode != LINK {
                above.push(number);
                continue;
            }
            links += 1;
            if links > 16 {
                return Ok(None);
            }
            let target = String::from_utf8_lossy(&self.contents(&inode)?).into_owned();
            if target.starts_with('/') {
                above.truncate(1);
            }
            rest.extend(target.split('/').rev().map(String::from));
        }
        self.inode(*above.last().expect("the root")).map(Some)
    }

    fn read(&mut self, path: &str) -> Option<Vec<u8>> {
        let inode = self.find(path).ok()??;
        self.contents(&inode).ok()
    }

    /// `/boot` may be a partition of its own, or a directory of this one.
    fn boot_entry(&mut self) -> Option<Entry> {
        for boot in ["/boot", ""] {
            if let Some(entry) = self.newest_loader_entry(&format!("{boot}/loader/entries")) {
                return Some(entry);
            }
            for (file, parse) in [
                ("grub/grub.cfg", grub_entry as fn(&str) -> Option<Entry>),
                ("grub2/grub.cfg", grub_entry),
                ("extlinux.conf", syslinux_entry),
                ("extlinux/extlinux.conf", syslinux_entry),
            ] {
                let Some(config) = self.read(&format!("{boot}/{file}")) else { continue };
                let Some(mut entry) = parse(&String::from_utf8_lossy(&config)) else { continue };
                // SYSLINUX looks for files next to its own.
                for path in std::iter::once(&mut entry.kernel).chain(entry.initrd.as_mut()) {
                    if !path.starts_with('/') {
                        *path = format!("{boot}/{path}");
                    }
                }
                return Some(entry);
            }
        }
        None
    }

    fn newest_loader_entry(&mut self, dir: &str) -> Option<Entry> {
        let inode = self.find(dir).ok()??;
        let names = self.entries(&inode).ok()?.into_iter().map(|(name, _)| name);
        let mut names: Vec<String> = names.filter(|n| n.ends_with(".conf") && !n.contains("rescue")).collect();
        names.sort_by_key(|name| version_key(name));
        let config = self.read(&format!("{dir}/{}", names.last()?))?;
        loader_entry(&String::from_utf8_lossy(&config))
    }

    fn load(&mut self, entry: &Entry) -> Result<BootFiles, ImageError> {
        let mut read = |path: &String| {
            // On a partition of its own, `/boot` is not part of the name there.
            self.read(path)
                .or_else(|| self.read(path.strip_prefix("/boot")?))
                .ok_or_else(|| ImageError::Archive(format!("{path} is not on the disk")))
        };
        Ok(BootFiles {
            kernel: read(&entry.kernel)?,
            initrd: entry.initrd.as_ref().map(&mut read).transpose()?,
            cmdline: entry.options.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn boot_loaders_say_what_they_start() {
        let debian = "set default=\"0\"\nmenuentry 'Debian GNU/Linux' --class debian {\n\tsearch --no-floppy\n\
                      \techo 'Loading Linux ...'\n\tlinux\t/boot/vmlinuz-6.12.63+deb13-amd64 root=UUID=ab-c ro  quiet $vt_handoff\n\
                      \techo 'x'\n\tinitrd\t/boot/initrd.img-6.12.63+deb13-amd64\n}\nmenuentry 'old' {\n\tlinux /boot/old root=x\n}\n";
        let found = grub_entry(debian).unwrap();
        assert_eq!(found.kernel, "/boot/vmlinuz-6.12.63+deb13-amd64");
        assert_eq!(found.initrd.as_deref(), Some("/boot/initrd.img-6.12.63+deb13-amd64"));
        assert_eq!(found.options, "root=UUID=ab-c ro quiet");

        let alpine = "DEFAULT menu.c32\nPROMPT 0\nMENU TITLE Alpine\nLABEL virt\n  MENU LABEL Linux virt\n  LINUX vmlinuz-virt\n\
                      \x20 INITRD initramfs-virt\n  APPEND root=UUID=1 modules=sd-mod,ext4 quiet rootfstype=ext4\n";
        let found = syslinux_entry(alpine).unwrap();
        assert_eq!((found.kernel.as_str(), found.initrd.as_deref()), ("vmlinuz-virt", Some("initramfs-virt")));
        assert!(found.options.starts_with("root=UUID=1 modules"));

        let fedora = "title Fedora Linux\nversion 6.17.1\nlinux /vmlinuz-6.17.1\ninitrd /initramfs-6.17.1.img $tuned_initrd\n\
                      options root=UUID=2 ro rhgb quiet $tuned_params\n";
        let found = loader_entry(fedora).unwrap();
        assert_eq!((found.initrd.as_deref(), found.options.as_str()), (Some("/initramfs-6.17.1.img"), "root=UUID=2 ro rhgb quiet"));
        assert_eq!(grub_entry("set timeout=5\n"), None);
        assert_eq!(syslinux_entry(""), None);

        // Ways of saying it that are found on ISO files.
        let found = grub_entry("menuentry a {\n linux ($root)/boot/loader/linux root=live:CDLABEL=F\n initrd ($root)/boot/loader/initrd\n}\n");
        let found = found.unwrap();
        assert_eq!((found.kernel.as_str(), found.initrd.as_deref()), ("/boot/loader/linux", Some("/boot/loader/initrd")));
        let found = syslinux_entry("label live\n kernel /casper/vmlinuz\n append boot=casper initrd=/casper/initrd.lz quiet --\n").unwrap();
        assert_eq!((found.initrd.as_deref(), found.options.as_str()), (Some("/casper/initrd.lz"), "boot=casper quiet --"));
    }

    #[test]
    fn installers_get_the_text_console() {
        assert_eq!(on_text_console("vga=788 --- quiet"), "console=ttyS0,115200 no_timer_check panic=-1");
        let alpine = on_text_console("modules=loop,squashfs quiet console=tty0 console=ttyS0,115200");
        assert_eq!(alpine, "modules=loop,squashfs console=ttyS0,115200 no_timer_check panic=-1");
        let debian = "menuentry Graphical {\n linux /a/vmlinuz vga=788 --- quiet\n initrd /a/gtk/initrd.gz\n}\n\
                      menuentry Install {\n linux /a/vmlinuz --- quiet\n initrd /a/initrd.gz\n}\n";
        let initrds: Vec<_> = grub_entries(debian).into_iter().filter_map(|e| e.initrd).collect();
        assert_eq!(initrds, ["/a/gtk/initrd.gz", "/a/initrd.gz"]);
    }

    /// An ISO file with these files, whose directories are only in their names.
    fn iso(files: &[(&str, &str)]) -> IsoImage<Cursor<Vec<u8>>> {
        const SECTOR: usize = 2048;
        let mut disc = vec![0u8; (18 + files.len()) * SECTOR];
        let record = |name: &str, sector: usize, length: usize, kind: u8| {
            let mut r = vec![0u8; 33 + name.len() + (name.len() + 1) % 2];
            (r[0], r[25], r[32]) = (r.len() as u8, kind, name.len() as u8);
            r[2..6].copy_from_slice(&(sector as u32).to_le_bytes());
            r[10..14].copy_from_slice(&(length as u32).to_le_bytes());
            r[33..33 + name.len()].copy_from_slice(name.as_bytes());
            r
        };
        let names = files.iter().enumerate().flat_map(|(n, (name, text))| record(name, 18 + n, text.len(), 0));
        let names: Vec<u8> = names.collect();
        disc[17 * SECTOR..][..names.len()].copy_from_slice(&names);
        disc[16 * SECTOR..][..6].copy_from_slice(b"\x01CD001");
        disc[16 * SECTOR + 156..][..34].copy_from_slice(&record("\0", 17, SECTOR, 2));
        for (n, (_, text)) in files.iter().enumerate() {
            disc[(18 + n) * SECTOR..][..text.len()].copy_from_slice(text.as_bytes());
        }
        IsoImage::from_reader(Cursor::new(disc)).unwrap()
    }

    #[test]
    fn a_screen_gets_the_graphical_installer() {
        let menu = "menuentry a {\n linux /a/linux --- quiet\n initrd /a/first\n}\n\
                    menuentry b {\n linux /a/linux vga=788 --- quiet\n initrd /a/gtk/first\n}\n";
        let mut debian = iso(&[("grub.cfg", menu), ("a/linux", "kernel"), ("a/first", "text"), ("a/gtk/first", "windows")]);
        assert!(wants_a_screen(&debian));
        let mut started = |screen| installer(&mut debian, screen).unwrap().unwrap();
        assert_eq!((started(false).initrd.unwrap(), started(true).initrd.unwrap()), (b"text".to_vec(), b"windows".to_vec()));
        let end = "console=ttyS0,115200 console=tty0 plymouth.ignore-serial-consoles no_timer_check panic=-1";
        assert_eq!(on_screen(&started(true).cmdline), format!("{FROM_AN_ISO} {end} --- quiet"));

        // One that is a whole desktop starts in the same way with and without a screen.
        let menu = "menuentry a {\n linux /casper/linux boot=casper quiet splash --\n initrd /casper/first\n}\n";
        let mut mint = iso(&[("grub.cfg", menu), ("casper/linux", "kernel"), ("casper/first", "windows")]);
        assert!(wants_a_screen(&mint));
        let found = installer(&mut mint, true).unwrap().unwrap();
        assert_eq!(on_screen(&found.cmdline), format!("{FROM_AN_ISO} boot=casper quiet splash {end}"));
        let started = from_an_iso("quiet rhgb root=live:CDLABEL=F rd.live.image");
        assert_eq!(started, format!("{FROM_AN_ISO} plymouth.enable=0 systemd.show_status=1 quiet root=live:CDLABEL=F rd.live.image"));
        assert!(installer(&mut mint, false).unwrap().is_some() && !wants_a_screen(&iso(&[("boot/linux", "kernel")])));
    }

    #[test]
    fn newer_versions_come_last() {
        let mut names = ["a-6.10.2.conf", "a-6.9.11.conf", "a-6.10.10.conf"];
        names.sort_by_key(|name| version_key(name));
        assert_eq!(names, ["a-6.9.11.conf", "a-6.10.2.conf", "a-6.10.10.conf"]);
    }

    #[test]
    fn partitions_are_found() {
        // In the old table, with one in an extended partition.
        let mut disk = vec![0u8; 4096 * 512];
        let mut part = |sector: usize, n: usize, kind: u8, start: u32| {
            let e = sector * 512 + 446 + 16 * n;
            disk[e + 4] = kind;
            disk[e + 8..e + 12].copy_from_slice(&start.to_le_bytes());
            disk[sector * 512 + 510..][..2].copy_from_slice(&[0x55, 0xAA]);
        };
        part(0, 0, 0x83, 64);
        part(0, 1, 0x05, 1000);
        part(1000, 0, 0x83, 8);
        assert_eq!(partitions(&mut Cursor::new(&disk)).unwrap(), [64 * 512, 1008 * 512, 0]);

        let mut disk = vec![0u8; 64 * 512];
        disk[512..520].copy_from_slice(b"EFI PART");
        disk[512 + 72] = 2;
        disk[512 + 80] = 4;
        disk[512 + 84] = 128;
        disk[2 * 512 + 128] = 1;
        disk[2 * 512 + 128 + 33] = 8;
        assert_eq!(partitions(&mut Cursor::new(&disk)).unwrap(), [2048 * 512, 0]);
    }

    #[test]
    fn an_empty_or_broken_disk_has_no_system() {
        assert_eq!(boot_files(&mut Cursor::new(vec![0u8; 1 << 20])).unwrap(), None);
        let mut disk = Cursor::new(vec![0u8; crate::ext4::SMALLEST_DISK as usize]);
        crate::ext4::format(&mut disk, crate::ext4::SMALLEST_DISK, b"x", 1).unwrap();
        let mut fs = Ext4::open(&mut disk, 0).unwrap();
        let root = fs.inode(ROOT).unwrap();
        let names: Vec<String> = fs.entries(&root).unwrap().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, [".", "..", "lost+found"]);
        assert!(fs.find("/lost+found/../lost+found").unwrap().is_some_and(|i| i.mode == DIRECTORY));
        assert!(fs.find("/boot/x").unwrap().is_none());
        assert_eq!(boot_files(&mut disk).unwrap(), None);
        // Whatever is in it, it must not end the program.
        let mut disk = disk.into_inner();
        for at in (1024..20_480).step_by(7) {
            disk[at] ^= 0xFF;
        }
        disk[1024 + 56..1024 + 58].copy_from_slice(&[0x53, 0xEF]);
        disk[1024 + 24..1024 + 28].copy_from_slice(&[2, 0, 0, 0]);
        let _ = boot_files(&mut Cursor::new(disk));
    }
}
