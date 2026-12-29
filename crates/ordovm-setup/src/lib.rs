//! Installs OrdoVM for one user, without administrator rights, and removes it again.
//!
//! The setup file is the window program with the other files behind it (see [`package`]), so
//! the installer looks and works like the program. Machines are never touched: they live in
//! a folder of their own.

#![cfg(windows)]

pub mod package;
pub mod system;

use ordovm_vmm::paths::{self, DATA_FOLDER_FILE, GUESTD_FILE, KERNEL_FILE};
use std::fs;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use system::RegistryKey;

pub const WINDOW_PROGRAM: &str = "ordovm-gui.exe";
pub const COMMAND_PROGRAM: &str = "ordovm.exe";
pub const LICENSE_FILE: &str = "LICENSE.txt";
/// The licences of the libraries inside the programs.
pub const NOTICES_FILE: &str = "THIRD-PARTY.txt";
pub const KERNEL_NOTE_FILE: &str = "KERNEL.txt";

/// Everything an installation can consist of; only these are ever removed.
const FILES: [&str; 8] = [
    WINDOW_PROGRAM,
    COMMAND_PROGRAM,
    GUESTD_FILE,
    KERNEL_FILE,
    LICENSE_FILE,
    NOTICES_FILE,
    KERNEL_NOTE_FILE,
    DATA_FOLDER_FILE,
];
/// Between a file name and a number: a file that was replaced while a program still used it.
const REPLACED: &str = ".replaced-";
const SHORTCUT: &str = "OrdoVM.lnk";

/// Where Windows is told about the installation.
#[derive(Debug, Clone)]
pub struct Places {
    pub start_menu: PathBuf,
    pub desktop: PathBuf,
    /// Keys below `HKEY_CURRENT_USER`: the list of installed apps, and the environment.
    pub apps_key: String,
    pub environment_key: String,
}

impl Places {
    pub fn of_user() -> io::Result<Self> {
        Ok(Self {
            start_menu: system::start_menu()?,
            desktop: system::desktop()?,
            apps_key: r"Software\Microsoft\Windows\CurrentVersion\Uninstall\OrdoVM".into(),
            environment_key: "Environment".into(),
        })
    }

    /// The folder of the present installation.
    pub fn installed(&self) -> Option<PathBuf> {
        let (dir, _) = RegistryKey::open(&self.apps_key).ok()??.text("InstallLocation").ok()??;
        let dir = PathBuf::from(dir);
        dir.join(WINDOW_PROGRAM).is_file().then_some(dir)
    }

    fn shortcuts(&self) -> [PathBuf; 2] {
        [self.start_menu.join(SHORTCUT), self.desktop.join(SHORTCUT)]
    }
}

/// What can be chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub folder: PathBuf,
    /// Where the machines are kept.
    pub data_folder: PathBuf,
    pub start_menu: bool,
    pub desktop: bool,
    /// `ordovm` can be typed in every terminal.
    pub command: bool,
}

impl Options {
    /// The present installation again, or what suits most people.
    pub fn suggested(places: &Places) -> io::Result<Self> {
        let folder = match places.installed() {
            Some(folder) => folder,
            None => system::local_data()?.join(r"Programs\OrdoVM"),
        };
        let data_folder = paths::chosen_data_dir(&folder).unwrap_or_else(paths::data_dir);
        Ok(Self { folder, data_folder, start_menu: true, desktop: true, command: true })
    }
}

fn explain(what: &str, path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("could not {what} {}: {e}", path.display()))
}

/// Install the files of `setup` (the bytes of a setup file), over an older version if there
/// is one. Returns the program to open.
pub fn install(setup: &[u8], options: &Options, places: &Places) -> io::Result<PathBuf> {
    if !options.folder.is_absolute() || !options.data_folder.is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the folders must be full paths"));
    }
    let files = package::unpack(setup)?;
    let dir = &options.folder;
    fs::create_dir_all(dir).map_err(|e| explain("make the folder", dir, e))?;
    fs::create_dir_all(&options.data_folder).map_err(|e| explain("make the folder", &options.data_folder, e))?;
    clear_replaced(dir);

    // First everything is written, then it is exchanged: a full disk leaves the old version.
    let new = |name: &str| dir.join(format!("{name}.new"));
    let written = files.iter().try_for_each(|(name, bytes)| {
        fs::write(new(name), bytes).map_err(|e| explain("write", &new(name), e))
    });
    let exchanged = written.and_then(|()| files.iter().try_for_each(|(name, _)| replace(&new(name), &dir.join(name))));
    if exchanged.is_err() {
        files.iter().for_each(|(name, _)| drop(fs::remove_file(new(name))));
    }
    exchanged?;
    let chosen = dir.join(DATA_FOLDER_FILE);
    fs::write(&chosen, format!("{}\r\n", options.data_folder.display())).map_err(|e| explain("write", &chosen, e))?;

    let program = dir.join(WINDOW_PROGRAM);
    for (file, wanted) in places.shortcuts().iter().zip([options.start_menu, options.desktop]) {
        if wanted {
            system::make_shortcut(file, &program, "Android and Linux machines on this computer")
                .map_err(|e| explain("make the shortcut", file, e))?;
        }
    }
    system::change_search_path(&places.environment_key, dir, options.command)?;
    let size: usize = files.iter().map(|(_, bytes)| bytes.len()).sum();
    tell_windows(dir, &program, size, places)?;
    Ok(program)
}

/// The entry in the list of installed apps.
fn tell_windows(dir: &Path, program: &Path, size: usize, places: &Places) -> io::Result<()> {
    let key = RegistryKey::create(&places.apps_key)?;
    let remove = format!("\"{}\" --uninstall", program.display());
    key.set_text("DisplayName", "OrdoVM")?;
    key.set_text("DisplayVersion", env!("CARGO_PKG_VERSION"))?;
    key.set_text("Publisher", "OrdoVM")?;
    key.set_text("DisplayIcon", program)?;
    key.set_text("InstallLocation", dir)?;
    key.set_text("QuietUninstallString", format!("{remove} --quiet"))?;
    key.set_text("UninstallString", remove)?;
    key.set_number("EstimatedSize", (size / 1024) as u32)?;
    key.set_number("NoModify", 1)?;
    key.set_number("NoRepair", 1)
}

/// Put `new` in the place of `old`. A program that runs cannot be overwritten, but its file
/// can get another name; [`clear_replaced`] removes it later.
fn replace(new: &Path, old: &Path) -> io::Result<()> {
    if old.exists() && fs::remove_file(old).is_err() {
        put_aside(old)?;
    }
    fs::rename(new, old).map_err(|e| explain("write", old, e))
}

fn put_aside(file: &Path) -> io::Result<PathBuf> {
    let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let aside = (0..100)
        .map(|n| file.with_file_name(format!("{name}{REPLACED}{n}")))
        .find(|aside| !aside.exists())
        .ok_or_else(|| io::Error::other(format!("{} is in use", file.display())))?;
    fs::rename(file, &aside).map_err(|e| explain("replace", file, e))?;
    Ok(aside)
}

/// Files of `dir` that were replaced while they were in use.
fn replaced(dir: &Path) -> Vec<PathBuf> {
    let ours = |name: &str| FILES.iter().any(|f| name.strip_prefix(f).is_some_and(|rest| rest.starts_with(REPLACED)));
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter(|e| ours(&e.file_name().to_string_lossy())).map(|e| e.path()).collect()
}

/// Remove what an update had to leave behind.
pub fn clear_replaced(dir: &Path) {
    replaced(dir).iter().for_each(|file| drop(fs::remove_file(file)));
}

/// What stays after [`uninstall`] until the programs that use it have ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub in_use: Vec<PathBuf>,
}

/// Remove the installation in `dir`. The machines stay.
pub fn uninstall(dir: &Path, places: &Places) -> io::Result<Removed> {
    let program = dir.join(WINDOW_PROGRAM);
    // Its windows would stay open without a program behind them.
    system::close_windows_of(&program);
    for file in places.shortcuts() {
        // A shortcut to another copy of OrdoVM is not ours.
        if file.exists() && system::shortcut_target(&file).is_ok_and(|target| same_file(&target, &program)) {
            fs::remove_file(&file).map_err(|e| explain("remove", &file, e))?;
        }
    }
    system::change_search_path(&places.environment_key, dir, false)?;
    if places.installed().is_none_or(|installed| same_file(&installed, dir)) {
        system::delete_registry_key(&places.apps_key)?;
    }
    clear_replaced(dir);
    for name in FILES {
        let file = dir.join(name);
        if file.exists() && fs::remove_file(&file).is_err() {
            put_aside(&file)?;
        }
    }
    // Fails if somebody has put other files there: then it stays with them.
    let _ = fs::remove_dir(dir);
    Ok(Removed { in_use: replaced(dir) })
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Remove the files that were still in use as soon as this program has ended, and their
/// folder if it is empty then. Another program can hold one for long; this gives up after
/// `patience`.
pub fn finish_after_exit(removed: &Removed, patience: Duration) -> io::Result<()> {
    const NO_WINDOW: u32 = 0x0800_0000;
    let Some(dir) = removed.in_use.first().and_then(|f| f.parent()) else { return Ok(()) };
    let names: Vec<String> =
        removed.in_use.iter().filter_map(|f| f.file_name()).map(|n| format!("\"{}\"", n.to_string_lossy())).collect();
    let names = names.join(" ");
    // The folder is given as an environment variable, so nothing in its name is a command.
    // `ping` waits for two seconds. It is over when our files are gone; files of somebody else
    // keep the folder.
    let gone = removed.in_use.iter().filter_map(|f| f.file_name());
    let gone: String = gone.map(|n| format!("if not exist \"%ORDOVM_DIR%\\{}\" ", n.to_string_lossy())).collect();
    let looks = patience.as_secs() / 2;
    let steps = format!(
        "for /l %i in (1,1,{looks}) do @(ping -n 3 127.0.0.1 >nul & \
         pushd \"%ORDOVM_DIR%\" && (del /q {names} 2>nul & popd) & \
         {gone}(rmdir \"%ORDOVM_DIR%\" 2>nul & exit))"
    );
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("System32");
    std::process::Command::new(system.join("cmd.exe"))
        .raw_arg(format!("/d /c {steps}"))
        .env("ORDOVM_DIR", dir)
        .current_dir(system)
        .creation_flags(NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Test {
        root: PathBuf,
        places: Places,
        options: Options,
    }

    impl Test {
        fn new(name: &str) -> Self {
            let id = format!("{name}-{}", std::process::id());
            let root = std::env::temp_dir().join(format!("ordovm-setup-{id}"));
            let places = Places {
                start_menu: root.join("start"),
                desktop: root.join("desktop"),
                apps_key: format!(r"Software\OrdoVM-test-{id}\App"),
                environment_key: format!(r"Software\OrdoVM-test-{id}\Environment"),
            };
            fs::create_dir_all(&places.start_menu).unwrap();
            fs::create_dir_all(&places.desktop).unwrap();
            let options = Options {
                folder: root.join("a folder & more"),
                data_folder: root.join("machines"),
                start_menu: true,
                desktop: true,
                command: true,
            };
            Self { root, places, options }
        }

        fn path(&self) -> String {
            let key = RegistryKey::create(&self.places.environment_key).unwrap();
            key.text("Path").unwrap().map(|(p, _)| p.to_string_lossy().into_owned()).unwrap_or_default()
        }

        fn names(&self) -> Vec<String> {
            let entries = fs::read_dir(&self.options.folder).into_iter().flatten().flatten();
            let mut names: Vec<_> = entries.map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        }
    }

    impl Drop for Test {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
            let key = self.places.apps_key.strip_suffix(r"\App").unwrap();
            let _ = system::delete_registry_key(key);
        }
    }

    fn setup(version: &str) -> Vec<u8> {
        let files = [
            (COMMAND_PROGRAM, format!("command {version}").into_bytes()),
            (GUESTD_FILE, format!("agent {version}").into_bytes()),
            (KERNEL_FILE, format!("kernel {version}").into_bytes()),
        ];
        package::pack((WINDOW_PROGRAM, format!("window {version}").as_bytes()), &files).unwrap()
    }

    #[test]
    fn install_update_and_uninstall() {
        let t = Test::new("whole");
        let dir = &t.options.folder;
        assert_eq!(t.places.installed(), None);
        let program = install(&setup("1"), &t.options, &t.places).unwrap();
        assert_eq!(fs::read(&program).unwrap(), b"window 1");
        assert_eq!(t.names(), [DATA_FOLDER_FILE, GUESTD_FILE, WINDOW_PROGRAM, KERNEL_FILE, COMMAND_PROGRAM]);
        assert_eq!(paths::chosen_data_dir(dir), Some(t.options.data_folder.clone()));
        for shortcut in t.places.shortcuts() {
            assert!(same_file(&system::shortcut_target(&shortcut).unwrap(), &program));
        }
        assert_eq!(t.path(), dir.display().to_string());
        assert_eq!(t.places.installed().as_ref(), Some(dir));

        // An update finds the folders and keeps them; a file that is in use gets out of the way.
        let machine = t.options.data_folder.join("disk.img");
        fs::write(&machine, "a machine").unwrap();
        let again = Options::suggested(&t.places).unwrap();
        assert_eq!((&again.folder, &again.data_folder), (dir, &t.options.data_folder));
        let in_use = run_as(&dir.join(COMMAND_PROGRAM));
        install(&setup("2"), &Options { desktop: false, command: false, ..again }, &t.places).unwrap();
        assert_eq!(fs::read(dir.join(COMMAND_PROGRAM)).unwrap(), b"command 2");
        assert_eq!(replaced(dir).len(), 1);
        assert_eq!(t.path(), "");
        drop(in_use);
        clear_replaced(dir);
        assert_eq!(replaced(dir).len(), 0);

        assert_eq!(uninstall(dir, &t.places).unwrap(), Removed { in_use: vec![] });
        assert!(!dir.exists());
        assert!(t.places.shortcuts().iter().all(|s| !s.exists()));
        assert_eq!(t.places.installed(), None);
        assert!(RegistryKey::open(&t.places.apps_key).unwrap().is_none());
        assert_eq!(fs::read(&machine).unwrap(), b"a machine");
    }

    struct Running(std::process::Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Windows lets the file of a running program be renamed but not deleted.
    fn run_as(file: &Path) -> Running {
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        fs::copy(system.join("PING.EXE"), file).unwrap();
        let mut command = std::process::Command::new(file);
        Running(command.args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap())
    }

    #[test]
    fn the_running_program_goes_when_it_has_ended() {
        let t = Test::new("last");
        install(&setup("1"), &t.options, &t.places).unwrap();
        let running = run_as(&t.options.folder.join(WINDOW_PROGRAM));
        let removed = uninstall(&t.options.folder, &t.places).unwrap();
        assert_eq!(removed.in_use.len(), 1);
        finish_after_exit(&removed, Duration::from_secs(60)).unwrap();
        // Longer than the first looks, as somebody may read the last page of the window.
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(t.names().len(), 1);
        drop(running);
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            !t.options.folder.exists()
        });
        assert!(gone, "{:?}", t.names());
    }

    #[test]
    fn a_damaged_setup_file_leaves_the_old_version() {
        let t = Test::new("damaged");
        let program = install(&setup("1"), &t.options, &t.places).unwrap();
        let mut broken = setup("2");
        broken[2] ^= 1;
        let error = install(&broken, &t.options, &t.places).unwrap_err().to_string();
        assert!(error.contains("damaged"), "{error}");
        assert_eq!(fs::read(program).unwrap(), b"window 1");
        assert_eq!(t.names().len(), 5);
    }

    #[test]
    fn uninstall_leaves_what_is_not_part_of_ordovm() {
        let t = Test::new("foreign");
        install(&setup("1"), &t.options, &t.places).unwrap();
        // The shortcut on the desktop starts another copy, and somebody keeps notes here.
        let other = t.root.join("other.exe");
        fs::write(&other, "MZ").unwrap();
        let shortcut = t.places.desktop.join(SHORTCUT);
        system::make_shortcut(&shortcut, &other, "").unwrap();
        let notes = t.options.folder.join("notes.txt");
        fs::write(&notes, "mine").unwrap();
        uninstall(&t.options.folder, &t.places).unwrap();
        assert!(shortcut.exists() && !t.places.start_menu.join(SHORTCUT).exists());
        assert_eq!(t.names(), ["notes.txt"]);
    }
}
