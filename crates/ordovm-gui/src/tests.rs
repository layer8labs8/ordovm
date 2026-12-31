//! The windows without a display: clicks on real widgets, a real lab, devices without a VM.

use super::*;
use crate::changes::ChangeMessage;
use ordovm_ai::{AgentRuntime, AgentStats, AiError, LiveTouchHandle, RgbaFrame, ScreenshotResult, SharedRuntime};
use ordovm_dev::virtio::gpu::{DisplayHandle, ScreenshotFormat};
use ordovm_dev::virtio::input::InputInjector;
use ordovm_lab::linux::Console;
use ordovm_lab::service::{Booted, Booter, Machine, Screen as Source, ServeOptions, serve};
use ordovm_lab::watch::{Frames, Live};
use ordovm_lab::{LabClient, LabError, Machines};
use ordovm_proto::{AgentAction, SemanticUiTree};
use ordovm_snap::RestoreMetrics;
use ordovm_vmm::manager::VmManager;
use iced_test::simulator;
use std::thread::JoinHandle;

type Actions = Arc<Mutex<Vec<String>>>;

struct Fake(Actions);

impl AgentRuntime for Fake {
    fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
        Err(AiError::Guest("none".into()))
    }
    fn screenshot(&mut self, _: ScreenshotFormat, _: Option<u32>) -> Result<ScreenshotResult, AiError> {
        Err(AiError::Screenshot("none".into()))
    }
    fn act(&mut self, action: AgentAction) -> Result<String, AiError> {
        self.0.lock().unwrap().push(format!("{action:?}"));
        Ok("ok".into())
    }
    fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
        Err(AiError::NoBaseSnapshot)
    }
    fn stats(&mut self) -> Result<AgentStats, AiError> {
        Err(AiError::Guest("none".into()))
    }
    fn exec(&mut self, _: &str, args: &[String], _: u64) -> Result<(i32, String, String), AiError> {
        let command = args.join(" ");
        let output = if command.contains("UTF8_STRING") { "from inside" } else { "" };
        self.0.lock().unwrap().push(command);
        Ok((0, output.into(), String::new()))
    }
    fn frame_rgba(&mut self) -> Result<RgbaFrame, AiError> {
        Ok(RgbaFrame { width: 72, height: 128, rgba: vec![200; 72 * 128 * 4] })
    }
}

struct FakeMachine(Actions, PathBuf);

impl Machine for FakeMachine {
    fn suspend(&self) -> Result<(), String> {
        std::fs::write(&self.1, "state").map_err(|e| e.to_string())
    }

    fn add_point(&self, machines: &Machines, key: &str, called: &str) -> Result<(), String> {
        // As if it were suspended for a moment.
        std::fs::write(&self.1, "state").map_err(|e| e.to_string())?;
        let result = machines.add_point(key, called).map(drop);
        std::fs::remove_file(&self.1).map_err(|e| e.to_string())?;
        result
    }

    fn wants_restart(&self) -> bool {
        let mut actions = self.0.lock().unwrap();
        let wanted = actions.iter().any(|a| a == "restart");
        if wanted {
            actions.clear();
        }
        wanted
    }
}

/// Answers every line with itself in red.
#[derive(Default)]
struct FakeConsole(Mutex<Vec<u8>>);

impl Console for FakeConsole {
    fn read_since(&self, position: &mut u64) -> Vec<u8> {
        let output = self.0.lock().unwrap();
        let new = output[*position as usize..].to_vec();
        *position = output.len() as u64;
        new
    }

    fn send(&self, bytes: &[u8]) {
        let mut output = self.0.lock().unwrap();
        for &b in bytes {
            match b {
                b'\r' => output.extend_from_slice(b"\r\n\x1b[31mdone\x1b[0m\r\n# "),
                3 => output.extend_from_slice(b"^C"),
                b => output.push(b),
            }
        }
    }
}

struct FakeBooter(Actions);

impl Booter for FakeBooter {
    fn boot(&self, machines: &Machines, name: &str) -> Result<Booted, String> {
        if name == "broken" {
            return Err("no kernel".into());
        }
        let state = machines.dir(name).join(ordovm_vmm::SUSPENDED_FILE);
        if std::fs::read(&state).is_ok_and(|state| state == b"bad") {
            return Err("cannot go on from the saved state".into());
        }
        let _ = std::fs::remove_file(&state);
        Ok(Booted {
            runtime: SharedRuntime::new(Box::new(Fake(self.0.clone()))),
            screen: match ordovm_lab::linux::vm_name(name) {
                Some("desk") => fake_desktop(self.0.clone()),
                Some(_) => Source::Console(Arc::new(FakeConsole(Mutex::new(b"Welcome\r\n# ".to_vec())))),
                None => Source::Polled,
            },
            quickboot: true,
            snapshot_bytes: None,
            machine: Box::new(FakeMachine(self.0.clone(), state)),
        })
    }
}

/// A screen of 80 x 50, and a mouse and keyboard whose every use is an action.
fn fake_desktop(actions: Actions) -> Source {
    let screen = DisplayHandle::new(80, 50);
    screen.set_rgba_frame(80, 50, [40, 80, 120, 255].repeat(80 * 50));
    let input = InputInjector::mouse_and_keyboard(screen.clone());
    let touch = LiveTouchHandle::new(input, move || actions.lock().unwrap().push("input".into()));
    let console = FakeConsole(Mutex::new(b"login: ".to_vec()));
    Source::Desktop(Live { touch, frames: Frames::Display(screen) }, Arc::new(console))
}

struct Setup {
    dir: PathBuf,
    actions: Actions,
    server: Option<JoinHandle<()>>,
}

impl Setup {
    fn new(test: &str, devices: &[&str]) -> Self {
        let dir = std::env::temp_dir().join(format!("ordovm-gui-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("base.img"), [1; 512]).unwrap();
        let actions = Actions::default();
        let setup = Self { dir, actions, server: None };
        for name in devices {
            let mut spec = DeviceSpec::new(name);
            (spec.adb_port, spec.api_port) = setup.store().free_ports().unwrap();
            setup.store().create(&spec, &mut |_, _| {}).unwrap();
        }
        setup.with_server()
    }

    fn with_server(mut self) -> Self {
        let options = ServeOptions {
            dir: self.dir.clone(),
            machines: self.machines(),
            port: 0,
            ..ServeOptions::new(FakeBooter(self.actions.clone()))
        };
        let (ready, is_ready) = std::sync::mpsc::channel();
        self.server = Some(std::thread::spawn(move || {
            serve(options, |_| ready.send(()).unwrap()).unwrap();
        }));
        is_ready.recv_timeout(Duration::from_secs(10)).unwrap();
        self
    }

    fn store(&self) -> DeviceStore {
        DeviceStore::new(self.dir.join("devices"), self.dir.join("base.img"))
    }

    fn machines(&self) -> Machines {
        Machines { devices: self.store(), vms: Some(VmManager::new(self.dir.join("vms")).unwrap()) }
    }

    /// A Linux VM with a disk of one MiB.
    fn make_vm(&self, name: &str) {
        let (vms, mode) = (self.machines().vms.unwrap(), ordovm_dev::virtio::blk::DiskMode::Persistent);
        vms.create(name, 2, 256, "k".into(), None, String::new(), 1, mode, Vec::new(), Default::default()).unwrap();
    }

    fn client(&self) -> LabClient {
        LabClient::connect(&self.dir).unwrap()
    }

    fn app(&self) -> App {
        let dir = self.dir.clone();
        App::new(window::Id::unique(), self.machines(), Lab::new(move |_| LabClient::connect(&dir)))
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        if let Ok(client) = LabClient::connect(&self.dir) {
            let _ = client.shut_down();
        }
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Click the widget with this text in a window and handle what comes of it.
fn click(app: &mut App, window: window::Id, label: &str) {
    let mut ui = simulator(app.view(window));
    ui.click(label).unwrap_or_else(|e| panic!("`{label}`: {e}"));
    let messages: Vec<Message> = ui.into_messages().collect();
    assert!(!messages.is_empty(), "`{label}` does nothing");
    for message in messages {
        let _ = app.update(message);
    }
}

fn shows(app: &App, window: window::Id, text: &str) -> bool {
    simulator(app.view(window)).find(text).is_ok()
}

/// Let time pass until `done`.
fn wait(app: &mut App, what: &str, mut done: impl FnMut(&App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done(app) {
        if Instant::now() >= deadline {
            let seen: Vec<_> = app.terminals.keys().map(|&id| terminal_text(app, id).join("\n")).collect();
            panic!("no `{what}`\n{}", seen.join("\n---\n"));
        }
        let _ = app.update(Message::Tick);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_device_is_used_and_outlives_the_program() {
    let lab = Setup::new("use", &["phone"]);
    let mut app = lab.app();
    let manager = app.manager;
    assert!(shows(&app, manager, "Stopped"));
    click(&mut app, manager, "Start");
    wait(&mut app, "Running", |a| shows(a, manager, "Running"));

    let device = *app.windows.keys().next().expect("a device window opens");
    wait(&mut app, "the screen", |a| a.windows[&device].image.is_some());
    assert_eq!(app.windows[&device].device_size, (72, 128));
    click(&mut app, device, "Recents");
    let actions = lab.actions.clone();
    wait(&mut app, "the key press", |_| actions.lock().unwrap().iter().any(|a| a.contains("AppSwitch")));

    // What a person does is not agent activity; what an agent does is shown.
    let mut agent = lab.client().runtime("phone").unwrap();
    agent.act(AgentAction::TapXy { x: 3, y: 4 }).unwrap();
    wait(&mut app, "agent activity", |a| !a.hosts["phone"].state().activity.is_empty());
    let activity = app.hosts["phone"].state().activity.clone();
    assert_eq!(activity.iter().map(|e| e.summary.as_str()).collect::<Vec<_>>(), ["tap (3, 4)"]);

    // Closing the program leaves the device running; the next one finds it.
    let _ = app.update(Message::WindowClosed(manager));
    drop(app);
    assert_eq!(lab.client().device("phone").unwrap().status, ordovm_lab::DeviceStatus::Running);
    let mut app = lab.app();
    let manager = app.manager;
    wait(&mut app, "Running", |a| shows(a, manager, "Running"));
    click(&mut app, manager, "Open");
    let device = *app.windows.keys().next().unwrap();
    wait(&mut app, "the screen", |a| a.windows[&device].image.is_some());

    // Stop, and start again into the window that is still open.
    click(&mut app, manager, "Stop");
    wait(&mut app, "Stopped", |a| shows(a, manager, "Stopped"));
    wait(&mut app, "an empty screen", |a| a.windows[&device].image.is_none());
    click(&mut app, manager, "Start");
    wait(&mut app, "the screen", |a| a.windows[&device].image.is_some());
}

#[test]
fn a_suspended_device_is_resumed_or_starts_anew() {
    let lab = Setup::new("suspend", &["phone"]);
    let mut app = lab.app();
    let manager = app.manager;
    click(&mut app, manager, "Start");
    wait(&mut app, "Running", |a| shows(a, manager, "Running"));
    click(&mut app, manager, "Suspend");
    wait(&mut app, "Suspended", |a| shows(a, manager, "Suspended"));
    assert!(!shows(&app, manager, "Settings"));

    // Another program knows as well, and its window opens again.
    let mut app = lab.app();
    let manager = app.manager;
    assert!(shows(&app, manager, "Suspended") && shows(&app, manager, "Click to resume"));
    click(&mut app, manager, "Resume");
    wait(&mut app, "Running", |a| shows(a, manager, "Running"));
    wait(&mut app, "how it started", |a| a.notice.as_ref().is_some_and(|n| n.contains("where it was suspended")));

    // A state that is of no use can be thrown away.
    click(&mut app, manager, "Suspend");
    wait(&mut app, "Suspended", |a| shows(a, manager, "Suspended"));
    std::fs::write(lab.store().suspend_path("phone"), "bad").unwrap();
    click(&mut app, manager, "Resume");
    wait(&mut app, "the failure", |a| shows(a, manager, "Start failed: cannot go on from the saved state"));
    click(&mut app, manager, "Discard state");
    click(&mut app, manager, "Keep it");
    assert!(lab.store().is_suspended("phone"));
    click(&mut app, manager, "Discard state");
    click(&mut app, manager, "Discard it");
    assert!(shows(&app, manager, "Stopped") && shows(&app, manager, "Settings"));
    click(&mut app, manager, "Start");
    wait(&mut app, "Running", |a| shows(a, manager, "Running"));
}

#[test]
fn a_device_goes_back_to_a_restore_point() {
    let lab = Setup::new("points", &["phone"]);
    let mut app = lab.app();
    let manager = app.manager;
    let idle = |a: &App| !shows(a, manager, "Making the restore point…") && !shows(a, manager, "Going back…");
    click(&mut app, manager, "New restore point");
    click(&mut app, manager, "Make it");
    wait(&mut app, "a point while it is off", |a| shows(a, manager, "Restore point 1"));
    click(&mut app, manager, "Start");
    wait(&mut app, "Running", |a| shows(a, manager, "Running"));
    click(&mut app, manager, "New restore point");
    let _ = app.update(Message::Points(points::PointMessage::Name("At work".into())));
    click(&mut app, manager, "Make it");
    wait(&mut app, "a point while it runs", |a| shows(a, manager, "At work"));
    wait(&mut app, "the end of it", idle);
    assert!(shows(&app, manager, "Running"));

    let list = lab.store().list_points("phone").unwrap();
    let (off, running) = (list.points[0].id, list.points[1].id);
    let _ = app.update(Message::Points(points::PointMessage::GoBack(off)));
    click(&mut app, manager, "Cancel");
    let _ = app.update(Message::Points(points::PointMessage::GoBack(off)));
    click(&mut app, manager, "Go back");
    wait(&mut app, "Stopped", |a| shows(a, manager, "Stopped") && idle(a));
    let window = *app.windows.keys().next().unwrap();
    let _ = app.update(Message::WindowClosed(window));
    // It runs again, and its window opens.
    let _ = app.update(Message::Points(points::PointMessage::GoBack(running)));
    click(&mut app, manager, "Go back");
    wait(&mut app, "Running", |a| shows(a, manager, "Running") && idle(a));
    let window = *app.windows.keys().next().expect("a device window opens");
    wait(&mut app, "the screen", |a| a.windows[&window].image.is_some());

    let _ = app.update(Message::Points(points::PointMessage::Remove(off)));
    click(&mut app, manager, "Remove it");
    wait(&mut app, "one point less", |a| !shows(a, manager, "Restore point 1"));
    assert!(shows(&app, manager, "At work"));
}

#[test]
fn a_machine_is_copied_and_the_copy_is_shown() {
    let lab = Setup::new("copy", &["phone"]);
    lab.make_vm("box");
    let mut app = lab.app();
    let manager = app.manager;
    click(&mut app, manager, "Clone");
    click(&mut app, manager, "Cancel");
    click(&mut app, manager, "Clone");
    let _ = app.update(Message::Changes(ChangeMessage::Name("phone".into())));
    click(&mut app, manager, "Copy it");
    wait(&mut app, "the mistake", |a| shows(a, manager, "device `phone` already exists"));
    click(&mut app, manager, "Clone");
    click(&mut app, manager, "Copy it");
    wait(&mut app, "the copy", |a| a.selected.as_deref() == Some("phone-copy"));
    assert!(shows(&app, manager, "`phone-copy` is a copy of `phone`."));
    click(&mut app, manager, "Start");
    wait(&mut app, "Running", |a| shows(a, manager, "Running"));
    assert!(!shows(&app, manager, "Clone"));

    // A Linux VM the same way. Nothing starts a machine while it is copied.
    let _ = app.update(Message::Select("vm:box".into()));
    click(&mut app, manager, "Clone");
    click(&mut app, manager, "Copy it");
    let _ = app.update(Message::Start("vm:box".into()));
    assert_eq!(app.status_of("vm:box"), Status::Stopped);
    wait(&mut app, "the copy", |a| a.selected.as_deref() == Some("vm:box-copy"));
    assert!(app.vm("vm:box-copy").is_some());
}

#[test]
fn folders_and_ports_are_chosen_in_the_forms() {
    let lab = Setup::new("folder", &["phone"]);
    lab.make_vm("box");
    let vms = lab.machines().vms.unwrap();
    let folder = lab.dir.join("for the machines");
    std::fs::create_dir_all(&folder).unwrap();
    let mut app = lab.app();
    let manager = app.manager;

    let _ = app.update(Message::Select("vm:box".into()));
    click(&mut app, manager, "Settings");
    let send = |app: &mut App, input| drop(app.update(Message::VmForm(input)));
    send(&mut app, FormInput::Folder(FolderInput::Chosen(Some(lab.dir.join("gone")))));
    click(&mut app, manager, "Save");
    assert!(app.vm_form.as_ref().unwrap().error.as_ref().unwrap().contains("is not there"));
    send(&mut app, FormInput::Folder(FolderInput::Chosen(Some(folder.clone()))));
    send(&mut app, FormInput::Folder(FolderInput::ReadOnly(true)));
    // Closing the question for a folder changes nothing.
    send(&mut app, FormInput::Folder(FolderInput::Chosen(None)));

    // The port has to be a number that nobody has.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let phone = lab.store().get("phone").unwrap().adb_port;
    click(&mut app, manager, "Add a port");
    click(&mut app, manager, "Add a port");
    for (text, answer) in [("many".to_string(), "between 1 and 65535"), (port.to_string(), "another program"), (phone.to_string(), "belongs to `phone`")] {
        send(&mut app, FormInput::PortOutside(0, text));
        click(&mut app, manager, "Save");
        let error = app.vm_form.as_ref().unwrap().error.clone().unwrap();
        assert!(error.contains(answer), "{error}");
    }
    drop(taken);
    send(&mut app, FormInput::PortOutside(0, port.to_string()));
    click(&mut app, manager, "Save");
    assert!(app.vm_form.is_none());
    let vm = vms.get("box").unwrap();
    assert_eq!(vm.shared_folder(), Some((folder.as_path(), true)));
    let ports: Vec<_> = vm.net_sim.port_forwards.iter().map(|p| (p.host_port, p.guest_port)).collect();
    assert_eq!(ports, [(port, 22)]);

    // Both can go again.
    click(&mut app, manager, "Settings");
    send(&mut app, FormInput::Folder(FolderInput::On(false)));
    send(&mut app, FormInput::RemovePort(0));
    click(&mut app, manager, "Save");
    let vm = vms.get("box").unwrap();
    assert!(vm.shared_folder().is_none() && vm.net_sim.port_forwards.is_empty());

    let _ = app.update(Message::Select("phone".into()));
    click(&mut app, manager, "Settings");
    let _ = app.update(Message::FormFolder(FolderInput::Chosen(Some(folder.clone()))));
    click(&mut app, manager, "Save");
    assert_eq!(lab.store().get("phone").unwrap().pc_folder, Some(PcFolder { path: folder, read_only: false }));
    assert!(shows(&app, manager, "Folder"));
}

/// The smallest ISO file with a Linux on it: a kernel, its first files, and what starts them.
fn installer_file(path: &std::path::Path) {
    const SECTOR: usize = 2048;
    let mut disc = vec![0u8; 24 * SECTOR];
    let record = |name: &[u8], sector: u32, length: u32, directory: bool| {
        let mut r = vec![0u8; 33 + name.len() + (name.len() + 1) % 2];
        r[0] = r.len() as u8;
        r[2..6].copy_from_slice(&sector.to_le_bytes());
        r[10..14].copy_from_slice(&length.to_le_bytes());
        r[25] = if directory { 2 } else { 0 };
        r[32] = name.len() as u8;
        r[33..33 + name.len()].copy_from_slice(name);
        r
    };
    let mut put = |sector: usize, bytes: &[u8]| disc[sector * SECTOR..][..bytes.len()].copy_from_slice(bytes);
    let volume = [&b"\x01CD001\x01"[..], &[0; 149], &record(&[0], 18, 2048, true)].concat();
    put(16, &volume);
    put(17, b"\xFFCD001\x01");
    put(18, &[record(&[0], 18, 2048, true), record(&[1], 18, 2048, true), record(b"BOOT", 19, 2048, true)].concat());
    let files = [record(b"LINUX.;1", 20, 8, false), record(b"FIRST.;1", 21, 9, false), record(b"SYSLINUX.CFG;1", 22, 58, false)];
    put(19, &[record(&[0], 19, 2048, true), record(&[1], 18, 2048, true), files.concat()].concat());
    put(20, b"a kernel");
    put(21, b"an initrd");
    put(22, b"LABEL a\nLINUX /boot/linux\nINITRD /boot/first\nAPPEND quiet\n");
    std::fs::write(path, disc).unwrap();
}

#[test]
fn a_machine_is_made_from_an_iso_file() {
    let lab = Setup::new("iso", &[]);
    let vms = lab.machines().vms.unwrap();
    let mut app = lab.app();
    let manager = app.manager;
    let send = |app: &mut App, input| drop(app.update(Message::VmForm(input)));
    app.new_vm_form();

    // Not every file is an installer, and nothing is made of those.
    let file = lab.dir.join("a system.iso");
    std::fs::write(&file, vec![0; 64 << 10]).unwrap();
    send(&mut app, FormInput::Iso(Some(file.clone())));
    send(&mut app, FormInput::Name("mine".into()));
    click(&mut app, manager, "Create");
    let error = app.vm_form.as_ref().unwrap().error.clone().unwrap();
    assert!(error.contains("a system.iso") && vms.get("mine").is_err(), "{error}");

    installer_file(&file);
    let form = app.vm_form.as_ref().unwrap();
    assert!(form.ram_mib == 1024 && !form.complete && !form.desktop);
    assert_eq!(form.image.as_ref().unwrap().to_string(), "a system.iso");
    assert!(shows(&app, manager, "The installer on this file begins in the terminal. Let it use the whole disk, /dev/vda."));
    // One with a graphical installer needs more, and all of that is taken back.
    let needs = |app: &App| app.vm_form.as_ref().map(|form| (form.ram_mib, form.disk_gib, form.desktop)).unwrap();
    send(&mut app, FormInput::Desktop(true));
    assert_eq!(needs(&app), (3072, 25, true));
    assert!(shows(&app, manager, "The installer on this file begins on its screen. Let it use the whole disk, /dev/vda."));
    assert!(shows(&app, manager, "Graphics") && !shows(&app, manager, "Copied text is shared with this PC"));
    send(&mut app, FormInput::Desktop(false));
    assert_eq!(needs(&app), (1024, 8, false));
    // Closing the question for a file changes nothing.
    send(&mut app, FormInput::Iso(None));
    click(&mut app, manager, "Create");
    let error = app.vm_form.as_ref().and_then(|form| form.error.clone());
    assert!(error.is_none(), "{error:?}");
    wait(&mut app, "the machine", |app| app.vm("vm:mine").is_some());
    let vm = vms.get("mine").unwrap();
    assert!(vm.installed && vm.iso.as_deref() == Some(file.as_path()) && vm.disk_mode == ordovm_dev::virtio::blk::DiskMode::Persistent);
    assert_eq!((vm.ram_mib, vm.vm_config(vm.disk_mode).cdrom), (1024, Some(file)));

    let _ = app.update(Message::Select("vm:mine".into()));
    assert!(shows(&app, manager, "a system.iso"));
    click(&mut app, manager, "Settings");
    send(&mut app, FormInput::KeepIso(false));
    click(&mut app, manager, "Save");
    assert!(vms.get("mine").unwrap().iso.is_none() && !shows(&app, manager, "a system.iso"));
}

#[test]
fn the_buttons_of_a_form_are_in_sight_in_the_smallest_window() {
    let lab = Setup::new("small", &["phone"]);
    lab.make_vm("box");
    let mut app = lab.app();
    let manager = app.manager;
    let edit = |key: &str| Message::EditDevice(key.into());
    for (open, button) in [(Message::NewDevice, "Create"), (Message::NewVm, "Create"), (edit("phone"), "Save"), (edit("vm:box"), "Save")] {
        let _ = app.update(open);
        let mut ui = iced_test::Simulator::with_size(look::settings(), (820.0, 520.0), app.view(manager));
        ui.click(button).unwrap_or_else(|e| panic!("`{button}`: {e}"));
        drop(ui);
        let _ = app.update(Message::CancelForm);
    }
}

/// For looking at them: `ORDOVM_GUI_SHOTS=<dir> cargo test -p ordovm-gui -- --ignored pictures_of_the_forms`
#[test]
#[ignore = "makes pictures"]
fn pictures_of_the_forms() {
    let dir = PathBuf::from(std::env::var("ORDOVM_GUI_SHOTS").expect("ORDOVM_GUI_SHOTS"));
    let lab = Setup::new("forms", &["phone"]);
    lab.make_vm("box");
    let mut app = lab.app();
    let manager = app.manager;
    let picture = |app: &App, file: &str| {
        let mut ui = iced_test::Simulator::with_size(look::settings(), (1060.0, 680.0), app.view(manager));
        let picture = ui.snapshot(&look::theme()).unwrap();
        let _ = std::fs::remove_file(dir.join(format!("{file}-tiny-skia.png")));
        assert!(picture.matches_image(dir.join(format!("{file}.png"))).unwrap());
    };
    click(&mut app, manager, "Clone");
    picture(&app, "clone");
    click(&mut app, manager, "Cancel");
    click(&mut app, manager, "Settings");
    let _ = app.update(Message::FormFolder(FolderInput::Chosen(Some(lab.dir.clone()))));
    picture(&app, "android-settings");
    click(&mut app, manager, "Cancel");
    let _ = app.update(Message::Select("vm:box".into()));
    click(&mut app, manager, "Settings");
    for input in [FormInput::Folder(FolderInput::Chosen(Some(lab.dir.clone()))), FormInput::AddPort, FormInput::AddPort] {
        let _ = app.update(Message::VmForm(input));
    }
    picture(&app, "linux-settings");
}

#[test]
fn a_disk_with_restore_points_keeps_its_size() {
    let lab = Setup::new("size", &["phone"]);
    let mut app = lab.app();
    let manager = app.manager;
    let about = "It can only become larger. It takes space on this PC as it fills up.";
    click(&mut app, manager, "Settings");
    assert!(shows(&app, manager, about));
    click(&mut app, manager, "Cancel");
    lab.store().add_point("phone", "before").unwrap();
    let _ = app.update(Message::Select("phone".into()));
    click(&mut app, manager, "Settings");
    assert!(!shows(&app, manager, about));
    // It can still be asked for, and says what is wrong.
    app.grow_disk("phone".into(), 9);
    click(&mut app, manager, "Cancel");
    wait(&mut app, "the reason", |a| a.notice.as_ref().is_some_and(|n| n.contains("remove its restore points first")));
}

#[test]
fn failures_are_shown() {
    let lab = Setup::new("fail", &["broken"]);
    let mut app = lab.app();
    let manager = app.manager;
    click(&mut app, manager, "Start");
    wait(&mut app, "failure", |a| shows(a, manager, "Failed"));
    assert!(shows(&app, manager, "Start failed: boot failed: no kernel") || shows(&app, manager, "Start failed: no kernel"));

    // Without a service nothing can start, and the reason is on screen.
    let mut app = App::new(window::Id::unique(), lab.machines(), Lab::new(|_| Err(LabError::NotRunning)));
    let manager = app.manager;
    click(&mut app, manager, "Start");
    wait(&mut app, "failure", |a| shows(a, manager, "Start failed: the OrdoVM lab is not running"));
}

#[test]
fn the_new_device_form_checks_its_input() {
    let lab = Setup::new("form", &["phone"]);
    let mut app = lab.app();
    let manager = app.manager;
    let _ = app.update(Message::Home);
    click(&mut app, manager, "New Android");
    assert!(shows(&app, manager, "New Android device"));
    let _ = app.update(Message::FormAdb("abc".into()));
    click(&mut app, manager, "Create");
    assert!(shows(&app, manager, "Ports must be numbers between 0 and 65535."));
    click(&mut app, manager, "Cancel");
    assert!(shows(&app, manager, "phone"));
}

#[test]
fn machines_have_tabs_and_the_library_can_be_searched() {
    let lab = Setup::new("tabs", &["phone", "tablet"]);
    let mut app = lab.app();
    let manager = app.manager;
    assert_eq!((app.selected.as_deref(), app.tabs.len()), (Some("phone"), 1));
    click(&mut app, manager, "tablet");
    click(&mut app, manager, "tablet");
    assert_eq!(app.tabs, ["phone", "tablet"]);
    assert!(shows(&app, manager, "Hardware"));

    let _ = app.update(Message::CloseTab("tablet".into()));
    assert_eq!((app.selected.as_deref(), app.tabs.len()), (Some("phone"), 1));
    let _ = app.update(Message::Search("TAB".into()));
    click(&mut app, manager, "Home");
    let _ = app.update(Message::CloseTab("phone".into()));
    assert!(shows(&app, manager, "tablet") && !shows(&app, manager, "phone"));
    click(&mut app, manager, "+ New");
    assert!(shows(&app, manager, "2 machines, 0 running"));

    // A deleted machine loses its tab.
    click(&mut app, manager, "tablet");
    click(&mut app, manager, "Delete");
    click(&mut app, manager, "Delete it");
    assert!(app.tabs.is_empty() && app.selected.is_none());
}

fn press(window: window::Id, key: keyboard::Key, code: keyboard::key::Code, modifiers: keyboard::Modifiers, text: Option<&str>) -> Message {
    let e = keyboard::Event::KeyPressed {
        modified_key: key.clone(),
        key,
        physical_key: keyboard::key::Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers,
        text: text.map(Into::into),
        repeat: false,
    };
    Message::KeyboardInput(window, e)
}

/// Text of a terminal window, line by line.
fn terminal_text(app: &App, window: window::Id) -> Vec<String> {
    let lines = &app.terminals[&window].picture.lines;
    lines.iter().map(|l| l.iter().map(|c| c.ch).collect::<String>().trim_end().to_string()).collect()
}

#[test]
fn a_linux_vm_is_used_through_its_terminal() {
    use iced::keyboard::key::{Code, Named};
    use iced::keyboard::{Key, Modifiers};

    let lab = Setup::new("linux", &["phone"]);
    let vms = VmManager::new(lab.dir.join("vms")).unwrap();
    let (cmdline, mode) = (String::new(), ordovm_dev::virtio::blk::DiskMode::Persistent);
    vms.create("box", 2, 256, "k".into(), None, cmdline, 0, mode, Vec::new(), Default::default()).unwrap();
    let mut app = lab.app();
    let manager = app.manager;
    click(&mut app, manager, "box");
    click(&mut app, manager, "Settings");
    let _ = app.update(Message::VmForm(FormInput::Ram(384)));
    click(&mut app, manager, "Save");
    assert_eq!(vms.get("box").unwrap().ram_mib, 384);

    click(&mut app, manager, "Start");
    let window = *app.terminals.keys().next().expect("a terminal window opens");
    assert!(app.windows.is_empty());
    wait(&mut app, "output", |a| terminal_text(a, window).starts_with(&["Welcome".into(), "#".into()]));
    let press = |key, code, modifiers, text| press(window, key, code, modifiers, text);
    let _ = app.update(press(Key::Character("l".into()), Code::KeyL, Modifiers::empty(), Some("l")));
    let _ = app.update(press(Key::Character("s".into()), Code::KeyS, Modifiers::empty(), Some("s")));
    let _ = app.update(press(Key::Named(Named::Enter), Code::Enter, Modifiers::empty(), None));
    wait(&mut app, "an answer", |a| terminal_text(a, window)[1..3] == ["# ls", "done"]);
    let _ = app.update(Message::ClipboardRead(window, Some("pasted\n".into())));
    wait(&mut app, "the paste", |a| terminal_text(a, window)[3] == "# pasted");
    let _ = app.update(press(Key::Character("c".into()), Code::KeyC, Modifiers::CTRL, None));
    wait(&mut app, "the interrupt", |a| terminal_text(a, window)[5] == "# ^C");

    // The system learns the size of the window.
    let _ = app.update(Message::Resized(window, Size::new(1000.0, 700.0)));
    let (cols, rows) = terminal_view::grid(Size::new(1000.0, 672.0));
    let actions = lab.actions.clone();
    let command = format!("cols {cols} rows {rows}");
    wait(&mut app, "the size", |_| actions.lock().unwrap().iter().any(|a| a.ends_with(&command)));
    assert_eq!(app.terminals[&window].picture.lines.len(), rows);

    click(&mut app, manager, "Stop");
    wait(&mut app, "Stopped", |a| a.status_of("vm:box") == Status::Stopped);
    assert_eq!(terminal_text(&app, window)[0], "Welcome"); // the last output stays
    click(&mut app, manager, "Delete");
    let _ = app.update(Message::ConfirmDelete("vm:box".into()));
    assert!(vms.get("box").is_err() && shows(&app, manager, "No VMs yet."));
}

/// Moves the mouse to a point of the screen in a desktop window, and does something there.
fn on_desktop(app: &App, window: window::Id, at: (f32, f32), events: Vec<iced::Event>) {
    let size = app.desktops[&window].size;
    let mut ui = iced_test::Simulator::with_size(look::settings(), Size::new(size.0 as f32, size.1 as f32 + 30.0), app.view(window));
    let position = Point::new(at.0, at.1);
    ui.point_at(position);
    let _ = ui.simulate([iced::Event::Mouse(mouse::Event::CursorMoved { position })]);
    let _ = ui.simulate(events);
}

fn left_click() -> Vec<iced::Event> {
    let button = mouse::Button::Left;
    [mouse::Event::ButtonPressed(button), mouse::Event::ButtonReleased(button)].map(iced::Event::Mouse).into()
}

#[test]
fn a_linux_desktop_has_a_window_of_its_own() {
    let lab = Setup::new("desktop", &[]);
    let vms = VmManager::new(lab.dir.join("vms")).unwrap();
    let (cmdline, mode) = (String::new(), ordovm_dev::virtio::blk::DiskMode::Persistent);
    vms.create("desk", 2, 1024, "k".into(), None, cmdline, 0, mode, Vec::new(), Default::default()).unwrap();
    let mut spec = vms.get("desk").unwrap();
    spec.desktop = Some(Default::default());
    vms.save_spec(&spec).unwrap();
    let mut app = lab.app();
    let manager = app.manager;
    click(&mut app, manager, "desk");
    assert!(shows(&app, manager, "1280 x 800"));
    click(&mut app, manager, "Settings");
    let _ = app.update(Message::VmForm(FormInput::Screen(linux::DesktopScreen(1024, 768))));
    let _ = app.update(Message::VmForm(FormInput::HostGraphics(true)));
    click(&mut app, manager, "Save");
    let screen = |vms: &VmManager| vms.get("desk").unwrap().desktop.map(|d| (d.width, d.height, d.host_graphics));
    assert_eq!(screen(&vms), Some((1024, 768, true)));
    assert!(shows(&app, manager, "This PC's graphics card"));
    // It stays when something else is changed.
    click(&mut app, manager, "Settings");
    click(&mut app, manager, "Save");
    assert_eq!(screen(&vms), Some((1024, 768, true)));

    click(&mut app, manager, "Start");
    let window = *app.desktops.keys().next().expect("a desktop window opens");
    assert!(app.windows.is_empty() && app.terminals.is_empty());
    wait(&mut app, "the screen", |a| a.desktops[&window].picture.is_some());
    assert_eq!(app.desktops[&window].size, (80, 50));
    let actions = lab.actions.clone();
    let inputs = |n| actions.lock().unwrap().iter().filter(|a| *a == "input").count() >= n;
    on_desktop(&app, window, (40.0, 25.0), left_click());
    wait(&mut app, "a click", |_| inputs(4));
    let done = |what: &str| actions.lock().unwrap().iter().any(|a| a.contains(what));
    let _ = app.update(Message::ClipboardRead(window, Some("salam".into())));
    wait(&mut app, "the text", |_| done("salam"));

    // The desktop takes the size of its window, on a screen with 1.5 pixels per unit as well.
    let _ = app.update(Message::DesktopScale(window, 1.5));
    let _ = app.update(Message::Resized(window, Size::new(1000.0, 730.0)));
    wait(&mut app, "the size", |_| done("xrandr") && done("1500 1050"));
    // What is copied outside goes in once, and what is copied inside comes out.
    let copies = || actions.lock().unwrap().iter().filter(|a| a.contains("line 1\nline 2")).count();
    for _ in 0..2 {
        let _ = app.update(Message::DesktopCopied(window, Some("line 1\r\nline 2".into())));
    }
    wait(&mut app, "the copied text", |_| done("xclip -selection clipboard -i"));
    assert_eq!(copies(), 1);
    let _ = app.update(Message::Focus(window, false));
    wait(&mut app, "what was copied inside", |a| a.desktops[&window].shared() == Some("from inside"));

    // Linux restarts: its window stays, and gives it its size again.
    actions.lock().unwrap().push("restart".into());
    wait(&mut app, "the restart", |_| !done("restart"));
    wait(&mut app, "the size after a restart", |_| done("1500 1050"));
    wait(&mut app, "the screen after a restart", |a| a.status_of("vm:desk") == Status::Running && a.desktops[&window].picture.is_some());
    assert_eq!(copies(), 0);

    // The text console is a second window of the same machine.
    let _ = app.update(Message::OpenConsole("vm:desk".into()));
    let console = *app.terminals.keys().next().expect("a terminal window opens");
    wait(&mut app, "the console", |a| terminal_text(a, console).first().is_some_and(|l| l == "login:"));
    let _ = app.update(Message::WindowClosed(window));
    let _ = app.update(Message::ClipboardRead(console, Some("me".into())));
    wait(&mut app, "the name", |a| terminal_text(a, console)[0] == "login: me");
    click(&mut app, manager, "Stop");
    wait(&mut app, "Stopped", |a| a.status_of("vm:desk") == Status::Stopped);
}

/// The desktop of the VM named by `ORDOVM_GUI_VM`, which the test starts and stops. Prints how
/// long it takes from a key to its letter on the screen.
#[test]
#[ignore = "needs a running lab and a Linux VM with a desktop"]
fn pictures_with_a_real_desktop() {
    let dir = PathBuf::from(std::env::var("ORDOVM_GUI_SHOTS").expect("ORDOVM_GUI_SHOTS"));
    let key = ordovm_lab::linux::key(&std::env::var("ORDOVM_GUI_VM").expect("ORDOVM_GUI_VM"));
    let mut app = App::new(window::Id::unique(), Machines::default_location(), Lab::of_installation());
    let manager = app.manager;
    let _ = app.update(Message::Select(key.clone()));
    let _ = app.update(Message::Start(key.clone()));
    let window = *app.desktops.keys().next().expect("a desktop window opens");
    wait(&mut app, "a start", |a| a.status_of(&key) == Status::Running);
    let settle = |app: &mut App| {
        let mut last = (0, Instant::now());
        wait(app, "a still picture", |a| {
            let now = a.hosts[&key].state().frame_seq;
            if now != last.0 {
                last = (now, Instant::now());
            }
            now > 0 && last.1.elapsed() > Duration::from_millis(2500)
        });
    };
    // The panel at the top comes with the desktop; before that, the screen is black.
    let desktop = |a: &App| match &a.desktops[&window].picture {
        Some(image::Handle::Rgba { pixels, .. }) => pixels.chunks(4).skip(200_000).step_by(97).any(|p| p[..3] != [0, 0, 0]),
        _ => false,
    };
    wait(&mut app, "the desktop", desktop);
    settle(&mut app);
    let picture = |app: &App, id, size: (f32, f32), file: &str| {
        let mut ui = iced_test::Simulator::with_size(look::settings(), size, app.view(id));
        ui.point_at(Point::new(300.0, 300.0));
        let picture = ui.snapshot(&look::theme()).unwrap();
        let _ = std::fs::remove_file(dir.join(format!("{file}-tiny-skia.png")));
        assert!(picture.matches_image(dir.join(format!("{file}.png"))).unwrap());
    };
    let (width, height) = app.desktops[&window].size;
    picture(&app, window, (width as f32, height as f32 + 30.0), "desktop");
    // The terminal in the middle of the lower panel.
    on_desktop(&app, window, (width as f32 / 2.0 - 73.0, height as f32 - 24.0), left_click());
    settle(&mut app);
    let _ = app.update(Message::ClipboardRead(window, Some("uname -r; echo Azərbaycan ".into())));
    settle(&mut app);
    let mut waits = Vec::new();
    for code in [keyboard::key::Code::KeyA, keyboard::key::Code::KeyB, keyboard::key::Code::KeyC, keyboard::key::Code::Enter] {
        let Message::KeyboardInput(_, down) = press(window, keyboard::Key::Unidentified, code, Default::default(), None) else { panic!() };
        let up = keyboard::Event::KeyReleased {
            key: keyboard::Key::Unidentified,
            modified_key: keyboard::Key::Unidentified,
            physical_key: keyboard::key::Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers: Default::default(),
        };
        std::thread::sleep(Duration::from_millis(300));
        let before = app.hosts[&key].state().frame_seq;
        let begin = Instant::now();
        on_desktop(&app, window, (300.0, 300.0), vec![iced::Event::Keyboard(down), iced::Event::Keyboard(up)]);
        while app.hosts[&key].state().frame_seq == before && begin.elapsed().as_secs() < 5 {
            std::thread::sleep(Duration::from_millis(1));
        }
        waits.push(begin.elapsed());
    }
    println!("from a key to the picture: {waits:?}");
    settle(&mut app);
    picture(&app, window, (width as f32 * 0.8, height as f32 * 0.8 + 30.0), "desktop-terminal");
    picture(&app, manager, (1060.0, 680.0), "desktop-manager");
    // Another size of the window, and copied text both ways.
    let _ = app.update(Message::Resized(window, Size::new(1101.0, 667.0)));
    wait(&mut app, "the new size", |a| a.desktops[&window].size == (1101, 637));
    settle(&mut app);
    picture(&app, window, (1101.0, 667.0), "desktop-resized");
    let mut runtime = LabClient::connect(&ordovm_lab::default_dir()).unwrap().runtime(&key).unwrap();
    let mut inside = |command: &str| {
        let args = ["sh", "-c", command].map(String::from);
        let (_, output, error) = runtime.exec("ordovm-desktop", &args, 5_000).unwrap();
        output + &error
    };
    let long = "it's \"quoted\" \\ $HOME `x`, ə\n".repeat(5_000);
    let _ = app.update(Message::DesktopCopied(window, Some(long.replace('\n', "\r\n"))));
    std::thread::sleep(Duration::from_secs(2));
    assert!(inside("xclip -selection clipboard -o") == long, "copied text is damaged");
    inside("printf 'from inside ə' | xclip -selection clipboard -i >/dev/null 2>&1");
    let begin = Instant::now();
    let _ = app.update(Message::Focus(window, false));
    wait(&mut app, "what was copied inside", |a| a.desktops[&window].shared() == Some("from inside ə"));
    println!("copied outside after {:?}", begin.elapsed());
    // A restore point of the running desktop, and back to it after a disaster.
    let _ = app.update(Message::Points(points::PointMessage::Name("Before the disaster".into())));
    let begin = Instant::now();
    let _ = app.update(Message::Points(points::PointMessage::Add));
    wait(&mut app, "a restore point", |a| shows(a, manager, "Before the disaster"));
    wait(&mut app, "the end of it", |a| !shows(a, manager, "Making the restore point…"));
    println!("restore point after {:?}", begin.elapsed());
    inside("rm -rf /home/user/* /usr/share/applications; sync; pkill xfce4-terminal");
    settle(&mut app);
    picture(&app, window, (1101.0, 667.0), "desktop-disaster");
    picture(&app, manager, (1060.0, 860.0), "desktop-manager-points");
    let point = app.vm_store.as_ref().unwrap().list_points(ordovm_lab::linux::vm_name(&key).unwrap()).unwrap().points[0].id;
    let _ = app.update(Message::Points(points::PointMessage::GoBack(point)));
    picture(&app, manager, (1060.0, 860.0), "desktop-manager-back");
    let begin = Instant::now();
    let _ = app.update(Message::Points(points::PointMessage::Confirm));
    wait(&mut app, "the end of the old desktop", |a| a.desktops[&window].picture.is_none());
    wait(&mut app, "the old desktop", |a| a.status_of(&key) == Status::Running && a.desktops[&window].picture.is_some());
    println!("back after {:?}", begin.elapsed());
    settle(&mut app);
    picture(&app, window, (1101.0, 667.0), "desktop-back");
    let mut runtime = LabClient::connect(&ordovm_lab::default_dir()).unwrap().runtime(&key).unwrap();
    let mut inside = |command: &str| {
        let args = ["sh", "-c", command].map(String::from);
        let (_, output, error) = runtime.exec("ordovm-desktop", &args, 5_000).unwrap();
        output + &error
    };
    assert_ne!(inside("ls /usr/share/applications | wc -l; pgrep xfce4-terminal >/dev/null || echo none").trim(), "0");
    assert!(inside("pgrep xfce4-terminal >/dev/null || echo none").is_empty());
    // Suspended with programs open and with sound, and resumed in the same window.
    inside("head -c 40000000 /dev/zero >/tmp/silence; nohup paplay --raw --format=s16le --rate=48000 --channels=2 /tmp/silence >/dev/null 2>&1 &");
    settle(&mut app);
    let state = "cat /proc/sys/kernel/random/boot_id; pgrep paplay; grep -h state /proc/asound/card*/pcm*p/sub0/status";
    let before = inside(state);
    let begin = Instant::now();
    let _ = app.update(Message::Suspend(key.clone()));
    wait(&mut app, "Suspended", |a| a.status_of(&key) == Status::Suspended);
    println!("suspended after {:?}", begin.elapsed());
    picture(&app, manager, (1060.0, 680.0), "desktop-manager-suspended");
    picture(&app, window, (1101.0, 667.0), "desktop-suspended");
    let begin = Instant::now();
    let _ = app.update(Message::Start(key.clone()));
    wait(&mut app, "a resume", |a| a.status_of(&key) == Status::Running && a.desktops[&window].picture.is_some());
    println!("resumed after {:?}", begin.elapsed());
    settle(&mut app);
    picture(&app, window, (1101.0, 667.0), "desktop-resumed");
    let mut runtime = LabClient::connect(&ordovm_lab::default_dir()).unwrap().runtime(&key).unwrap();
    let mut inside = |command: &str| runtime.exec("sh", &["-c".into(), command.into()], 5_000).unwrap().1;
    assert_eq!(inside(state), before, "not the same system, or no sound any more");
    let position = "grep -h hw_ptr /proc/asound/card*/pcm*p/sub0/status";
    let heard = inside(position);
    std::thread::sleep(Duration::from_secs(1));
    assert_ne!(inside(position), heard, "the sound stands still");
    inside("pkill paplay");
    // Keys and the mouse still arrive.
    on_desktop(&app, window, (300.0, 300.0), left_click());
    let _ = app.update(Message::ClipboardRead(window, Some("echo after the pause".into())));
    settle(&mut app);
    picture(&app, window, (1101.0, 667.0), "desktop-resumed-typed");
    // "Restart" inside: the window stays, and the new desktop takes its size.
    let begin = Instant::now();
    runtime.exec("sh", &["-c", "(sleep 0.5; systemctl reboot) >/dev/null 2>&1 &"].map(String::from), 5_000).unwrap();
    wait(&mut app, "the end of the old desktop", |a| a.desktops[&window].picture.is_none());
    picture(&app, window, (1101.0, 667.0), "desktop-restarts");
    wait(&mut app, "the size after a restart", |a| {
        a.desktops[&window].picture.is_some() && a.desktops[&window].size == (1101, 637)
    });
    wait(&mut app, "the desktop after a restart", desktop);
    println!("the desktop is back after {:?}", begin.elapsed());
    settle(&mut app);
    picture(&app, window, (1101.0, 667.0), "desktop-restarted");
    let _ = app.update(Message::Stop(key.clone()));
    wait(&mut app, "Stopped", |a| a.status_of(&key) == Status::Stopped);
}

/// Pictures of the windows with the first live device of this computer's lab, for a look at the
/// real thing: `ORDOVM_GUI_SHOTS=<dir> cargo test -p ordovm-gui -- --ignored`
#[test]
#[ignore = "needs a running device"]
fn pictures_with_a_real_device() {
    let dir = PathBuf::from(std::env::var("ORDOVM_GUI_SHOTS").expect("ORDOVM_GUI_SHOTS"));
    let mut app = App::new(window::Id::unique(), Machines::default_location(), Lab::of_installation());
    let manager = app.manager;
    wait(&mut app, "live device", |a| a.hosts.values().any(|h| h.status() == Status::Running));
    let name = app.hosts.iter().find(|(_, h)| h.status() == Status::Running).unwrap().0.clone();
    let _ = app.update(Message::Select(name.clone()));
    let _ = app.update(Message::OpenWindow(name));
    let device = *app.windows.keys().next().unwrap();
    wait(&mut app, "the screen", |a| a.windows[&device].image.is_some());
    let draw = |app: &App, window, size: (f32, f32), file: &str| {
        let mut ui = iced_test::Simulator::with_size(look::settings(), size, app.view(window));
        let picture = ui.snapshot(&look::theme()).unwrap();
        let _ = std::fs::remove_file(dir.join(format!("{file}-tiny-skia.png")));
        assert!(picture.matches_image(dir.join(format!("{file}.png"))).unwrap());
    };
    draw(&app, manager, (1060.0, 680.0), "manager");
    let _ = app.update(Message::ToggleAgents);
    draw(&app, manager, (1060.0, 680.0), "manager-agents");
    let selected = app.selected.clone().unwrap();
    let _ = app.update(Message::Home);
    draw(&app, manager, (1060.0, 680.0), "home");
    let _ = app.update(Message::Select(selected));
    let window_size = |a: &App, panel| {
        let size = device::window_size(a.windows[&device].device_size, panel);
        (size.width, size.height)
    };
    draw(&app, device, window_size(&app, false), "device");
    let _ = app.update(Message::SwitchTab(device, SideTab::Logcat));
    wait(&mut app, "the log", |a| a.hosts.values().any(|h| !h.state().logcat_lines.is_empty()));
    draw(&app, device, window_size(&app, true), "device-log");
    let _ = app.update(Message::NewDevice);
    draw(&app, manager, (1060.0, 680.0), "new-device");
    let _ = app.update(Message::CancelForm);
    if let Some(vm) = app.vms.first().map(|v| ordovm_lab::linux::key(&v.name)) {
        let _ = app.update(Message::Select(vm));
        draw(&app, manager, (1060.0, 680.0), "linux");
        let _ = app.update(Message::NewVm);
        draw(&app, manager, (1060.0, 680.0), "new-linux");
    }
}

/// The same for the Linux VM named by `ORDOVM_GUI_VM`, which the test starts and stops:
/// use one made for tests.
#[test]
#[ignore = "needs a running lab and a Linux VM"]
fn pictures_with_a_real_linux() {
    let dir = PathBuf::from(std::env::var("ORDOVM_GUI_SHOTS").expect("ORDOVM_GUI_SHOTS"));
    let key = ordovm_lab::linux::key(&std::env::var("ORDOVM_GUI_VM").expect("ORDOVM_GUI_VM"));
    let mut app = App::new(window::Id::unique(), Machines::default_location(), Lab::of_installation());
    let manager = app.manager;
    let _ = app.update(Message::Select(key.clone()));
    let _ = app.update(Message::Start(key.clone()));
    let window = *app.terminals.keys().next().expect("a terminal window opens");
    let size = terminal_view::area(100, 30);
    let _ = app.update(Message::Resized(window, Size::new(size.width, size.height + 28.0)));
    let has = |a: &App, text: &str| terminal_text(a, window).iter().any(|l| l.contains(text));
    wait(&mut app, "output", |a| terminal_text(a, window).iter().any(|l| l.ends_with("~#") || l.ends_with("~$")));
    let begin = Instant::now();
    wait(&mut app, "some time", |_| begin.elapsed() >= Duration::from_secs(2));
    let script = "clear; stty size; ls --color=always -d /*; for i in 31 32 33 34 35 36; do printf \"\\033[${i}mcolour \\033[1m$i \\033[0;7m$i\\033[0m \"; done; echo; printf 'Azərbaycan ┌─┬─┐ 漢字\\n'; echo rea''dy";
    let _ = app.update(Message::ClipboardRead(window, Some(script.into())));
    let enter = keyboard::Key::Named(keyboard::key::Named::Enter);
    let _ = app.update(press(window, enter, keyboard::key::Code::Enter, keyboard::Modifiers::empty(), None));
    wait(&mut app, "the answer", |a| has(a, "ready"));
    assert!(has(&app, "30 100"), "the system knows the size of the window");
    let sizes = [(manager, (1060.0, 680.0), "linux-manager"), (window, (size.width, size.height + 28.0), "linux-terminal")];
    for (id, size, file) in sizes {
        let mut ui = iced_test::Simulator::with_size(look::settings(), size, app.view(id));
        let picture = ui.snapshot(&look::theme()).unwrap();
        let _ = std::fs::remove_file(dir.join(format!("{file}-tiny-skia.png")));
        assert!(picture.matches_image(dir.join(format!("{file}.png"))).unwrap());
    }
    let _ = app.update(Message::Stop(key.clone()));
    wait(&mut app, "Stopped", |a| a.status_of(&key) == Status::Stopped);
}

/// The line in which a shell waits for a command: `me@pc:~$` in Debian, `[me@pc ~]$` in Fedora.
fn is_prompt(line: &str) -> bool {
    [":~$", " ~]$"].iter().any(|end| line.trim_end().ends_with(end))
}

/// Paste a command into a terminal. A shell waits for the Enter key after that, whatever is in it.
fn paste_command(app: &mut App, window: window::Id, command: &str) {
    let _ = app.update(Message::ClipboardRead(window, Some(command.into())));
    let enter = keyboard::Key::Named(keyboard::key::Named::Enter);
    let _ = app.update(press(window, enter, keyboard::key::Code::Enter, keyboard::Modifiers::empty(), None));
}

/// The disk of a complete Linux was closed properly, all its services start, and it has internet.
fn works_after_a_restart(app: &mut App, window: window::Id, key: &str) {
    // What is on the screen from before must not be taken for the new start.
    paste_command(app, window, "clear");
    wait(app, "an empty screen", |a| !terminal_text(a, window).iter().any(|l| l.contains("automatic login")));
    let _ = app.update(Message::Stop(key.into()));
    wait(app, "Stopped", |a| a.status_of(key) == Status::Stopped);
    let _ = app.update(Message::Start(key.into()));
    wait(app, "the shell again", |a| {
        let lines = terminal_text(a, window);
        let login = lines.iter().position(|l| l.contains("automatic login"));
        login.is_some_and(|login| lines[login..].iter().any(|l| is_prompt(l)))
    });
    let question = "clear; systemctl is-system-running --wait; sudo dmesg | grep -c 'recovery complete'; sudo seq 2; getent ahostsv4 archive.ubuntu.com | head -c 1 | wc -c; head -c 3 < /dev/tcp/127.0.0.1/22; echo; echo do''ne";
    paste_command(app, window, question);
    wait(app, "the answer", |a| terminal_text(a, window).iter().any(|l| l == "done"));
    assert_eq!(terminal_text(app, window)[..7], ["running", "0", "1", "2", "1", "SSH", "done"]);
}

/// `ORDOVM_GUI_VM` names a complete Linux, whose user is at the prompt after its start.
#[test]
#[ignore = "needs a running lab and a Linux VM"]
fn long_text_reaches_a_real_linux() {
    let key = ordovm_lab::linux::key(&std::env::var("ORDOVM_GUI_VM").expect("ORDOVM_GUI_VM"));
    let mut app = App::new(window::Id::unique(), Machines::default_location(), Lab::of_installation());
    let _ = app.update(Message::Start(key.clone()));
    let window = *app.terminals.keys().next().expect("a terminal window opens");
    wait(&mut app, "a prompt", |a| terminal_text(a, window).iter().any(|l| is_prompt(l)));
    for length in [100, 200, 1000, 3000] {
        paste_command(&mut app, window, &format!("clear; printf %s {} | wc -c", "x".repeat(length)));
        wait(&mut app, "its length", |a| terminal_text(a, window)[0] == length.to_string());
    }
    works_after_a_restart(&mut app, window, &key);
    let _ = app.update(Message::Stop(key.clone()));
    wait(&mut app, "Stopped", |a| a.status_of(&key) == Status::Stopped);
}

/// From the form to a shell of its user; downloads packages.
#[test]
#[ignore = "needs a running lab and the internet, and takes two minutes"]
fn a_complete_linux_is_made_from_the_form() {
    let dir = PathBuf::from(std::env::var("ORDOVM_GUI_SHOTS").expect("ORDOVM_GUI_SHOTS"));
    let mut app = App::new(window::Id::unique(), Machines::default_location(), Lab::of_installation());
    let manager = app.manager;
    let name = format!("form-test-{}", std::process::id());
    let key = ordovm_lab::linux::key(&name);
    let _ = app.update(Message::NewVm);
    for input in [FormInput::Name(name.clone()), FormInput::User("tester".into())] {
        let _ = app.update(Message::VmForm(input));
    }
    // Another one than the first, such as `ubuntu-22`.
    if let Ok(system) = std::env::var("ORDOVM_GUI_SYSTEM") {
        let image = app.vm_form.as_ref().unwrap().images.iter().find(|i| i.catalog == Some(system.as_str())).cloned().unwrap();
        let _ = app.update(Message::VmForm(FormInput::Image(image)));
    } else {
        assert_eq!(app.vm_form.as_ref().unwrap().image.as_ref().unwrap().catalog, Some("ubuntu-24"));
    }
    let picture = |app: &App, id, size: (f32, f32), file: &str| {
        let mut ui = iced_test::Simulator::with_size(look::settings(), size, app.view(id));
        let picture = ui.snapshot(&look::theme()).unwrap();
        let _ = std::fs::remove_file(dir.join(format!("{file}-tiny-skia.png")));
        assert!(picture.matches_image(dir.join(format!("{file}.png"))).unwrap());
    };
    picture(&app, manager, (1060.0, 760.0), "linux-form");
    click(&mut app, manager, "Create");
    let begin = std::time::Instant::now();
    while app.creating.is_some() && begin.elapsed().as_secs() < 400 {
        std::thread::sleep(std::time::Duration::from_millis(200));
        let _ = app.update(Message::Tick);
    }
    assert!(app.vm_form.is_none(), "{:?}", app.vm_form.as_ref().and_then(|f| f.error.clone()));
    let _ = app.update(Message::Start(key.clone()));
    let window = *app.terminals.keys().next().expect("a terminal window opens");
    let whose = format!("tester@{name}");
    wait(&mut app, "the user's shell", |a| terminal_text(a, window).iter().any(|l| is_prompt(l) && l.contains(&whose)));
    let size = terminal_view::area(80, 24);
    picture(&app, window, (size.width, size.height + 28.0), "linux-shell");
    works_after_a_restart(&mut app, window, &key);
    let _ = app.update(Message::Stop(key.clone()));
    wait(&mut app, "Stopped", |a| a.status_of(&key) == Status::Stopped);
    app.delete_vm(&key).unwrap();
}

/// The same with a desktop, up to a page in its browser.
#[test]
#[ignore = "needs a running lab and the internet, and takes some minutes"]
fn a_desktop_is_made_from_the_form() {
    let dir = PathBuf::from(std::env::var("ORDOVM_GUI_SHOTS").expect("ORDOVM_GUI_SHOTS"));
    // `ordovm lab start` first: a test program cannot be the service itself.
    LabClient::connect(&ordovm_lab::default_dir()).expect("the lab runs");
    let mut app = App::new(window::Id::unique(), Machines::default_location(), Lab::of_installation());
    let manager = app.manager;
    let name = format!("form-desktop-{}", std::process::id());
    let key = ordovm_lab::linux::key(&name);
    let picture = |app: &App, id, size: (f32, f32), file: &str| {
        let mut ui = iced_test::Simulator::with_size(look::settings(), size, app.view(id));
        let picture = ui.snapshot(&look::theme()).unwrap();
        let _ = std::fs::remove_file(dir.join(format!("{file}-tiny-skia.png")));
        assert!(picture.matches_image(dir.join(format!("{file}.png"))).unwrap());
    };
    let _ = app.update(Message::NewVm);
    if let Ok(system) = std::env::var("ORDOVM_GUI_SYSTEM") {
        let image = app.vm_form.as_ref().unwrap().images.iter().find(|i| i.catalog == Some(system.as_str())).cloned().unwrap();
        let _ = app.update(Message::VmForm(FormInput::Image(image)));
    }
    for input in [FormInput::Name(name.clone()), FormInput::Desktop(true)] {
        let _ = app.update(Message::VmForm(input));
    }
    picture(&app, manager, (1060.0, 860.0), "desktop-form");
    click(&mut app, manager, "Create");
    let begin = Instant::now();
    let mut shown = 0;
    while let Some(c) = app.creating.as_ref().filter(|_| begin.elapsed().as_secs() < 1200) {
        let percent = c.progress.lock().unwrap().0;
        if percent >= shown + 5 {
            shown = percent;
            println!("{percent} % after {} s", begin.elapsed().as_secs());
        }
        std::thread::sleep(Duration::from_millis(200));
        let _ = app.update(Message::Tick);
    }
    println!("made in {:?}", begin.elapsed());
    assert!(app.vm_form.is_none(), "{:?}", app.vm_form.as_ref().and_then(|f| f.error.clone()));
    let _ = app.update(Message::Start(key.clone()));
    let window = *app.desktops.keys().next().expect("a desktop window opens");
    wait(&mut app, "a start", |a| a.status_of(&key) == Status::Running);
    let pause = |app: &mut App, seconds| {
        let begin = Instant::now();
        wait(app, "some time", |_| begin.elapsed().as_secs() >= seconds);
    };
    // The lower panel grows while it is made for the first time.
    pause(&mut app, 25);
    // The browser in its middle. A click is lost while the panel is still growing.
    let (width, height) = app.desktops[&window].size;
    let mut runtime = LabClient::connect(&ordovm_lab::default_dir()).unwrap().runtime(&key).unwrap();
    for _ in 0..4 {
        on_desktop(&app, window, (width as f32 / 2.0 + 24.0, height as f32 - 24.0), left_click());
        pause(&mut app, 20);
        let (_, browsers, _) = runtime.exec("pgrep", &["-c".into(), "WebKitWebProces".into()], 10_000).unwrap();
        if browsers.trim() != "0" {
            break;
        }
    }
    picture(&app, window, (width as f32, height as f32 + 30.0), "desktop-browser");
    let question = "pgrep -c WebKitWebProces; systemctl is-system-running; free -m | sed -n 2p; df -m / | tail -1";
    let (_, answer, _) = runtime.exec("sh", &["-c".into(), question.into()], 10_000).unwrap();
    println!("{answer}");
    assert!(answer.contains("running") && !answer.starts_with('0'), "no browser");
    let sound = "head -c 176400 /dev/zero | timeout 5 paplay --raw --channels=2 --rate=44100 /dev/stdin; sleep 2; pactl list sinks short";
    let (code, answer, error) = runtime.exec("ordovm-desktop", &["sh", "-c", sound].map(String::from), 10_000).unwrap();
    println!("{answer}{error}");
    assert!(code == 0 && answer.contains("alsa_output"), "no sound");
    let _ = app.update(Message::Stop(key.clone()));
    wait(&mut app, "Stopped", |a| a.status_of(&key) == Status::Stopped);
    app.delete_vm(&key).unwrap();
}

/// Run with `ORDOVM_WRITE_ICON=1` after a change of the logo.
#[test]
fn the_icon_file_is_the_logo() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/ordovm.ico");
    let icon = look::icon_file();
    if std::env::var_os("ORDOVM_WRITE_ICON").is_some() {
        std::fs::write(path, &icon).unwrap();
    }
    assert!(std::fs::read(path).unwrap() == icon, "assets/ordovm.ico is not the logo of the program");
}

fn missing(state: ordovm_hv::Readiness) -> ready::Ready {
    ready::Ready { state, working: false, error: None }
}

#[test]
fn the_form_says_that_android_is_downloaded_first() {
    let lab = Setup::new("first", &[]);
    let mut app = lab.app();
    let note = "Android is not on this PC yet. Create downloads it once: about 650 MB from Docker Hub.";
    let _ = app.update(Message::NewDevice);
    assert!(simulator(app.view(app.manager)).find(note).is_err());
    std::fs::remove_file(lab.dir.join("base.img")).unwrap();
    assert!(simulator(app.view(app.manager)).find(note).is_ok());

    let progress = Arc::new(Mutex::new((40, 100)));
    let doing = Arc::new(Mutex::new("Downloading Android".to_string()));
    app.creating = Some(Creation { name: "android-1".into(), doing, progress, result: Default::default() });
    let mut ui = simulator(app.view(app.manager));
    assert!(ui.find("Downloading Android…").is_ok() && ui.find(note).is_err());
}

#[test]
fn a_computer_that_cannot_run_machines_yet_is_told_on_the_first_page() {
    let lab = Setup::new("ready", &[]);
    let mut app = lab.app();
    app.ready = missing(ordovm_hv::Readiness::Off);
    let ui = simulator(app.view(app.manager)).find("Windows must turn on virtual machines").is_ok();
    assert_eq!(ui, cfg!(windows));
    // What Windows answers is not asked for here: that would change this computer.
    let _ = app.update(Message::Ready(ready::ReadyMessage::TurnedOn(Err("Not allowed.".into()))));
    assert!(simulator(app.view(app.manager)).find("Not allowed.").is_ok());
    let _ = app.update(Message::Ready(ready::ReadyMessage::TurnedOn(Ok(()))));
    assert!(simulator(app.view(app.manager)).find("Restart the computer").is_ok());
    app.ready = missing(ordovm_hv::Readiness::Ready);
    assert!(simulator(app.view(app.manager)).find("Restart the computer").is_err());
}

#[cfg(windows)]
mod installer {
    use super::*;
    use ordovm_setup::{Options, Removed};
    use setup::{Page, SetupMessage, SetupWindow};

    fn window(page: Page) -> SetupWindow {
        let options = Options {
            folder: r"C:\Users\me\AppData\Local\Programs\OrdoVM".into(),
            data_folder: r"C:\Users\me\AppData\Local\OrdoVM".into(),
            start_menu: true,
            desktop: true,
            command: true,
        };
        SetupWindow::at(page, options, missing(ordovm_hv::Readiness::Ready))
    }

    #[test]
    fn every_page_of_the_installer() {
        let mut w = window(Page::Install);
        drop(w.update(SetupMessage::Desktop(false)));
        assert!(!w.options.desktop && w.options.command);
        drop(w.update(SetupMessage::DataFolder(Some(r"D:\games".into()))));
        assert_eq!(w.options.data_folder, PathBuf::from(r"D:\games\OrdoVM"));
        drop(w.update(SetupMessage::DataFolder(Some(r"D:\OrdoVM".into()))));
        assert_eq!(w.options.data_folder, PathBuf::from(r"D:\OrdoVM"));
        drop(w.update(SetupMessage::DataFolder(None)));
        assert_eq!(w.options.data_folder, PathBuf::from(r"D:\OrdoVM"));

        drop(w.update(SetupMessage::Installed(Ok(r"C:\x\ordovm-gui.exe".into()))));
        assert!(simulator(w.view()).find("Open OrdoVM").is_ok());
        w.ready = missing(ordovm_hv::Readiness::Off);
        assert!(simulator(w.view()).find("Turn it on").is_ok());
        drop(w.update(SetupMessage::Installed(Err("The disk is full.".into()))));
        assert!(simulator(w.view()).find("The disk is full.").is_ok());

        let mut w = window(Page::Uninstall);
        w.running = vec!["pixel".into()];
        assert!(simulator(w.view()).find("These machines run now and are turned off first: pixel.").is_ok());
        drop(w.update(SetupMessage::Removed(Ok(Removed { in_use: vec![] }))));
        assert!(simulator(w.view()).find("OrdoVM is removed").is_ok());
    }

    /// Pictures of the pages, in `ORDOVM_GUI_SHOTS`.
    #[test]
    #[ignore = "writes pictures"]
    fn pictures_of_the_installer() {
        let dir = PathBuf::from(std::env::var_os("ORDOVM_GUI_SHOTS").expect("ORDOVM_GUI_SHOTS"));
        let installed = || Page::Installed(PathBuf::new());
        let mut off = window(installed());
        off.ready = missing(ordovm_hv::Readiness::Off);
        let mut remove = window(Page::Uninstall);
        remove.running = vec!["pixel".into(), "ubuntu24".into()];
        let pages = [("install", window(Page::Install)), ("installed", window(installed())), ("off", off), ("remove", remove)];
        for (name, window) in pages {
            let mut ui = iced_test::Simulator::with_size(look::settings(), Size::new(560.0, 500.0), window.view());
            let picture = ui.snapshot(&look::theme()).unwrap();
            picture.matches_image(dir.join(format!("setup-{name}.png"))).unwrap();
        }
    }
}

#[cfg(windows)]
#[test]
fn the_main_window_stays_above_the_taskbar() {
    // Free parts of a 1366x768 laptop, of 1920x1080 with the taskbar on the left, and of 1280x720 at 150 %.
    for (free, wanted) in [
        ([0.0, 0.0, 1366.0, 728.0], MANAGER),
        ([62.0, 0.0, 1858.0, 1080.0], MANAGER),
        ([0.0, 0.0, 853.0, 440.0], Size::new(837.0, 520.0)),
        ([0.0, 0.0, 1024.0, 600.0], Size::new(1008.0, 560.0)),
    ] {
        let (size, position) = place(free);
        let window::Position::Specific(corner) = position else { panic!("{position:?}") };
        assert_eq!(size, wanted);
        assert!(corner.x >= free[0] && corner.y >= free[1], "{corner:?}");
        assert!(size.height == MANAGER_MIN.height || corner.y + size.height + 40.0 <= free[1] + free[3], "{corner:?}");
    }
}

#[test]
fn a_double_click_removes_one_port_at_most() {
    let lab = Setup::new("ports-twice", &["phone"]);
    lab.make_vm("box");
    let mut app = lab.app();
    let manager = app.manager;
    let _ = app.update(Message::EditDevice("vm:box".into()));
    click(&mut app, manager, "Add a port");
    // The first `×` closes a tab.
    app.tabs.clear();
    // Both clicks are for the same picture of the window.
    let mut ui = simulator(app.view(manager));
    ui.click("×").unwrap();
    let _ = ui.simulate(left_click());
    let messages: Vec<Message> = ui.into_messages().collect();
    assert_eq!(messages.len(), 2);
    for message in messages {
        let _ = app.update(message);
    }
    for input in [linux::FormInput::PortOutside(5, "1".into()), linux::FormInput::PortInside(5, "1".into())] {
        let _ = app.update(Message::VmForm(input));
    }
    assert!(app.vm_form.as_ref().unwrap().ports.is_empty());
}

#[test]
fn a_double_click_does_not_answer_the_question_about_a_restore_point() {
    let lab = Setup::new("points-twice", &["phone"]);
    lab.store().add_point("phone", "the only good state").unwrap();
    let mut app = lab.app();
    let manager = app.manager;
    let _ = app.update(Message::Select("phone".into()));
    for button in ["Remove", "Restore"] {
        let size = (1060.0, 680.0);
        let place = iced_test::Simulator::with_size(look::settings(), size, app.view(manager)).find(button).unwrap().bounds().center();
        let mut asked = Vec::new();
        for _ in 0..2 {
            let mut ui = iced_test::Simulator::with_size(look::settings(), size, app.view(manager));
            ui.point_at(place);
            let _ = ui.simulate(left_click());
            for message in ui.into_messages().collect::<Vec<_>>() {
                asked.push(format!("{message:?}"));
                let _ = app.update(message);
            }
        }
        assert!(!asked.is_empty() && !asked.iter().any(|m| m.contains("Confirm")), "{asked:?}");
        let _ = app.update(Message::Points(points::PointMessage::Cancel));
    }
    assert_eq!(lab.store().list_points("phone").unwrap().points.len(), 1);
}
