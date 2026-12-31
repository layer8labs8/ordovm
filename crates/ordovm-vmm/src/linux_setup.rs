//! New Linux VMs with a complete system: services, a user, tools and an SSH server.

use crate::MicroVm;
use crate::manager::{DesktopSpec, ManagedVmSpec, SharedDirSpec, VmManager};
use ordovm_dev::cmos::ResetSignal;
use ordovm_dev::virtio::blk::DiskMode;
use ordovm_dev::virtio::nat::NetSimConfig;
use ordovm_image::{GENERIC_LINUX_INIT_SCRIPT, LINUX_SETUP_SCRIPT, OsCatalogEntry};
use ordovm_proto::{GuestRequest, GuestResponse};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Memory for the installation; the VM itself may have less later.
const SETUP_RAM_MIB: usize = 1024;
/// Users and groups that Debian, Ubuntu and Fedora have from the beginning, or get with the packages.
/// `useradd` refuses the groups, and the users have no home and no shell.
const TAKEN: &[&str] = &[
    "root", "daemon", "bin", "sys", "sync", "games", "man", "lp", "mail", "news", "uucp", "proxy", "www-data", "backup", "list",
    "irc", "nobody", "nogroup", "adm", "tty", "disk", "kmem", "dialout", "fax", "voice", "cdrom", "floppy", "tape", "sudo", "wheel",
    "audio", "dip", "operator", "src", "shadow", "utmp", "video", "sasl", "plugdev", "staff", "users", "input", "render", "kvm",
    "sgx", "clock", "crontab", "messagebus", "dbus", "sshd", "polkitd", "lightdm", "pulse", "pulse-access", "avahi", "rtkit",
    "geoclue", "tss", "halt", "shutdown", "ftp", "lock", "mem", "nopasswdlogin", "netdev", "bluetooth", "scanner", "ssl-cert",
];
/// Without any news for so long, the installation is taken for dead.
const PATIENCE: Duration = Duration::from_secs(180);
pub const DEFAULT_USER: &str = "user";
/// Memory and disk that a graphical desktop with a browser is comfortable with.
pub const DESKTOP_RAM_MIB: usize = 1536;
pub const DESKTOP_DISK_MIB: u64 = 12 * 1024;

/// How the system inside of a new VM is to be.
#[derive(Debug, Clone)]
pub struct LinuxSetup {
    /// Works in the terminal, without a password, and may use `sudo`.
    pub user: String,
    /// Such as `Asia/Baku`; that of this computer by default.
    pub time_zone: Option<String>,
    /// Public keys that SSH lets in, one per line.
    pub ssh_keys: String,
    /// With a graphical desktop on a screen of this size.
    pub desktop: Option<DesktopSpec>,
    /// Keyboard layouts of the desktop, such as `az,us`; those of this computer by default.
    pub keyboard: String,
}

impl Default for LinuxSetup {
    fn default() -> Self {
        Self {
            user: DEFAULT_USER.into(),
            time_zone: host_time_zone(),
            ssh_keys: String::new(),
            desktop: None,
            keyboard: host_keyboard(),
        }
    }
}

/// The virtual hardware of a new VM.
pub struct NewVm {
    pub name: String,
    pub vcpus: u32,
    pub ram_mib: usize,
    pub kernel: PathBuf,
    pub disk_mib: u64,
    pub shared_dirs: Vec<SharedDirSpec>,
    pub net: NetSimConfig,
}

impl VmManager {
    /// Create a VM with `system` on its disk. With a `setup` it is made ready for every day, which
    /// needs the internet; without, it is the bare system.
    /// `progress` gets what happens and how much of the whole is done, in percent.
    pub fn create_linux(
        &self,
        mut vm: NewVm,
        system: &OsCatalogEntry,
        setup: Option<&LinuxSetup>,
        progress: &mut dyn FnMut(&str, u32),
    ) -> Result<ManagedVmSpec, String> {
        if let Some(setup) = setup {
            setup.check()?;
        }
        if !system.supports_ext4_rootfs {
            return Err(format!("{} cannot be set up this way yet", system.display_name));
        }
        let desktop = setup.and_then(|s| s.desktop);
        if desktop.is_some() {
            // The usual kernel has no driver for the screen.
            vm.kernel = crate::paths::android_kernel();
            if !vm.kernel.is_file() {
                return Err("a desktop needs the kernel that OrdoVM builds: run `ordovm android build-kernel` first".into());
            }
        }
        progress("Getting the system", 0);
        let agent = std::fs::read(crate::paths::guestd()).map_err(|e| format!("no agent for Linux: {e}"))?;
        let files = ordovm_image::catalog_rootfs(system, &crate::paths::data_dir()).map_err(|e| e.to_string())?;
        progress("Preparing the disk", 5);
        let (packed, _) =
            ordovm_image::tar_gz_to_cpio_initramfs(&files, GENERIC_LINUX_INIT_SCRIPT.as_bytes(), Some(&agent))
                .map_err(|e| e.to_string())?;
        let initrd = std::env::temp_dir().join(format!("ordovm-{}-{}.cpio.gz", std::process::id(), vm.name));
        std::fs::write(&initrd, packed).map_err(|e| format!("{}: {e}", initrd.display()))?;
        let name = vm.name.clone();
        let created = self.create_rootfs_disk_vm(
            &name, vm.vcpus, vm.ram_mib, vm.kernel, &initrd, vm.disk_mib, DiskMode::Persistent, vm.shared_dirs, vm.net,
        );
        let _ = std::fs::remove_file(&initrd);
        let mut spec = created?;
        if let Some(setup) = setup {
            spec.desktop = desktop;
            // Nobody may start it on the same disk meanwhile.
            let lock = self.lock(&name)?;
            let outcome = self.save_spec(&spec).and_then(|()| set_up(&spec, setup, progress));
            drop(lock);
            if let Err(e) = outcome {
                let _ = self.delete(&name);
                return Err(e);
            }
        }
        progress("Ready", 100);
        Ok(spec)
    }
}

impl LinuxSetup {
    /// These end up in a script and in files of the system.
    fn check(&self) -> Result<(), String> {
        let letters = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_';
        let first = self.user.starts_with(|c: char| c.is_ascii_lowercase());
        if !first || self.user.len() > 32 || !self.user.chars().all(letters) || self.user == "root" {
            return Err(format!("`{}` cannot be a user: use a-z, 0-9, - and _, a letter first", self.user));
        }
        if TAKEN.contains(&self.user.as_str()) || self.user.starts_with("systemd-") {
            return Err(format!("Linux needs the name `{}` for itself; choose another one", self.user));
        }
        let zone = |c: char| c.is_ascii_alphanumeric() || "/_+-".contains(c);
        if self.time_zone.as_ref().is_some_and(|z| !z.chars().all(zone)) {
            return Err("a time zone looks like `Asia/Baku`".into());
        }
        if !self.keyboard.chars().all(|c| c.is_ascii_lowercase() || c == ',') {
            return Err("keyboard layouts look like `az,us`".into());
        }
        if self.ssh_keys.contains("PRIVATE KEY") {
            return Err("this is a private key; SSH needs the public one, which ends with `.pub`".into());
        }
        let of_ssh = |line: &str| {
            let mut words = line.split_whitespace().skip_while(|w| !["ssh-", "ecdsa-", "sk-"].iter().any(|kind| w.starts_with(kind)));
            words.next().is_some() && words.next().is_some_and(|key| key.starts_with("AAAA"))
        };
        let lines = self.ssh_keys.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
        if let Some(line) = lines.into_iter().find(|line| !of_ssh(line)) {
            let begin: String = line.chars().take(40).collect();
            return Err(format!("this is no public key of SSH: `{begin}`; it looks like `ssh-ed25519 AAAA…` (PuTTYgen shows it at the top)"));
        }
        Ok(())
    }

    fn script(&self, host_name: &str) -> String {
        let quoted = |s: &str| format!("'{}'", s.trim().replace('\'', r"'\''"));
        format!(
            "export ORDOVM_USER={} ORDOVM_HOSTNAME={} ORDOVM_TIMEZONE={} ORDOVM_SSH_KEYS={} ORDOVM_DESKTOP={} \
             ORDOVM_KEYBOARD={}\n{LINUX_SETUP_SCRIPT}",
            quoted(&self.user),
            quoted(host_name),
            quoted(present_name(self.time_zone.as_deref().unwrap_or("Etc/UTC"))),
            quoted(&self.ssh_keys),
            u8::from(self.desktop.is_some()),
            quoted(&self.keyboard),
        )
    }
}

/// Windows (ICU) goes on using the old names of some time zones. Since Ubuntu 24.04 and Debian 13
/// those are in a package of their own, `tzdata-legacy`, and the clock would stay at UTC.
fn present_name(zone: &str) -> &str {
    const RENAMED: [(&str, &str); 18] = [
        ("Africa/Asmera", "Africa/Asmara"),
        ("America/Buenos_Aires", "America/Argentina/Buenos_Aires"),
        ("America/Catamarca", "America/Argentina/Catamarca"),
        ("America/Cordoba", "America/Argentina/Cordoba"),
        ("America/Godthab", "America/Nuuk"),
        ("America/Indianapolis", "America/Indiana/Indianapolis"),
        ("America/Jujuy", "America/Argentina/Jujuy"),
        ("America/Louisville", "America/Kentucky/Louisville"),
        ("America/Mendoza", "America/Argentina/Mendoza"),
        ("Asia/Calcutta", "Asia/Kolkata"),
        ("Asia/Katmandu", "Asia/Kathmandu"),
        ("Asia/Rangoon", "Asia/Yangon"),
        ("Asia/Saigon", "Asia/Ho_Chi_Minh"),
        ("Atlantic/Faeroe", "Atlantic/Faroe"),
        ("Europe/Kiev", "Europe/Kyiv"),
        ("Pacific/Enderbury", "Pacific/Kanton"),
        ("Pacific/Ponape", "Pacific/Pohnpei"),
        ("Pacific/Truk", "Pacific/Chuuk"),
    ];
    RENAMED.iter().find(|(old, _)| *old == zone).map_or(zone, |(_, new)| new)
}

/// A name that Linux takes for a computer.
pub(crate) fn host_name(vm: &str) -> String {
    let name: String = vm.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let name = name.trim_matches('-');
    if name.is_empty() { "ordovm".into() } else { name.into() }
}

/// Start the bare system, let the script work in it, and switch it off.
fn set_up(spec: &ManagedVmSpec, setup: &LinuxSetup, progress: &mut dyn FnMut(&str, u32)) -> Result<(), String> {
    let mut config = spec.vm_config(DiskMode::Persistent);
    config.ram_mib = config.ram_mib.max(SETUP_RAM_MIB);
    config.net_sim = NetSimConfig { enable_nat: true, ..Default::default() };
    config.shared_dirs.clear();
    let mut vm = MicroVm::new(config).map_err(|e| e.to_string())?;
    spec.load_kernel(&mut vm)?;
    // Nobody needs a half finished system after a power failure.
    vm.sync_disks_at_the_end();
    let off = vm.off_signal();
    vm.start();

    let start = Instant::now();
    while !matches!(vm.rpc_call(GuestRequest::Ping { seq: 0 }, Duration::from_millis(500)), Ok(GuestResponse::Pong { .. })) {
        if off.is_triggered() || start.elapsed() > Duration::from_secs(60) {
            return Err("the new system does not start".into());
        }
    }
    let script = setup.script(&host_name(&spec.name));
    run(&mut vm, &["cat > /run/setup.sh <<'END_OF_SETUP'\n", &script, "\nEND_OF_SETUP"].concat())?;
    run(
        &mut vm,
        "(sh /run/setup.sh </dev/null >/run/setup.log 2>&1 3>/run/setup.status; echo \"end:$?\" >>/run/setup.status) \
         >/dev/null 2>&1 &",
    )?;
    let (mut last, mut news) = (String::new(), Instant::now());
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let status = run(&mut vm, "grep -E '^(phase|end):' /run/setup.status | tail -n 1; tail -n 1 /run/setup.status")?;
        if let Some(code) = status.lines().find_map(|l| l.strip_prefix("end:")) {
            if code == "0" {
                break;
            }
            let log = run(&mut vm, "grep -E '^(E|Err|W):?' /run/setup.log | tail -n 5; tail -n 5 /run/setup.log")?;
            return Err(format!("setting up Linux failed; is this computer on the internet?\n{}", log.trim()));
        }
        let (phase, percent) = progress_of(&status);
        progress(phase, percent);
        if status != last {
            (last, news) = (status, Instant::now());
        } else if news.elapsed() > PATIENCE {
            return Err("setting up Linux got stuck; is this computer on the internet?".into());
        }
    }
    run(&mut vm, "(sleep 0.1; exec /usr/local/bin/ordovm-guestd --poweroff) >/dev/null 2>&1 &")?;
    wait_until_off(&off)
}

fn wait_until_off(off: &ResetSignal) -> Result<(), String> {
    let start = Instant::now();
    while !off.is_triggered() {
        if start.elapsed() > Duration::from_secs(20) {
            return Err("the new system does not switch off".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn run(vm: &mut MicroVm, command: &str) -> Result<String, String> {
    let request = GuestRequest::Exec { program: "sh".into(), args: vec!["-c".into(), command.into()], timeout_ms: 20_000 };
    match vm.rpc_call(request, Duration::from_secs(25)) {
        Ok(GuestResponse::ExecResult { stdout, .. }) => Ok(stdout),
        Ok(other) => Err(format!("unexpected answer of the new system: {other:?}")),
        Err(e) => Err(e.to_string()),
    }
}

/// What the status of the script says: the phase, then the newest line, often one of apt's
/// `pmstatus:curl:61.5:Unpacking curl`.
fn progress_of(status: &str) -> (&'static str, u32) {
    let phase = status.lines().next().and_then(|l| l.strip_prefix("phase:")).unwrap_or_default();
    let news: Vec<&str> = status.lines().last().unwrap_or_default().split(':').collect();
    let part = news.get(2).and_then(|p| p.parse::<f32>().ok()).unwrap_or(0.0).clamp(0.0, 100.0) / 100.0;
    let within = |from: f32, to: f32| (from + (to - from) * part) as u32;
    match (phase, news.first()) {
        ("lists", _) => ("Looking for packages", within(10.0, 20.0)),
        ("packages", Some(&"pmstatus")) => ("Installing", within(45.0, 95.0)),
        ("packages", _) => ("Downloading packages", within(20.0, 45.0)),
        ("settings" | "user" | "services", _) => ("Setting up", 96),
        ("ready", _) => ("Setting up", 98),
        _ => ("Starting the system", 8),
    }
}

/// The time zone of this computer by its international name.
#[cfg(windows)]
pub fn host_time_zone() -> Option<String> {
    use std::ffi::{c_char, c_void};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *const c_void;
    }
    const SYSTEM32_ONLY: u32 = 0x800;
    type DefaultTimeZone = unsafe extern "C" fn(*mut u16, i32, *mut i32) -> i32;
    let name: Vec<u16> = "icu.dll\0".encode_utf16().collect();
    let mut zone = [0u16; 128];
    let mut error = 0;
    // SAFETY: a library of Windows itself; the function has had this shape since it is part of it,
    // and writes at most as much as the buffer holds.
    let length = unsafe {
        let library = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), SYSTEM32_ONLY);
        if library.is_null() {
            return None;
        }
        let function = GetProcAddress(library, c"ucal_getDefaultTimeZone".as_ptr());
        if function.is_null() {
            return None;
        }
        let function = std::mem::transmute::<*const c_void, DefaultTimeZone>(function);
        function(zone.as_mut_ptr(), zone.len() as i32, &mut error)
    };
    // Below zero are warnings.
    (error <= 0).then(|| String::from_utf16_lossy(zone.get(..length.max(0) as usize).unwrap_or_default())).filter(|z| z.contains('/'))
}

#[cfg(not(windows))]
pub fn host_time_zone() -> Option<String> {
    let target = std::fs::read_link("/etc/localtime").ok()?;
    target.to_str()?.split_once("zoneinfo/").map(|(_, zone)| zone.to_string())
}

/// The layouts of this computer in the words of Linux, the usual one first. English is always
/// there, for commands.
pub fn host_keyboard() -> String {
    let mut layouts: Vec<&str> = host_languages().into_iter().filter_map(layout_of).collect();
    layouts.push("us");
    let mut seen = std::collections::HashSet::new();
    layouts.retain(|l| seen.insert(*l));
    // The X server has room for four.
    layouts.truncate(4);
    layouts.join(",")
}

/// Languages of Windows (the low half of a layout's number) and their usual keyboards.
fn layout_of(language: u16) -> Option<&'static str> {
    Some(match language {
        0x0809 => "gb",
        0x0807 | 0x100C => "ch",
        0x080C | 0x0813 => "be",
        0x0416 => "br",
        _ => match language & 0x3FF {
            0x02 => "bg",
            0x05 => "cz",
            0x06 => "dk",
            0x07 => "de",
            0x08 => "gr",
            0x09 => "us",
            0x0A => "es",
            0x0B => "fi",
            0x0C => "fr",
            0x0D => "il",
            0x0E => "hu",
            0x10 => "it",
            0x11 => "jp",
            0x12 => "kr",
            0x13 => "nl",
            0x14 => "no",
            0x15 => "pl",
            0x16 => "pt",
            0x18 => "ro",
            0x19 => "ru",
            0x1B => "sk",
            0x1D => "se",
            0x1F => "tr",
            0x22 => "ua",
            0x23 => "by",
            0x25 => "ee",
            0x26 => "lv",
            0x27 => "lt",
            0x29 => "ir",
            0x2B => "am",
            0x2C => "az",
            0x37 => "ge",
            0x3F => "kz",
            0x43 => "uz",
            _ => return None,
        },
    })
}

#[cfg(windows)]
fn host_languages() -> Vec<u16> {
    use std::ffi::c_void;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetKeyboardLayoutList(count: i32, list: *mut *mut c_void) -> i32;
        fn SystemParametersInfoW(action: u32, param: u32, value: *mut c_void, flags: u32) -> i32;
    }
    const SPI_GETDEFAULTINPUTLANG: u32 = 0x59;
    let mut usual: *mut c_void = std::ptr::null_mut();
    let mut list = [std::ptr::null_mut(); 16];
    // SAFETY: both write at most what they are given room for.
    let count = unsafe {
        SystemParametersInfoW(SPI_GETDEFAULTINPUTLANG, 0, (&raw mut usual).cast(), 0);
        GetKeyboardLayoutList(list.len() as i32, list.as_mut_ptr())
    };
    let all = list.into_iter().take(count.max(0) as usize);
    std::iter::once(usual).chain(all).map(|layout| layout as usize as u16).collect()
}

#[cfg(not(windows))]
fn host_languages() -> Vec<u16> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_never_goes_back() {
        let steps = [
            "",
            "phase:lists\nphase:lists\n",
            "phase:lists\ndlstatus:3:50.0:Retrieving file 3 of 34\n",
            "phase:packages\nphase:packages\n",
            "phase:packages\ndlstatus:9:80.5:Retrieving file 9 of 60\n",
            "phase:packages\npmstatus:curl:1.5:Unpacking curl\n",
            "phase:packages\npmstatus:curl:99.0:Configuring curl\n",
            "phase:user\nphase:user\n",
            "phase:ready\nphase:ready\n",
        ];
        let percents: Vec<u32> = steps.iter().map(|s| progress_of(s).1).collect();
        assert!(percents.is_sorted(), "{percents:?}");
        assert_eq!((percents[2], percents[5]), (15, 45));
    }

    #[test]
    fn settings_cannot_break_out_of_the_script() {
        let mut setup = LinuxSetup { ssh_keys: "ssh-ed25519 AAAA it's me".into(), ..Default::default() };
        assert_eq!(setup.check(), Ok(()));
        assert!(setup.script("a").contains(r"ORDOVM_SSH_KEYS='ssh-ed25519 AAAA it'\''s me'"));
        for user in ["", "root", "a b", "1a", "x;reboot", "Ä"] {
            setup.user = user.into();
            assert!(setup.check().is_err(), "{user}");
        }
        assert_eq!(host_name("My VM_1"), "my-vm-1");
        assert_eq!(host_name("--"), "ordovm");
    }

    #[test]
    fn keyboards_have_the_names_linux_gives_them() {
        assert_eq!([0x042C, 0x0409, 0x0809, 0x0C07].map(layout_of), [Some("az"), Some("us"), Some("gb"), Some("de")]);
        let here = LinuxSetup::default();
        assert_eq!(here.check(), Ok(()));
        assert!(here.keyboard.split(',').any(|l| l == "us"), "{}", here.keyboard);
    }

    #[test]
    fn this_computer_knows_its_time_zone() {
        if cfg!(windows) {
            assert!(host_time_zone().is_some_and(|z| z.contains('/')), "{:?}", host_time_zone());
        }
    }

    #[test]
    fn old_names_of_time_zones_are_replaced() {
        let zone = |z: &str| LinuxSetup { time_zone: Some(z.into()), ..Default::default() }.script("a");
        assert!(zone("Asia/Calcutta").contains("ORDOVM_TIMEZONE='Asia/Kolkata'"));
        assert!(zone("Europe/Kiev").contains("ORDOVM_TIMEZONE='Europe/Kyiv'"));
        assert!(zone("Asia/Baku").contains("ORDOVM_TIMEZONE='Asia/Baku'"));
    }

    #[test]
    fn names_of_the_system_and_other_files_are_refused() {
        for user in ["sudo", "mail", "games", "staff", "systemd-network"] {
            assert!(LinuxSetup { user: user.into(), ..Default::default() }.check().unwrap_err().contains("choose another"));
        }
        let keys = |keys: &str| LinuxSetup { ssh_keys: keys.into(), ..Default::default() }.check();
        for good in ["", "ssh-ed25519 AAAAC3 me@pc\r\necdsa-sha2-nistp256 AAAAE2 b\n", "# mine\nno-pty ssh-rsa AAAAB3 it's me"] {
            assert_eq!(keys(good), Ok(()), "{good}");
        }
        for bad in ["hello", "ssh-rsa", "---- BEGIN SSH2 PUBLIC KEY ----\nComment: x\nAAAAB3"] {
            assert!(keys(bad).is_err(), "{bad}");
        }
    }
}
