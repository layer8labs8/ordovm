//! The icon and the version information of the Windows programs.
//!
//! Resource compilers are not part of the Rust toolchain, so this writes the object file that
//! they would make. Used by the build scripts of `ordovm-gui` and `ordovm-cli`.

use std::path::PathBuf;

const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const RT_VERSION: u32 = 16;
const ENGLISH: u32 = 0x409;

/// One resource: its type, its number and its bytes.
type Resource = (u32, u32, Vec<u8>);

/// Give the program `file_name` its icon and the name that Windows shows for it.
pub fn add(file_name: &str, description: &str) {
    let icon = "../../assets/ordovm.ico";
    println!("cargo:rerun-if-changed={icon}");
    println!("cargo:rerun-if-changed=../../build/windows_resources.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("x86_64")
    {
        return;
    }
    let version = std::env::var("CARGO_PKG_VERSION").expect("cargo sets the version");
    let mut resources = icons(&std::fs::read(icon).expect("assets/ordovm.ico"));
    resources.push((RT_VERSION, 1, version_info(file_name, description, &version)));
    let object = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR")).join("resources.o");
    std::fs::write(&object, object_file(&resources)).expect("write the resources");
    println!("cargo:rustc-link-arg-bins={}", object.display());
}

fn word(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&u16::try_from(value).expect("fits in 16 bits").to_le_bytes());
}

fn long(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&u32::try_from(value).expect("fits in 32 bits").to_le_bytes());
}

fn align(out: &mut Vec<u8>, to: usize) {
    out.resize(out.len().next_multiple_of(to), 0);
}

/// An `.ico` file as resources: every picture, and the list of them.
fn icons(ico: &[u8]) -> Vec<Resource> {
    let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
    let mut group = ico[..6].to_vec();
    let mut resources = Vec::new();
    for (number, entry) in ico[6..6 + 16 * count].chunks_exact(16).enumerate() {
        let field = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().expect("4 bytes")) as usize;
        let (size, offset) = (field(8), field(12));
        // The same entry, but with the number of the picture instead of its place in the file.
        group.extend_from_slice(&entry[..12]);
        word(&mut group, number + 1);
        resources.push((RT_ICON, number as u32 + 1, ico[offset..offset + size].to_vec()));
    }
    resources.push((RT_GROUP_ICON, 1, group));
    resources
}

/// A block of `VS_VERSIONINFO`; `value` is text or bytes, `children` are blocks.
fn block(key: &str, text: Option<&str>, bytes: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let wide = |s: &str| -> Vec<u8> { s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect() };
    let value = text.map_or_else(|| bytes.to_vec(), wide);
    let mut out = Vec::new();
    word(&mut out, 0); // the length, set at the end
    word(&mut out, if text.is_some() { value.len() / 2 } else { value.len() });
    word(&mut out, usize::from(text.is_some() || bytes.is_empty()));
    out.extend_from_slice(&wide(key));
    align(&mut out, 4);
    out.extend_from_slice(&value);
    for child in children {
        align(&mut out, 4);
        out.extend_from_slice(child);
    }
    let length = out.len() as u16;
    out[..2].copy_from_slice(&length.to_le_bytes());
    out
}

fn version_info(file_name: &str, description: &str, version: &str) -> Vec<u8> {
    let mut numbers = version.split(['.', '-']).map(|n| n.parse::<usize>().unwrap_or(0));
    let mut next = || numbers.next().unwrap_or(0);
    let (major, minor, patch) = (next(), next(), next());
    let mut fixed = Vec::new();
    for value in [0xFEEF_04BD, 0x1_0000, major << 16 | minor, patch << 16, major << 16 | minor, patch << 16] {
        long(&mut fixed, value);
    }
    // No flags, for Windows NT, a program.
    for value in [0x3F, 0, 0x4_0004, 1, 0, 0, 0] {
        long(&mut fixed, value);
    }
    let strings = [
        ("CompanyName", "OrdoVM"),
        ("FileDescription", description),
        ("FileVersion", version),
        ("InternalName", file_name),
        ("LegalCopyright", "AGPL-3.0-only"),
        ("OriginalFilename", file_name),
        ("ProductName", "OrdoVM"),
        ("ProductVersion", version),
    ];
    let strings: Vec<_> = strings.iter().map(|(key, value)| block(key, Some(value), &[], &[])).collect();
    let table = block("040904B0", None, &[], &strings);
    let translation = block("Translation", None, &[0x09, 0x04, 0xB0, 0x04], &[]);
    let info = [block("StringFileInfo", None, &[], &[table]), block("VarFileInfo", None, &[], &[translation])];
    block("VS_VERSION_INFO", None, &fixed, &info)
}

/// A COFF object with one section `.rsrc`: type, number and language of every resource, each
/// a level of directories, then the bytes.
fn object_file(resources: &[Resource]) -> Vec<u8> {
    let mut types: Vec<u32> = resources.iter().map(|r| r.0).collect();
    types.sort_unstable();
    types.dedup();
    let of = |kind: u32| resources.iter().filter(move |r| r.0 == kind);

    const DIRECTORY: usize = 16;
    const ENTRY: usize = 8;
    const SUBDIRECTORY: usize = 0x8000_0000;
    let numbers_at = DIRECTORY + ENTRY * types.len();
    let languages_at = numbers_at + DIRECTORY * types.len() + ENTRY * resources.len();
    let places_at = languages_at + (DIRECTORY + ENTRY) * resources.len();
    let data_at = places_at + 16 * resources.len();

    let directory = |out: &mut Vec<u8>, entries: usize| {
        out.extend_from_slice(&[0; 14]);
        word(out, entries);
    };
    let mut section = Vec::new();
    directory(&mut section, types.len());
    let mut at = numbers_at;
    for &kind in &types {
        long(&mut section, kind as usize);
        long(&mut section, SUBDIRECTORY | at);
        at += DIRECTORY + ENTRY * of(kind).count();
    }
    let mut at = languages_at;
    for &kind in &types {
        directory(&mut section, of(kind).count());
        for (_, number, _) in of(kind) {
            long(&mut section, *number as usize);
            long(&mut section, SUBDIRECTORY | at);
            at += DIRECTORY + ENTRY;
        }
    }
    for index in 0..resources.len() {
        directory(&mut section, 1);
        long(&mut section, ENGLISH as usize);
        long(&mut section, places_at + 16 * index);
    }
    let mut data = Vec::new();
    let mut relocations = Vec::new();
    for (_, _, bytes) in types.iter().flat_map(|&kind| of(kind)) {
        align(&mut data, 8);
        // The linker adds where the section ends up.
        long(&mut relocations, section.len());
        long(&mut relocations, 0);
        word(&mut relocations, 3); // IMAGE_REL_AMD64_ADDR32NB
        long(&mut section, data_at + data.len());
        long(&mut section, bytes.len());
        long(&mut section, 0);
        long(&mut section, 0);
        data.extend_from_slice(bytes);
    }
    section.extend_from_slice(&data);
    align(&mut section, 4);

    const HEADERS: usize = 20 + 40;
    let mut out = Vec::new();
    word(&mut out, 0x8664);
    word(&mut out, 1);
    long(&mut out, 0);
    long(&mut out, HEADERS + section.len() + relocations.len());
    long(&mut out, 1);
    word(&mut out, 0);
    word(&mut out, 0);

    let name = *b".rsrc\0\0\0";
    out.extend_from_slice(&name);
    long(&mut out, 0);
    long(&mut out, 0);
    long(&mut out, section.len());
    long(&mut out, HEADERS);
    long(&mut out, HEADERS + section.len());
    long(&mut out, 0);
    word(&mut out, resources.len());
    word(&mut out, 0);
    long(&mut out, 0x4030_0040); // data that can be read, aligned to 4 bytes

    out.extend_from_slice(&section);
    out.extend_from_slice(&relocations);

    // The symbol that the relocations are about: the section itself.
    out.extend_from_slice(&name);
    long(&mut out, 0);
    word(&mut out, 1);
    word(&mut out, 0);
    out.extend_from_slice(&[3, 0]);
    // An empty table of long names.
    long(&mut out, 4);
    out
}
