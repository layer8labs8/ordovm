//! Host filesystem locations used by OrdoVM, resolved from the environment instead of
//! being hardcoded to one developer machine.
//!
//! | Variable              | Meaning                                   | Default                                   |
//! |-----------------------|-------------------------------------------|-------------------------------------------|
//! | `ORDOVM_DATA_DIR`     | images, VMs, shared folders, snapshots    | see [`data_dir`]                          |
//! | `ORDOVM_KERNEL`       | Linux `bzImage` used by default           | `<data>/kernel`, the installed one, WSL's |
//! | `ORDOVM_GUESTD`       | static musl `ordovm-guestd` binary        | the installed one, cargo's target dir     |
//! | `CARGO_TARGET_DIR`    | used to locate a freshly built guestd     |                                           |
//!
//! The installer puts a kernel and the guest agent next to the programs.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const GUESTD_REL: &str = "x86_64-unknown-linux-musl/release/ordovm-guestd";

/// The kernel of an installed OrdoVM, for Linux and Android, next to the programs.
pub const KERNEL_FILE: &str = "ordovm-kernel";
/// The guest agent of an installed OrdoVM, next to the programs.
pub const GUESTD_FILE: &str = "ordovm-guestd";
/// Holds the folder that was chosen for the machines when OrdoVM was installed.
pub const DATA_FOLDER_FILE: &str = "data-folder.txt";

/// Folder of the running program.
fn program_dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| Some(std::env::current_exe().ok()?.parent()?.to_path_buf())).as_deref()
}

/// The file `name` that was installed with this program.
fn installed(name: &str) -> Option<PathBuf> {
    program_dir().map(|dir| dir.join(name)).filter(|p| p.is_file())
}

/// The folder that the installation in `program_dir` keeps its machines in.
pub fn chosen_data_dir(program_dir: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(program_dir.join(DATA_FOLDER_FILE)).ok()?;
    let dir = PathBuf::from(text.trim());
    dir.is_absolute().then_some(dir)
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Root directory for OrdoVM data.
///
/// `$ORDOVM_DATA_DIR` wins, then the folder chosen in the installer. Otherwise an existing
/// legacy `E:\droidbox-data` is reused so earlier installs keep working, falling back to
/// `%LOCALAPPDATA%\OrdoVM` on Windows and `$XDG_DATA_HOME/ordovm` (or `~/.local/share/ordovm`)
/// elsewhere.
pub fn data_dir() -> PathBuf {
    if let Some(p) = env_path("ORDOVM_DATA_DIR") {
        return p;
    }
    static CHOSEN: OnceLock<Option<PathBuf>> = OnceLock::new();
    if let Some(p) = CHOSEN.get_or_init(|| chosen_data_dir(program_dir()?)) {
        return p.clone();
    }
    #[cfg(windows)]
    {
        let legacy = Path::new(r"E:\droidbox-data");
        if legacy.is_dir() {
            return legacy.to_path_buf();
        }
        if let Some(local) = env_path("LOCALAPPDATA") {
            return local.join("OrdoVM");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = env_path("XDG_DATA_HOME") {
            return xdg.join("ordovm");
        }
        if let Some(home) = env_path("HOME") {
            return home.join(".local/share/ordovm");
        }
    }
    PathBuf::from("droidbox-data")
}

/// Default Linux kernel image for new VMs.
pub fn kernel() -> PathBuf {
    if let Some(p) = env_path("ORDOVM_KERNEL") {
        return p;
    }
    let bundled = data_dir().join("kernel");
    if bundled.is_file() {
        return bundled;
    }
    if let Some(p) = installed(KERNEL_FILE) {
        return p;
    }
    #[cfg(windows)]
    {
        if let Some(pf) = env_path("ProgramFiles") {
            let wsl = pf.join(r"WSL\tools\kernel");
            if wsl.is_file() {
                return wsl;
            }
        }
    }
    bundled
}

/// Default static `ordovm-guestd` (PID 1 agent) binary.
pub fn guestd() -> PathBuf {
    if let Some(p) = env_path("ORDOVM_GUESTD") {
        return p;
    }
    if let Some(p) = installed(GUESTD_FILE) {
        return p;
    }
    let mut candidates = Vec::new();
    if let Some(target) = env_path("CARGO_TARGET_DIR") {
        candidates.push(target.join(GUESTD_REL));
    }
    candidates.push(data_dir().join("target").join(GUESTD_REL));
    candidates.push(PathBuf::from("target").join(GUESTD_REL));
    candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .unwrap_or_else(|| candidates.swap_remove(0))
}

/// File name of the most recently built Android guest kernel inside `android/kernel-build/out`
/// (the builder also keeps a versioned copy next to it).
pub const ANDROID_KERNEL_LATEST: &str = "bzImage-ordovm-android";

/// Default Android guest kernel: `$ORDOVM_ANDROID_KERNEL`, else the latest builder output, else
/// the installed one.
pub fn android_kernel() -> PathBuf {
    if let Some(p) = env_path("ORDOVM_ANDROID_KERNEL") {
        return p;
    }
    let out = data_dir().join("android").join("kernel-build").join("out");
    // A kernel built before the program got its present name is as good.
    let old = out.join("bzImage-droidbox-android");
    let latest = out.join(ANDROID_KERNEL_LATEST);
    let built = [&latest, &old].into_iter().find(|p| p.is_file()).cloned();
    built.or_else(|| installed(KERNEL_FILE)).unwrap_or(latest)
}

/// Directory holding managed VM definitions (`vm.json`, disks, snapshots).
pub fn vm_store() -> PathBuf {
    data_dir().join("vms")
}

/// Default host folder exposed to guests over VirtIO-9P.
pub fn shared_dir() -> PathBuf {
    data_dir().join("shared")
}

/// `<data>/<name>` convenience for image files.
pub fn data_file(name: &str) -> PathBuf {
    data_dir().join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_paths_live_under_data_dir() {
        let root = data_dir();
        assert_eq!(vm_store(), root.join("vms"));
        assert_eq!(shared_dir(), root.join("shared"));
        assert_eq!(data_file("a.img"), root.join("a.img"));
        assert!(guestd().ends_with("ordovm-guestd"));
    }

    #[test]
    fn an_installation_remembers_where_its_machines_are() {
        let dir = std::env::temp_dir().join(format!("ordovm-paths-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(chosen_data_dir(&dir), None);
        std::fs::write(dir.join(DATA_FOLDER_FILE), "machines").unwrap();
        assert_eq!(chosen_data_dir(&dir), None, "only a full path names a folder");
        let chosen = dir.join("my machines");
        std::fs::write(dir.join(DATA_FOLDER_FILE), format!("{}\r\n", chosen.display())).unwrap();
        assert_eq!(chosen_data_dir(&dir), Some(chosen));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
