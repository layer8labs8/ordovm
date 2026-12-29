//! Makes the setup file from programs that are already built:
//!
//! `pack-setup <folder of the programs> <ordovm-guestd> <kernel> <its linux-….tar.xz> <setup file to write>`
//!
//! Next to it comes `ordovm-kernel-source.tar`: whoever offers the setup file offers that, too.

#[cfg(windows)]
mod kernel;
#[cfg(windows)]
mod notices;

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use ordovm_setup::{COMMAND_PROGRAM, KERNEL_NOTE_FILE, LICENSE_FILE, NOTICES_FILE, WINDOW_PROGRAM, package};
    use ordovm_vmm::paths::{GUESTD_FILE, KERNEL_FILE};
    use std::path::{Path, PathBuf};

    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [programs, guestd, kernel, linux, out] = &args[..] else {
        eprintln!(
            "usage: pack-setup <folder of the programs> <ordovm-guestd> <kernel> <its linux-….tar.xz> <setup file to write>"
        );
        std::process::exit(2);
    };
    let read = |path: &PathBuf| {
        std::fs::read(path).map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", path.display())))
    };
    let kernel = read(kernel)?;
    let source = kernel::Source::of(&kernel, linux).map_err(std::io::Error::other)?;
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let license = read(&workspace.join("LICENSE"))?;
    let notices = notices::text(&workspace).map_err(std::io::Error::other)?;
    let files = [
        (COMMAND_PROGRAM, read(&programs.join(COMMAND_PROGRAM))?),
        (GUESTD_FILE, read(guestd)?),
        (KERNEL_FILE, kernel),
        (LICENSE_FILE, license),
        (NOTICES_FILE, for_windows(&notices)),
        (KERNEL_NOTE_FILE, for_windows(&source.note())),
    ];
    let setup = package::pack((WINDOW_PROGRAM, &read(&programs.join(WINDOW_PROGRAM))?), &files)?;
    package::unpack(&setup)?;
    std::fs::write(out, &setup)?;
    println!("{} ({} MB)", out.display(), setup.len() >> 20);
    let archive = out.with_file_name(kernel::ARCHIVE);
    source.write(&archive)?;
    println!("{} ({} MB)", archive.display(), std::fs::metadata(&archive)?.len() >> 20);
    Ok(())
}

/// Every line ends as programs for text on Windows want it.
#[cfg(windows)]
fn for_windows(text: &str) -> Vec<u8> {
    text.replace("\r\n", "\n").replace('\n', "\r\n").into_bytes()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("the setup file is for Windows and is made there");
}
