//! The setup file: the window program, followed by everything else that is installed.
//!
//! ```text
//! ordovm-gui.exe | compressed files | index (JSON) | length of the index | magic
//! ```

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAGIC: &[u8; 16] = b"ORDOVM-SETUP-001";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    name: String,
    /// Bytes in the setup file, and after they are unpacked.
    stored: usize,
    size: usize,
    sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Index {
    program: Entry,
    files: Vec<Entry>,
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn damaged(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("the setup file is damaged ({what}); download it again"))
}

/// A setup file made of the window program `(name, bytes)` and the other files.
pub fn pack(program: (&str, &[u8]), files: &[(&str, Vec<u8>)]) -> io::Result<Vec<u8>> {
    let entry = |name: &str, bytes: &[u8], stored| Entry {
        name: name.into(),
        stored,
        size: bytes.len(),
        sha256: sha256(bytes),
    };
    let mut out = program.1.to_vec();
    let mut index = Index { program: entry(program.0, program.1, program.1.len()), files: Vec::new() };
    for (name, bytes) in files {
        let mut packer = ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        packer.write_all(bytes)?;
        let packed = packer.finish()?;
        index.files.push(entry(name, bytes, packed.len()));
        out.extend_from_slice(&packed);
    }
    let index = serde_json::to_vec(&index)?;
    out.extend_from_slice(&index);
    out.extend_from_slice(&(index.len() as u32).to_le_bytes());
    out.extend_from_slice(MAGIC);
    Ok(out)
}

/// Whether `file` is a setup file; reads only its end.
pub fn is_setup(file: &Path) -> bool {
    let end = || -> io::Result<[u8; 16]> {
        let mut file = File::open(file)?;
        file.seek(SeekFrom::End(-(MAGIC.len() as i64)))?;
        let mut end = [0; 16];
        file.read_exact(&mut end)?;
        Ok(end)
    };
    end().is_ok_and(|end| &end == MAGIC)
}

/// Every file of a setup file, checked against its checksum.
pub fn unpack(setup: &[u8]) -> io::Result<Vec<(String, Vec<u8>)>> {
    let body = setup.strip_suffix(MAGIC).ok_or_else(|| damaged("no end"))?;
    let (body, length) = body.split_last_chunk::<4>().ok_or_else(|| damaged("no index"))?;
    let index_at = body.len().checked_sub(u32::from_le_bytes(*length) as usize).ok_or_else(|| damaged("index"))?;
    let index: Index = serde_json::from_slice(&body[index_at..]).map_err(|_| damaged("index"))?;

    let mut rest = &body[..index_at];
    let mut files = Vec::new();
    for (number, entry) in std::iter::once(&index.program).chain(&index.files).enumerate() {
        // Names come from a file: they must not lead out of the folder.
        if entry.name.is_empty() || entry.name.contains(['/', '\\', ':']) || entry.name.starts_with('.') {
            return Err(damaged("a name"));
        }
        let stored = rest.split_off(..entry.stored).ok_or_else(|| damaged(&entry.name))?;
        let mut bytes = Vec::with_capacity(entry.size.min(1 << 28));
        match number {
            0 => bytes.extend_from_slice(stored),
            _ => drop(ZlibDecoder::new(stored).take(entry.size as u64 + 1).read_to_end(&mut bytes)?),
        }
        if bytes.len() != entry.size || sha256(&bytes) != entry.sha256 {
            return Err(damaged(&entry.name));
        }
        files.push((entry.name.clone(), bytes));
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_packed_comes_out_again_and_damage_is_noticed() {
        let kernel: Vec<u8> = (0..100_000u32).flat_map(u32::to_le_bytes).collect();
        let setup = pack(("gui.exe", b"MZ program"), &[("kernel", kernel.clone()), ("empty", vec![])]).unwrap();
        assert!(setup.starts_with(b"MZ program") && setup.len() < kernel.len());
        let files = unpack(&setup).unwrap();
        assert_eq!(files[0], ("gui.exe".into(), b"MZ program".to_vec()));
        assert_eq!(files[1], ("kernel".into(), kernel));
        assert_eq!(files[2], ("empty".into(), vec![]));

        for at in [3, 5000, setup.len() - 30] {
            let mut broken = setup.clone();
            broken[at] ^= 0x55;
            assert!(unpack(&broken).is_err(), "byte {at}");
        }
        assert!(unpack(&setup[..setup.len() - 1]).is_err());
        assert!(unpack(b"").is_err());
        let bad = pack(("..\\gui.exe", b"MZ"), &[]).unwrap();
        assert!(unpack(&bad).is_err());
    }
}
