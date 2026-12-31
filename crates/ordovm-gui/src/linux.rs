//! Linux VMs in the manager, and the windows with their text console.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ordovm_dev::virtio::blk::DiskMode;
use ordovm_dev::virtio::nat::{NetSimConfig, PortForwardSpec};
use ordovm_image::OS_CATALOG;
use ordovm_lab::linux::{key, vm_name};
use ordovm_vmm::linux_setup::{DEFAULT_USER, DESKTOP_DISK_MIB, DESKTOP_RAM_MIB, LinuxSetup, NewVm};
use ordovm_vmm::manager::{DesktopSpec, ManagedVmSpec, SHARE_TAG, SharedDirSpec, VmManager, installer_needs, wants_a_screen};
use ordovm_vmm::paths;
use iced::widget::{button, column, container, row, space, text};
use iced::{Alignment, Element, Length, Size, Task, keyboard, mouse, window};

use crate::host::{Command, Status};
use crate::look;
use crate::terminal::Picture;
use crate::terminal_view::{self, TerminalView};
use crate::{App, Creation, Message};

const CMDLINE: &str = "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1";
pub const MIN_RAM_MIB: u32 = 128;
/// Height of the line below the text.
const BAR: f32 = 28.0;

/// A Linux system on this computer that VMs can be made of.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub name: String,
    /// Its prepared files; without them it can still be downloaded and set up.
    pub path: Option<PathBuf>,
    /// What the catalog calls it, if a complete system can be made of it.
    pub catalog: Option<&'static str>,
    /// Can put its system on a disk of its own; without that, it runs from memory.
    pub to_disk: bool,
    /// An installer on an ISO file, or, without a path, the wish to choose one.
    pub iso: bool,
}

impl std::fmt::Display for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

/// Images that `ordovm os` and `ordovm image` have prepared.
pub fn images(dir: &std::path::Path) -> Vec<Image> {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut images: Vec<Image> = files
        .filter_map(|file| {
            let file_name = file.file_name().into_string().ok()?;
            let stem = file_name.strip_suffix("-initrd.cpio.gz")?;
            let known = OS_CATALOG.iter().find(|os| os.initrd_filename == file_name);
            Some(Image {
                name: known.map_or(stem, |os| os.display_name).to_string(),
                path: Some(file.path()),
                catalog: known.filter(|os| os.supports_ext4_rootfs).map(|os| os.id),
                to_disk: known.is_some_and(|os| os.supports_ext4_rootfs),
                iso: false,
            })
        })
        .collect();
    let missing = OS_CATALOG.iter().filter(|os| os.supports_ext4_rootfs && !images.iter().any(|i| i.catalog == Some(os.id)));
    let more: Vec<Image> = missing
        .map(|os| Image { name: os.display_name.into(), path: None, catalog: Some(os.id), to_disk: true, iso: false })
        .collect();
    images.extend(more);
    let ready = |i: &Image| i.path.is_some();
    // The catalog begins with what suits most people.
    let place = |i: &Image| OS_CATALOG.iter().position(|os| i.catalog == Some(os.id)).unwrap_or(usize::MAX);
    images.sort_by_key(|i| (!i.to_disk, place(i), !ready(i), i.name.clone()));
    images.push(Image { name: "An ISO file…".into(), path: None, catalog: None, to_disk: false, iso: true });
    images
}


/// Size of the screen of a desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopScreen(pub u32, pub u32);

pub const SCREENS: [DesktopScreen; 6] = [
    DesktopScreen(1024, 768),
    DesktopScreen(1280, 720),
    DesktopScreen(1280, 800),
    DesktopScreen(1366, 768),
    DesktopScreen(1600, 900),
    DesktopScreen(1920, 1080),
];

impl std::fmt::Display for DesktopScreen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} x {}", self.0, self.1)
    }
}

impl From<DesktopSpec> for DesktopScreen {
    fn from(d: DesktopSpec) -> Self {
        Self(d.width, d.height)
    }
}

/// Memory for the text system alone.
const TEXT_RAM_MIB: u32 = 512;
const TEXT_DISK_GIB: u32 = 8;

pub struct VmForm {
    /// The VM whose settings are changed; `None` for a new one.
    pub editing: Option<ManagedVmSpec>,
    pub name: String,
    pub images: Vec<Image>,
    pub image: Option<Image>,
    pub ram_mib: u32,
    pub vcpus: u32,
    pub on_disk: bool,
    /// With services, a user and tools instead of the bare system.
    pub complete: bool,
    pub user: String,
    /// With a graphical desktop on a screen of this size.
    pub desktop: bool,
    pub screen: DesktopScreen,
    pub shared_clipboard: bool,
    pub host_graphics: bool,
    pub disk_gib: u32,
    /// What the disk of a VM has now; it can only become larger. 0 if it has none of its own.
    pub disk_now_gib: u32,
    /// Restore points are for a disk of this size.
    pub disk_fixed: bool,
    /// The ISO file in the drive of a VM, and whether it is to stay there.
    pub drive: Option<(PathBuf, bool)>,
    pub folder: SharedFolder,
    /// Ports of this computer and the ones inside that they lead to, as they are typed.
    pub ports: Vec<(String, String)>,
    pub error: Option<String>,
}

/// The part of a form about the folder that a machine shares with this computer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SharedFolder {
    pub on: bool,
    pub path: Option<PathBuf>,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub enum FolderInput {
    On(bool),
    ReadOnly(bool),
    /// Ask for the folder.
    Choose,
    Chosen(Option<PathBuf>),
}

impl SharedFolder {
    pub fn new(folder: Option<(PathBuf, bool)>) -> Self {
        Self { on: folder.is_some(), read_only: folder.as_ref().is_some_and(|(_, r)| *r), path: folder.map(|(path, _)| path) }
    }

    /// What was chosen, unless it is not there any more.
    pub fn chosen(&self) -> Result<Option<(PathBuf, bool)>, String> {
        match &self.path {
            Some(path) if self.on && !path.is_dir() => Err(format!("The folder {} is not there.", path.display())),
            Some(path) if self.on => Ok(Some((path.clone(), self.read_only))),
            None if self.on => Err("Choose the folder that is to be shared.".into()),
            _ => Ok(None),
        }
    }

    pub fn update(&mut self, input: FolderInput) -> Task<FolderInput> {
        let choose = match input {
            FolderInput::On(on) => {
                self.on = on;
                on && self.path.is_none()
            }
            FolderInput::ReadOnly(on) => {
                self.read_only = on;
                false
            }
            FolderInput::Choose => true,
            FolderInput::Chosen(path) => {
                self.path = path.or(self.path.take());
                self.on = self.path.is_some();
                false
            }
        };
        if !choose {
            return Task::none();
        }
        let mut dialog = rfd::AsyncFileDialog::new();
        if let Some(path) = &self.path {
            dialog = dialog.set_directory(path);
        }
        Task::perform(async { dialog.pick_folder().await.map(|folder| folder.path().to_path_buf()) }, FolderInput::Chosen)
    }
}

/// Memory in MB and disk in GB for an installer.
fn needs(screen: bool) -> (u32, u32) {
    let (ram, disk) = installer_needs(screen);
    (ram as u32, (disk / 1024) as u32)
}

impl VmForm {
    /// The ports in numbers. Lines that were left empty do not count.
    fn port_forwards(&self) -> Result<Vec<PortForwardSpec>, String> {
        let number = |text: &str| text.trim().parse::<u16>().ok().filter(|&p| p != 0);
        let filled = self.ports.iter().filter(|(outside, inside)| !(outside.trim().is_empty() && inside.trim().is_empty()));
        let ports = filled.map(|(outside, inside)| Some(PortForwardSpec { host_port: number(outside)?, guest_port: number(inside)? }));
        ports.collect::<Option<_>>().ok_or_else(|| "Ports must be numbers between 1 and 65535.".into())
    }

    /// Whether the system comes from an ISO file: then there is no agent inside.
    pub(crate) fn is_installer(&self) -> bool {
        self.image.as_ref().is_some_and(|i| i.iso) || self.editing.as_ref().is_some_and(|vm| vm.installed)
    }

    /// What was chosen by hand stays if it is enough.
    fn take_what_an_installer_needs(&mut self, screen: bool) {
        let ((ram, disk), before) = (needs(screen), needs(self.desktop));
        self.desktop = screen;
        self.ram_mib = if self.ram_mib == before.0 { ram } else { self.ram_mib.max(ram) };
        self.disk_gib = if self.disk_gib == before.1 { disk } else { self.disk_gib.max(disk) };
    }

    fn desktop_spec(&self) -> DesktopSpec {
        let DesktopScreen(width, height) = self.screen;
        DesktopSpec { width, height, shared_clipboard: self.shared_clipboard, host_graphics: self.host_graphics }
    }
}

#[derive(Debug, Clone)]
pub enum FormInput {
    Name(String),
    Image(Image),
    /// The file that was chosen.
    Iso(Option<PathBuf>),
    KeepIso(bool),
    Ram(u32),
    Vcpus(u32),
    OnDisk(bool),
    Complete(bool),
    User(String),
    Desktop(bool),
    Screen(DesktopScreen),
    SharedClipboard(bool),
    HostGraphics(bool),
    Disk(u32),
    Folder(FolderInput),
    AddPort,
    RemovePort(usize),
    /// The port of this computer in a line, and the one inside.
    PortOutside(usize, String),
    PortInside(usize, String),
}

/// A window with the console of a VM.
pub struct TerminalWindow {
    pub device: String,
    pub picture: Picture,
    seen_seq: u64,
    /// Lines scrolled back.
    back: usize,
    drawn_back: usize,
    size: (usize, usize),
}

impl App {
    pub(crate) fn vm(&self, key: &str) -> Option<&ManagedVmSpec> {
        let name = vm_name(key)?;
        self.vms.iter().find(|vm| vm.name == name)
    }

    pub(crate) fn new_vm_form(&mut self) {
        let images = images(&paths::data_dir());
        // The usual folder is always there to choose.
        let _ = std::fs::create_dir_all(paths::shared_dir());
        let n = (1..).find(|n| self.vm(&key(&format!("linux-{n}"))).is_none()).unwrap_or(1);
        self.form = None;
        self.vm_form = Some(VmForm {
            editing: None,
            name: format!("linux-{n}"),
            on_disk: images.first().is_some_and(|i| i.to_disk),
            complete: images.first().is_some_and(|i| i.catalog.is_some()),
            image: images.first().cloned(),
            images,
            ram_mib: TEXT_RAM_MIB,
            vcpus: 2.min(self.host_threads),
            user: DEFAULT_USER.into(),
            desktop: false,
            screen: DesktopSpec::default().into(),
            shared_clipboard: true,
            host_graphics: false,
            disk_gib: TEXT_DISK_GIB,
            disk_now_gib: 0,
            disk_fixed: false,
            drive: None,
            folder: SharedFolder::new(Some((paths::shared_dir(), false))),
            ports: Vec::new(),
            error: None,
        });
    }

    pub(crate) fn edit_vm_form(&mut self, key: &str) {
        let Some(vm) = self.vm(key).cloned() else { return };
        let disk_gib = self.vm_store.as_ref().and_then(|store| store.disk_size(&vm)).map_or(0, crate::whole_gib);
        self.form = None;
        self.vm_form = Some(VmForm {
            name: vm.name.clone(),
            images: Vec::new(),
            image: None,
            ram_mib: vm.ram_mib as u32,
            vcpus: vm.vcpus,
            on_disk: vm.root_on_disk,
            complete: false,
            user: String::new(),
            desktop: vm.desktop.is_some(),
            screen: vm.desktop.unwrap_or_default().into(),
            shared_clipboard: vm.desktop.is_none_or(|d| d.shared_clipboard),
            host_graphics: vm.desktop.is_some_and(|d| d.host_graphics),
            disk_gib,
            disk_now_gib: disk_gib,
            disk_fixed: !self.points.is_empty_for(key),
            drive: vm.iso.clone().map(|iso| (iso, true)),
            folder: SharedFolder::new(vm.shared_folder().map(|(path, read_only)| (path.into(), read_only))),
            ports: vm.net_sim.port_forwards.iter().map(|p| (p.host_port.to_string(), p.guest_port.to_string())).collect(),
            error: None,
            editing: Some(vm),
        });
    }

    pub(crate) fn vm_form_input(&mut self, input: FormInput) -> Task<Message> {
        let Some(form) = &mut self.vm_form else { return Task::none() };
        form.error = None;
        match input {
            FormInput::Name(name) => form.name = name,
            FormInput::Image(image) if image.iso && image.path.is_none() => {
                let dialog = rfd::AsyncFileDialog::new().set_title("The ISO file of an installer").add_filter("ISO files", &["iso"]);
                let choice = async { dialog.pick_file().await.map(|file| file.path().to_path_buf()) };
                return Task::perform(choice, |path| Message::VmForm(FormInput::Iso(path)));
            }
            FormInput::Iso(None) => {}
            FormInput::Iso(Some(path)) => {
                let name = path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned());
                form.images.retain(|i| !(i.iso && i.path.is_some()));
                let image = Image { name, path: Some(path), catalog: None, to_disk: false, iso: true };
                form.images.insert(form.images.len() - 1, image.clone());
                (form.on_disk, form.complete) = (false, false);
                let screen = image.path.as_deref().is_some_and(wants_a_screen);
                form.image = Some(image);
                form.take_what_an_installer_needs(screen);
            }
            FormInput::KeepIso(on) => {
                if let Some((_, keep)) = &mut form.drive {
                    *keep = on;
                }
            }
            FormInput::Image(image) => {
                if form.is_installer() {
                    if (form.ram_mib, form.disk_gib) == needs(form.desktop) {
                        (form.ram_mib, form.disk_gib) = (TEXT_RAM_MIB, TEXT_DISK_GIB);
                    }
                    form.desktop = false;
                }
                form.on_disk = image.to_disk;
                form.complete = image.catalog.is_some();
                form.image = Some(image);
            }
            FormInput::Ram(ram) => form.ram_mib = ram,
            FormInput::Vcpus(vcpus) => form.vcpus = vcpus,
            FormInput::OnDisk(on) => (form.on_disk, form.complete) = (on, on && form.complete),
            FormInput::Complete(on) => form.complete = on,
            FormInput::User(user) => form.user = user,
            FormInput::Screen(screen) => form.screen = screen,
            FormInput::SharedClipboard(on) => form.shared_clipboard = on,
            FormInput::HostGraphics(on) => form.host_graphics = on,
            FormInput::Desktop(on) if form.is_installer() => form.take_what_an_installer_needs(on),
            FormInput::Desktop(on) => {
                let (ram, disk) = (DESKTOP_RAM_MIB as u32, (DESKTOP_DISK_MIB / 1024) as u32);
                form.desktop = on;
                // What was chosen by hand stays if it is enough.
                (form.ram_mib, form.disk_gib) = match on {
                    true => (form.ram_mib.max(ram), form.disk_gib.max(disk)),
                    false if (form.ram_mib, form.disk_gib) == (ram, disk) => (TEXT_RAM_MIB, TEXT_DISK_GIB),
                    false => (form.ram_mib, form.disk_gib),
                };
            }
            FormInput::Disk(gib) => form.disk_gib = gib,
            FormInput::Folder(input) => {
                return form.folder.update(input).map(|input| Message::VmForm(FormInput::Folder(input)));
            }
            // The first one is most often for SSH.
            FormInput::AddPort if form.ports.is_empty() => form.ports.push(("2222".into(), "22".into())),
            FormInput::AddPort => form.ports.push(Default::default()),
            // The second click of a double click can belong to a picture that still shows the line.
            FormInput::RemovePort(line) if line < form.ports.len() => drop(form.ports.remove(line)),
            FormInput::RemovePort(_) => {}
            FormInput::PortOutside(line, port) => {
                if let Some(ports) = form.ports.get_mut(line) {
                    ports.0 = port;
                }
            }
            FormInput::PortInside(line, port) => {
                if let Some(ports) = form.ports.get_mut(line) {
                    ports.1 = port;
                }
            }
        }
        Task::none()
    }

    pub(crate) fn submit_vm_form(&mut self) {
        let machines = self.machines();
        let changed = self.vm_form.as_ref().and_then(|form| form.editing.as_ref()).map(|vm| key(&vm.name));
        let (Some(form), Some(manager)) = (&mut self.vm_form, &self.vm_store) else { return };
        if self.creating.is_some() {
            return;
        }
        let checked = form.folder.chosen().and_then(|folder| {
            let ports = form.port_forwards()?;
            let outside: Vec<u16> = ports.iter().map(|p| p.host_port).collect();
            let name = changed.unwrap_or_else(|| key(form.name.trim()));
            machines.check_ports(&name, &outside).map_err(|e| format!("Choose another port: {e}."))?;
            Ok((folder, ports))
        });
        let (folder, ports) = match checked {
            Ok(checked) => checked,
            Err(e) => {
                form.error = Some(e);
                return;
            }
        };
        if let Some(vm) = &form.editing {
            // What else is in the file may have changed since the form was opened.
            let saved = manager.change(&vm.name, |vm| {
                (vm.ram_mib, vm.vcpus) = (form.ram_mib as usize, form.vcpus);
                vm.desktop = vm.desktop.map(|_| form.desktop_spec());
                if form.drive.as_ref().is_some_and(|(_, keep)| !keep) {
                    vm.iso = None;
                }
                vm.share_folder(folder);
                vm.net_sim.port_forwards = ports;
            });
            match saved {
                Ok(()) => {
                    self.notice = Some(format!("Saved updated settings for `{}`.", vm.name));
                    let larger = (form.disk_gib > form.disk_now_gib).then(|| (key(&vm.name), form.disk_gib));
                    self.vm_form = None;
                    self.reload();
                    if let Some((key, gib)) = larger {
                        self.grow_disk(key, gib);
                    }
                }
                Err(e) => form.error = Some(e),
            }
            return;
        }
        let name = form.name.trim().to_string();
        let Some(image) = form.image.clone() else {
            form.error = Some("Choose a system first.".into());
            return;
        };
        if manager.get(&name).is_ok() {
            form.error = Some(format!("A VM named `{name}` already exists."));
            return;
        }
        let system = image.catalog.filter(|_| form.on_disk).and_then(ordovm_image::find_catalog_entry);
        if let Some(iso) = image.path.as_ref().filter(|_| image.iso) {
            if let Err(e) = ordovm_vmm::manager::installer(iso, form.desktop) {
                form.error = Some(e);
                return;
            }
        }
        if system.is_none() && image.path.is_none() {
            form.error = Some("This system is not on this PC yet: let it keep its changes, then it is downloaded.".into());
            return;
        }
        let desktop = form.desktop.then(|| form.desktop_spec());
        let screen = desktop.filter(|_| image.iso);
        let setup = form.complete.then(|| LinuxSetup { user: form.user.trim().into(), desktop, ..Default::default() });
        let result = Arc::new(Mutex::new(None));
        let progress = Arc::new(Mutex::new((0, 100)));
        let creation = Creation { name: key(&name), doing: Default::default(), progress: progress.clone(), result: result.clone() };
        let (root, on_disk) = (manager.root().to_path_buf(), form.on_disk && image.to_disk);
        let (ram, vcpus, disk_mib) = (form.ram_mib as usize, form.vcpus, u64::from(form.disk_gib) * 1024);
        std::thread::spawn(move || {
            let shares = folder.map(|(host_path, read_only)| SharedDirSpec { tag: SHARE_TAG.into(), host_path, read_only });
            let shares: Vec<_> = shares.into_iter().collect();
            let outcome = VmManager::new(root).and_then(|manager| {
                let net = NetSimConfig { port_forwards: ports, ..NetSimConfig::internet_default() };
                let (kernel, mode) = (paths::kernel(), DiskMode::Persistent);
                if let Some(system) = system {
                    let vm = NewVm { name, vcpus, ram_mib: ram, kernel, disk_mib, shared_dirs: shares, net };
                    return manager.create_linux(vm, system, setup.as_ref(), &mut |_, percent| {
                        progress.lock().unwrap_or_else(|e| e.into_inner()).0 = u64::from(percent);
                    });
                }
                let path = image.path.ok_or("this system is not on this PC yet")?;
                if image.iso {
                    let vm = NewVm { name, vcpus, ram_mib: ram, kernel, disk_mib, shared_dirs: shares, net };
                    return manager.create_from_iso(vm, &path, screen);
                }
                if on_disk {
                    manager.create_rootfs_disk_vm(&name, vcpus, ram, kernel, &path, disk_mib, mode, shares, net)
                } else {
                    let cmdline = CMDLINE.into();
                    manager.create(&name, vcpus, ram, kernel, Some(path), cmdline, disk_mib, mode, shares, net)
                }
            });
            *result.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome.map(|_| ()));
        });
        self.creating = Some(creation);
    }

    pub(crate) fn vm_creation_failed(&mut self, error: String) {
        if let Some(form) = &mut self.vm_form {
            form.error = Some(error);
        }
    }

    pub(crate) fn delete_vm(&mut self, key: &str) -> Result<(), String> {
        let (Some(name), Some(manager)) = (vm_name(key), &self.vm_store) else { return Ok(()) };
        manager.delete(name)
    }

    // ----- Terminal windows -----------------------------------------------------------

    pub(crate) fn open_terminal(&mut self, key: &str) -> Task<Message> {
        if let Some((&id, _)) = self.terminals.iter().find(|(_, w)| w.device == key) {
            return window::gain_focus(id);
        }
        let (cols, rows) = (80, 24);
        let area = terminal_view::area(cols, rows);
        let (id, open) = window::open(window::Settings {
            size: Size::new(area.width, area.height + BAR),
            icon: look::window_icon(),
            min_size: Some(Size::new(320.0, 200.0)),
            position: window::Position::Centered,
            ..Default::default()
        });
        let terminal = TerminalWindow {
            device: key.into(),
            picture: Picture::default(),
            seen_seq: 0,
            back: 0,
            drawn_back: 0,
            size: (cols, rows),
        };
        self.terminals.insert(id, terminal);
        if let Some(host) = self.hosts.get(key) {
            host.send(Command::Console(true));
        }
        open.discard()
    }

    pub(crate) fn terminal_resized(&mut self, id: window::Id, size: Size) {
        if let Some(w) = self.terminals.get_mut(&id) {
            w.size = terminal_view::grid(Size::new(size.width, size.height - BAR));
        }
    }

    /// Show what the consoles have printed since the last time.
    pub(crate) fn update_terminals(&mut self) {
        for w in self.terminals.values_mut() {
            let Some(host) = self.hosts.get(&w.device) else { continue };
            let mut state = host.state();
            if state.terminal_size != w.size {
                state.terminal_size = w.size;
                if let Some(terminal) = &mut state.terminal {
                    terminal.resize(w.size.0, w.size.1);
                }
                state.terminal_seq += 1;
            }
            let Some(terminal) = &state.terminal else { continue };
            w.back = w.back.min(terminal.history_len());
            if (state.terminal_seq, w.back) != (w.seen_seq, w.drawn_back) {
                (w.seen_seq, w.drawn_back) = (state.terminal_seq, w.back);
                w.picture = terminal.picture(w.back);
            }
        }
    }

    pub(crate) fn follow_terminals(&mut self, key: &str) {
        for w in self.terminals.values_mut().filter(|w| w.device == key) {
            w.seen_seq = 0;
        }
    }

    pub(crate) fn scroll_terminal(&mut self, id: window::Id, delta: mouse::ScrollDelta) {
        let Some(w) = self.terminals.get_mut(&id) else { return };
        let lines = match delta {
            mouse::ScrollDelta::Lines { y, .. } => y * 3.0,
            mouse::ScrollDelta::Pixels { y, .. } => y / 18.0,
        };
        w.back = w.back.saturating_add_signed(lines.round() as isize);
    }

    /// Send bytes made by the terminal, which knows the modes the program has set.
    fn type_into(&mut self, id: window::Id, bytes: impl FnOnce(&crate::terminal::Terminal) -> Option<Vec<u8>>) {
        let Some(w) = self.terminals.get_mut(&id) else { return };
        let Some(host) = self.hosts.get(&w.device) else { return };
        let state = host.state();
        let (Some(terminal), Some(console)) = (&state.terminal, state.console.clone()) else { return };
        let bytes = bytes(terminal);
        drop(state);
        if let Some(bytes) = bytes.filter(|b| !b.is_empty()) {
            w.back = 0;
            // A lost connection shows up in the thread that reads the output.
            let _ = console.send(&bytes);
        }
    }

    pub(crate) fn paste_into_terminal(&mut self, id: window::Id, content: &str) {
        self.type_into(id, |t| Some(t.paste(content)));
    }

    pub(crate) fn terminal_key(&mut self, id: window::Id, event: keyboard::Event) -> Task<Message> {
        use keyboard::key::Named;
        let keyboard::Event::KeyPressed { key, modified_key, physical_key, modifiers, text, .. } = event else {
            return Task::none();
        };
        let named = |n| key == keyboard::Key::Named(n);
        let paste = (modifiers.control() && !modifiers.alt() && key.to_latin(physical_key) == Some('v'))
            || (modifiers.shift() && named(Named::Insert));
        if paste {
            return iced::clipboard::read().map(move |content| Message::ClipboardRead(id, content));
        }
        if modifiers.shift() && (named(Named::PageUp) || named(Named::PageDown)) {
            if let Some(w) = self.terminals.get_mut(&id) {
                let page = w.size.1.saturating_sub(1) as isize;
                w.back = w.back.saturating_add_signed(if named(Named::PageUp) { page } else { -page });
            }
            return Task::none();
        }
        // The number pad has names for its keys even when it types digits.
        let key = if text.is_some() && !matches!(modified_key, keyboard::Key::Named(_)) { modified_key } else { key };
        self.type_into(id, |t| t.key(&key, physical_key, modifiers, text.as_deref()));
        Task::none()
    }

    pub(crate) fn terminal_view<'a>(&'a self, id: window::Id, w: &'a TerminalWindow) -> Element<'a, Message> {
        let status = self.status_of(&w.device);
        let screen: Element<'a, Message> = if w.picture.lines.is_empty() {
            let label = match &status {
                Status::Failed(e) => format!("Start failed:\n{e}"),
                Status::Running => "Connecting…".into(),
                other => other.label().to_string(),
            };
            container(text(label))
                .center(Length::Fill)
                .style(look::black_area)
                .into()
        } else {
            let version = w.seen_seq.wrapping_mul(31).wrapping_add(w.drawn_back as u64);
            TerminalView::new(&w.picture, version, Message::TerminalCopied, Message::TerminalPaste(id)).into()
        };
        let hint = if w.back > 0 {
            format!("{} lines back", w.back)
        } else {
            "Drag to copy · Ctrl+V or right-click to paste · Wheel to scroll back".into()
        };
        let mut bar = row![
            text(status.label().to_string()).size(12),
            space().width(Length::Fill),
            text(hint).size(12).style(look::silver),
        ]
        .spacing(10)
        .align_y(Alignment::Center);
        if !status.is_live() {
            let start = button(text("Start").size(12)).padding([2, 10]).style(look::main_button).on_press(Message::Start(w.device.clone()));
            bar = bar.push(start);
        }
        column![screen, container(bar).padding([0, 10]).center_y(BAR).style(look::black_area)].into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_systems_are_found() {
        let dir = std::env::temp_dir().join(format!("ordovm-gui-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for file in ["mine-initrd.cpio.gz", "ubuntu-initrd.cpio.gz", "disk.img"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let found: Vec<_> = images(&dir).into_iter().map(|i| (i.name, i.to_disk, i.path.is_some())).collect();
        std::fs::remove_dir_all(&dir).unwrap();
        let system = |id| ordovm_image::find_catalog_entry(id).unwrap().display_name.to_string();
        assert_eq!(found[0], (system("ubuntu-24"), true, true));
        assert_eq!(found[1], (system("ubuntu-26"), true, false));
        assert_eq!(found[found.len() - 2], ("mine".into(), false, true));
        assert!(["debian-13", "fedora-45"].iter().all(|id| found.contains(&(system(id), true, false))));
        // What can be downloaded is offered on a new PC as well.
        let new = images(&dir);
        assert!(new.len() == found.len() - 1 && new.iter().all(|i| i.path.is_none() && i.catalog.is_some() != i.iso));
    }
}
