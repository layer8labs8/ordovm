//! The service side: devices, their life cycle and the HTTP routes.

use crate::linux::{self, Console, LinuxBooter};
use crate::watch::{self, Frames, Live};
use crate::{DEFAULT_PORT, DeviceStatus, DeviceView, LabClient, LabInfo, LabView, Machines, clock};
use ordovm_ai::client::{LiveApiInfo, remove_live_api, write_live_api};
use ordovm_ai::server::{HttpAuth, HttpHandler, dispatch_http, generate_api_token, serve_handler_until};
use ordovm_ai::{ActivityLog, AgentRuntime, LiveAgentSession, RecordingRuntime, SharedRuntime};
use ordovm_android::devices::{DeviceLock, boot_device};
use ordovm_dev::cmos::ResetSignal;
use ordovm_vmm::PowerButton;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Where the live screen of a device comes from.
#[derive(Clone)]
pub enum Screen {
    /// Only from [`AgentRuntime::frame_rgba`].
    Polled,
    /// The guest's frame stream and touchscreen, in this process.
    Live(Live),
    /// A text console instead of a screen.
    Console(Arc<dyn Console>),
    /// The screen of a Linux desktop, and the text console it has as well.
    Desktop(Live, Arc<dyn Console>),
    /// The lab process that owns the device.
    Process(LabInfo),
}

/// What keeps a device running.
pub trait Machine: Send + Sync + 'static {
    /// Shut the device down; returns when it is off. An error if its power had to be cut.
    fn stop(&self) -> Result<(), String> {
        Ok(())
    }

    /// Keep the state of the device in a file, from which the next boot goes on, and end it.
    /// If that fails, the device runs on.
    fn suspend(&self) -> Result<(), String> {
        Err("this device cannot be suspended".into())
    }

    /// Make a restore point `called` of the device `key`, which runs on.
    fn add_point(&self, machines: &Machines, key: &str, called: &str) -> Result<(), String> {
        let _ = (machines, key);
        Err(format!("this device cannot make the restore point `{called}`"))
    }

    /// End the device at once, as if its power were cut; what it is now is not needed any more.
    fn cut_power(&self) {
        let _ = self.stop();
    }

    /// `true` once the system on the device has shut itself down.
    fn turned_off(&self) -> bool {
        false
    }

    /// `true` if it did so to start again.
    fn wants_restart(&self) -> bool {
        false
    }

    /// `false` once the device is gone without having been stopped.
    fn alive(&self) -> bool {
        true
    }
}

/// A booted device. Field order matters: the VM goes first, what guards its files last.
pub struct Booted {
    pub runtime: SharedRuntime,
    pub screen: Screen,
    pub quickboot: bool,
    pub snapshot_bytes: Option<usize>,
    pub machine: Box<dyn Machine>,
}

/// How the lab gets a device running; replaced in tests.
pub trait Booter: Send + Sync + 'static {
    fn boot(&self, machines: &Machines, name: &str) -> Result<Booted, String>;
}

/// Runs each device in a process of its own, a lab with only that device. Windows cannot map
/// the memory of two large virtual machines into one process, and a crash stays contained.
pub struct ProcessBooter {
    /// Command that runs [`serve_device`] for the device with this name.
    pub command: fn(&str) -> io::Result<Command>,
}

/// How the process of a device ends when the system on the device wants to start again.
const RESTART: i32 = 75;
/// And when that system did not shut down.
const POWER_CUT: i32 = 76;

/// What whoever stops a machine is told then.
pub(crate) const DID_NOT_SHUT_DOWN: &str = "it did not shut down in time, so its power was cut; what it had not written to its disk is lost";

/// How long to wait for a command that runs in the machine before it is shut down without the agent.
pub(crate) const PATIENCE_WITH_COMMANDS: Duration = Duration::from_secs(5);

struct DeviceProcess {
    name: String,
    client: LabClient,
    child: Mutex<Child>,
}

impl DeviceProcess {
    fn child(&self) -> MutexGuard<'_, Child> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Machine for DeviceProcess {
    fn stop(&self) -> Result<(), String> {
        let _ = self.client.shut_down();
        let mut child = self.child();
        // More than the longest that a machine in it waits for its system.
        let deadline = Instant::now() + Duration::from_secs(155);
        loop {
            match child.try_wait() {
                Ok(None) if Instant::now() > deadline => {
                    tracing::warn!("device process {} hangs; ending it", child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(DID_NOT_SHUT_DOWN.into());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Ok(Some(status)) if status.code() == Some(POWER_CUT) => return Err(DID_NOT_SHUT_DOWN.into()),
                _ => return Ok(()),
            }
        }
    }

    fn suspend(&self) -> Result<(), String> {
        self.client.suspend(&self.name).map_err(|e| e.to_string())?;
        // The state is in its file already.
        let _ = self.stop();
        Ok(())
    }

    fn add_point(&self, _: &Machines, key: &str, called: &str) -> Result<(), String> {
        self.client.add_point(key, called).map_err(|e| e.to_string())
    }

    fn cut_power(&self) {
        let mut child = self.child();
        let _ = child.kill();
        let _ = child.wait();
    }

    fn turned_off(&self) -> bool {
        // The process ends by itself, without an error, when that happens.
        matches!(self.child().try_wait(), Ok(Some(status)) if status.success() || status.code() == Some(RESTART))
    }

    fn wants_restart(&self) -> bool {
        matches!(self.child().try_wait(), Ok(Some(status)) if status.code() == Some(RESTART))
    }

    fn alive(&self) -> bool {
        matches!(self.child().try_wait(), Ok(None))
    }
}

impl Drop for DeviceProcess {
    fn drop(&mut self) {
        if self.alive() {
            let _ = self.stop();
        }
    }
}

impl Booter for ProcessBooter {
    fn boot(&self, machines: &Machines, name: &str) -> Result<Booted, String> {
        let dir = machines.dir(name);
        // A file of an earlier process would lead to the wrong one.
        let _ = fs::remove_file(crate::info_path(&dir));
        let log = File::create(crate::log_path(&dir)).map_err(|e| e.to_string())?;
        let mut child = (self.command)(name)
            .and_then(|mut command| {
                // The device ends when its standard input does, that is with the lab.
                command.stdin(Stdio::piped()).stdout(log.try_clone()?).stderr(log);
                crate::client::hide_window(&mut command);
                command.spawn()
            })
            .map_err(|e| format!("cannot start the device process: {e}"))?;
        let started = Instant::now();
        let client = loop {
            match LabClient::connect(&dir) {
                Ok(client) => break client,
                Err(_) if matches!(child.try_wait(), Ok(None)) && started.elapsed() < Duration::from_secs(20) => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("the device process does not answer ({e}); see {}", crate::log_path(&dir).display()));
                }
            }
        };
        let process = DeviceProcess { name: name.into(), client, child: Mutex::new(child) };
        let client = &process.client;
        let device = client
            .start(name)
            .and_then(|()| client.wait_running(name, Duration::from_secs(400)))
            .map_err(|e| e.to_string())?;
        // This lab records the agent's calls itself.
        let runtime = client.user_runtime(name).map_err(|e| e.to_string())?;
        Ok(Booted {
            runtime: SharedRuntime::new(Box::new(runtime)),
            screen: Screen::Process(client.info().clone()),
            quickboot: device.quickboot,
            snapshot_bytes: device.snapshot_bytes,
            machine: Box::new(process),
        })
    }
}

/// Boots a real Android device in this process.
struct AndroidBooter;

struct AndroidMachine {
    runtime: Mutex<Option<SharedRuntime>>,
    off: ResetSignal,
    power_button: PowerButton,
    /// Where its state is kept when it is suspended; `None` if it forgets its changes anyway.
    state: Option<PathBuf>,
    _lock: DeviceLock,
}

impl Machine for AndroidMachine {
    fn stop(&self) -> Result<(), String> {
        match self.runtime.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some(runtime) => power_off(&runtime, &self.off, &self.power_button),
            None => Ok(()),
        }
    }

    fn suspend(&self) -> Result<(), String> {
        let state = self.state.as_ref().ok_or("a device in testing mode cannot be suspended: it starts fresh every time")?;
        suspend(&self.runtime, &self.off, state)
    }

    fn add_point(&self, machines: &Machines, key: &str, called: &str) -> Result<(), String> {
        add_point(&self.runtime, machines, key, called)
    }

    fn turned_off(&self) -> bool {
        self.off.is_triggered()
    }

    fn wants_restart(&self) -> bool {
        self.off.wants_restart()
    }
}

/// Suspend the machine behind `runtime`, and take it away if that works.
pub(crate) fn suspend(runtime: &Mutex<Option<SharedRuntime>>, off: &ResetSignal, state: &Path) -> Result<(), String> {
    let mut slot = runtime.lock().unwrap_or_else(|e| e.into_inner());
    let runtime = slot.as_mut().filter(|_| !off.is_triggered()).ok_or("it is already off")?;
    let started = Instant::now();
    let bytes = runtime.suspend(state).map_err(|e| e.to_string())?;
    tracing::info!("suspended in {:?}: {} MiB", started.elapsed(), bytes >> 20);
    *slot = None;
    Ok(())
}

/// Make a restore point of the machine behind `runtime`.
pub(crate) fn add_point(
    runtime: &Mutex<Option<SharedRuntime>>,
    machines: &Machines,
    key: &str,
    called: &str,
) -> Result<(), String> {
    let (points, settings) = machines.points_to_add(key)?;
    let runtime = runtime.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let started = Instant::now();
    runtime.ok_or("it is already off")?.add_point(&points, called, settings).map_err(|e| e.to_string())?;
    tracing::info!("restore point after {:?}", started.elapsed());
    Ok(())
}

impl Booter for AndroidBooter {
    fn boot(&self, machines: &Machines, name: &str) -> Result<Booted, String> {
        let store = &machines.devices;
        check_memory(store.get(name).map_err(|e| e.to_string())?.ram_mib)?;
        let image = ordovm_android::system::image_dir();
        let device = boot_device(
            store,
            name,
            ordovm_vmm::paths::android_kernel(),
            &image,
            Some(ordovm_vmm::paths::guestd()),
        )
        .map_err(|e| e.to_string())?;
        let (off, power_button) = (device.vm.off_signal(), device.vm.power_button());
        let state = (!device.spec.ai_testing).then(|| store.suspend_path(name));
        let session = LiveAgentSession::new_android_with_snapshot(device.vm, device.base_snapshot)
            .map_err(|e| e.to_string())?
            .with_share(store.share_dir(name), ordovm_proto::ANDROID_SHARE);
        let screen = Screen::Live(Live { touch: session.touch_handle(), frames: Frames::Stream(session.frame_reader()) });
        let snapshot_bytes = session.reset_snapshot_size().map(|(stored, _)| stored);
        let runtime = SharedRuntime::new(Box::new(session));
        Ok(Booted {
            runtime: runtime.clone(),
            screen,
            quickboot: device.restored_from_quickboot,
            snapshot_bytes,
            machine: Box::new(AndroidMachine { runtime: Mutex::new(Some(runtime)), off, power_button, state, _lock: device.lock }),
        })
    }
}

/// Run the device or VM `key` for the lab that started this process, until standard input ends
/// or the system on it shuts down.
pub fn serve_device(key: &str) -> io::Result<()> {
    let machines = Machines::default_location();
    let booter: Box<dyn Booter> = match linux::vm_name(key) {
        None => Box::new(AndroidBooter),
        Some(_) => Box::new(LinuxBooter),
    };
    let options = ServeOptions {
        dir: machines.dir(key),
        machines,
        booter,
        port: 0,
        idle_exit: None,
        publish: false,
    };
    let code = run(options, |info| {
        let info = info.clone();
        std::thread::spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
            let _ = LabClient::from_info(info).shut_down();
        });
    })?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// Refuse to boot when the host would have to swap out the guest.
pub(crate) fn check_memory(ram_mib: usize) -> Result<(), String> {
    let Some(host) = ordovm_vmm::host_memory::host_memory() else { return Ok(()) };
    let allocatable = ram_mib + 256;
    // Android does not touch all of its memory while booting.
    let physical = ram_mib / 2;
    if host.allocatable_mib < allocatable || host.available_mib < physical {
        return Err(format!(
            "not enough memory: the device needs {ram_mib} MiB, this computer has {} MiB free \
             ({} MiB with the page file); stop another device or close programs",
            host.available_mib, host.allocatable_mib
        ));
    }
    Ok(())
}

struct SlotState {
    status: DeviceStatus,
    error: Option<String>,
    boot_ms: Option<u64>,
    booted: Option<Arc<Booted>>,
    /// Agent calls go through this one, which records them.
    agent: Option<SharedRuntime>,
    stop_wanted: bool,
    /// Its system did not shut down when it was stopped.
    power_cut: bool,
    /// It is being suspended, or that is what it went on from.
    suspending: bool,
    resumed: bool,
}

/// A device that was started in this lab.
struct Slot {
    state: Mutex<SlotState>,
    log: ActivityLog,
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Notice a device that switched itself off, or whose process is gone.
    /// Returns whether that just happened. Afterwards it is queued if it wants to start again.
    fn check_alive(&self, name: &str) -> bool {
        let mut state = self.lock();
        let Some(booted) = state.booted.as_ref().filter(|_| state.status == DeviceStatus::Running) else { return false };
        if booted.machine.wants_restart() && !state.stop_wanted {
            tracing::info!("`{name}` restarts");
            state.status = DeviceStatus::Queued;
            state.boot_ms = None;
        } else if booted.machine.turned_off() {
            tracing::info!("`{name}` switched itself off");
            state.status = DeviceStatus::Stopped;
        } else if !booted.machine.alive() {
            tracing::warn!("`{name}` ended unexpectedly");
            state.status = DeviceStatus::Failed;
            state.error = Some("the device ended unexpectedly".into());
        } else {
            return false;
        }
        state.booted = None;
        state.agent = None;
        true
    }

    fn is_live(&self) -> bool {
        !matches!(self.lock().status, DeviceStatus::Stopped | DeviceStatus::Failed)
    }

    fn running(&self) -> Option<(Arc<Booted>, SharedRuntime)> {
        let state = self.lock();
        match state.status {
            DeviceStatus::Running => Some((state.booted.clone()?, state.agent.clone()?)),
            _ => None,
        }
    }
}

/// Lets devices boot one at a time, in the order they were started: two at once would only
/// slow each other down.
#[derive(Default)]
struct BootQueue {
    /// Next ticket to hand out, and the ticket whose turn it is.
    tickets: Mutex<(u64, u64)>,
    changed: Condvar,
}

/// Ends the turn when dropped.
struct BootTurn<'a>(&'a BootQueue);

impl BootQueue {
    fn lock(&self) -> MutexGuard<'_, (u64, u64)> {
        self.tickets.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ticket(&self) -> u64 {
        let mut tickets = self.lock();
        tickets.0 += 1;
        tickets.0 - 1
    }

    /// Wait for the turn of `ticket`. Every ticket has to be waited for, or the queue stands still.
    fn wait(&self, ticket: u64) -> BootTurn<'_> {
        let tickets = self.lock();
        drop(self.changed.wait_while(tickets, |t| t.1 != ticket).unwrap_or_else(|e| e.into_inner()));
        BootTurn(self)
    }
}

impl Drop for BootTurn<'_> {
    fn drop(&mut self) {
        self.0.lock().1 += 1;
        self.0.changed.notify_all();
    }
}

pub struct Lab {
    machines: Machines,
    booter: Box<dyn Booter>,
    slots: Mutex<BTreeMap<String, Arc<Slot>>>,
    boot_queue: BootQueue,
    port: u16,
    token: String,
    stop: Arc<AtomicBool>,
    /// Held while the disk of a machine is put in order that does not run.
    disks: Mutex<()>,
    /// Last request, for [`ServeOptions::idle_exit`].
    last_used: Mutex<Instant>,
    publish: bool,
}

type Reply = (u16, Value);

fn error(status: u16, message: impl Into<String>) -> Reply {
    (status, json!({ "error": message.into() }))
}

impl Lab {
    fn slots(&self) -> MutexGuard<'_, BTreeMap<String, Arc<Slot>>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn check_alive(self: &Arc<Self>, slots: &BTreeMap<String, Arc<Slot>>) {
        for (name, slot) in slots {
            if slot.check_alive(name) {
                self.withdraw(name);
                if slot.lock().status == DeviceStatus::Queued {
                    self.boot_in_turn(name, slot);
                }
            }
        }
    }

    fn disks(&self) -> MutexGuard<'_, ()> {
        self.disks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Free what removed restore points of `name` have used, in the background. A machine that is
    /// started meanwhile waits for it.
    fn tidy_points(self: &Arc<Self>, name: &str) {
        if !self.publish {
            return;
        }
        let (lab, name) = (self.clone(), name.to_string());
        std::thread::spawn(move || {
            let _disks = lab.disks();
            if let Err(e) = lab.machines.tidy_points(&name) {
                tracing::warn!("`{name}`: {e}");
            }
        });
    }

    fn boot_in_turn(self: &Arc<Self>, name: &str, slot: &Arc<Slot>) {
        let ticket = self.boot_queue.ticket();
        let (lab, name, slot) = (self.clone(), name.to_string(), slot.clone());
        std::thread::spawn(move || lab.boot(&name, &slot, ticket));
    }

    /// Tell other programs where a running device is. Only the lab itself does that, not the
    /// processes of its devices.
    fn announce(&self, name: &str) {
        if !self.publish || linux::vm_name(name).is_some() {
            return;
        }
        let info = LiveApiInfo {
            device: name.into(),
            port: self.port,
            token: self.token.clone(),
            pid: std::process::id(),
            instance: name.into(),
        };
        if let Err(e) = write_live_api(&self.machines.dir(name), &info) {
            tracing::warn!("`{name}`: cannot write api.json: {e}");
        }
    }

    fn withdraw(&self, name: &str) {
        if self.publish && linux::vm_name(name).is_none() {
            remove_live_api(&self.machines.dir(name));
        }
    }

    fn view(self: &Arc<Self>) -> LabView {
        let slots = self.slots().clone();
        self.check_alive(&slots);
        let with_state = |views: Vec<DeviceView>| views.into_iter().map(|view| with_state(&slots, view)).collect();
        let host = ordovm_vmm::host_memory::host_memory();
        LabView {
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            host_total_mib: host.map_or(0, |h| h.total_mib),
            host_available_mib: host.map_or(0, |h| h.available_mib),
            devices: with_state(self.machines.device_views()),
            vms: with_state(self.machines.vm_views()),
        }
    }

    /// The state of one machine. Windows ask for it all the time.
    fn view_one(self: &Arc<Self>, name: &str) -> Reply {
        let slots = self.slots().clone();
        self.check_alive(&slots);
        match self.machines.view(name) {
            Ok(view) => (200, json!(with_state(&slots, view))),
            Err(e) => error(404, e),
        }
    }

    /// Start booting `name` in the background; does nothing if it already runs.
    fn start(self: &Arc<Self>, name: &str) -> Reply {
        if let Err(e) = self.machines.check(name) {
            return error(404, e);
        }
        if self.stop.load(Ordering::Acquire) {
            return error(503, "the lab is stopping");
        }
        let slot = {
            let mut slots = self.slots();
            if slots.get(name).is_some_and(|s| s.lock().status == DeviceStatus::Stopping) {
                return error(409, format!("`{name}` is still stopping"));
            }
            if slots.get(name).is_some_and(|s| s.is_live()) {
                return (200, json!({ "ok": true }));
            }
            let slot = Arc::new(Slot {
                state: Mutex::new(SlotState {
                    status: DeviceStatus::Queued,
                    error: None,
                    boot_ms: None,
                    booted: None,
                    agent: None,
                    stop_wanted: false,
                    power_cut: false,
                    suspending: false,
                    resumed: false,
                }),
                log: ActivityLog::new(),
            });
            slots.insert(name.into(), slot.clone());
            slot
        };
        self.boot_in_turn(name, &slot);
        (200, json!({ "ok": true }))
    }

    fn boot(self: &Arc<Self>, name: &str, slot: &Slot, ticket: u64) {
        let turn = self.boot_queue.wait(ticket);
        {
            let mut state = slot.lock();
            if state.stop_wanted {
                state.status = DeviceStatus::Stopped;
                return;
            }
            state.status = DeviceStatus::Booting;
        }
        drop(self.disks());
        let resumed = self.machines.is_suspended(name);
        tracing::info!("booting `{name}`");
        let started = Instant::now();
        let result = self.booter.boot(&self.machines, name);
        drop(turn);
        let stop_wanted = {
            let mut state = slot.lock();
            match result {
                Ok(booted) => {
                    let recording = RecordingRuntime::new(booted.runtime.clone(), slot.log.clone());
                    state.agent = Some(SharedRuntime::new(Box::new(recording)));
                    state.booted = Some(Arc::new(booted));
                    state.boot_ms = Some(started.elapsed().as_millis() as u64);
                    state.resumed = resumed;
                    state.status = DeviceStatus::Running;
                    tracing::info!("`{name}` runs after {:?}", started.elapsed());
                }
                Err(e) => {
                    tracing::warn!("`{name}` failed to start: {e}");
                    state.error = Some(e);
                    state.status = DeviceStatus::Failed;
                    return;
                }
            }
            state.stop_wanted
        };
        self.announce(name);
        // The processes of the machines see to it, not the lab itself.
        if !self.publish {
            let booted = slot.lock().booted.as_ref().map(Arc::downgrade).unwrap_or_default();
            clock::keep_right(move || booted.upgrade().map(|booted| booted.runtime.clone()));
        }
        if stop_wanted {
            self.shut_down(name, slot);
        }
    }

    /// Stop `name` and wait until its VM is gone.
    fn stop_device(self: &Arc<Self>, name: &str) -> Reply {
        let Some(slot) = self.slots().get(name).cloned() else {
            return match self.machines.check(name) {
                Ok(_) => (200, json!({ "ok": true })),
                Err(e) => error(404, e),
            };
        };
        slot.lock().stop_wanted = true;
        self.shut_down(name, &slot);
        let deadline = Instant::now() + Duration::from_secs(170);
        while slot.is_live() {
            if Instant::now() > deadline {
                return error(500, format!("`{name}` did not stop in time"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        match slot.lock().power_cut {
            true => error(500, format!("`{name}` is off, but {DID_NOT_SHUT_DOWN}")),
            false => (200, json!({ "ok": true })),
        }
    }

    /// Shut a running device down. Queued and booting ones notice `stop_wanted` themselves.
    fn shut_down(self: &Arc<Self>, name: &str, slot: &Slot) {
        self.end(name, slot, |machine| {
            if let Err(e) = machine.stop() {
                tracing::warn!("`{name}`: {e}");
                slot.lock().power_cut = true;
            }
        });
    }

    fn end(self: &Arc<Self>, name: &str, slot: &Slot, how: impl FnOnce(&dyn Machine)) {
        let booted = {
            let mut state = slot.lock();
            if state.status != DeviceStatus::Running {
                return;
            }
            state.status = DeviceStatus::Stopping;
            state.agent = None;
            state.booted.take()
        };
        self.withdraw(name);
        if let Some(booted) = booted {
            how(&*booted.machine);
            wait_for_requests(booted);
        }
        slot.lock().status = DeviceStatus::Stopped;
        self.tidy_points(name);
        tracing::info!("`{name}` stopped");
    }

    /// Keep the state of `name` in a file and end it.
    fn suspend(self: &Arc<Self>, name: &str) -> Reply {
        if let Err(e) = self.machines.check(name) {
            return error(404, e);
        }
        let Some(slot) = self.slots().get(name).cloned() else { return error(409, format!("`{name}` is not running")) };
        let booted = {
            let mut state = slot.lock();
            let Some(booted) = state.booted.clone().filter(|_| state.status == DeviceStatus::Running) else {
                return error(409, format!("`{name}` is not running"));
            };
            // Viewers leave when it no longer runs.
            (state.status, state.suspending) = (DeviceStatus::Stopping, true);
            booted
        };
        if let Err(e) = booted.machine.suspend() {
            tracing::warn!("`{name}` is not suspended: {e}");
            drop(booted);
            let stop_wanted = {
                let mut state = slot.lock();
                (state.status, state.suspending) = (DeviceStatus::Running, false);
                state.stop_wanted
            };
            if stop_wanted {
                self.shut_down(name, &slot);
            }
            return error(500, format!("`{name}` cannot be suspended: {e}"));
        }
        {
            let mut state = slot.lock();
            (state.booted, state.agent) = (None, None);
        }
        self.withdraw(name);
        wait_for_requests(booted);
        let mut state = slot.lock();
        (state.status, state.suspending) = (DeviceStatus::Stopped, false);
        self.tidy_points(name);
        tracing::info!("`{name}` is suspended");
        (200, json!({ "ok": true }))
    }

    /// Forget the state of a suspended machine.
    fn discard(&self, name: &str) -> Reply {
        if let Err(e) = self.machines.check(name) {
            return error(404, e);
        }
        if self.slots().get(name).is_some_and(|s| s.is_live()) || !self.machines.is_suspended(name) {
            return error(409, format!("`{name}` is not suspended"));
        }
        match self.machines.discard_suspended(name) {
            Ok(()) => {
                // The next start is a new one, whatever happened to the last.
                self.slots().remove(name);
                (200, json!({ "ok": true }))
            }
            Err(e) => error(500, e),
        }
    }

    fn points(&self, name: &str) -> Reply {
        match self.machines.check(name).and_then(|()| self.machines.list_points(name)) {
            Ok(points) => (200, json!(points)),
            Err(e) => error(404, e),
        }
    }

    /// Make a restore point of `name`, running or not.
    fn add_point(self: &Arc<Self>, name: &str, body: &[u8]) -> Reply {
        if let Err(e) = self.machines.check(name) {
            return error(404, e);
        }
        let body: Value = serde_json::from_slice(body).unwrap_or_default();
        let Some(called) = body["name"].as_str() else { return error(400, "the restore point needs a `name`") };
        let slot = self.slots().get(name).cloned().filter(|slot| slot.is_live());
        let result = match slot {
            None => {
                let _disks = self.disks();
                self.machines.add_point(name, called).map(drop)
            }
            Some(slot) => match slot.running() {
                Some((booted, _)) => booted.machine.add_point(&self.machines, name, called),
                None => return error(409, format!("`{name}` is still starting or stopping")),
            },
        };
        match result {
            Ok(()) => (200, json!({ "ok": true })),
            Err(e) => error(500, e),
        }
    }

    /// Make `name` what it was at a restore point. What it is now is lost.
    fn go_back(self: &Arc<Self>, name: &str, point: &str) -> Reply {
        let point = match self.find_point(name, point) {
            Ok(point) => point,
            Err(e) => return e,
        };
        if let Some(slot) = self.slots().get(name).cloned().filter(|slot| slot.is_live()) {
            if slot.running().is_none() {
                return error(409, format!("`{name}` is still starting or stopping"));
            }
            self.end(name, &slot, |machine| machine.cut_power());
        }
        let result = {
            let _disks = self.disks();
            self.machines.go_back(name, point)
        };
        match result {
            Ok(point) => {
                tracing::info!("`{name}` is back at `{}`", point.name);
                self.slots().remove(name);
                self.tidy_points(name);
                if point.running { self.start(name) } else { (200, json!({ "ok": true })) }
            }
            Err(e) => error(500, e),
        }
    }

    fn remove_point(self: &Arc<Self>, name: &str, point: &str) -> Reply {
        let point = match self.find_point(name, point) {
            Ok(point) => point,
            Err(e) => return e,
        };
        match self.machines.remove_point(name, point) {
            Ok(()) => {
                self.tidy_points(name);
                (200, json!({ "ok": true }))
            }
            Err(e) => error(500, e),
        }
    }

    fn find_point(&self, name: &str, point: &str) -> Result<u32, Reply> {
        let points = self.machines.check(name).and_then(|()| self.machines.list_points(name)).map_err(|e| error(404, e))?;
        let found = points.points.iter().find(|p| p.id.to_string() == point);
        found.map(|p| p.id).ok_or_else(|| error(404, format!("`{name}` has no restore point {point}")))
    }

    fn stop_all(self: &Arc<Self>) {
        let names: Vec<String> = self.slots().keys().cloned().collect();
        std::thread::scope(|scope| {
            for name in &names {
                scope.spawn(move || self.stop_device(name));
            }
        });
    }

    /// The slot of `name`; `default` means the only running device.
    fn running(self: &Arc<Self>, name: &str) -> Result<(Arc<Slot>, Arc<Booted>, SharedRuntime), Reply> {
        let slots = self.slots().clone();
        self.check_alive(&slots);
        let name = if name == "default" && !slots.contains_key(name) {
            let mut running = slots.iter().filter(|(n, s)| linux::vm_name(n).is_none() && s.running().is_some()).map(|(n, _)| n);
            match (running.next(), running.next()) {
                (Some(only), None) => only.as_str(),
                (None, _) => return Err(error(409, "no device is running")),
                _ => return Err(error(409, "several devices are running: name one")),
            }
        } else {
            name
        };
        let slot = slots.get(name).cloned();
        match slot.and_then(|s| s.running().map(|(booted, agent)| (s, booted, agent))) {
            Some(found) => Ok(found),
            None => Err(error(409, format!("device `{name}` is not running"))),
        }
    }
}

/// What is stored about a machine, with what it is doing.
fn with_state(slots: &BTreeMap<String, Arc<Slot>>, mut view: DeviceView) -> DeviceView {
    let Some(slot) = slots.get(&view.name) else { return view };
    let state = slot.lock();
    view.status = state.status;
    view.error = state.error.clone();
    view.boot_ms = state.boot_ms;
    view.suspended |= state.suspending;
    view.resumed = state.resumed;
    if let Some(booted) = &state.booted {
        view.quickboot = booted.quickboot;
        view.snapshot_bytes = booted.snapshot_bytes;
    }
    view
}

/// Requests that are being answered still hold the device.
fn wait_for_requests(booted: Arc<Booted>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(&booted) > 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Flush the disk and power Android off, returning as soon as that is done.
fn power_off(rt: &SharedRuntime, off: &ResetSignal, power_button: &PowerButton) -> Result<(), String> {
    if off.is_triggered() {
        return Ok(());
    }
    if let Some(mut rt) = rt.lock_within(PATIENCE_WITH_COMMANDS) {
        let _ = rt.exec("sync", &[], 20_000);
        let _ = rt.exec("sh", &["-c".into(), "(sleep 0.2; reboot -p) >/dev/null 2>&1 &".into()], 5_000);
    } else {
        tracing::warn!("the agent is busy, so the kernel shuts Android down");
        power_button.shut_down();
    }
    // Android ends the apps and closes the disk first.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !off.is_triggered() {
        if Instant::now() >= deadline {
            return Err(DID_NOT_SHUT_DOWN.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// HTTP routes of a [`Lab`].
struct Routes(Arc<Lab>);

impl HttpHandler for Routes {
    fn handle(&self, method: &str, path: &str, body: &[u8]) -> Reply {
        let lab = &self.0;
        if path != "/health" {
            *lab.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        }
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        match (method, parts.as_slice()) {
            ("GET", ["health"]) => (200, json!({ "status": "ok", "engine": "ordovm-lab" })),
            ("GET", ["lab"]) => (200, json!(lab.view())),
            ("POST", ["lab", "stop"]) => {
                lab.stop.store(true, Ordering::Release);
                (200, json!({ "ok": true }))
            }
            ("GET", ["devices", name]) => lab.view_one(name),
            ("POST", ["devices", name, "start"]) => lab.start(name),
            ("POST", ["devices", name, "stop"]) => lab.stop_device(name),
            ("POST", ["devices", name, "suspend"]) => lab.suspend(name),
            ("POST", ["devices", name, "discard"]) => lab.discard(name),
            ("GET", ["devices", name, "points"]) => lab.points(name),
            ("POST", ["devices", name, "points"]) => lab.add_point(name, body),
            ("POST", ["devices", name, "points", point, "restore"]) => lab.go_back(name, point),
            ("POST", ["devices", name, "points", point, "delete"]) => lab.remove_point(name, point),
            ("POST", ["instances", name, "activity"]) => match lab.running(name) {
                Ok((slot, ..)) => (200, json!({ "entries": slot.log.recent(ActivityLog::CAPACITY) })),
                Err(e) => e,
            },
            // `user` marks calls made for a person at the GUI, which are not agent activity.
            (_, ["instances", name, rest @ ..]) => match (lab.running(name), rest) {
                (Err(e), _) => e,
                (Ok((_, booted, _)), ["user", operation]) => {
                    let mut runtime = booted.runtime.clone();
                    dispatch_http(method, &format!("/instances/default/{operation}"), body, &mut runtime)
                }
                (Ok((_, _booted, mut agent)), [operation]) => {
                    dispatch_http(method, &format!("/instances/default/{operation}"), body, &mut agent)
                }
                _ => error(404, format!("not found: {method} {path}")),
            },
            _ => error(404, format!("not found: {method} {path}")),
        }
    }

    fn stream(&self, method: &str, path: &str, stream: &TcpStream) -> bool {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let ("GET", ["instances", name, what @ ("watch" | "console")]) = (method, parts.as_slice()) else { return false };
        // An error is answered by `handle`, which finds the same one.
        let Ok((slot, booted, _)) = self.0.running(name) else { return false };
        // Holding `booted` makes a stop wait for this viewer to let go of the device.
        let running = || {
            // After a restart another machine has the same name.
            let state = slot.lock();
            let same = state.booted.as_ref().is_some_and(|now| Arc::ptr_eq(now, &booted));
            same && state.status == DeviceStatus::Running && !booted.machine.turned_off()
        };
        let result = match (&booted.screen, *what) {
            (Screen::Polled, "watch") => watch::serve(stream, booted.runtime.clone(), None, &running),
            (Screen::Live(live) | Screen::Desktop(live, _), "watch") => {
                watch::serve(stream, booted.runtime.clone(), Some(live.clone()), &running)
            }
            (Screen::Console(console) | Screen::Desktop(_, console), "console") => linux::serve(stream, console.clone(), &running),
            (Screen::Process(info), _) => {
                let host_port = format!("127.0.0.1:{}", info.port);
                let request = watch::request(&host_port, &info.token, name, what);
                TcpStream::connect(&host_port).and_then(|device| watch::forward(stream, device, &request))
            }
            _ => return false,
        };
        if let Err(e) = result {
            tracing::debug!("viewer of `{name}` left: {e}");
        }
        true
    }
}

pub struct ServeOptions {
    /// Where `lab.json` and `lab.lock` live.
    pub dir: PathBuf,
    pub machines: Machines,
    pub booter: Box<dyn Booter>,
    /// Port to try first; `0` always takes a free one.
    pub port: u16,
    /// End the service after this long without devices and requests.
    pub idle_exit: Option<Duration>,
    /// Announce running devices to other programs (`api.json`).
    pub publish: bool,
}

impl ServeOptions {
    /// The lab of this installation.
    pub fn new(booter: impl Booter) -> Self {
        Self {
            dir: crate::default_dir(),
            machines: Machines::default_location(),
            booter: Box::new(booter),
            port: DEFAULT_PORT,
            idle_exit: None,
            publish: true,
        }
    }
}

/// Only one lab may run per data directory.
fn take_lock(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("lab.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => {
            Err(io::Error::new(io::ErrorKind::AlreadyExists, "the OrdoVM lab is already running"))
        }
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Run the service until it is told to stop. Calls `ready` once clients can connect.
pub fn serve(options: ServeOptions, ready: impl FnOnce(&LabInfo)) -> io::Result<()> {
    run(options, ready).map(|_| ())
}

/// Returns how the process of the only device is to end.
fn run(options: ServeOptions, ready: impl FnOnce(&LabInfo)) -> io::Result<i32> {
    let _lock = take_lock(&options.dir)?;
    let listener = TcpListener::bind(("127.0.0.1", options.port))
        .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))?;
    let info = LabInfo {
        port: listener.local_addr()?.port(),
        token: generate_api_token(),
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").into(),
    };
    // Left over from a lab that was killed; devices of other processes hold their lock.
    for spec in options.machines.devices.list().unwrap_or_default() {
        if options.publish && !options.machines.devices.is_running(&spec.name) {
            remove_live_api(&options.machines.devices.device_dir(&spec.name));
        }
    }
    let info_path = crate::info_path(&options.dir);
    let temporary = info_path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(&info)?)?;
    fs::rename(&temporary, &info_path)?;

    let stop = Arc::new(AtomicBool::new(false));
    let lab = Arc::new(Lab {
        machines: options.machines,
        booter: options.booter,
        slots: Mutex::default(),
        boot_queue: BootQueue::default(),
        port: info.port,
        token: info.token.clone(),
        stop: stop.clone(),
        disks: Mutex::new(()),
        last_used: Mutex::new(Instant::now()),
        publish: options.publish,
    });
    let restart = Arc::new(AtomicBool::new(false));
    {
        let (lab, restart) = (lab.clone(), restart.clone());
        std::thread::spawn(move || {
            while !lab.stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(200));
                let slots = lab.slots().clone();
                if options.publish {
                    lab.check_alive(&slots);
                    continue;
                }
                // The process of a device ends when the device turns itself off.
                for (booted, _) in slots.values().filter_map(|slot| slot.running()) {
                    if booted.machine.turned_off() {
                        restart.store(booted.machine.wants_restart(), Ordering::Release);
                        lab.stop.store(true, Ordering::Release);
                    }
                }
            }
        });
    }
    if let Some(limit) = options.idle_exit {
        let lab = lab.clone();
        std::thread::spawn(move || {
            while !lab.stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(500).min(limit));
                let idle = lab.last_used.lock().unwrap_or_else(|e| e.into_inner()).elapsed() >= limit;
                if idle && !lab.slots().values().any(|s| s.is_live()) {
                    tracing::info!("no devices and no clients: ending");
                    lab.stop.store(true, Ordering::Release);
                }
            }
        });
    }
    tracing::info!("lab listens on http://127.0.0.1:{}", info.port);
    ready(&info);
    let result = serve_handler_until(listener, Arc::new(Routes(lab.clone())), HttpAuth::with_token(info.token), stop);
    lab.stop_all();
    let _ = fs::remove_file(info_path);
    let power_cut = lab.slots().values().any(|slot| slot.lock().power_cut);
    result.map(|()| match restart.load(Ordering::Acquire) {
        true => RESTART,
        false if power_cut => POWER_CUT,
        false => 0,
    })
}
