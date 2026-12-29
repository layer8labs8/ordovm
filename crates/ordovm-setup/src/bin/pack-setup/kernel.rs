//! The source of the kernel in the setup file. Its licence asks everybody who passes the kernel
//! on to offer that as well: the source of Linux, what was changed, and the settings.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub const ARCHIVE: &str = "ordovm-kernel-source.tar";
const PATCH: &str = include_str!("../../../../ordovm-android/src/linux.patch");
const GPL: &str = include_str!("../../../licenses/GPL-2.0.txt");

pub struct Source {
    /// As `6.18.70-ordovm-android`, and without what follows the number.
    version: String,
    number: String,
    config: String,
    linux: PathBuf,
}

impl Source {
    /// Of the kernel in `image`, if `linux` is the source that it was built from.
    pub fn of(image: &[u8], linux: &Path) -> Result<Self, String> {
        let version = version(image).ok_or("the kernel is not a bzImage")?;
        let number = version.split('-').next().unwrap_or_default().to_string();
        let wanted = format!("linux-{number}.tar.xz");
        if linux.file_name().is_none_or(|name| name != wanted.as_str()) {
            return Err(format!("the source of this kernel is {wanted}, not {}", linux.display()));
        }
        let config = ordovm_boot::kconfig::kernel_config_text(image).map_err(|e| e.to_string())?;
        let config = config.ok_or("the kernel does not hold its settings")?;
        Ok(Self { version, number, config, linux: linux.into() })
    }

    /// Goes with the kernel.
    pub fn note(&self) -> String {
        let Self { version, number, .. } = self;
        let major = number.split('.').next().unwrap_or_default();
        format!(
            "ordovm-kernel is Linux {version}, under the GNU General Public License, version 2, which is below.\n\
             This is so whichever license you have for OrdoVM: the kernel is a program of its own.\n\n\
             Its complete source, with the changes and the settings, is in {ARCHIVE}. You get that\n\
             where you got OrdoVM-Setup.exe, and at https://github.com/layer8labs8/ordovm/releases\n\
             next to every version. Linux without the changes is also at\n\
             https://cdn.kernel.org/pub/linux/kernel/v{major}.x/linux-{number}.tar.xz\n\n\n{GPL}"
        )
    }

    /// Everything that is needed to build the kernel again.
    pub fn write(&self, archive: &Path) -> io::Result<()> {
        let Self { version, number, .. } = self;
        let how = format!(
            "The source of ordovm-kernel, which is Linux {version}, under the GNU GPL, version 2 (COPYING).\n\n\
             linux-{number}.tar.xz  Linux as it is at kernel.org\n\
             ordovm.patch  what OrdoVM changes in it\n\
             ordovm.config  the settings\n\n\
             To build it on Linux, with gcc, make, flex, bison, bc, libelf-dev and libssl-dev:\n\n\
             tar -xf linux-{number}.tar.xz\n\
             cd linux-{number}\n\
             patch -p1 < ../ordovm.patch\n\
             cp ../ordovm.config .config\n\
             make olddefconfig\n\
             make bzImage\n\n\
             The kernel is then arch/x86/boot/bzImage. OrdoVM itself does all of this with\n\
             `ordovm android build-kernel`.\n"
        );
        let mut out = File::create(archive)?;
        let texts = [("README.txt", how.as_str()), ("COPYING", GPL), ("ordovm.patch", PATCH), ("ordovm.config", &self.config)];
        for (name, text) in texts {
            let text = text.replace("\r\n", "\n");
            add(&mut out, name, text.len() as u64, &mut text.as_bytes())?;
        }
        let mut linux = File::open(&self.linux)?;
        let size = linux.metadata()?.len();
        add(&mut out, &format!("linux-{number}.tar.xz"), size, &mut linux)?;
        // Two empty blocks end a tar file.
        out.write_all(&[0; 1024])
    }
}

/// The version stands in the header of a kernel.
fn version(image: &[u8]) -> Option<String> {
    if image.get(0x202..0x206)? != b"HdrS" {
        return None;
    }
    let at = usize::from(u16::from_le_bytes([*image.get(0x20E)?, *image.get(0x20F)?])) + 0x200;
    let version = image.get(at..)?.split(|&c| c == b' ' || c == 0).next()?;
    Some(String::from_utf8_lossy(version).into_owned())
}

/// One more file in a tar file, all of them in the folder `ordovm-kernel-source`.
fn add(out: &mut impl Write, name: &str, size: u64, content: &mut impl Read) -> io::Result<()> {
    let name = format!("ordovm-kernel-source/{name}");
    let mut header = [0u8; 512];
    let mut put = |at: usize, text: &[u8]| header[at..at + text.len()].copy_from_slice(text);
    put(0, name.as_bytes());
    put(100, b"0000644\0");
    put(108, b"0000000\0");
    put(116, b"0000000\0");
    put(124, format!("{size:011o}\0").as_bytes());
    put(136, b"00000000000\0");
    // The sum is made with spaces in its own place.
    put(148, b"        ");
    put(156, b"0");
    put(257, b"ustar\x0000");
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.write_all(&header)?;
    if io::copy(content, out)? != size {
        return Err(io::Error::other(format!("{name} changed while it was read")));
    }
    let rest = (512 - size % 512) % 512;
    out.write_all(&vec![0; rest as usize])
}
