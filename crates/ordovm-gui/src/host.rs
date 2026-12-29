//! Devices as the GUI sees them. They run inside the OrdoVM lab, a background service, and go
//! on when this program ends. Every live device has a thread here that follows its state and
//! carries out commands; an open device window adds a second one for the live screen.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ordovm_ai::{ActivityEntry, AgentRuntime, AiError, RemoteHttpRuntime};
use ordovm_dev::virtio::gpu::{ScreenshotFormat, encode_rgba};
use crate::session;
use ordovm_lab::linux::ConsoleWriter;
use ordovm_lab::watch::{Change, Input, WatchInput};
use ordovm_lab::{DeviceStatus, DeviceView, LabClient, LabError};
use ordovm_proto::{AgentAction, AndroidKey};
use iced::widget::image;

use crate::terminal::Terminal;
use crate::wake;

/// How often the state of a device is looked up.
const POLL: Duration = Duration::from_millis(400);

/// Where a device is in its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Waits for another device to finish booting.
    Queued,
    Booting,
    Running,
    Stopping,
    /// On its way to a file, from which it goes on later.
    Suspending,
    Stopped,
    Suspended,
    Failed(String),
}

impl Status {
    pub fn label(&self) -> &str {
        match self {
            Status::Queued => "Waiting to start…",
            Status::Booting => "Starting…",
            Status::Running => "Running",
            Status::Stopping => "Stopping…",
            Status::Suspending => "Suspending…",
            Status::Stopped => "Stopped",
            Status::Suspended => "Suspended",
            Status::Failed(_) => "Failed",
        }
    }

    pub fn is_live(&self) -> bool {
        !matches!(self, Status::Stopped | Status::Suspended | Status::Failed(_))
    }

    pub fn of(device: &DeviceView) -> Self {
        match device.status {
            DeviceStatus::Stopped if device.suspended => Status::Suspended,
            DeviceStatus::Stopping if device.suspended => Status::Suspending,
            DeviceStatus::Stopped => Status::Stopped,
            DeviceStatus::Queued => Status::Queued,
            DeviceStatus::Booting => Status::Booting,
            DeviceStatus::Running => Status::Running,
            DeviceStatus::Stopping => Status::Stopping,
            DeviceStatus::Failed => Status::Failed(device.error.clone().unwrap_or_default()),
        }
    }
}

/// The AI agent API of a running device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiInfo {
    pub url: String,
    pub token: String,
}

/// Finds the lab service.
#[derive(Clone)]
pub struct Lab {
    /// Called with `true` when the service has to be started if none runs.
    find: Arc<dyn Fn(bool) -> Result<LabClient, LabError> + Send + Sync>,
}

impl Lab {
    pub fn new(find: impl Fn(bool) -> Result<LabClient, LabError> + Send + Sync + 'static) -> Self {
        Self { find: Arc::new(find) }
    }

    /// The service, which is started if none runs.
    pub fn client(&self) -> Result<LabClient, LabError> {
        (self.find)(true)
    }

    pub fn of_installation() -> Self {
        Self::new(|start| match start {
            true => LabClient::connect_or_start_own(),
            false => LabClient::connect(&ordovm_lab::default_dir()),
        })
    }
}

/// Devices of the lab, kept up to date in the background; empty while no lab runs.
#[derive(Clone, Default)]
pub struct LabDevices(Arc<Mutex<Vec<DeviceView>>>);

impl LabDevices {
    pub fn follow(lab: Lab) -> Self {
        let devices = Self::default();
        let weak = Arc::downgrade(&devices.0);
        std::thread::spawn(move || {
            while let Some(devices) = weak.upgrade() {
                let view = (lab.find)(false).and_then(|c| c.view());
                let now = view.map(|v| v.devices.into_iter().chain(v.vms).collect()).unwrap_or_default();
                *devices.lock().unwrap_or_else(|e| e.into_inner()) = now;
                drop(devices);
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        devices
    }

    /// Devices that run or are about to.
    pub fn live(&self) -> Vec<(String, Status)> {
        let devices = self.0.lock().unwrap_or_else(|e| e.into_inner());
        devices.iter().map(|d| (d.name.clone(), Status::of(d))).filter(|(_, s)| s.is_live()).collect()
    }
}

/// Touch and hardware keys, straight to the device without waiting for an answer.
#[derive(Clone)]
pub struct LiveTouch(WatchInput);

impl LiveTouch {
    pub fn send(&self, input: Input) {
        // A lost connection shows up in the thread that reads the screen.
        let _ = self.0.send(input);
    }

    pub fn touch_down(&self, x: i32, y: i32) {
        self.send(Input::Down { x, y });
    }

    pub fn touch_move(&self, x: i32, y: i32) {
        self.send(Input::Move { x, y });
    }

    pub fn touch_up(&self) {
        self.send(Input::Up);
    }

    pub fn inject_key(&self, key: AndroidKey) {
        self.send(Input::Key(key.linux_evdev_code()));
    }

    pub fn inject_swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, steps: i32) {
        self.touch_down(x1, y1);
        for i in 1..=steps {
            self.touch_move(x1 + (x2 - x1) * i / steps, y1 + (y2 - y1) * i / steps);
        }
        self.touch_up();
    }
}

/// A mouse pointer to draw, with the point that is at the position of the mouse.
#[derive(Clone)]
pub struct Cursor {
    pub picture: image::Handle,
    pub size: (u32, u32),
    pub hot: (u32, u32),
}

/// Everything the GUI shows about a device.
#[derive(Default)]
pub struct HostState {
    pub status: Option<Status>,
    /// Zero-copy `iced` image handle (O(1) `Arc` clone on UI ticks).
    pub frame_handle: Option<image::Handle>,
    pub frame_size: (u32, u32),
    /// The mouse pointer of a Linux desktop; `None` before the first and while it is hidden.
    pub cursor: Option<Cursor>,
    /// Bumped whenever `frame_handle` changes.
    pub frame_seq: u64,
    /// Measured live display frame rate while animating (`0.0` when screen is static).
    pub live_fps: f32,
    /// Real-time touch, drag, and hardware keys, while a device window is open.
    pub touch: Option<LiveTouch>,
    pub boot_ms: Option<u64>,
    pub restored_from_quickboot: bool,
    /// It went on where it was suspended.
    pub resumed: bool,
    pub snapshot_bytes: Option<usize>,
    pub api: Option<ApiInfo>,
    /// What agents did recently, oldest first.
    pub activity: Vec<ActivityEntry>,
    /// Result of the last user command (errors included), for the status bar.
    pub message: Option<String>,
    /// Most recent logcat lines fetched for the device side panel.
    pub logcat_lines: Vec<String>,
    pub logcat_crashes: usize,
    pub logcat_anrs: usize,
    pub rotated_landscape: bool,
    /// What was copied inside, until a window takes it.
    pub copied: Option<String>,
    /// Text console of a Linux VM, while a window shows it.
    pub terminal: Option<Terminal>,
    /// Bumped whenever `terminal` changes.
    pub terminal_seq: u64,
    /// Columns and lines of the window.
    pub terminal_size: (usize, usize),
    /// Types into the console.
    pub console: Option<ConsoleWriter>,
}

impl HostState {
    /// The machine starts again: its last picture is not to stay on the screen, and a window has
    /// to notice that the next one is from a system that knows nothing of it.
    fn forget_picture(&mut self) {
        if self.frame_handle.take().is_some() {
            self.frame_seq += 1;
        }
    }
}

/// What the GUI can ask a running device to do.
#[derive(Debug, Clone)]
pub enum Command {
    Tap { x: i32, y: i32 },
    Swipe { x1: i32, y1: i32, x2: i32, y2: i32 },
    Text(String),
    Key(AndroidKey),
    Rotate,
    RefreshLogcat,
    Reset,
    InstallApk(PathBuf),
    SaveScreenshot(PathBuf),
    /// Start or stop following the live screen (only while a device window is open).
    Frames(bool),
    /// The same for the text console of a Linux VM.
    Console(bool),
    /// Give the desktop inside this size.
    DesktopSize((u32, u32)),
    /// Let the desktop inside paste this text.
    CopyIn(String),
    /// Look what was copied inside, for [`HostState::copied`].
    ReadCopied,
    /// End it, to go on later from the same point.
    Suspend,
    Stop,
}

/// Handle to one device of the lab. Dropping it leaves the device alone.
pub struct DeviceHost {
    commands: Sender<Command>,
    state: Arc<Mutex<HostState>>,
    thread: JoinHandle<()>,
}

impl DeviceHost {
    /// Start device `name`.
    pub fn start(lab: &Lab, name: &str) -> Self {
        Self::new(lab, name, Status::Queued, true)
    }

    /// Follow a device that somebody else started.
    pub fn attach(lab: &Lab, name: &str, status: Status) -> Self {
        Self::new(lab, name, status, false)
    }

    fn new(lab: &Lab, name: &str, status: Status, start: bool) -> Self {
        let (commands, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(HostState { status: Some(status), ..Default::default() }));
        let thread = {
            let (lab, name, state) = (lab.clone(), name.to_string(), state.clone());
            std::thread::Builder::new()
                .name(format!("device-{name}"))
                .spawn(move || run(&lab, &name, start, rx, &state))
                .expect("spawn device thread")
        };
        Self { commands, state, thread }
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn state(&self) -> MutexGuard<'_, HostState> {
        lock(&self.state)
    }

    pub fn touch(&self) -> Option<LiveTouch> {
        self.state().touch.clone()
    }

    pub fn status(&self) -> Status {
        self.state().status.clone().unwrap_or(Status::Stopped)
    }

    /// `true` once the device is gone.
    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }
}

fn lock(state: &Mutex<HostState>) -> MutexGuard<'_, HostState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device thread: start the device if asked to, then follow it until it is gone.
fn run(lab: &Lab, name: &str, start: bool, rx: Receiver<Command>, state: &Arc<Mutex<HostState>>) {
    let end = match follow(lab, name, start, rx, state) {
        Ok(status) => status,
        Err(e) => Status::Failed(e.to_string()),
    };
    let mut s = lock(state);
    s.status = Some(end);
    s.frame_handle = None;
    s.live_fps = 0.0;
    s.api = None;
    drop(s);
    wake::changed();
}

fn follow(
    lab: &Lab,
    name: &str,
    start: bool,
    rx: Receiver<Command>,
    state: &Arc<Mutex<HostState>>,
) -> Result<Status, LabError> {
    let client = (lab.find)(start)?;
    if start {
        client.start(name)?;
    }
    let mut runtime = client.user_runtime(name)?;
    let (mut screen, mut console): (Option<Viewer>, Option<Viewer>) = (None, None);
    let (mut frames_wanted, mut console_wanted) = (false, false);
    let mut pending: VecDeque<Command> = VecDeque::new();
    let mut last_poll: Option<Instant> = None;
    let mut guest_size = None;
    let mut chores = Chores::default();

    loop {
        if last_poll.is_none_or(|t| t.elapsed() >= POLL) {
            last_poll = Some(Instant::now());
            let device = client.device(name)?;
            let status = Status::of(&device);
            if !status.is_live() {
                return Ok(status);
            }
            let running = status == Status::Running;
            if !running {
                // A system that starts again knows nothing of the terminal.
                guest_size = None;
                if !matches!(status, Status::Stopping | Status::Suspending) {
                    lock(state).forget_picture();
                }
            }
            let activity = if running && frames_wanted { client.activity(name).ok() } else { None };
            let mut s = lock(state);
            s.status = Some(status);
            s.boot_ms = device.boot_ms;
            s.restored_from_quickboot = device.quickboot;
            s.resumed = device.resumed;
            s.snapshot_bytes = device.snapshot_bytes;
            s.api = running.then(|| ApiInfo {
                url: format!("http://{}/instances/{name}", client.host_port()),
                token: client.info().token.clone(),
            });
            if let Some(activity) = activity {
                s.activity = activity;
            }
            drop(s);
            for (viewer, wanted, follow) in
                [(&mut screen, frames_wanted, watch as Follow), (&mut console, console_wanted, follow_console)]
            {
                if !(running && wanted) {
                    *viewer = None;
                } else if viewer.is_none() {
                    *viewer = Some(Viewer::open(client.clone(), name, state.clone(), follow));
                }
            }
            // The guest cannot see the size of the window by itself.
            let (size, connected) = {
                let s = lock(state);
                (s.terminal_size, s.console.is_some())
            };
            if running && connected && guest_size != Some(size) {
                guest_size = Some(size);
                let size = format!("cols {} rows {}", size.0, size.1);
                // A terminal forgets its size between two logins; they look it up there.
                let command =
                    format!("echo '{size}' 2>/dev/null >/run/ordovm-terminal; stty -F /dev/ttyS0 {size}");
                if let Err(e) = runtime.exec("sh", &["-c".into(), command], 5_000) {
                    tracing::debug!("terminal size of `{name}`: {e}");
                }
            }
        }

        if lock(state).status == Some(Status::Running) {
            chores.work(&mut runtime);
        }
        if pending.is_empty() {
            match rx.recv_timeout(POLL) {
                Ok(cmd) => pending.push_back(cmd),
                Err(RecvTimeoutError::Timeout) => continue,
                // Nobody looks at this device any more; it goes on without us.
                Err(RecvTimeoutError::Disconnected) => return Ok(Status::Stopped),
            }
        }
        pending.extend(rx.try_iter());
        let message = match pending.pop_front() {
            Some(Command::Text(mut text)) => {
                // Merge what was typed meanwhile into one call.
                while let Some(Command::Text(more)) = pending.front() {
                    text.push_str(more);
                    pending.pop_front();
                }
                execute(&mut runtime, Command::Text(text))
            }
            Some(end @ (Command::Stop | Command::Suspend)) => {
                let suspend = matches!(end, Command::Suspend);
                lock(state).status = Some(if suspend { Status::Suspending } else { Status::Stopping });
                (screen, console) = (None, None);
                last_poll = None;
                let result = if suspend { client.suspend(name) } else { client.stop(name) };
                result.err().map(|e| e.to_string())
            }
            Some(Command::Frames(on)) => {
                frames_wanted = on;
                last_poll = None;
                None
            }
            Some(Command::DesktopSize(size)) => {
                chores = Chores { size: Some(size), copy: chores.copy, ..Default::default() };
                None
            }
            Some(Command::CopyIn(text)) => {
                chores = Chores { copy: Some(text), size: chores.size, ..Default::default() };
                None
            }
            Some(Command::ReadCopied) => {
                // What is on its way inside is newer.
                if chores.copy.is_none() {
                    match session::copied(&mut runtime) {
                        Ok(text) => {
                            lock(state).copied = text;
                            wake::changed();
                        }
                        Err(e) => tracing::debug!("copied inside of `{name}`: {e}"),
                    }
                }
                None
            }
            Some(Command::Console(on)) => {
                console_wanted = on;
                last_poll = None;
                None
            }
            Some(Command::RefreshLogcat) => Some(match runtime.logcat(160) {
                Ok(res) => {
                    let mut s = lock(state);
                    s.logcat_crashes = res.crashes.len();
                    s.logcat_anrs = res.anrs.len();
                    s.logcat_lines = res.lines;
                    format!("Logcat updated ({} lines, {} crashes)", s.logcat_lines.len(), s.logcat_crashes)
                }
                Err(e) => format!("Logcat error: {e}"),
            }),
            Some(Command::Rotate) => {
                let landscape = !lock(state).rotated_landscape;
                Some(match rotate(&mut runtime, landscape) {
                    Ok(()) => {
                        lock(state).rotated_landscape = landscape;
                        format!("Rotated to {}", if landscape { "Landscape" } else { "Portrait" })
                    }
                    Err(e) => format!("Rotate failed: {e}"),
                })
            }
            Some(other) => execute(&mut runtime, other),
            None => None,
        };
        if message.is_some() {
            lock(state).message = message;
            wake::changed();
        }
    }
}

/// What a desktop is to do as soon as it can: its machine is ready before it is.
#[derive(Default)]
struct Chores {
    size: Option<(u32, u32)>,
    copy: Option<String>,
    tried: Option<Instant>,
    tries: u32,
}

impl Chores {
    fn work(&mut self, runtime: &mut RemoteHttpRuntime) {
        let waiting = self.tried.is_some_and(|t| t.elapsed() < Duration::from_secs(1));
        if waiting || (self.size.is_none() && self.copy.is_none()) {
            return;
        }
        if self.size.is_some_and(|size| session::resize(runtime, size).is_ok()) {
            self.size = None;
        }
        if self.copy.as_ref().is_some_and(|text| session::copy_in(runtime, text).is_ok()) {
            self.copy = None;
        }
        (self.tried, self.tries) = (Some(Instant::now()), self.tries + 1);
        if self.tries == 90 {
            tracing::warn!("the desktop does not take its size or copied text");
            *self = Self::default();
        }
    }
}

/// Shows a screen or a text console until the connection ends or `closed` is set.
type Follow = fn(&LabClient, &str, &AtomicBool, &Mutex<HostState>) -> std::io::Result<()>;

/// Follows the live screen or the console on a thread of its own until dropped.
struct Viewer {
    closed: Arc<AtomicBool>,
    state: Arc<Mutex<HostState>>,
    follow: Follow,
}

impl Viewer {
    fn open(client: LabClient, name: &str, state: Arc<Mutex<HostState>>, follow: Follow) -> Self {
        let closed = Arc::new(AtomicBool::new(false));
        let viewer = Self { closed: closed.clone(), state: state.clone(), follow };
        let name = name.to_string();
        std::thread::spawn(move || {
            while !closed.load(Ordering::Acquire) {
                if let Err(e) = follow(&client, &name, &closed, &state) {
                    tracing::debug!("live view of `{name}`: {e}");
                }
                if !closed.load(Ordering::Acquire) {
                    disconnect(&state, follow);
                    if follow as usize == watch as Follow as usize {
                        lock(&state).forget_picture();
                    }
                }
                // The device may be about to stop.
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        viewer
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        // Ends the thread's wait for the next frame.
        disconnect(&self.state, self.follow);
    }
}

/// Closes the connection that `follow` has made.
fn disconnect(state: &Mutex<HostState>, follow: Follow) {
    let mut state = lock(state);
    if follow as usize == watch as Follow as usize {
        state.cursor = None;
        if let Some(touch) = state.touch.take() {
            touch.0.close();
        }
    } else if let Some(console) = state.console.take() {
        console.close();
    }
}

/// Show what a Linux VM prints until the connection ends.
fn follow_console(client: &LabClient, name: &str, closed: &AtomicBool, state: &Mutex<HostState>) -> std::io::Result<()> {
    let (mut reader, writer) = client.console(name)?;
    {
        let mut s = lock(state);
        if s.terminal_size == (0, 0) {
            s.terminal_size = (80, 24);
        }
        let (cols, rows) = s.terminal_size;
        s.terminal = Some(Terminal::new(cols, rows));
        s.console = Some(writer.clone());
    }
    // First comes everything printed so far; questions in there have been answered already.
    let mut live = false;
    while !closed.load(Ordering::Acquire) {
        let wait = Duration::from_millis(if live { 1_000 } else { 50 });
        let Some(output) = reader.read(wait)? else {
            live = true;
            continue;
        };
        let mut s = lock(state);
        s.terminal_seq += 1;
        let Some(terminal) = &mut s.terminal else { break };
        terminal.feed(&output);
        let answer = terminal.take_replies();
        drop(s);
        wake::changed();
        if live && !answer.is_empty() {
            writer.send(&answer)?;
        }
    }
    Ok(())
}

/// Show one connection's frames until it ends.
fn watch(
    client: &LabClient,
    name: &str,
    closed: &AtomicBool,
    state: &Mutex<HostState>,
) -> std::io::Result<()> {
    let mut watch = client.watch(name)?;
    lock(state).touch = Some(LiveTouch(watch.input()));
    let mut window = (Instant::now(), 0u32);
    let mut last_frame = Instant::now();
    while !closed.load(Ordering::Acquire) {
        let frame = match watch.next()? {
            Change::Screen(frame) => frame,
            Change::Cursor(cursor) => {
                lock(state).cursor = cursor.map(|c| Cursor {
                    size: (c.width, c.height),
                    hot: c.hot,
                    picture: image::Handle::from_rgba(c.width, c.height, c.rgba),
                });
                wake::changed();
                continue;
            }
            Change::Nothing => {
                // Decay the rate to 0 when the phone screen is static.
                if last_frame.elapsed() > Duration::from_millis(750) {
                    window = (Instant::now(), 0);
                    lock(state).live_fps = 0.0;
                }
                continue;
            }
        };
        last_frame = Instant::now();
        window.1 += 1;
        let elapsed = window.0.elapsed().as_secs_f32();
        let (w, h) = (frame.width, frame.height);
        let handle = image::Handle::from_rgba(w, h, frame.rgba.clone());
        let mut s = lock(state);
        s.frame_handle = Some(handle);
        s.frame_size = (w, h);
        s.frame_seq += 1;
        if elapsed >= 0.45 {
            s.live_fps = window.1 as f32 / elapsed;
            window = (Instant::now(), 0);
        }
        drop(s);
        wake::changed();
    }
    Ok(())
}

fn rotate(runtime: &mut RemoteHttpRuntime, landscape: bool) -> Result<(), String> {
    let command = format!(
        "settings put system accelerometer_rotation 0 && settings put system user_rotation {}",
        u8::from(landscape)
    );
    match runtime.exec("sh", &["-c".into(), command], 10_000) {
        Ok((0, _, _)) => Ok(()),
        Ok((code, _, err)) => Err(format!("exit {code}: {}", err.trim())),
        Err(e) => Err(e.to_string()),
    }
}

/// Run one user command; returns a status line for errors and notable results.
fn execute(rt: &mut RemoteHttpRuntime, cmd: Command) -> Option<String> {
    let result = match cmd {
        Command::Tap { x, y } => rt.act(AgentAction::TapXy { x, y }).map(|_| None),
        Command::Swipe { x1, y1, x2, y2 } => {
            rt.act(AgentAction::Swipe { x1, y1, x2, y2, duration_ms: 220 }).map(|_| None)
        }
        Command::Text(text) => rt.act(AgentAction::TypeText { text }).map(|_| None),
        Command::Key(key) => rt.act(AgentAction::Key { key }).map(|_| None),
        Command::Reset => rt.reset().map(|m| Some(format!("Reset in {} ms", m.elapsed_us / 1000))),
        Command::InstallApk(path) => {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            rt.install_apk(&path).map(|r| Some(format!("Installed {name}: {r}")))
        }
        Command::SaveScreenshot(path) => rt.frame_rgba().and_then(|f| {
            let png = encode_rgba(f.width, f.height, f.rgba, ScreenshotFormat::Png, None)
                .map_err(AiError::Screenshot)?;
            std::fs::write(&path, png).map_err(|e| AiError::Screenshot(e.to_string()))?;
            Ok(Some(format!("Saved {}", path.display())))
        }),
        // Handled by the device thread itself.
        Command::Frames(_) | Command::Console(_) | Command::DesktopSize(_) | Command::CopyIn(_) | Command::ReadCopied | Command::Rotate | Command::RefreshLogcat | Command::Suspend | Command::Stop => Ok(None),
    };
    match result {
        Ok(message) => message,
        Err(e) => Some(format!("Error: {e}")),
    }
}
