//! 100% Pure-Rust ISO-9660 (ECMA-119) + Rock Ridge (`NM`) CD/DVD `.iso` Reader.
//!
//! Enables OrdoVM to inspect any Linux or Android-x86 `.iso` image and automatically locate
//! and extract bootable kernels (`vmlinuz` / `kernel`), `initrd` / `initramfs`, and SquashFS
//! rootfs payloads without any external C libraries or host OS tools.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const SECTOR_SIZE: u64 = 2048;

/// Metadata for a single file or directory discovered inside an ISO-9660 image.
#[derive(Debug, Clone)]
pub struct IsoEntry {
    pub path: String,
    pub extent_lba: u32,
    pub size: u32,
    pub is_dir: bool,
}

/// Automatically detected Linux / Android boot assets inside an `.iso` image.
#[derive(Debug, Clone, Default)]
pub struct IsoBootAssets {
    pub volume_id: String,
    pub total_files: usize,
    pub kernel_path: Option<String>,
    pub initrd_path: Option<String>,
    pub squashfs_path: Option<String>,
    pub is_android_x86: bool,
    pub is_windows_iso: bool,
}

/// Pure-Rust ISO-9660 image reader backed by any `Read + Seek` stream (file or in-memory cursor).
pub struct IsoImage<R: Read + Seek> {
    reader: R,
    pub volume_id: String,
    block_size: u64,
    entries: Vec<IsoEntry>,
}

impl IsoImage<File> {
    pub fn open(path: &Path) -> io::Result<Self> {
        let f = File::open(path)?;
        Self::from_reader(f)
    }
}

impl<R: Read + Seek> IsoImage<R> {
    pub fn from_reader(mut reader: R) -> io::Result<Self> {
        // Scan volume descriptors starting at sector 16 (`0x8000`) for Primary Volume Descriptor (type 1).
        let mut pvd = [0u8; 2048];
        let mut found = false;
        for sector in 16u64..32 {
            reader.seek(SeekFrom::Start(sector * SECTOR_SIZE))?;
            if reader.read_exact(&mut pvd).is_err() {
                break;
            }
            if &pvd[1..6] != b"CD001" {
                break;
            }
            if pvd[0] == 1 {
                found = true;
                break;
            }
            if pvd[0] == 255 {
                break;
            }
        }
        if !found {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a valid ISO-9660 image (missing CD001 Primary Volume Descriptor)",
            ));
        }

        let volume_id = String::from_utf8_lossy(&pvd[40..72])
            .trim_matches(|c: char| c == '\0' || c.is_whitespace())
            .to_string();
        let raw_bs = u16::from_le_bytes([pvd[128], pvd[129]]) as u64;
        let block_size = if raw_bs >= 512 && raw_bs.is_power_of_two() {
            raw_bs
        } else {
            SECTOR_SIZE
        };

        // Root directory record sits at bytes 156..190 of the Primary Volume Descriptor.
        let root_lba = u32::from_le_bytes(pvd[158..162].try_into().unwrap());
        let root_len = u32::from_le_bytes(pvd[166..170].try_into().unwrap());

        let mut img = Self {
            reader,
            volume_id,
            block_size,
            entries: Vec::new(),
        };
        img.walk_dir(root_lba, root_len, "", 0)?;
        Ok(img)
    }

    fn walk_dir(&mut self, lba: u32, len: u32, prefix: &str, depth: usize) -> io::Result<()> {
        if depth > 12 || len == 0 || len > 16 * 1024 * 1024 {
            return Ok(());
        }
        let mut dir_buf = vec![0u8; len as usize];
        self.reader.seek(SeekFrom::Start((lba as u64) * self.block_size))?;
        self.reader.read_exact(&mut dir_buf)?;

        let mut subdirs: Vec<(u32, u32, String)> = Vec::new();
        let mut off = 0usize;
        let bs = self.block_size as usize;

        while off < dir_buf.len() {
            let rec_len = dir_buf[off] as usize;
            if rec_len == 0 {
                // Advance to the start of the next logical block.
                let next_blk = ((off / bs) + 1) * bs;
                if next_blk <= off || next_blk >= dir_buf.len() {
                    break;
                }
                off = next_blk;
                continue;
            }
            if off + rec_len > dir_buf.len() || rec_len < 34 {
                break;
            }
            let rec = &dir_buf[off..off + rec_len];
            off += rec_len;

            let extent_lba = u32::from_le_bytes(rec[2..6].try_into().unwrap());
            let data_len = u32::from_le_bytes(rec[10..14].try_into().unwrap());
            let flags = rec[25];
            let is_dir = (flags & 0x02) != 0;
            let name_len = rec[32] as usize;
            if 33 + name_len > rec.len() {
                continue;
            }
            let raw_name = &rec[33..33 + name_len];
            // Skip `.` (`0x00`) and `..` (`0x01`)
            if raw_name == [0] || raw_name == [1] {
                continue;
            }

            // Parse Rock Ridge `NM` (Alternate Name) from System Use area if present.
            let su_start = 33 + name_len + usize::from(name_len % 2 == 0);
            let name = parse_rock_ridge_nm(&rec[su_start.min(rec.len())..])
                .unwrap_or_else(|| clean_iso_name(raw_name));
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }

            let full_path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };

            self.entries.push(IsoEntry {
                path: full_path.clone(),
                extent_lba,
                size: data_len,
                is_dir,
            });

            if is_dir && extent_lba != lba {
                subdirs.push((extent_lba, data_len, full_path));
            }
        }

        for (sub_lba, sub_len, sub_path) in subdirs {
            let _ = self.walk_dir(sub_lba, sub_len, &sub_path, depth + 1);
        }
        Ok(())
    }

    pub fn entries(&self) -> &[IsoEntry] {
        &self.entries
    }

    /// Read a file inside the `.iso` by case-insensitive path (e.g., `"boot/vmlinuz"`).
    pub fn read_file(&mut self, path: &str) -> io::Result<Vec<u8>> {
        let needle = path.trim_start_matches('/').to_ascii_lowercase();
        let entry = self
            .entries
            .iter()
            .find(|e| !e.is_dir && e.path.to_ascii_lowercase() == needle)
            .cloned()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("ISO entry not found: {path}"))
            })?;

        let mut buf = vec![0u8; entry.size as usize];
        self.reader
            .seek(SeekFrom::Start((entry.extent_lba as u64) * self.block_size))?;
        self.reader.read_exact(&mut buf)?;
        Ok(buf)
    }

    /// Extract a file inside the `.iso` directly to a host path using streamed chunks (low RAM).
    pub fn extract_file_to(&mut self, iso_path: &str, dest: &Path) -> io::Result<u64> {
        let needle = iso_path.trim_start_matches('/').to_ascii_lowercase();
        let entry = self
            .entries
            .iter()
            .find(|e| !e.is_dir && e.path.to_ascii_lowercase() == needle)
            .cloned()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("ISO entry not found: {iso_path}"),
                )
            })?;

        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.reader
            .seek(SeekFrom::Start((entry.extent_lba as u64) * self.block_size))?;
        let mut out = File::create(dest)?;
        let mut remaining = entry.size as u64;
        let mut chunk = vec![0u8; 64 * 1024];
        while remaining > 0 {
            let take = (remaining as usize).min(chunk.len());
            self.reader.read_exact(&mut chunk[..take])?;
            io::Write::write_all(&mut out, &chunk[..take])?;
            remaining -= take as u64;
        }
        Ok(entry.size as u64)
    }

    /// Inspect all files in the `.iso` and detect Linux/Android kernel, initrd, and SquashFS payloads.
    pub fn detect_boot_assets(&self) -> IsoBootAssets {
        let mut assets = IsoBootAssets {
            volume_id: self.volume_id.clone(),
            total_files: self.entries.iter().filter(|e| !e.is_dir).count(),
            ..Default::default()
        };

        for e in self.entries.iter().filter(|e| !e.is_dir) {
            let lower = e.path.to_ascii_lowercase();
            let base = lower.rsplit('/').next().unwrap_or(&lower);

            if lower.contains("sources/install.wim")
                || lower.contains("sources/install.esd")
                || lower.contains("sources/boot.wim")
            {
                assets.is_windows_iso = true;
            }
            if base == "system.sfs" || base == "ramdisk.img" || lower.contains("android") {
                assets.is_android_x86 = true;
            }

            if assets.kernel_path.is_none()
                && (base.starts_with("vmlinuz")
                    || base == "kernel"
                    || base == "bzimage"
                    || base == "linux")
                && e.size > 512 * 1024
            {
                assets.kernel_path = Some(e.path.clone());
            }
            if assets.initrd_path.is_none()
                && (base.starts_with("initrd") || base.starts_with("initramfs"))
                && e.size > 64 * 1024
            {
                assets.initrd_path = Some(e.path.clone());
            }
            if assets.squashfs_path.is_none()
                && (base.ends_with(".squashfs") || base.ends_with(".sfs"))
                && e.size > 1024 * 1024
            {
                assets.squashfs_path = Some(e.path.clone());
            }
        }
        assets
    }
}

fn clean_iso_name(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    let no_ver = s.split(';').next().unwrap_or(&s);
    no_ver.trim_end_matches('.').to_string()
}

fn parse_rock_ridge_nm(su: &[u8]) -> Option<String> {
    let mut name = String::new();
    let mut off = 0usize;
    while off + 4 <= su.len() {
        let sig = &su[off..off + 2];
        let len = su[off + 2] as usize;
        if len < 4 || off + len > su.len() {
            break;
        }
        if sig == b"NM" && len >= 5 {
            let flags = su[off + 4];
            if (flags & 0x06) == 0 {
                // Normal name segment (not CURRENT/PARENT)
                name.push_str(&String::from_utf8_lossy(&su[off + 5..off + len]));
            }
        }
        off += len;
    }
    if name.is_empty() { None } else { Some(name) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_dir_record(lba: u32, size: u32, is_dir: bool, iso_name: &[u8], rr_name: Option<&str>) -> Vec<u8> {
        let mut rec = vec![0u8; 33 + iso_name.len()];
        rec[2..6].copy_from_slice(&lba.to_le_bytes());
        rec[6..10].copy_from_slice(&lba.to_be_bytes());
        rec[10..14].copy_from_slice(&size.to_le_bytes());
        rec[14..18].copy_from_slice(&size.to_be_bytes());
        rec[25] = if is_dir { 0x02 } else { 0x00 };
        rec[32] = iso_name.len() as u8;
        rec[33..33 + iso_name.len()].copy_from_slice(iso_name);
        if iso_name.len() % 2 == 0 {
            rec.push(0); // padding byte so System Use starts on even offset
        }
        if let Some(rr) = rr_name {
            let rb = rr.as_bytes();
            rec.push(b'N');
            rec.push(b'M');
            rec.push((5 + rb.len()) as u8);
            rec.push(1); // version
            rec.push(0); // flags
            rec.extend_from_slice(rb);
        }
        if rec.len() % 2 == 1 {
            rec.push(0);
        }
        rec[0] = rec.len() as u8;
        rec
    }

    #[test]
    fn pure_rust_iso9660_parses_pvd_rock_ridge_and_detects_linux_assets() {
        // Build a valid minimal synthetic ISO-9660 image in memory:
        // Sector 16: Primary Volume Descriptor
        // Sector 17: Terminator
        // Sector 18: Root directory containing `boot/`
        // Sector 19: `boot/` directory containing `vmlinuz-6.8` (600 KiB placeholder? use small test + direct size)
        let total_sectors = 24usize;
        let mut iso = vec![0u8; total_sectors * 2048];

        // Sector 16: PVD
        let pvd = &mut iso[16 * 2048..17 * 2048];
        pvd[0] = 1;
        pvd[1..6].copy_from_slice(b"CD001");
        pvd[6] = 1;
        pvd[40..49].copy_from_slice(b"ORDOVMISO");
        pvd[128..130].copy_from_slice(&2048u16.to_le_bytes());
        // Root dir record at offset 156: LBA 18, len 2048
        pvd[156] = 34;
        pvd[158..162].copy_from_slice(&18u32.to_le_bytes());
        pvd[166..170].copy_from_slice(&2048u32.to_le_bytes());
        pvd[181] = 0x02;

        // Sector 17: Terminator
        iso[17 * 2048] = 255;
        iso[17 * 2048 + 1..17 * 2048 + 6].copy_from_slice(b"CD001");

        // Sector 18: Root dir -> `BOOT` (Rock Ridge `boot`) at LBA 19
        let mut root_dir = Vec::new();
        root_dir.extend_from_slice(&make_dir_record(18, 2048, true, &[0], None));
        root_dir.extend_from_slice(&make_dir_record(18, 2048, true, &[1], None));
        root_dir.extend_from_slice(&make_dir_record(19, 2048, true, b"BOOT", Some("boot")));
        iso[18 * 2048..18 * 2048 + root_dir.len()].copy_from_slice(&root_dir);

        // Sector 19: `boot/` dir -> `vmlinuz` (LBA 20, 12 bytes) + `README.TXT` (LBA 21, 14 bytes)
        let mut boot_dir = Vec::new();
        boot_dir.extend_from_slice(&make_dir_record(19, 2048, true, &[0], None));
        boot_dir.extend_from_slice(&make_dir_record(18, 2048, true, &[1], None));
        boot_dir.extend_from_slice(&make_dir_record(
            20,
            600_000, // declared >512KiB for asset detection
            false,
            b"VMLINUZ.;1",
            Some("vmlinuz-custom"),
        ));
        boot_dir.extend_from_slice(&make_dir_record(
            21,
            14,
            false,
            b"README.TXT;1",
            Some("readme.txt"),
        ));
        iso[19 * 2048..19 * 2048 + boot_dir.len()].copy_from_slice(&boot_dir);

        // Sector 21: `readme.txt` content
        iso[21 * 2048..21 * 2048 + 14].copy_from_slice(b"HELLO-ISO9660!");

        let mut reader = IsoImage::from_reader(Cursor::new(iso)).expect("parse ISO-9660");
        assert_eq!(reader.volume_id, "ORDOVMISO");
        let assets = reader.detect_boot_assets();
        assert_eq!(assets.kernel_path.as_deref(), Some("boot/vmlinuz-custom"));
        assert!(!assets.is_windows_iso);

        let readme = reader.read_file("boot/readme.txt").expect("read file from ISO");
        assert_eq!(&readme, b"HELLO-ISO9660!");
    }

    #[test]
    fn iso9660_rejects_non_iso_bytes() {
        let junk = vec![0xAAu8; 40960];
        assert!(IsoImage::from_reader(Cursor::new(junk)).is_err());
    }
}
