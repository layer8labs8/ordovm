//! OrdoVM desktop app: the main window with the library of Android and Linux machines, and one
//! window per running machine with its live screen or terminal.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod changes;
mod desktop;
mod device;
mod forms;
mod host;
mod linux;
mod look;
mod manager;
mod points;
mod ready;
mod session;
#[cfg(windows)]
mod setup;
mod terminal;
mod terminal_view;
#[cfg(test)]
mod tests;
mod util;
mod wake;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ordovm_android::boot::PcFolder;
use ordovm_android::devices::{DeviceSpec, DeviceStore, SCREEN_PRESETS};
use ordovm_android::system;
use ordovm_lab::Machines;
use ordovm_proto::AndroidKey;
use ordovm_vmm::manager::{ManagedVmSpec, VmManager};
use iced::widget::image;
use iced::{Element, Point, Size, Subscription, Task, keyboard, mouse, window};

use desktop::DesktopWindow;
use host::{Command, DeviceHost, Lab, LabDevices, Status};
use linux::{FolderInput, FormInput, SharedFolder, TerminalWindow, VmForm};

fn main() -> iced::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(result) = run_as_service(&args) {
        if let Err(e) = result {
            eprintln!("OrdoVM lab: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    #[cfg(windows)]
    if let Some(result) = setup::run(&args) {
        return result;
    }
    iced::daemon(App::boot, App::update, App::view)
        .title(App::title)
        .subscription(App::subscription)
        .settings(look::settings())
        .theme(look::theme())
        .run()
}

/// The same program is the background service (`lab serve`) and the process of each device
/// (`lab device <name>`), see [`ordovm_lab::run_service`]. `None`: show the windows.
fn run_as_service(args: &[String]) -> Option<std::io::Result<()>> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let service: Box<dyn FnOnce() -> std::io::Result<()>> = match args[..] {
        ["lab", "serve", ..] => {
            Box::new(|| ordovm_lab::run_service(ordovm_lab::DEFAULT_PORT, Some(Duration::from_secs(600))))
        }
        ["lab", "device", name] => {
            let name = name.to_string();
            Box::new(move || ordovm_lab::service::serve_device(&name))
        }
        _ => return None,
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,ordovm_lab=info")),
        )
        .init();
    Some(service())
}

/// Screen size choice in the New/Edit device form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Screen {
    width: u32,
    height: u32,
    dpi: u32,
}

impl std::fmt::Display for Screen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = if self.width > self.height { "tablet" } else { "phone" };
        write!(f, "{} x {} ({kind}, {} dpi)", self.width, self.height, self.dpi)
    }
}

fn screens() -> Vec<Screen> {
    SCREEN_PRESETS.iter().map(|&(width, height, dpi)| Screen { width, height, dpi }).collect()
}

struct DeviceForm {
    /// `None` when creating a new device; `Some(original_name)` when editing an existing one.
    editing: Option<String>,
    name: String,
    ram_mib: u32,
    vcpus: u32,
    screen: Screen,
    ai_testing: bool,
    host_graphics: bool,
    disk_gib: u32,
    /// What the disk has now; it can only become larger.
    disk_now_gib: u32,
    /// Restore points are for a disk of this size.
    disk_fixed: bool,
    folder: SharedFolder,
    adb_port: String,
    api_port: String,
    error: Option<String>,
}

/// A device disk being copied on a background thread.
struct Creation {
    name: String,
    /// What happens now, if it is not only one thing.
    doing: Arc<Mutex<String>>,
    progress: Arc<Mutex<(u64, u64)>>,
    result: Arc<Mutex<Option<Result<(), String>>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SideTab {
    Activity,
    Logcat,
}

/// A device window and its pointer/panel state.
struct DeviceWindow {
    device: String,
    image: Option<image::Handle>,
    seen_seq: u64,
    device_size: (u32, u32),
    cursor: Option<Point>,
    press: Option<Point>,
    live_touch_active: bool,
    last_move_sent: Instant,
    hover_screen: bool,
    /// What is open next to the screen.
    tab: Option<SideTab>,
}

struct App {
    store: DeviceStore,
    /// Linux VMs; their keys in `selected`, `hosts` and messages start with `vm:`.
    vm_store: Option<VmManager>,
    vms: Vec<ManagedVmSpec>,
    devices: Vec<DeviceSpec>,
    selected: Option<String>,
    lab: Lab,
    lab_devices: LabDevices,
    hosts: HashMap<String, DeviceHost>,
    manager: window::Id,
    windows: HashMap<window::Id, DeviceWindow>,
    terminals: HashMap<window::Id, TerminalWindow>,
    desktops: HashMap<window::Id, DesktopWindow>,
    form: Option<DeviceForm>,
    vm_form: Option<VmForm>,
    /// Machines with a tab in the main window.
    tabs: Vec<String>,
    /// What the library is searched for.
    search: String,
    /// The part about AI agents of a page is open.
    agents_open: bool,
    /// Pictures of the screens for the main window, and when they were taken.
    previews: HashMap<String, (Instant, image::Handle)>,
    creating: Option<Creation>,
    confirm_delete: Option<String>,
    confirm_discard: Option<String>,
    points: points::Points,
    changes: changes::Changes,
    /// Machines that go on from a file when they are started.
    suspended: HashSet<String>,
    notice: Option<String>,
    /// Free MiB on the disk with the machines, while one of them runs.
    disk_left: Option<u64>,
    /// What this computer still needs before it can run machines.
    ready: ready::Ready,
    /// When the lists of machines were read.
    loaded: Instant,
    host_ram_mib: usize,
    host_threads: u32,
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    WindowClosed(window::Id),
    Home,
    CloseTab(String),
    Search(String),
    ToggleAgents,
    HideNotice,
    Ready(ready::ReadyMessage),
    Select(String),
    Start(String),
    Stop(String),
    Suspend(String),
    Points(points::PointMessage),
    Changes(changes::ChangeMessage),
    /// Forget the state of a suspended machine.
    Discard(String),
    ConfirmDiscard(String),
    OpenWindow(String),
    Reset(String),
    ClearQuickBoot(String),
    Delete(String),
    ConfirmDelete(String),
    CancelDelete,
    SetAiTesting(String, bool),
    CopyToken(String),
    CopyMcpConfig,
    NewDevice,
    EditDevice(String),
    CancelForm,
    FormName(String),
    FormRam(u32),
    FormVcpus(u32),
    FormScreen(Screen),
    FormAiTesting(bool),
    FormHostGraphics(bool),
    FormDisk(u32),
    FormFolder(FolderInput),
    FormAdb(String),
    FormApi(String),
    SubmitForm,
    ScreenEnter(window::Id),
    ScreenExit(window::Id),
    ScreenMoved(window::Id, Point),
    ScreenPressed(window::Id),
    ScreenReleased(window::Id),
    WheelScrolled(window::Id, mouse::ScrollDelta),
    FileDropped(window::Id, PathBuf),
    DeviceKey(window::Id, AndroidKey),
    DeviceRotate(window::Id),
    KeyboardInput(window::Id, keyboard::Event),
    Resized(window::Id, Size),
    NewVm,
    VmForm(FormInput),
    SubmitVmForm,
    TerminalCopied(String),
    TerminalPaste(window::Id),
    ClipboardRead(window::Id, Option<String>),
    /// The size of the screen that a desktop window has opened on.
    DesktopMonitor(window::Id, Option<Size>),
    DesktopPaste(window::Id),
    /// How many pixels of its screen a window has for one of its units.
    DesktopScale(window::Id, f32),
    /// What is copied on this computer, for the desktop in a window.
    DesktopCopied(window::Id, Option<String>),
    Focus(window::Id, bool),
    FullScreen(window::Id),
    /// The text console of a VM that has a desktop.
    OpenConsole(String),
    InstallApk(window::Id),
    ApkPicked(window::Id, Option<PathBuf>),
    SaveScreenshot(window::Id),
    ScreenshotPathPicked(window::Id, Option<PathBuf>),
    DeviceReset(window::Id),
    SwitchTab(window::Id, SideTab),
    RefreshLogcat(window::Id),
}

/// The disk of a new device, unless it is to be larger.
const ANDROID_DISK_GIB: u32 = 8;

/// How long a picture of a screen stays in the main window: drawing each one would cost
/// processor time that the devices need.
const PREVIEW_AGE: Duration = Duration::from_secs(1);

/// Largest size a device screen is shown at; fits a 1366x768 laptop display with the
/// window frame and the taskbar.
const SCREEN_MAX_W: f32 = 880.0;
const SCREEN_MAX_H: f32 = 600.0;

const MANAGER: Size = Size::new(1060.0, 680.0);
const MANAGER_MIN: Size = Size::new(820.0, 520.0);

/// Size and place of the main window in the part of the screen that the taskbar leaves free
/// (x, y, width, height). The middle of the whole screen would put its lower edge, with the
/// button for a new machine, behind the taskbar of a small display.
#[cfg(windows)]
fn place([x, y, width, height]: [f32; 4]) -> (Size, window::Position) {
    const FRAME: Size = Size::new(16.0, 40.0);
    let size = MANAGER.min(Size::new(width, height) - FRAME).max(MANAGER_MIN);
    let middle = |free: f32, inner: f32, frame: f32| ((free - inner - frame) / 2.0).max(0.0);
    let corner = (x + middle(width, size.width, FRAME.width), y + middle(height, size.height, FRAME.height));
    (size, window::Position::Specific(corner.into()))
}

impl App {
    fn boot() -> (Self, Task<Message>) {
        #[cfg(windows)]
        let (size, position) = ordovm_setup::system::free_screen().map_or((MANAGER, window::Position::Centered), place);
        #[cfg(not(windows))]
        let (size, position) = (MANAGER, window::Position::Centered);
        let (manager, open) = window::open(window::Settings {
            size,
            icon: look::window_icon(),
            min_size: Some(MANAGER_MIN),
            position,
            ..Default::default()
        });
        let mut app = Self::new(manager, Machines::default_location(), Lab::of_installation());
        let mut tasks = vec![open.discard()];
        if let Some(name) = parse_launch_args() {
            let vm = ordovm_lab::linux::key(&name);
            let name = if app.spec(&name).is_none() && app.vm(&vm).is_some() { vm } else { name };
            if app.spec(&name).is_some() || app.vm(&name).is_some() {
                app.select(name.clone());
                tasks.push(app.update(Message::Start(name)));
            } else {
                app.notice = Some(format!("Device `{name}` not found."));
            }
        }
        (app, Task::batch(tasks))
    }

    fn new(manager: window::Id, machines: Machines, lab: Lab) -> Self {
        let Machines { devices: store, vms: vm_store } = machines;
        let devices = store.list().unwrap_or_default();
        let vms = vm_store.as_ref().and_then(|m| m.specs().ok()).unwrap_or_default();
        let mut app = Self {
            tabs: devices.first().map(|d| d.name.clone()).into_iter().collect(),
            selected: devices.first().map(|d| d.name.clone()),
            search: String::new(),
            agents_open: false,
            previews: HashMap::new(),
            vm_store,
            vms,
            store,
            devices,
            lab_devices: LabDevices::follow(lab.clone()),
            lab,
            hosts: HashMap::new(),
            manager,
            windows: HashMap::new(),
            terminals: HashMap::new(),
            desktops: HashMap::new(),
            form: None,
            vm_form: None,
            creating: None,
            confirm_delete: None,
            confirm_discard: None,
            points: Default::default(),
            changes: Default::default(),
            suspended: HashSet::new(),
            notice: None,
            disk_left: None,
            ready: ready::Ready::check(),
            loaded: Instant::now(),
            host_ram_mib: ordovm_vmm::host_memory::host_memory().map_or(8192, |m| m.total_mib),
            host_threads: util::host_threads(),
        };
        app.find_suspended();
        app.read_points();
        app
    }

    fn find_suspended(&mut self) {
        let devices = self.devices.iter().map(|d| &d.name).filter(|name| self.store.is_suspended(name)).cloned();
        let vms = self.vms.iter().filter(|vm| self.vm_store.as_ref().is_some_and(|store| store.is_suspended(&vm.name)));
        self.suspended = devices.chain(vms.map(|vm| ordovm_lab::linux::key(&vm.name))).collect();
    }

    fn title(&self, id: window::Id) -> String {
        if let Some(w) = self.terminals.get(&id) {
            return format!("{} — OrdoVM", ordovm_lab::linux::vm_name(&w.device).unwrap_or(&w.device));
        }
        if let Some(w) = self.desktops.get(&id) {
            return format!("{} — OrdoVM", ordovm_lab::linux::vm_name(&w.device).unwrap_or(&w.device));
        }
        match self.windows.get(&id) {
            Some(w) => format!("{} — OrdoVM", w.device),
            None => "OrdoVM".into(),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        // What nobody tells: work that goes on, and the end of a change of size.
        let resized = self.desktops.values().any(DesktopWindow::is_resized);
        let busy = resized || self.creating.is_some();
        let tick = Duration::from_millis(if busy { 60 } else { 250 });
        Subscription::batch([
            iced::time::every(tick).map(|_| Message::Tick),
            wake::when_changed(),
            window::close_events().map(Message::WindowClosed),
            iced::event::listen_with(|event, status, id| match (event, status) {
                (
                    iced::Event::Keyboard(e @ keyboard::Event::KeyPressed { .. }),
                    iced::event::Status::Ignored,
                ) => Some(Message::KeyboardInput(id, e)),
                (iced::Event::Mouse(mouse::Event::WheelScrolled { delta }), _) => {
                    Some(Message::WheelScrolled(id, delta))
                }
                (iced::Event::Window(window::Event::Resized(size)), _) => Some(Message::Resized(id, size)),
                (iced::Event::Window(window::Event::Rescaled(scale)), _) => Some(Message::DesktopScale(id, scale)),
                (iced::Event::Window(window::Event::Focused), _) => Some(Message::Focus(id, true)),
                (iced::Event::Window(window::Event::Unfocused), _) => Some(Message::Focus(id, false)),
                (iced::Event::Window(window::Event::FileDropped(path)), _) => {
                    Some(Message::FileDropped(id, path))
                }
                _ => None,
            }),
        ])
    }

    fn spec(&self, name: &str) -> Option<&DeviceSpec> {
        self.devices.iter().find(|d| d.name == name)
    }

    fn status_of(&self, name: &str) -> Status {
        match self.hosts.get(name) {
            Some(host) => host.status(),
            None if self.suspended.contains(name) => Status::Suspended,
            None => Status::Stopped,
        }
    }

    fn reload(&mut self) {
        if let Ok(devices) = self.store.list() {
            self.devices = devices;
        }
        if let Some(Ok(vms)) = self.vm_store.as_ref().map(VmManager::specs) {
            self.vms = vms;
        }
        self.find_suspended();
        let known: Vec<String> = self.tabs.iter().filter(|k| self.spec(k).is_some() || self.vm(k).is_some()).cloned().collect();
        self.tabs = known;
        if self.selected.as_ref().is_some_and(|s| !self.tabs.contains(s)) {
            self.selected = None;
        }
        self.read_points();
    }

    /// The machines of this program, for other threads.
    fn machines(&self) -> Machines {
        Machines { devices: self.store.clone(), vms: self.vm_store.clone() }
    }

    /// Show the page of a machine, in a tab of its own.
    fn select(&mut self, key: String) {
        if !self.tabs.contains(&key) {
            self.tabs.push(key.clone());
        }
        self.selected = Some(key);
        self.read_points();
    }

    /// Take over the state of a device from `host`, also in a window that is already open.
    fn follow_device(&mut self, name: &str, host: DeviceHost) {
        for w in self.windows.values_mut().filter(|w| w.device == name) {
            w.seen_seq = 0;
            host.send(Command::Frames(true));
        }
        if self.terminals.values().any(|w| w.device == name) {
            self.follow_terminals(name);
            host.send(Command::Console(true));
        }
        if self.desktops.values().any(|w| w.device == name) {
            host.send(Command::Frames(true));
        }
        self.hosts.insert(name.into(), host);
    }

    fn open_device_window(&mut self, name: &str) -> Task<Message> {
        if let Some(vm) = self.vm(name) {
            return match vm.desktop {
                Some(d) => self.open_desktop(name, (d.width, d.height)),
                None => self.open_terminal(name),
            };
        }
        if let Some((&id, _)) = self.windows.iter().find(|(_, w)| w.device == name) {
            return window::gain_focus(id);
        }
        let Some(spec) = self.spec(name) else { return Task::none() };
        let (id, open) = window::open(window::Settings {
            size: device::window_size((spec.width, spec.height), false),
            icon: look::window_icon(),
            resizable: true,
            position: window::Position::Centered,
            ..Default::default()
        });
        self.windows.insert(
            id,
            DeviceWindow {
                device: name.into(),
                image: None,
                seen_seq: 0,
                device_size: (spec.width, spec.height),
                cursor: None,
                press: None,
                live_touch_active: false,
                last_move_sent: Instant::now() - Duration::from_secs(1),
                hover_screen: false,
                tab: None,
            },
        );
        if let Some(host) = self.hosts.get(name) {
            host.send(Command::Frames(true));
        }
        open.discard()
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        if matches!(message, Message::Tick) {
            return self.tick();
        }
        // It may have changed what a window is to show of its machine.
        wake::changed();
        match message {
            Message::Tick => {}
            Message::WindowClosed(id) => {
                if id == self.manager {
                    // Devices belong to the lab and keep running.
                    return iced::exit();
                }
                let screen = self.windows.remove(&id).map(|w| w.device);
                let screen = screen.or_else(|| self.desktops.remove(&id).map(|w| w.device));
                let console = self.terminals.remove(&id).map(|w| w.device);
                for (device, command) in [(screen, Command::Frames(false)), (console, Command::Console(false))] {
                    if let Some(host) = device.and_then(|d| self.hosts.get(&d)) {
                        host.send(command);
                    }
                }
            }
            Message::Select(name) => {
                self.select(name);
                self.form = None;
                self.vm_form = None;
                self.confirm_delete = None;
                self.confirm_discard = None;
            }
            Message::Home => {
                (self.selected, self.form, self.vm_form, self.confirm_delete) = (None, None, None, None);
            }
            Message::CloseTab(key) => {
                self.tabs.retain(|k| *k != key);
                if self.selected.as_ref() == Some(&key) {
                    self.selected = self.tabs.last().cloned();
                    self.read_points();
                }
            }
            Message::Search(what) => self.search = what,
            Message::ToggleAgents => self.agents_open = !self.agents_open,
            Message::HideNotice => self.notice = None,
            Message::Ready(message) => return self.ready.update(message).map(Message::Ready),
            Message::Start(name) if self.changes.is_busy(&name) => {
                self.notice = Some(format!("`{name}` can start when its disk is ready."));
            }
            Message::Start(name) => {
                if !self.status_of(&name).is_live() {
                    let host = DeviceHost::start(&self.lab, &name);
                    self.follow_device(&name, host);
                    self.notice = Some(format!("Starting `{name}`…"));
                    return self.open_device_window(&name);
                }
            }
            Message::Stop(name) => {
                self.notice = None;
                if let Some(host) = self.hosts.get(&name) {
                    host.send(Command::Stop);
                }
            }
            Message::OpenWindow(name) => return self.open_device_window(&name),
            Message::Reset(name) => {
                if let Some(host) = self.hosts.get(&name) {
                    host.send(Command::Reset);
                }
            }
            Message::ClearQuickBoot(name) => {
                self.store.clear_quickboot(&name);
                self.notice = Some(format!("Cleared Quick-Boot cache for `{name}` (next start will cold boot)."));
            }
            Message::Delete(name) => self.confirm_delete = Some(name),
            Message::CancelDelete => (self.confirm_delete, self.confirm_discard) = (None, None),
            Message::Suspend(name) => {
                self.notice = None;
                if let Some(host) = self.hosts.get(&name) {
                    host.send(Command::Suspend);
                }
            }
            Message::Points(message) => self.update_points(message),
            Message::Changes(message) => self.update_changes(message),
            Message::Discard(name) => self.confirm_discard = Some(name),
            Message::ConfirmDiscard(name) => {
                self.confirm_discard = None;
                let discarded = match (ordovm_lab::linux::vm_name(&name), &self.vm_store) {
                    (Some(vm), Some(store)) => store.discard_suspended(vm),
                    _ => self.store.discard_suspended(&name).map_err(|e| e.to_string()),
                };
                match discarded {
                    // Why it could not go on does not matter any more.
                    Ok(()) => drop(self.hosts.remove(&name)),
                    Err(e) => self.notice = Some(format!("Could not discard the state of `{name}`: {e}")),
                }
                self.reload();
            }
            Message::ConfirmDelete(name) => {
                self.confirm_delete = None;
                let deleted = match self.vm(&name).is_some() {
                    true => self.delete_vm(&name),
                    false => self.store.delete(&name).map_err(|e| e.to_string()),
                };
                match deleted {
                    Ok(()) => self.notice = Some(format!("Deleted `{name}`.")),
                    Err(e) => self.notice = Some(format!("Could not delete `{name}`: {e}")),
                }
                self.reload();
            }
            Message::SetAiTesting(name, on) => {
                if let Err(e) = self.store.change(&name, |spec| spec.ai_testing = on) {
                    self.notice = Some(e.to_string());
                }
                self.reload();
            }
            Message::CopyToken(token) => {
                self.notice = Some("API bearer token copied to clipboard.".into());
                return iced::clipboard::write(token);
            }
            Message::CopyMcpConfig => {
                let exe = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join(if cfg!(windows) { "ordovm.exe" } else { "ordovm" })))
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|| "ordovm".to_string());
                let cfg = format!(
                    "{{\n  \"mcpServers\": {{\n    \"ordovm\": {{\n      \"command\": \"{exe}\",\n      \"args\": [\"lab\", \"mcp\"]\n    }}\n  }}\n}}"
                );
                self.notice = Some(
                    "MCP config copied: one server for all devices (Antigravity, Claude, Cursor, Gemini, Codex).".into(),
                );
                return iced::clipboard::write(cfg);
            }
            Message::NewVm => self.new_vm_form(),
            Message::VmForm(input) => return self.vm_form_input(input),
            Message::SubmitVmForm => self.submit_vm_form(),
            Message::Resized(id, size) => {
                self.terminal_resized(id, size);
                self.desktop_resized(id, size);
            }
            Message::TerminalCopied(content) => return iced::clipboard::write(content),
            Message::TerminalPaste(id) => {
                return iced::clipboard::read().map(move |content| Message::ClipboardRead(id, content));
            }
            Message::DesktopMonitor(id, monitor) => return self.fit_desktop(id, monitor),
            Message::DesktopScale(id, scale) => self.desktop_scaled(id, scale),
            Message::DesktopCopied(id, text) => self.copied_outside(id, text),
            Message::Focus(id, focused) => return self.desktop_focus(id, focused),
            Message::DesktopPaste(id) => {
                return iced::clipboard::read().map(move |content| Message::ClipboardRead(id, content));
            }
            Message::FullScreen(id) => return self.toggle_full_screen(id),
            Message::OpenConsole(key) => return self.open_terminal(&key),
            Message::NewDevice => {
                self.vm_form = None;
                let (adb, api) = self.store.free_ports().unwrap_or((5555, 8080));
                let n = (1..).find(|n| self.spec(&format!("android-{n}")).is_none()).unwrap_or(1);
                self.form = Some(DeviceForm {
                    editing: None,
                    name: format!("android-{n}"),
                    ram_mib: 2048,
                    vcpus: 2.min(self.host_threads),
                    screen: screens()[0],
                    ai_testing: false,
                    host_graphics: false,
                    disk_gib: ANDROID_DISK_GIB,
                    disk_now_gib: ANDROID_DISK_GIB,
                    disk_fixed: false,
                    folder: SharedFolder::default(),
                    adb_port: adb.to_string(),
                    api_port: api.to_string(),
                    error: None,
                });
            }
            Message::EditDevice(name) if self.vm(&name).is_some() => self.edit_vm_form(&name),
            Message::EditDevice(name) => {
                if let Some(spec) = self.spec(&name).cloned() {
                    let screen = screens()
                        .into_iter()
                        .find(|s| s.width == spec.width && s.height == spec.height && s.dpi == spec.dpi)
                        .unwrap_or(Screen {
                            width: spec.width,
                            height: spec.height,
                            dpi: spec.dpi,
                        });
                    let disk_gib = self.store.disk_size(&name).map_or(0, whole_gib);
                    self.form = Some(DeviceForm {
                        editing: Some(spec.name.clone()),
                        name: spec.name,
                        ram_mib: spec.ram_mib as u32,
                        vcpus: spec.vcpus,
                        screen,
                        ai_testing: spec.ai_testing,
                        host_graphics: spec.host_graphics,
                        disk_gib,
                        disk_now_gib: disk_gib,
                        disk_fixed: !self.points.is_empty_for(&name),
                        folder: SharedFolder::new(spec.pc_folder.map(|folder| (folder.path, folder.read_only))),
                        adb_port: spec.adb_port.to_string(),
                        api_port: spec.api_port.to_string(),
                        error: None,
                    });
                }
            }
            Message::CancelForm => (self.form, self.vm_form) = (None, None),
            Message::FormName(v) => self.with_form(|f| f.name = v),
            Message::FormRam(v) => self.with_form(|f| f.ram_mib = v),
            Message::FormVcpus(v) => self.with_form(|f| f.vcpus = v),
            Message::FormScreen(v) => self.with_form(|f| f.screen = v),
            Message::FormAiTesting(v) => self.with_form(|f| f.ai_testing = v),
            Message::FormHostGraphics(v) => self.with_form(|f| f.host_graphics = v),
            Message::FormFolder(input) => {
                if let Some(form) = &mut self.form {
                    form.error = None;
                    return form.folder.update(input).map(Message::FormFolder);
                }
            }
            Message::FormDisk(v) => self.with_form(|f| f.disk_gib = v),
            Message::FormAdb(v) => self.with_form(|f| f.adb_port = v),
            Message::FormApi(v) => self.with_form(|f| f.api_port = v),
            Message::SubmitForm => self.submit_form(),
            Message::ScreenEnter(id) => {
                if let Some(w) = self.windows.get_mut(&id) {
                    w.hover_screen = true;
                }
            }
            Message::ScreenExit(id) => {
                let release_dev = self.windows.get_mut(&id).and_then(|w| {
                    w.hover_screen = false;
                    if w.live_touch_active {
                        w.live_touch_active = false;
                        w.press = None;
                        Some(w.device.clone())
                    } else {
                        None
                    }
                });
                if let Some(dev) = release_dev {
                    if let Some(touch) = self.hosts.get(&dev).and_then(|h| h.touch()) {
                        touch.touch_up();
                    }
                }
            }
            Message::ScreenMoved(id, p) => {
                let live_move = self.windows.get_mut(&id).and_then(|w| {
                    w.cursor = Some(p);
                    if w.live_touch_active && w.last_move_sent.elapsed() >= Duration::from_millis(8) {
                        w.last_move_sent = Instant::now();
                        let (dw, dh) = w.device_size;
                        let (vw, vh) = util::display_size(dw, dh, SCREEN_MAX_W, SCREEN_MAX_H);
                        let (x, y) = util::to_device(p.x, p.y, vw, vh, dw, dh);
                        Some((w.device.clone(), x, y))
                    } else {
                        None
                    }
                });
                if let Some((dev, x, y)) = live_move {
                    if let Some(touch) = self.hosts.get(&dev).and_then(|h| h.touch()) {
                        touch.touch_move(x, y);
                    }
                }
            }
            Message::ScreenPressed(id) => {
                let press_info = self.windows.get_mut(&id).and_then(|w| {
                    let p = w.cursor?;
                    w.press = Some(p);
                    let (dw, dh) = w.device_size;
                    let (vw, vh) = util::display_size(dw, dh, SCREEN_MAX_W, SCREEN_MAX_H);
                    let (x, y) = util::to_device(p.x, p.y, vw, vh, dw, dh);
                    Some((w.device.clone(), x, y))
                });
                if let Some((dev, x, y)) = press_info {
                    if let Some(touch) = self.hosts.get(&dev).and_then(|h| h.touch()) {
                        if let Some(w) = self.windows.get_mut(&id) {
                            w.live_touch_active = true;
                            w.last_move_sent = Instant::now();
                        }
                        touch.touch_down(x, y);
                    }
                }
            }
            Message::ScreenReleased(id) => self.screen_released(id),
            Message::WheelScrolled(id, delta) if self.terminals.contains_key(&id) => self.scroll_terminal(id, delta),
            Message::WheelScrolled(id, delta) => self.wheel_scrolled(id, delta),
            Message::FileDropped(id, path) => {
                if self.windows.contains_key(&id) {
                    let is_apk = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("apk"));
                    if is_apk {
                        self.send_to_window(id, Command::InstallApk(path));
                    } else if let Some(w) = self.windows.get(&id) {
                        if let Some(host) = self.hosts.get(&w.device) {
                            host.state().message = Some(format!(
                                "Drop an .apk file to install (got {})",
                                path.file_name().unwrap_or_default().to_string_lossy()
                            ));
                        }
                    }
                }
            }
            Message::DeviceKey(id, key) => {
                // Deliver hardware keys directly via VirtIO-Input (< 1 ms) except AppSwitch,
                // which uses Binder `cmd input keyevent 187` for universal Recents compatibility.
                let delivered = if key != AndroidKey::AppSwitch {
                    self.windows
                        .get(&id)
                        .and_then(|w| self.hosts.get(&w.device))
                        .and_then(|h| h.touch())
                        .map(|t| t.inject_key(key))
                        .is_some()
                } else {
                    false
                };
                if !delivered {
                    self.send_to_window(id, Command::Key(key));
                }
            }
            Message::DeviceRotate(id) => self.send_to_window(id, Command::Rotate),
            Message::KeyboardInput(id, event) if self.terminals.contains_key(&id) => return self.terminal_key(id, event),
            Message::KeyboardInput(id, event) => return self.keyboard(id, event),
            Message::ClipboardRead(id, content) if self.terminals.contains_key(&id) => {
                self.paste_into_terminal(id, &content.unwrap_or_default());
            }
            Message::ClipboardRead(id, maybe_text) => {
                if let Some(text) = maybe_text {
                    let clean: String = text.chars().filter(|c| !c.is_control()).take(512).collect();
                    if !clean.is_empty() {
                        self.send_to_window(id, Command::Text(clean));
                    }
                }
            }
            Message::InstallApk(id) => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .add_filter("Android app", &["apk"])
                            .pick_file()
                            .await
                            .map(|h| h.path().to_path_buf())
                    },
                    move |path| Message::ApkPicked(id, path),
                );
            }
            Message::ApkPicked(id, Some(path)) => self.send_to_window(id, Command::InstallApk(path)),
            Message::ApkPicked(_, None) => {}
            Message::SaveScreenshot(id) => {
                let key = self.machine_in(id).unwrap_or_default();
                let name = ordovm_lab::linux::vm_name(key).unwrap_or(key).to_string();
                return Task::perform(
                    async move {
                        rfd::AsyncFileDialog::new()
                            .add_filter("PNG image", &["png"])
                            .set_file_name(format!("{name}-screenshot.png"))
                            .save_file()
                            .await
                            .map(|h| h.path().to_path_buf())
                    },
                    move |path| Message::ScreenshotPathPicked(id, path),
                );
            }
            Message::ScreenshotPathPicked(id, Some(path)) => {
                self.send_to_window(id, Command::SaveScreenshot(path));
            }
            Message::ScreenshotPathPicked(_, None) => {}
            Message::DeviceReset(id) => self.send_to_window(id, Command::Reset),
            Message::SwitchTab(id, tab) => {
                let Some(w) = self.windows.get_mut(&id) else { return Task::none() };
                let was_open = w.tab.is_some();
                w.tab = Some(tab).filter(|_| w.tab != Some(tab));
                let (now, size) = (w.tab, device::window_size(w.device_size, w.tab.is_some()));
                if now == Some(SideTab::Logcat) {
                    self.send_to_window(id, Command::RefreshLogcat);
                }
                if was_open != now.is_some() {
                    return window::resize(id, size);
                }
            }
            Message::RefreshLogcat(id) => self.send_to_window(id, Command::RefreshLogcat),
        }
        Task::none()
    }

    fn with_form(&mut self, f: impl FnOnce(&mut DeviceForm)) {
        if let Some(form) = self.form.as_mut() {
            f(form);
            form.error = None;
        }
    }

    fn send_to_window(&self, id: window::Id, command: Command) {
        if let Some(host) = self.machine_in(id).and_then(|m| self.hosts.get(m)) {
            host.send(command);
        }
    }

    /// The machine whose screen a window shows.
    fn machine_in(&self, id: window::Id) -> Option<&str> {
        let device = self.windows.get(&id).map(|w| &w.device);
        device.or_else(|| self.desktops.get(&id).map(|w| &w.device)).map(String::as_str)
    }

    fn tick(&mut self) -> Task<Message> {
        self.follow_changes();
        let mut tasks = vec![self.follow_points()];
        // Devices created or deleted by other tools show up within ~2 seconds.
        if self.loaded.elapsed() >= Duration::from_secs(2) {
            self.loaded = Instant::now();
            self.reload();
            let data = ordovm_vmm::paths::data_dir();
            self.disk_left = (!self.hosts.is_empty()).then(|| ordovm_vmm::disk_space::free_mib(&data)).flatten();
        }
        // Finished device threads leave the map.
        let before = self.hosts.len();
        self.hosts.retain(|_, host| !(host.is_finished() && matches!(host.status(), Status::Stopped | Status::Suspended)));
        if self.hosts.len() < before {
            self.find_suspended();
        }
        self.previews.retain(|name, _| self.hosts.contains_key(name));
        // Update stale "Starting `<name>`…" notice once the device finishes booting.
        if let Some(notice) = &self.notice {
            if let Some(rest) = notice.strip_prefix("Starting `") {
                if let Some(name) = rest.strip_suffix("`…") {
                    if let Some(host) = self.hosts.get(name) {
                        let st = host.state();
                        if st.status == Some(Status::Running) {
                            let ms = st.boot_ms.unwrap_or(0) as f64 / 1000.0;
                            let how = match (st.resumed, st.restored_from_quickboot) {
                                (true, _) => "where it was suspended",
                                (_, true) => "via Quick-Boot",
                                _ => "via cold boot",
                            };
                            self.notice = Some(format!("`{name}` is running ({ms:.1} s {how})."));
                        }
                    }
                }
            }
        }
        // Devices started by other programs, or before this one was opened.
        for (name, status) in self.lab_devices.live() {
            if self.hosts.get(&name).is_none_or(DeviceHost::is_finished) {
                let host = DeviceHost::attach(&self.lab, &name, status);
                self.follow_device(&name, host);
            }
        }
        // New frames for open device windows (O(1) zero-copy Handle clone).
        for (&id, w) in &mut self.windows {
            if let Some(host) = self.hosts.get(&w.device) {
                let state = host.state();
                if state.frame_seq != w.seen_seq {
                    let prev_size = w.device_size;
                    w.seen_seq = state.frame_seq;
                    w.image = state.frame_handle.clone();
                    let old = self.previews.get(&w.device).is_none_or(|(at, _)| at.elapsed() >= PREVIEW_AGE);
                    if let Some(picture) = w.image.clone().filter(|_| old) {
                        self.previews.insert(w.device.clone(), (Instant::now(), picture));
                    }
                    if state.frame_size.0 > 0 && state.frame_size.1 > 0 {
                        w.device_size = state.frame_size;
                    }
                    if w.device_size != prev_size {
                        tasks.push(window::resize(id, device::window_size(w.device_size, w.tab.is_some())));
                    }
                }
                if !state.status.as_ref().is_some_and(Status::is_live) {
                    w.image = None;
                }
            } else {
                w.image = None;
            }
        }
        self.update_terminals();
        tasks.push(self.update_desktops());
        // Device creation progress.
        if let Some(c) = &self.creating {
            let done = c.result.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(result) = done {
                let name = c.name.clone();
                self.creating = None;
                match result {
                    Ok(()) => {
                        self.notice = Some(format!("Created `{name}`. Press Start to boot it."));
                        (self.form, self.vm_form) = (None, None);
                        self.reload();
                        self.select(name);
                    }
                    Err(e) => {
                        self.vm_creation_failed(e.clone());
                        if let Some(form) = self.form.as_mut() {
                            form.error = Some(e);
                        }
                    }
                }
            }
        }
        Task::batch(tasks)
    }

    fn submit_form(&mut self) {
        let Some(form) = self.form.as_mut() else { return };
        if self.creating.is_some() {
            return;
        }
        let ports = (form.adb_port.trim().parse::<u16>(), form.api_port.trim().parse::<u16>());
        let (Ok(adb_port), Ok(api_port)) = ports else {
            form.error = Some("Ports must be numbers between 0 and 65535.".into());
            return;
        };
        let pc_folder = match form.folder.chosen() {
            Ok(folder) => folder.map(|(path, read_only)| PcFolder { path, read_only }),
            Err(e) => {
                form.error = Some(e);
                return;
            }
        };

        if let Some(orig_name) = form.editing.clone() {
            let saved = self.store.change(&orig_name, |spec| {
                spec.ram_mib = form.ram_mib as usize;
                spec.vcpus = form.vcpus;
                spec.width = form.screen.width;
                spec.height = form.screen.height;
                spec.dpi = form.screen.dpi;
                spec.adb_port = adb_port;
                spec.api_port = api_port;
                spec.ai_testing = form.ai_testing;
                spec.host_graphics = form.host_graphics;
                spec.pc_folder = pc_folder;
            });
            if let Err(e) = saved {
                form.error = Some(e.to_string());
                return;
            }
            self.notice = Some(format!("Saved updated settings for `{orig_name}`."));
            let larger = (form.disk_gib > form.disk_now_gib).then_some(form.disk_gib);
            self.form = None;
            self.reload();
            if let Some(gib) = larger {
                self.grow_disk(orig_name, gib);
            }
            return;
        }

        let mut spec = DeviceSpec::new(form.name.trim());
        spec.ram_mib = form.ram_mib as usize;
        spec.vcpus = form.vcpus;
        spec.width = form.screen.width;
        spec.height = form.screen.height;
        spec.dpi = form.screen.dpi;
        spec.adb_port = adb_port;
        spec.api_port = api_port;
        spec.ai_testing = form.ai_testing;
        spec.host_graphics = form.host_graphics;
        spec.pc_folder = pc_folder;
        if let Err(e) = spec.validate() {
            form.error = Some(e.to_string());
            return;
        }
        let progress = Arc::new(Mutex::new((0u64, 1u64)));
        let doing = Arc::new(Mutex::new(String::new()));
        let result = Arc::new(Mutex::new(None));
        {
            let (progress, result, doing) = (progress.clone(), result.clone(), doing.clone());
            let spec = spec.clone();
            let (store, larger) = (self.store.clone(), (form.disk_gib > form.disk_now_gib).then_some(form.disk_gib));
            std::thread::spawn(move || {
                let now = |what: &str, done, total| {
                    *progress.lock().unwrap_or_else(|e| e.into_inner()) = (done, total);
                    what.clone_into(&mut doing.lock().unwrap_or_else(|e| e.into_inner()));
                };
                let prepared = match system::is_prepared() {
                    true => Ok(()),
                    false => system::prepare(&mut |what, percent| now(what, u64::from(percent), 100)),
                };
                let outcome = prepared.map_err(|e| e.to_string()).and_then(|()| {
                    let copying = "Copying the Android system";
                    store.create(&spec, &mut |done, total| now(copying, done, total)).map_err(|e| e.to_string())?;
                    larger.map_or(Ok(()), |gib| {
                        now("Making its disk larger", 1, 1);
                        store.grow_disk(&spec.name, gib.into()).map_err(|e| {
                            let _ = store.delete(&spec.name);
                            e.to_string()
                        })
                    })
                });
                *result.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
            });
        }
        self.creating = Some(Creation { name: spec.name, doing, progress, result });
    }

    fn screen_released(&mut self, id: window::Id) {
        let Some(w) = self.windows.get_mut(&id) else { return };
        if w.live_touch_active {
            w.live_touch_active = false;
            w.press = None;
            let dev = w.device.clone();
            if let Some(touch) = self.hosts.get(&dev).and_then(|h| h.touch()) {
                touch.touch_up();
            }
            return;
        }
        let (Some(from), Some(to)) = (w.press.take(), w.cursor) else { return };
        let (dw, dh) = w.device_size;
        let (vw, vh) = util::display_size(dw, dh, SCREEN_MAX_W, SCREEN_MAX_H);
        let map = |x: f32, y: f32| util::to_device(x, y, vw, vh, dw, dh);
        let command = match util::gesture((from.x, from.y), (to.x, to.y)) {
            util::Gesture::Tap { x, y } => {
                let (x, y) = map(x, y);
                Command::Tap { x, y }
            }
            util::Gesture::Swipe { from, to } => {
                let ((x1, y1), (x2, y2)) = (map(from.0, from.1), map(to.0, to.1));
                Command::Swipe { x1, y1, x2, y2 }
            }
        };
        self.send_to_window(id, command);
    }

    fn wheel_scrolled(&mut self, id: window::Id, delta: mouse::ScrollDelta) {
        let Some(w) = self.windows.get(&id) else { return };
        if !w.hover_screen {
            return;
        }
        let y_delta = match delta {
            mouse::ScrollDelta::Lines { y, .. } => y,
            mouse::ScrollDelta::Pixels { y, .. } => y / 40.0,
        };
        if y_delta.abs() < 0.05 {
            return;
        }
        let (dw, dh) = w.device_size;
        let cx = (dw / 2) as i32;
        let cy = (dh / 2) as i32;
        let span = ((dh as f32) * 0.22) as i32;
        // Wheel down (y < 0) scrolls page down => swipe finger UP (y1 > y2).
        let (y1, y2) = if y_delta < 0.0 {
            ((cy + span).min(dh as i32 - 20), (cy - span).max(20))
        } else {
            ((cy - span).max(20), (cy + span).min(dh as i32 - 20))
        };
        if let Some(touch) = self.hosts.get(&w.device).and_then(|h| h.touch()) {
            touch.inject_swipe(cx, y1, cx, y2, 10);
        } else {
            self.send_to_window(id, Command::Swipe { x1: cx, y1, x2: cx, y2 });
        }
    }

    fn keyboard(&mut self, id: window::Id, event: keyboard::Event) -> Task<Message> {
        if !self.windows.contains_key(&id) {
            return Task::none();
        }
        let keyboard::Event::KeyPressed { key, text, modifiers, .. } = event else {
            return Task::none();
        };
        // Ctrl+V pastes host clipboard text directly into Android!
        if modifiers.control() && !modifiers.alt() {
            if let keyboard::Key::Character(ref c) = key {
                if c.eq_ignore_ascii_case("v") {
                    return iced::clipboard::read().map(move |txt| Message::ClipboardRead(id, txt));
                }
            }
            return Task::none();
        }
        if modifiers.alt() || modifiers.logo() {
            return Task::none();
        }
        use keyboard::key::Named;
        let named_key = match key {
            keyboard::Key::Named(Named::Backspace) => Some(AndroidKey::Delete),
            keyboard::Key::Named(Named::Enter) => Some(AndroidKey::Enter),
            keyboard::Key::Named(Named::Tab) => Some(AndroidKey::Tab),
            keyboard::Key::Named(Named::Escape) => Some(AndroidKey::Back),
            keyboard::Key::Named(Named::ArrowUp) => Some(AndroidKey::DpadUp),
            keyboard::Key::Named(Named::ArrowDown) => Some(AndroidKey::DpadDown),
            keyboard::Key::Named(Named::ArrowLeft) => Some(AndroidKey::DpadLeft),
            keyboard::Key::Named(Named::ArrowRight) => Some(AndroidKey::DpadRight),
            _ => None,
        };
        if let Some(k) = named_key {
            let delivered = self
                .windows
                .get(&id)
                .and_then(|w| self.hosts.get(&w.device))
                .and_then(|h| h.touch())
                .map(|t| t.inject_key(k))
                .is_some();
            if !delivered {
                self.send_to_window(id, Command::Key(k));
            }
            return Task::none();
        }
        if let Some(t) = text.filter(|t| !t.chars().any(char::is_control)) {
            self.send_to_window(id, Command::Text(t.to_string()));
        }
        Task::none()
    }

    fn view(&self, id: window::Id) -> Element<'_, Message> {
        if let Some(w) = self.terminals.get(&id) {
            return self.terminal_view(id, w);
        }
        if let Some(w) = self.desktops.get(&id) {
            return self.desktop_view(id, w);
        }
        match self.windows.get(&id) {
            Some(w) => self.device_view(id, w),
            None => self.manager_view(),
        }
    }

}

/// Bytes in whole GB, rounded up.
fn whole_gib(bytes: u64) -> u32 {
    bytes.div_ceil(1 << 30) as u32
}

fn plural(n: u32, what: &str) -> String {
    if n == 1 { format!("1 {what}") } else { format!("{n} {what}s") }
}

/// `HH:MM:SS` (UTC) of a Unix millisecond timestamp.
fn clock(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    format!("{:02}:{:02}:{:02}", secs / 3600 % 24, secs / 60 % 60, secs % 60)
}

/// Device to start right away: `--start <device>` or just its name.
fn parse_launch_args() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--start" | "-s" => return args.next(),
            other if !other.starts_with('-') => return Some(arg),
            _ => {}
        }
    }
    None
}
