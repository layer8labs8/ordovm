//! Linux VMs of `ordovm vm` in the lab: they run like Android devices, with a text console
//! instead of a screen, or with both when they have a graphical desktop.

use crate::service::{Booted, Booter, DID_NOT_SHUT_DOWN, Machine, PATIENCE_WITH_COMMANDS, Screen, add_point, check_memory, suspend};
use crate::watch::{Frames, Live};
use crate::{Machines, watch};
use ordovm_ai::{AgentRuntime, LiveAgentSession, SharedRuntime};
use ordovm_dev::cmos::ResetSignal;
use ordovm_dev::virtio::blk::DiskMode;
use ordovm_proto::{GuestRequest, GuestResponse};
use ordovm_vmm::manager::VmLock;
use ordovm_vmm::{MicroVm, PowerButton, SerialConsole};
use std::io::{self, BufRead, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How the lab calls the Linux VM `name`. Android devices go by their plain name.
pub fn key(name: &str) -> String {
    format!("{PREFIX}{name}")
}

/// The VM's name if `key` belongs to a Linux VM.
pub fn vm_name(key: &str) -> Option<&str> {
    key.strip_prefix(PREFIX)
}

const PREFIX: &str = "vm:";

/// The agent ends all programs, writes everything to the disk and mounts it read-only. `init` may
/// not offer anything of the kind: it is often just a shell.
/// Systems made before the program got its present name have an old agent, which only does the
/// last part; the shell sees to the rest there.
const POWER_OFF: &str = "sync; (trap '' TERM HUP; sleep 0.1; \
    [ -x /usr/local/bin/ordovm-guestd ] && exec /usr/local/bin/ordovm-guestd --poweroff; \
    kill -s TERM -- -1; kill -s HUP -- -1; sleep 1; kill -s KILL -- -1; \
    /usr/local/bin/droidbox-guestd --poweroff || poweroff -f) >/dev/null 2>&1 &";

/// Whether X draws with the graphics card or by itself. Without a card that draws, its own way is
/// the fastest, and what programs do with OpenGL is slow. The settings are changed when the
/// machine has got or lost the card since the last start; X usually has not read them yet.
const DRAW_WITH_WHAT_IS_THERE: &str = r#"file=/etc/X11/xorg.conf.d/10-ordovm.conf; grep -q AccelMethod $file || exit 0
case $(cat /sys/bus/virtio/drivers/virtio_gpu/virtio*/features) in 1*) by=glamor ;; *) by=none ;; esac
grep -q "\"AccelMethod\" \"$by\"" $file && exit 0
sed -i "s/\"AccelMethod\" \"[a-z]*\"/\"AccelMethod\" \"$by\"/" $file
sed -i /^WEBKIT_DISABLE_DMABUF_RENDERER=/d /etc/environment
[ $by = glamor ] || echo WEBKIT_DISABLE_DMABUF_RENDERER=1 >> /etc/environment
systemctl --no-block try-restart lightdm.service"#;

/// Boots a Linux VM in this process.
pub(crate) struct LinuxBooter;

struct LinuxMachine {
    runtime: Mutex<Option<SharedRuntime>>,
    off: ResetSignal,
    power_button: PowerButton,
    /// Whether there is an agent inside, which shuts the system down.
    has_agent: bool,
    /// Whether it runs from an ISO file, with nothing to lose.
    installer: bool,
    /// Where its state is kept when it is suspended; `None` if it forgets its changes anyway.
    state: Option<PathBuf>,
    console: Arc<SerialConsole>,
    _lock: VmLock,
}

impl Machine for LinuxMachine {
    fn stop(&self) -> Result<(), String> {
        let Some(runtime) = self.runtime.lock().unwrap_or_else(|e| e.into_inner()).take() else { return Ok(()) };
        if self.off.is_triggered() {
            return Ok(());
        }
        let mut patience = Duration::from_secs(10);
        let mut press = None;
        // It does one thing after the other, and a command can take minutes.
        let agent = self.has_agent.then(|| runtime.lock_within(PATIENCE_WITH_COMMANDS));
        let answer = agent.map(|agent| match agent {
            Some(mut agent) => agent.exec("sh", &["-c".into(), POWER_OFF.into()], 20_000).map(drop).map_err(|e| e.to_string()),
            None => Err("it is busy with a command".into()),
        });
        if let Some(Err(e)) = &answer {
            tracing::warn!("the agent does not answer, so the power button shuts Linux down: {e}");
        }
        let told = matches!(answer, Some(Ok(())));
        if !told && !self.off.is_triggered() {
            // It stops its services first, and may give each of them 90 seconds. An installer often
            // does not listen at all.
            self.power_button.shut_down();
            press = Some(Instant::now() + Duration::from_secs(10));
            patience = Duration::from_secs(if self.installer { 40 } else { 100 });
        }
        let deadline = Instant::now() + patience;
        while !self.off.is_triggered() && Instant::now() < deadline {
            if press.take_if(|at| Instant::now() >= *at).is_some() {
                self.power_button.press();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        match self.off.is_triggered() || self.installer {
            true => Ok(()),
            false => Err(DID_NOT_SHUT_DOWN.into()),
        }
    }

    fn suspend(&self) -> Result<(), String> {
        let state = self.state.as_ref().ok_or("a VM whose disk forgets its changes cannot be suspended")?;
        suspend(&self.runtime, &self.off, state)
    }

    fn add_point(&self, machines: &Machines, key: &str, called: &str) -> Result<(), String> {
        add_point(&self.runtime, machines, key, called)
    }

    fn turned_off(&self) -> bool {
        self.off.is_triggered()
    }

    fn wants_restart(&self) -> bool {
        // A system that crashed asks for a restart too, and could go on like that forever.
        self.off.wants_restart() && !has(&self.console.read_since(&mut 0), b"Kernel panic - not syncing")
    }
}

impl Booter for LinuxBooter {
    fn boot(&self, machines: &Machines, key: &str) -> Result<Booted, String> {
        let name = vm_name(key).ok_or_else(|| format!("`{key}` is not a Linux VM"))?;
        let manager = machines.vms.as_ref().ok_or("no Linux VMs")?;
        manager.get(name)?;
        let lock = manager.lock_suspended(name)?;
        let spec = manager.get(name)?;
        check_memory(spec.ram_mib)?;
        let mut vm = MicroVm::new(spec.vm_config(spec.disk_mode)).map_err(|e| e.to_string())?;
        let suspended = manager.suspend_path(name);
        let go_on = suspended.is_file();
        let mut installer = false;
        if go_on {
            vm.go_on_from(&suspended).map_err(|e| format!("cannot go on from the saved state: {e}"))?;
            // The disk changes from now on.
            std::fs::remove_file(&suspended).map_err(|e| format!("{}: {e}", suspended.display()))?;
        } else {
            installer = spec.load_kernel(&mut vm)?;
        }
        let _ = manager.touch_started(name);
        let (console, off, power_button) = (vm.serial_console(), vm.off_signal(), vm.power_button());
        vm.start();
        if spec.installed {
            // There is no agent to wait for: what it does is on its console.
        } else if !go_on {
            wait_for_agent(&mut vm, &off, &console)?;
            give_shell_a_terminal(&mut vm, &console);
            if spec.desktop.is_some() {
                choose_how_to_draw(&mut vm);
            }
        } else if let Err(e) = vm.set_guest_clock() {
            tracing::warn!("{e}");
        }
        let session = LiveAgentSession::new(vm, false).map_err(|e| e.to_string())?;
        let session = if spec.installed { session.without_agent() } else { session };
        let live = Live { touch: session.touch_handle(), frames: Frames::Display(session.display()) };
        let runtime = SharedRuntime::new(Box::new(session));
        let console = Arc::new(console);
        Ok(Booted {
            runtime: runtime.clone(),
            screen: match spec.desktop {
                Some(_) => Screen::Desktop(live, console.clone()),
                None => Screen::Console(console.clone()),
            },
            quickboot: false,
            snapshot_bytes: None,
            machine: Box::new(LinuxMachine {
                runtime: Mutex::new(Some(runtime)),
                off,
                power_button,
                has_agent: !spec.installed,
                installer,
                state: (spec.disk_path.is_none() || spec.disk_mode != DiskMode::CopyOnWrite).then_some(suspended),
                console,
                _lock: lock,
            }),
        })
    }
}

fn has(output: &[u8], word: &[u8]) -> bool {
    output.windows(word.len()).any(|w| w == word)
}

/// Wait until the agent answers, which the system starts right before its shell. A system
/// without it can still be used through its console.
fn wait_for_agent(vm: &mut MicroVm, off: &ResetSignal, console: &SerialConsole) -> Result<(), String> {
    let (begin, mut listens) = (Instant::now(), false);
    while begin.elapsed() < Duration::from_secs(60) {
        if off.is_triggered() {
            let output = console.read_since(&mut 0);
            let output = String::from_utf8_lossy(&output);
            let tail: Vec<&str> = output.lines().rev().take(8).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            return Err(format!("Linux switched itself off while starting:\n{}", tail.join("\n")));
        }
        // Until the agent has opened its line, Linux treats it as a terminal: it sends everything
        // back and swallows some of it, and the agent may not find its way into the rest.
        if !listens && begin.elapsed() < Duration::from_secs(15) {
            listens = has(&console.read_since(&mut 0), b"RPC_LISTENING");
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        let answer = vm.rpc_call(GuestRequest::Ping { seq: 0 }, Duration::from_millis(500));
        if matches!(answer, Ok(GuestResponse::Pong { .. })) {
            return Ok(());
        }
    }
    Ok(())
}

/// Older images start their shell without a controlling terminal, so Ctrl+C reaches nobody.
/// Let such a shell start others that have it, one after the other: when one ends, its terminal
/// is closed for everybody. (Not in its own place: `setsid` may fork, and the end of the first
/// process is the end of the system.)
fn give_shell_a_terminal(vm: &mut MicroVm, console: &SerialConsole) {
    // systemd has logins with everything that belongs to them.
    let first = GuestRequest::Exec { program: "cat".into(), args: vec!["/proc/1/comm".into()], timeout_ms: 5_000 };
    if matches!(vm.rpc_call(first, Duration::from_secs(8)), Ok(GuestResponse::ExecResult { stdout, .. }) if stdout.trim() == "systemd") {
        return;
    }
    // Field 7 is the controlling terminal of the first process.
    let check = "read -r _ name _ _ _ _ tty _ < /proc/1/stat; command -v setsid >/dev/null && [ \"$tty\" = 0 ] && \
                 case $name in '(bash)') echo '/bin/bash --norc -i';; '(sh)') echo '/bin/sh -i';; esac";
    let request =
        GuestRequest::Exec { program: "sh".into(), args: vec!["-c".into(), check.into()], timeout_ms: 5_000 };
    let mut position = 0;
    let mut printed = Vec::new();
    // The prompt may be followed by control sequences.
    let at_prompt = |printed: &[u8]| {
        let line = printed.rsplit(|&b| b == b'\n').next().unwrap_or_default();
        line.windows(2).any(|w| w == b"# " || w == b"$ ")
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    // The agent answers a moment before the script in front of the shell is done.
    while Instant::now() < deadline {
        printed.extend(console.read_since(&mut position));
        if at_prompt(&printed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !at_prompt(&printed) {
        return;
    }
    if let Ok(GuestResponse::ExecResult { stdout, .. }) = vm.rpc_call(request, Duration::from_secs(8)) {
        let shell = stdout.trim();
        if !shell.is_empty() {
            let tty = "</dev/ttyS0 >/dev/ttyS0 2>&1";
            // The first thing the new shell does is to clear away this line.
            let start = r"printf '\033[H\033[2J'; uname -sr; export TERM=xterm-256color";
            let line = format!("{start}; while sleep 0.1; do setsid -c {shell} {tty}; {start}; done\r");
            console.send(line.as_bytes());
        }
    }
}

fn choose_how_to_draw(vm: &mut MicroVm) {
    let args = vec!["-c".into(), DRAW_WITH_WHAT_IS_THERE.into()];
    let request = GuestRequest::Exec { program: "sh".into(), args, timeout_ms: 5_000 };
    match vm.rpc_call(request, Duration::from_secs(8)) {
        Ok(GuestResponse::ExecResult { exit_code: 0, .. }) => {}
        other => tracing::warn!("cannot tell the desktop how to draw: {other:?}"),
    }
}

/// A text console: what the machine prints, and a way to type.
pub trait Console: Send + Sync + 'static {
    /// Output since `position`, which starts at 0 and is moved to the end.
    fn read_since(&self, position: &mut u64) -> Vec<u8>;
    fn send(&self, bytes: &[u8]);
}

impl Console for SerialConsole {
    fn read_since(&self, position: &mut u64) -> Vec<u8> {
        SerialConsole::read_since(self, position)
    }

    fn send(&self, bytes: &[u8]) {
        SerialConsole::send(self, bytes);
    }
}

/// Connect a viewer to a console: everything printed so far, then both directions live, as
/// plain bytes.
pub(crate) fn serve(stream: &TcpStream, console: Arc<dyn Console>, running: &dyn Fn() -> bool) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(None)?;
    let mut out = stream.try_clone()?;
    out.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: ordovm-console\r\n\r\n")?;
    let mut input = stream.try_clone()?;
    let typed = console.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = input.read(&mut buf) {
            typed.send(&buf[..n]);
        }
    });
    let mut position = 0;
    let mut result = Ok(());
    // The reader ends with the connection.
    while result.is_ok() && !reader.is_finished() {
        // What a system prints last still has to arrive.
        let last = !running();
        let output = console.read_since(&mut position);
        if !output.is_empty() {
            result = out.write_all(&output);
        } else if !last {
            std::thread::sleep(Duration::from_millis(10));
        }
        if last {
            break;
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
    result
}

/// Viewer side of a console connection.
pub struct ConsoleReader {
    reader: io::BufReader<TcpStream>,
}

impl ConsoleReader {
    /// Wait for output, for at most `timeout`. `None`: nothing came.
    pub fn read(&mut self, timeout: Duration) -> io::Result<Option<Vec<u8>>> {
        self.reader.get_ref().set_read_timeout(Some(timeout))?;
        match self.reader.fill_buf() {
            Ok([]) => Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(data) => {
                let data = data.to_vec();
                self.reader.consume(data.len());
                Ok(Some(data))
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Types into a console; clones share the connection.
#[derive(Clone)]
pub struct ConsoleWriter {
    stream: Arc<Mutex<TcpStream>>,
}

impl ConsoleWriter {
    fn stream(&self) -> std::sync::MutexGuard<'_, TcpStream> {
        self.stream.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn send(&self, bytes: &[u8]) -> io::Result<()> {
        self.stream().write_all(bytes)
    }

    /// End the connection; the matching [`ConsoleReader`] returns an error.
    pub fn close(&self) {
        let _ = self.stream().shutdown(Shutdown::Both);
    }
}

pub(crate) fn connect(host_port: &str, token: &str, key: &str) -> io::Result<(ConsoleReader, ConsoleWriter)> {
    let (reader, stream) = watch::open(host_port, token, key, "console")?;
    Ok((ConsoleReader { reader }, ConsoleWriter { stream: Arc::new(Mutex::new(stream)) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordovm_android::devices::DeviceStore;
    use ordovm_dev::virtio::blk::DiskMode;
    use ordovm_image::{UBUNTU_INIT_SCRIPT, tar_gz_to_cpio_initramfs};
    use ordovm_vmm::linux_setup::NewVm;
    use ordovm_vmm::manager::VmManager;
    use ordovm_vmm::paths;

    /// A real Ubuntu, made from the downloaded base system and the agent of this source tree.
    /// Without them, or without a hypervisor, there is nothing to test.
    #[test]
    fn a_disk_needs_no_repair_after_a_shutdown() {
        let entry = ordovm_image::find_catalog_entry("ubuntu-24").unwrap();
        let (Ok(base), Ok(agent)) =
            (std::fs::read(paths::data_file(entry.cache_filename)), std::fs::read(paths::guestd()))
        else {
            return;
        };
        if !ordovm_hv::hypervisor_tests_enabled() || !paths::kernel().exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("ordovm-linux-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let vms = VmManager::new(dir.join("vms")).unwrap();
        let initrd = dir.join("initrd");
        let (packed, _) = tar_gz_to_cpio_initramfs(&base, UBUNTU_INIT_SCRIPT.as_bytes(), Some(&agent)).unwrap();
        std::fs::write(&initrd, packed).unwrap();
        vms.create_rootfs_disk_vm(
            "t", 2, 256, paths::kernel(), &initrd, 512, DiskMode::Persistent, Vec::new(), Default::default(),
        )
        .unwrap();
        let machines = Machines { devices: DeviceStore::new(dir.join("devices"), dir.join("none")), vms: Some(vms) };

        let writer = "nohup sh -c 'exec 3>/root/open; while :; do echo x >&3; sleep 0.1; done' >/dev/null 2>&1 &";
        let mut runs = Vec::new();
        for start in ["", "", "", "", writer, writer, "sleep 1000 >/dev/null 2>&1 &", ""] {
            let mut booted = LinuxBooter.boot(&machines, &key("t")).unwrap();
            let command = format!("dmesg | grep -c 'recovery complete'; {start}");
            let (_, repairs, _) = booted.runtime.exec("sh", &["-c".into(), command], 10_000).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            let begin = Instant::now();
            booted.machine.stop().unwrap();
            runs.push((start, repairs.trim().to_string(), booted.machine.turned_off(), begin.elapsed()));
        }
        // A larger disk, and a copy that is another computer.
        let vms = machines.vms.as_ref().unwrap();
        vms.grow_disk("t", 1).unwrap();
        assert!(vms.grow_disk("t", 0).is_err());
        vms.clone_vm("t", "T_2", &mut |_, _| {}).unwrap();
        let mut systems = Vec::new();
        for name in ["t", "T_2"] {
            let mut booted = LinuxBooter.boot(&machines, &key(name)).unwrap();
            let command = "df -m / | tail -1 | awk '{print $2}'; dmesg | grep -cE 'EXT4-fs (error|warning)'; ls /root/open";
            systems.push(booted.runtime.exec("sh", &["-c".into(), command.into()], 10_000).unwrap().1);
            booted.machine.stop().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
        for system in &systems {
            let lines: Vec<&str> = system.lines().collect();
            assert!(lines[0].parse::<u32>().is_ok_and(|mib| mib > 900) && lines[1..] == ["0", "/root/open"], "{systems:#?}");
        }
        let good = |r: &(&str, String, bool, Duration)| r.1 == "0" && r.2 && r.3 < Duration::from_secs(3);
        assert!(runs.iter().all(good), "{runs:#?}");
    }

    /// `ORDOVM_ISO=<file> cargo test -p ordovm-lab -- --ignored installer`, with Alpine's for virtual machines.
    #[test]
    #[ignore = "needs the ISO file of Alpine"]
    fn an_installer_starts_from_its_iso_file() {
        let iso = PathBuf::from(std::env::var("ORDOVM_ISO").expect("ORDOVM_ISO"));
        let dir = std::env::temp_dir().join(format!("ordovm-iso-{}", std::process::id()));
        let vms = VmManager::new(dir.join("vms")).unwrap();
        let (name, kernel) = ("i".to_string(), PathBuf::new());
        let vm = NewVm { name, vcpus: 2, ram_mib: 512, kernel, disk_mib: 1024, shared_dirs: Vec::new(), net: Default::default() };
        vms.create_from_iso(vm, &iso, None).unwrap();
        let machines = Machines { devices: DeviceStore::new(dir.join("devices"), dir.join("none")), vms: Some(vms) };
        let booted = LinuxBooter.boot(&machines, &key("i")).unwrap();
        let Screen::Console(console) = &booted.screen else { panic!("no console") };
        let says = |what: &str| {
            let begin = Instant::now();
            while !has(&console.read_since(&mut 0), what.as_bytes()) {
                assert!(begin.elapsed() < Duration::from_secs(60), "{}", String::from_utf8_lossy(&console.read_since(&mut 0)));
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        says("login: ");
        console.send(b"root\r");
        says("setup-alpine");
        // The drive, the clock of this computer, and the button.
        console.send(b"rc-service acpid start; echo rea''dy $(mount | grep -c ^/dev/sr0) $(cat /sys/class/rtc/rtc0/name)\r");
        says("\r\nready 1 rtc_cmos");
        let begin = Instant::now();
        booted.machine.stop().unwrap();
        assert!(booted.machine.turned_off() && begin.elapsed() < Duration::from_secs(15), "{:?}", begin.elapsed());
        drop(booted);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
