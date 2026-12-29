//! What the installer needs from Windows: the registry, shortcuts, folders and programs that
//! run as administrator.

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

fn from_wide(text: &[u16]) -> OsString {
    OsString::from_wide(&text[..text.iter().position(|&c| c == 0).unwrap_or(text.len())])
}

// ----- Registry -------------------------------------------------------------------------

type Key = *mut c_void;
const CURRENT_USER: Key = 0x8000_0001_u32 as i32 as isize as Key;
const KEY_READ_WRITE: u32 = 0x2001F;
const FILE_NOT_FOUND: i32 = 2;
const MORE_DATA: i32 = 234;
const REG_SZ: u32 = 1;
pub const REG_EXPAND_SZ: u32 = 2;
const REG_DWORD: u32 = 4;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegCreateKeyExW(
        key: Key,
        path: *const u16,
        reserved: u32,
        class: *const u16,
        options: u32,
        access: u32,
        security: *const c_void,
        out: *mut Key,
        made: *mut u32,
    ) -> i32;
    fn RegOpenKeyExW(key: Key, path: *const u16, options: u32, access: u32, out: *mut Key) -> i32;
    fn RegCloseKey(key: Key) -> i32;
    fn RegSetValueExW(key: Key, name: *const u16, reserved: u32, kind: u32, data: *const u8, size: u32) -> i32;
    fn RegQueryValueExW(
        key: Key,
        name: *const u16,
        reserved: *mut u32,
        kind: *mut u32,
        data: *mut u8,
        size: *mut u32,
    ) -> i32;
    fn RegDeleteTreeW(key: Key, path: *const u16) -> i32;
}

/// A key below `HKEY_CURRENT_USER`.
pub struct RegistryKey(Key);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        // SAFETY: the key was opened by this type and is closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

fn registry_result(code: i32) -> io::Result<()> {
    if code == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(code)) }
}

impl RegistryKey {
    pub fn create(path: &str) -> io::Result<Self> {
        let mut key = null_mut();
        // SAFETY: the path ends with 0 and `key` receives the opened key.
        registry_result(unsafe {
            let path = wide(path);
            RegCreateKeyExW(CURRENT_USER, path.as_ptr(), 0, null(), 0, KEY_READ_WRITE, null(), &mut key, null_mut())
        })?;
        Ok(Self(key))
    }

    /// `None` if there is no such key.
    pub fn open(path: &str) -> io::Result<Option<Self>> {
        let mut key = null_mut();
        // SAFETY: as in `create`.
        match unsafe { RegOpenKeyExW(CURRENT_USER, wide(path).as_ptr(), 0, KEY_READ_WRITE, &mut key) } {
            FILE_NOT_FOUND => Ok(None),
            code => registry_result(code).map(|()| Some(Self(key))),
        }
    }

    fn set(&self, name: &str, kind: u32, data: &[u8]) -> io::Result<()> {
        // SAFETY: name and data live during the call, and the size is that of the data.
        registry_result(unsafe {
            RegSetValueExW(self.0, wide(name).as_ptr(), 0, kind, data.as_ptr(), data.len() as u32)
        })
    }

    pub fn set_text(&self, name: &str, value: impl AsRef<OsStr>) -> io::Result<()> {
        self.set_text_of(name, value, REG_SZ)
    }

    fn set_text_of(&self, name: &str, value: impl AsRef<OsStr>, kind: u32) -> io::Result<()> {
        let data: Vec<u8> = wide(value).into_iter().flat_map(u16::to_le_bytes).collect();
        self.set(name, kind, &data)
    }

    pub fn set_number(&self, name: &str, value: u32) -> io::Result<()> {
        self.set(name, REG_DWORD, &value.to_le_bytes())
    }

    /// A text and its kind; `None` if there is no such value.
    pub fn text(&self, name: &str) -> io::Result<Option<(OsString, u32)>> {
        let name = wide(name);
        let mut data = vec![0u16; 512];
        loop {
            let (mut kind, mut size) = (0, (data.len() * 2) as u32);
            // SAFETY: `size` is the size of the buffer in bytes.
            let code = unsafe {
                RegQueryValueExW(self.0, name.as_ptr(), null_mut(), &mut kind, data.as_mut_ptr().cast(), &mut size)
            };
            match code {
                FILE_NOT_FOUND => return Ok(None),
                MORE_DATA => data.resize(size as usize / 2 + 1, 0),
                code => {
                    registry_result(code)?;
                    if kind != REG_SZ && kind != REG_EXPAND_SZ {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a text in the registry"));
                    }
                    return Ok(Some((from_wide(&data[..size as usize / 2]), kind)));
                }
            }
        }
    }
}

/// Remove a key with everything in it; it may be missing.
pub fn delete_registry_key(path: &str) -> io::Result<()> {
    // SAFETY: the path ends with 0.
    match unsafe { RegDeleteTreeW(CURRENT_USER, wide(path).as_ptr()) } {
        FILE_NOT_FOUND => Ok(()),
        code => registry_result(code),
    }
}

/// Add `dir` to the search path in `key`, or take it out. Everything else in it stays as it is.
pub fn change_search_path(key: &str, dir: &Path, add: bool) -> io::Result<()> {
    let key = RegistryKey::create(key)?;
    let (old, kind) = key.text("Path")?.unwrap_or((OsString::new(), REG_EXPAND_SZ));
    let old: Vec<u16> = old.encode_wide().collect();
    let dir = dir.as_os_str();
    let is_dir = |part: &&[u16]| {
        let part = from_wide(part);
        part.to_string_lossy().trim_end_matches('\\').eq_ignore_ascii_case(&dir.to_string_lossy())
    };
    let parts: Vec<&[u16]> = old.split(|&c| c == u16::from(b';')).collect();
    if parts.iter().any(|p| is_dir(p)) == add {
        return Ok(());
    }
    let new = if add {
        let mut new = old.clone();
        if !new.is_empty() && new.last() != Some(&u16::from(b';')) {
            new.push(u16::from(b';'));
        }
        new.extend(dir.encode_wide());
        new
    } else {
        parts.into_iter().filter(|p| !is_dir(p)).collect::<Vec<_>>().join(&u16::from(b';'))
    };
    key.set_text_of("Path", OsString::from_wide(&new), kind)?;
    tell_programs_about_environment();
    Ok(())
}

#[link(name = "user32")]
unsafe extern "system" {
    fn SendMessageTimeoutW(
        window: *mut c_void,
        message: u32,
        w: usize,
        l: *const u16,
        flags: u32,
        timeout_ms: u32,
        result: *mut usize,
    ) -> isize;
}

/// Terminals opened from now on know the new search path.
fn tell_programs_about_environment() {
    const EVERY_WINDOW: *mut c_void = 0xFFFF as *mut c_void;
    const SETTING_CHANGE: u32 = 0x1A;
    const ABORT_IF_HUNG: u32 = 2;
    let what = wide("Environment");
    let mut result = 0;
    // SAFETY: the text lives during the call.
    unsafe { SendMessageTimeoutW(EVERY_WINDOW, SETTING_CHANGE, 0, what.as_ptr(), ABORT_IF_HUNG, 1000, &mut result) };
}

// ----- Windows on the screen --------------------------------------------------------------

type Window = *mut c_void;

#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(each: unsafe extern "system" fn(Window, isize) -> i32, data: isize) -> i32;
    fn GetWindowThreadProcessId(window: Window, process: *mut u32) -> u32;
    fn IsWindowVisible(window: Window) -> i32;
    fn GetWindowTextLengthW(window: Window) -> i32;
    fn PostMessageW(window: Window, message: u32, w: usize, l: isize) -> i32;
    fn SystemParametersInfoW(what: u32, number: u32, data: *mut c_void, save: u32) -> i32;
    fn GetDpiForSystem() -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, id: u32) -> *mut c_void;
    fn QueryFullProcessImageNameW(process: *mut c_void, kind: u32, name: *mut u16, size: *mut u32) -> i32;
}

/// The file that the process `id` runs, if this user may know it.
fn program_of(id: u32) -> Option<PathBuf> {
    const ASK_A_LITTLE: u32 = 0x1000;
    let mut name = vec![0_u16; 32768];
    let mut size = name.len() as u32;
    // SAFETY: `size` is the length of the buffer; the handle is closed once.
    let known = unsafe {
        let process = OpenProcess(ASK_A_LITTLE, 0, id);
        if process.is_null() {
            return None;
        }
        let known = QueryFullProcessImageNameW(process, 0, name.as_mut_ptr(), &mut size);
        CloseHandle(process);
        known
    };
    (known != 0).then(|| from_wide(&name).into())
}

/// Ask the windows of `program` to close, as their X does, except those of this process.
/// Returns the processes that had any.
pub fn close_windows_of(program: &Path) -> Vec<u32> {
    unsafe extern "system" fn each(window: Window, found: isize) -> i32 {
        let mut process = 0;
        // SAFETY: `found` is the list below, which nothing else uses during the call.
        unsafe {
            GetWindowThreadProcessId(window, &mut process);
            // Without the hidden window that brings a program its events: it would hang.
            if IsWindowVisible(window) != 0 && GetWindowTextLengthW(window) > 0 {
                (*(found as *mut Vec<(Window, u32)>)).push((window, process));
            }
        }
        1
    }
    const CLOSE: u32 = 0x10;
    let mut windows: Vec<(Window, u32)> = Vec::new();
    // SAFETY: the list outlives the call, which returns after the last window.
    unsafe { EnumWindows(each, &raw mut windows as isize) };

    let mut processes: Vec<u32> = windows.iter().map(|&(_, id)| id).filter(|&id| id != std::process::id()).collect();
    processes.sort_unstable();
    processes.dedup();
    let wanted = program.canonicalize().ok();
    processes.retain(|&id| wanted.is_some() && program_of(id).and_then(|p| p.canonicalize().ok()) == wanted);
    for (window, _) in windows.iter().filter(|(_, id)| processes.contains(id)) {
        // SAFETY: a window that is gone meanwhile only makes this fail.
        unsafe { PostMessageW(*window, CLOSE, 0, 0) };
    }
    processes
}

/// The part of the first screen that the taskbar leaves free: x, y, width and height, in
/// the units that windows are measured in at any scale of the screen.
pub fn free_screen() -> Option<[f32; 4]> {
    const WORK_AREA: u32 = 0x30;
    let mut free = Rect { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: this question is answered with one `Rect`.
    let (known, dpi) = unsafe { (SystemParametersInfoW(WORK_AREA, 0, (&raw mut free).cast(), 0), GetDpiForSystem()) };
    let units = |pixels: i32| pixels as f32 * 96.0 / dpi.max(1) as f32;
    (known != 0).then(|| [units(free.left), units(free.top), units(free.right - free.left), units(free.bottom - free.top)])
}

// ----- COM: shortcuts -------------------------------------------------------------------

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

const OLE: [u8; 8] = [0xC0, 0, 0, 0, 0, 0, 0, 0x46];
const SHELL_LINK: Guid = Guid(0x0002_1401, 0, 0, OLE);
const I_SHELL_LINK: Guid = Guid(0x0002_14F9, 0, 0, OLE);
const I_PERSIST_FILE: Guid = Guid(0x0000_010B, 0, 0, OLE);
const FOLDER_DESKTOP: Guid = Guid(0xB4BF_CC3A, 0xDB2C, 0x424C, [0xB0, 0x29, 0x7F, 0xE9, 0x9A, 0x87, 0xC6, 0x41]);
const FOLDER_START_MENU: Guid = Guid(0xA77F_5D77, 0x2E2B, 0x44C3, [0xA6, 0xA2, 0xAB, 0xA6, 0x01, 0x05, 0x4A, 0x51]);
const FOLDER_LOCAL_DATA: Guid = Guid(0xF1B3_2785, 0x6FBA, 0x4FCF, [0x9D, 0x55, 0x7B, 0x8E, 0x7F, 0x15, 0x70, 0x91]);

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *const c_void, kind: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(class: *const Guid, outer: *mut c_void, context: u32, id: *const Guid, out: *mut Com) -> i32;
    fn CoTaskMemFree(memory: *const c_void);
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHGetKnownFolderPath(id: *const Guid, flags: u32, token: *mut c_void, path: *mut *mut u16) -> i32;
    fn ShellExecuteExW(info: *mut ExecuteInfo) -> i32;
}

/// A COM object: a pointer to its table of functions.
type Com = *mut *const *const c_void;

fn com_result(code: i32) -> io::Result<()> {
    if code >= 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(code)) }
}

/// Holds one reference to a COM object.
struct Object(Com);

impl Object {
    /// The function at `slot` of the object's table.
    ///
    /// # Safety
    /// `F` must be the type of that function.
    unsafe fn function<F: Copy>(&self, slot: usize) -> F {
        // SAFETY: the table of a live object holds a function pointer in every slot.
        unsafe { std::mem::transmute_copy(&*(*self.0).add(slot)) }
    }

    fn cast(&self, id: &Guid) -> io::Result<Object> {
        let mut out: Com = null_mut();
        // SAFETY: slot 0 of every object is QueryInterface.
        let code = unsafe {
            self.function::<unsafe extern "system" fn(Com, *const Guid, *mut Com) -> i32>(0)(self.0, id, &mut out)
        };
        com_result(code).map(|()| Object(out))
    }

    /// Call the function at `slot` that takes one text.
    ///
    /// # Safety
    /// That must be its type.
    unsafe fn set_text(&self, slot: usize, text: impl AsRef<OsStr>) -> io::Result<()> {
        // SAFETY: by the contract of this function; the text ends with 0.
        com_result(unsafe {
            self.function::<unsafe extern "system" fn(Com, *const u16) -> i32>(slot)(self.0, wide(text).as_ptr())
        })
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: slot 2 of every object is Release, and this reference is given up once.
        unsafe { self.function::<unsafe extern "system" fn(Com) -> u32>(2)(self.0) };
    }
}

/// Run `work` with an empty shell link.
fn with_link<T>(work: impl FnOnce(&Object) -> io::Result<T>) -> io::Result<T> {
    const APARTMENT: u32 = 2;
    const IN_PROCESS: u32 = 1;
    // SAFETY: every successful CoInitializeEx is paired with CoUninitialize below, after the
    // object is gone; a thread that is already set up in another way can be used as it is.
    unsafe {
        let ready = CoInitializeEx(null(), APARTMENT) >= 0;
        let mut link: Com = null_mut();
        let made = com_result(CoCreateInstance(&SHELL_LINK, null_mut(), IN_PROCESS, &I_SHELL_LINK, &mut link));
        let result = made.map(|()| Object(link)).and_then(|link| work(&link));
        if ready {
            CoUninitialize();
        }
        result
    }
}

/// Write the shortcut `file` (`….lnk`) to `program`.
pub fn make_shortcut(file: &Path, program: &Path, about: &str) -> io::Result<()> {
    with_link(|link| {
        // SAFETY: these are SetPath, SetDescription and SetWorkingDirectory of IShellLinkW and
        // Save of IPersistFile, with their types.
        unsafe {
            link.set_text(20, program)?;
            link.set_text(7, about)?;
            link.set_text(9, program.parent().unwrap_or(Path::new("")))?;
            let on_disk = link.cast(&I_PERSIST_FILE)?;
            let save = on_disk.function::<unsafe extern "system" fn(Com, *const u16, i32) -> i32>(6);
            com_result(save(on_disk.0, wide(file).as_ptr(), 1))
        }
    })
}

/// The program that a shortcut starts.
pub fn shortcut_target(file: &Path) -> io::Result<PathBuf> {
    with_link(|link| {
        type GetPath = unsafe extern "system" fn(Com, *mut u16, i32, *mut c_void, u32) -> i32;
        let on_disk = link.cast(&I_PERSIST_FILE)?;
        let mut path = [0u16; 1024];
        // SAFETY: Load of IPersistFile and GetPath of IShellLinkW, with their types; the length
        // is that of the buffer, and the file information may be left out.
        unsafe {
            let load = on_disk.function::<unsafe extern "system" fn(Com, *const u16, u32) -> i32>(5);
            com_result(load(on_disk.0, wide(file).as_ptr(), 0))?;
            com_result(link.function::<GetPath>(3)(link.0, path.as_mut_ptr(), path.len() as i32, null_mut(), 0))?;
        }
        Ok(from_wide(&path).into())
    })
}

fn known_folder(id: &Guid) -> io::Result<PathBuf> {
    let mut path = null_mut();
    // SAFETY: `path` receives a text that ends with 0 and is freed after it was copied.
    unsafe {
        let code = SHGetKnownFolderPath(id, 0, null_mut(), &mut path);
        let result = com_result(code).map(|()| {
            let length = (0..).take_while(|&i| *path.add(i) != 0).count();
            OsString::from_wide(std::slice::from_raw_parts(path, length)).into()
        });
        CoTaskMemFree(path.cast());
        result
    }
}

pub fn desktop() -> io::Result<PathBuf> {
    known_folder(&FOLDER_DESKTOP)
}

pub fn start_menu() -> io::Result<PathBuf> {
    known_folder(&FOLDER_START_MENU)
}

pub fn local_data() -> io::Result<PathBuf> {
    known_folder(&FOLDER_LOCAL_DATA)
}

// ----- Programs that run as administrator -----------------------------------------------

#[repr(C)]
struct ExecuteInfo {
    size: u32,
    mask: u32,
    window: *mut c_void,
    verb: *const u16,
    file: *const u16,
    parameters: *const u16,
    directory: *const u16,
    show: i32,
    instance: *mut c_void,
    id_list: *mut c_void,
    class: *const u16,
    class_key: *mut c_void,
    hot_key: u32,
    icon: *mut c_void,
    process: *mut c_void,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn WaitForSingleObject(handle: *mut c_void, timeout_ms: u32) -> u32;
    fn GetExitCodeProcess(process: *mut c_void, code: *mut u32) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

/// Windows asks the user, then the program runs without a window. Returns its exit code.
fn run_as_administrator(program: &Path, parameters: &str) -> io::Result<u32> {
    const KEEP_PROCESS: u32 = 0x40;
    const FOREVER: u32 = u32::MAX;
    let (verb, file, parameters) = (wide("runas"), wide(program), wide(parameters));
    // SAFETY: the structure has its size set and its texts live until the process has ended;
    // the process handle is closed once.
    unsafe {
        let mut info: ExecuteInfo = std::mem::zeroed();
        info.size = size_of::<ExecuteInfo>() as u32;
        info.mask = KEEP_PROCESS;
        info.verb = verb.as_ptr();
        info.file = file.as_ptr();
        info.parameters = parameters.as_ptr();
        if ShellExecuteExW(&mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        WaitForSingleObject(info.process, FOREVER);
        let mut code = 0;
        let known = GetExitCodeProcess(info.process, &mut code);
        let error = io::Error::last_os_error();
        CloseHandle(info.process);
        if known == 0 { Err(error) } else { Ok(code) }
    }
}

/// Turn on the part of Windows that runs virtual machines. It works after a restart of the
/// computer.
pub fn turn_on_hypervisor_platform() -> Result<(), String> {
    const CANCELLED: i32 = 1223;
    const DONE: u32 = 0;
    const DONE_AFTER_RESTART: u32 = 3010;
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let dism = PathBuf::from(windows).join(r"System32\Dism.exe");
    let what = "/online /enable-feature /featurename:HypervisorPlatform /all /norestart /quiet";
    match run_as_administrator(&dism, what) {
        Ok(DONE | DONE_AFTER_RESTART) => Ok(()),
        Ok(code) => Err(format!("Windows could not turn it on (error {code:#x}).")),
        Err(e) if e.raw_os_error() == Some(CANCELLED) => Err("Windows was not allowed to turn it on.".into()),
        Err(e) => Err(format!("Windows could not turn it on: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_search_path_keeps_everything_else() {
        let key = format!(r"Software\OrdoVM-test-path-{}", std::process::id());
        let path = || RegistryKey::open(&key).unwrap().unwrap().text("Path").unwrap().unwrap();
        let dir = Path::new(r"C:\Programs\OrdoVM");

        change_search_path(&key, dir, false).unwrap();
        assert!(RegistryKey::open(&key).unwrap().unwrap().text("Path").unwrap().is_none(), "nothing to take out");
        change_search_path(&key, dir, true).unwrap();
        assert_eq!(path(), (r"C:\Programs\OrdoVM".into(), REG_EXPAND_SZ));
        change_search_path(&key, dir, false).unwrap();
        assert_eq!(path().0, "");

        // Longer than the first buffer, with a variable, an empty part and no kind of its own.
        let long = format!(r"%USERPROFILE%\bin;;C:\{};D:\ə", "x".repeat(3000));
        RegistryKey::create(&key).unwrap().set_text("Path", &long).unwrap();
        change_search_path(&key, dir, true).unwrap();
        change_search_path(&key, dir, true).unwrap();
        assert_eq!(path(), (format!(r"{long};C:\Programs\OrdoVM").into(), REG_SZ));
        change_search_path(&key, Path::new(r"c:\programs\ordovm"), false).unwrap();
        assert_eq!(path(), (long.into(), REG_SZ));

        delete_registry_key(&key).unwrap();
        assert!(RegistryKey::open(&key).unwrap().is_none());
        delete_registry_key(&key).unwrap();
    }

    #[test]
    fn a_shortcut_starts_its_program() {
        let dir = std::env::temp_dir().join(format!("ordovm-shortcut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (link, program) = (dir.join("Test.lnk"), dir.join("a program.exe"));
        std::fs::write(&program, "MZ").unwrap();
        make_shortcut(&link, &program, "A test").unwrap();
        // Windows may write the short names of the folders.
        let target = shortcut_target(&link).unwrap().canonicalize().unwrap();
        assert_eq!(target, program.canonicalize().unwrap());
        assert!(shortcut_target(&dir.join("missing.lnk")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(desktop().unwrap().is_dir() && start_menu().unwrap().is_dir() && local_data().unwrap().is_dir());
    }
}
