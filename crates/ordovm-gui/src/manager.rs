//! The main window: tools on top, the library of machines at the left, and a tab for the
//! home page and for each machine that was opened.

use ordovm_android::devices::DeviceSpec;
use ordovm_dev::virtio::blk::DiskMode;
use ordovm_lab::linux;
use ordovm_vmm::manager::ManagedVmSpec;
use iced::widget::{button, column, container, image, mouse_area, row, scrollable, space, text, text_input, toggler};
use iced::{Alignment, ContentFit, Element, Length, mouse};

use crate::changes::ChangeMessage;
use crate::host::Status;
use crate::look::{self, Icon, icon};
use crate::{App, Message, plural, util};

/// With less than this left on the disk, the window says so.
const LITTLE_ROOM_MIB: u64 = 1024;

/// What the page of a machine shows, whatever kind it is.
struct Machine<'a> {
    key: String,
    name: &'a str,
    kind: Icon,
    can_reset: bool,
    can_suspend: bool,
    hardware: Vec<(Icon, &'static str, String)>,
    details: Vec<(&'static str, String)>,
    /// Below everything else.
    more: Element<'a, Message>,
}

impl App {
    pub(crate) fn manager_view(&self) -> Element<'_, Message> {
        let page = if let Some(form) = &self.form {
            self.form_view(form)
        } else if let Some(form) = &self.vm_form {
            self.vm_form_view(form)
        } else {
            let selected = self.selected.as_deref();
            let machine = selected
                .and_then(|key| self.vm(key).map(|vm| self.linux_machine(vm)))
                .or_else(|| selected.and_then(|key| self.spec(key).map(|spec| self.android_machine(spec))));
            match machine {
                Some(machine) => self.machine_view(machine),
                None => self.home_view(),
            }
        };
        let mut main = column![self.tabs(), container(page).padding(24).width(Length::Fill).height(Length::Fill)];
        if let Some(notice) = &self.notice {
            let hide = button(text("×").size(14)).padding([0, 8]).style(button::text).on_press(Message::HideNotice);
            let line = row![text(notice).size(12), space::horizontal(), hide].align_y(Alignment::Center);
            main = main.push(look::thin()).push(container(line).padding([4, 12]));
        }
        if let Some(left) = self.disk_left.filter(|&left| left < LITTLE_ROOM_MIB) {
            let line = format!("The disk of this PC is almost full ({left} MB free). Machines stand still when they find no room for what they write; they go on when there is some again.");
            main = main.push(look::thin()).push(container(text(line).size(12)).padding([4, 12]));
        }
        column![self.tools(), row![self.library(), main].height(Length::Fill)].into()
    }

    /// The black bar on top. Its tools are for the machine that is selected.
    fn tools(&self) -> Element<'_, Message> {
        let key = self.selected.clone().filter(|_| self.form.is_none() && self.vm_form.is_none());
        let status = key.as_deref().map(|k| self.status_of(k));
        let live = status.as_ref().is_some_and(Status::is_live);
        let can_reset = status == Some(Status::Running) && key.as_deref().and_then(|k| self.spec(k)).is_some_and(|s| s.ai_testing);
        let suspended = key.as_ref().is_some_and(|k| self.is_suspended(k));
        let can_suspend = status == Some(Status::Running) && key.as_deref().is_some_and(|k| self.can_suspend(k));
        let when = |possible: bool, message: fn(String) -> Message| key.clone().filter(|_| possible).map(message);
        let name = row![icon(Icon::Logo, 24.0, look::ORANGE), text("OrdoVM").size(17).font(look::BOLD)].spacing(10);
        let tools = row![
            container(name.align_y(Alignment::Center)).width(LIBRARY - 12.0),
            look::tool(Icon::Home, "Home", Some(Message::Home)),
            look::gap(),
            look::tool(Icon::Play, if suspended { "Resume this machine" } else { "Start this machine" }, when(!live, Message::Start)),
            look::tool(Icon::Pause, "Suspend: go on later from here", when(can_suspend, Message::Suspend)),
            look::tool(Icon::Stop, "Stop this machine", when(live && !status.as_ref().is_some_and(ends), Message::Stop)),
            look::tool(Icon::Reset, "Back to the start state", when(can_reset, Message::Reset)),
            look::tool(Icon::Window, "Show its screen", when(live, Message::OpenWindow)),
            look::gap(),
            look::tool(Icon::Settings, "Change its settings", when(!live && !suspended, Message::EditDevice)),
            look::tool(Icon::Trash, "Delete this machine", when(!live, Message::Delete)),
        ];
        let bar = container(tools.spacing(2).align_y(Alignment::Center));
        bar.padding([6, 12]).width(Length::Fill).style(look::black_area).into()
    }

    /// Whether a start goes on where the machine was, or tries to: that may have failed before.
    fn is_suspended(&self, key: &str) -> bool {
        match self.status_of(key) {
            Status::Suspended => true,
            Status::Failed(_) => self.suspended.contains(key),
            _ => false,
        }
    }

    /// Machines that forget their changes anyway cannot be suspended.
    fn can_suspend(&self, key: &str) -> bool {
        match self.vm(key) {
            Some(vm) => vm.disk_path.is_none() || vm.disk_mode != DiskMode::CopyOnWrite,
            None => self.spec(key).is_some_and(|spec| !spec.ai_testing),
        }
    }

    fn library(&self) -> Element<'_, Message> {
        let heading = |label| container(text(label).size(12).style(look::silver)).padding([4, 8]);
        let wanted = self.search.trim().to_lowercase();
        let matches = |name: &str| name.to_lowercase().contains(&wanted);

        let mut list = column![heading("Android")].spacing(2);
        for d in self.devices.iter().filter(|d| matches(&d.name)) {
            list = list.push(self.library_entry(d.name.clone(), &d.name, Icon::Phone));
        }
        if self.devices.is_empty() {
            list = list.push(container(text("No devices yet.").size(13).style(look::silver)).padding([4, 8]));
        }
        list = list.push(space().height(10)).push(heading("Linux"));
        for vm in self.vms.iter().filter(|vm| matches(&vm.name)) {
            list = list.push(self.library_entry(linux::key(&vm.name), &vm.name, Icon::Terminal));
        }
        if self.vms.is_empty() {
            list = list.push(container(text("No VMs yet.").size(13).style(look::silver)).padding([4, 8]));
        }

        let search = text_input("Search", &self.search).on_input(Message::Search).size(13).padding([6, 10]);
        let new = button(container(text("+ New").size(14).font(look::BOLD)).center_x(Length::Fill));
        let library = column![
            text("Library").size(14).font(look::BOLD),
            search.style(look::search_field),
            scrollable(list).height(Length::Fill),
            new.width(Length::Fill).style(look::main_button).on_press(Message::Home),
        ];
        container(library.spacing(10)).padding(12).width(LIBRARY).height(Length::Fill).style(look::black_area).into()
    }

    fn library_entry<'a>(&self, key: String, name: &'a str, kind: Icon) -> Element<'a, Message> {
        let status = self.status_of(&key);
        let selected = self.selected.as_deref() == Some(&key);
        let colour = if status.is_live() { look::ORANGE } else { look::SILVER };
        let words = column![text(name).size(14), text(status.label().to_string()).size(11).style(look::silver)];
        button(row![icon(kind, 20.0, colour), words].spacing(10).align_y(Alignment::Center))
            .width(Length::Fill)
            .padding([6, 8])
            .style(look::library_button(selected))
            .on_press(Message::Select(key))
            .into()
    }

    fn tabs(&self) -> Element<'_, Message> {
        let busy = self.form.is_some() || self.vm_form.is_some();
        let tab = |kind, name, open: bool, message, close: Option<Message>| {
            let colour = if open { look::ORANGE } else { look::GREY };
            let mut content = row![icon(kind, 15.0, colour), text(name).size(13)].spacing(8).align_y(Alignment::Center);
            if let Some(close) = close {
                content = content.push(button(text("×").size(13)).padding([0, 4]).style(button::text).on_press(close));
            }
            button(content).padding([8, 14]).style(look::tab_button(open)).on_press(message)
        };
        let mut tabs = row![tab(Icon::Home, "Home", self.selected.is_none() && !busy, Message::Home, None)];
        for key in &self.tabs {
            let (kind, name) = match self.vm(key) {
                Some(vm) => (Icon::Terminal, vm.name.as_str()),
                None => (Icon::Phone, key.as_str()),
            };
            let open = self.selected.as_ref() == Some(key) && !busy;
            tabs = tabs.push(tab(kind, name, open, Message::Select(key.clone()), Some(Message::CloseTab(key.clone()))));
        }
        let scroll = scrollable::Direction::Horizontal(scrollable::Scrollbar::hidden());
        let tabs = scrollable(tabs).direction(scroll).width(Length::Fill);
        container(tabs).width(Length::Fill).style(look::tab_area).into()
    }

    fn home_view(&self) -> Element<'_, Message> {
        let tile = |kind, title, about, message: Option<Message>| {
            let colour = if message.is_some() { look::ORANGE } else { look::SILVER };
            let words = column![text(title).size(16).font(look::BOLD), text(about).size(12).center().style(look::grey)];
            let content = column![icon(kind, 44.0, colour), words.spacing(4).align_x(Alignment::Center)];
            button(container(content.spacing(16).align_x(Alignment::Center)).center(Length::Fill))
                .width(210)
                .height(170)
                .style(look::tile_button)
                .on_press_maybe(message)
        };
        let vms = self.vm_store.is_some().then_some(Message::NewVm);
        let running = self.hosts.values().filter(|h| h.status().is_live()).count();
        let total = self.devices.len() + self.vms.len();
        let content = column![
            row![icon(Icon::Logo, 46.0, look::ORANGE), text("OrdoVM").size(34).font(look::BOLD)]
                .spacing(14)
                .align_y(Alignment::Center),
            text("Android and Linux machines on this computer").style(look::grey),
            space().height(6),
            row![
                tile(Icon::Phone, "New Android", "A phone or a tablet", Some(Message::NewDevice)),
                tile(Icon::Terminal, "New Linux", "A computer with a terminal", vms),
            ]
            .spacing(16),
            text(format!("{}, {running} running", plural(total as u32, "machine"))).size(12).style(look::grey),
        ]
        .push(self.ready.view().map(|v| container(v.map(Message::Ready)).max_width(436)));
        container(content.spacing(14).align_x(Alignment::Center)).center(Length::Fill).into()
    }

    // ----- The page of a machine ------------------------------------------------------

    fn machine_view<'a>(&'a self, machine: Machine<'a>) -> Element<'a, Message> {
        let Machine { key, name, kind, can_reset, can_suspend, hardware, details, more } = machine;
        let status = self.status_of(&key);
        let suspended = self.is_suspended(&key);
        let colour = if status.is_live() { look::ORANGE } else { look::BLACK };
        let title = row![
            icon(kind, 30.0, colour),
            text(name).size(26).font(look::BOLD),
            space::horizontal(),
            text(status.label().to_string()).size(14).color(if status.is_live() { look::ORANGE_DARK } else { look::GREY }),
        ];

        let press = |what, label, style: fn(&iced::Theme, button::Status) -> button::Style, message: Option<Message>| {
            let enabled = message.is_some();
            let colour = match label {
                "Stop" if enabled => iced::Color::WHITE,
                _ if enabled => look::BLACK,
                _ => look::SILVER,
            };
            button(look::labelled(what, label, colour)).padding([8, 14]).style(style).on_press_maybe(message)
        };
        let actions = if status.is_live() {
            let stop = (!ends(&status)).then(|| Message::Stop(key.clone()));
            let suspend = (status == Status::Running).then(|| Message::Suspend(key.clone()));
            let reset = (status == Status::Running).then(|| Message::Reset(key.clone()));
            row![
                press(Icon::Window, "Open", look::main_button, Some(Message::OpenWindow(key.clone()))),
                press(Icon::Stop, "Stop", look::black_button, stop),
            ]
            .push(can_suspend.then(|| press(Icon::Pause, "Suspend", look::plain_button, suspend)))
            .push(can_reset.then(|| press(Icon::Reset, "Reset", look::plain_button, reset)))
        } else if suspended {
            row![
                press(Icon::Play, "Resume", look::main_button, Some(Message::Start(key.clone()))),
                press(Icon::Reset, "Discard state", look::plain_button, Some(Message::Discard(key.clone()))),
                press(Icon::Trash, "Delete", look::plain_button, Some(Message::Delete(key.clone()))),
            ]
        } else {
            let when = |message| Some(message).filter(|_| !self.changes.is_busy(&key));
            row![
                press(Icon::Play, "Start", look::main_button, when(Message::Start(key.clone()))),
                press(Icon::Settings, "Settings", look::plain_button, when(Message::EditDevice(key.clone()))),
                press(Icon::Copy, "Clone", look::plain_button, when(Message::Changes(ChangeMessage::Clone(key.clone())))),
                press(Icon::Trash, "Delete", look::plain_button, when(Message::Delete(key.clone()))),
            ]
        };

        let mut page = column![title.spacing(12).align_y(Alignment::Center), actions.spacing(8)].push(self.changes_view(&key));
        if let Status::Failed(e) = &status {
            let mistake = text(format!("Start failed: {e}")).color(look::RED);
            page = page.push(container(mistake).padding(12).width(Length::Fill).style(look::alert));
        }
        if self.confirm_delete.as_ref() == Some(&key) {
            let question = format!("Delete `{name}` and its disk? This cannot be undone.");
            page = page.push(confirm(question, "Delete it", Message::ConfirmDelete(key.clone())));
        }
        if suspended && self.confirm_discard.as_ref() == Some(&key) {
            let question = format!("Start `{name}` anew next time? What was not saved inside is lost, as after a power cut.");
            page = page.push(confirm(question, "Discard it", Message::ConfirmDiscard(key.clone())));
        }

        let heading = |label| column![text(label).size(14).font(look::BOLD), look::thin()].spacing(6);
        let mut left = column![heading("Hardware")].spacing(12);
        for (what, label, value) in hardware {
            let words = row![text(label).size(14).width(92).style(look::grey), text(value).size(14)];
            left = left.push(row![icon(what, 18.0, look::BLACK), words.spacing(8)].spacing(10).align_y(Alignment::Center));
        }
        let mut right = column![self.preview(&key, kind, &status), heading("Details")].spacing(12).width(PREVIEW);
        for (label, value) in details {
            let value = text(value).size(12).wrapping(text::Wrapping::WordOrGlyph).width(Length::Fill);
            right = right.push(row![text(label).size(12).width(84).style(look::grey), value].spacing(8));
        }
        let page = page.push(row![left.width(Length::Fill), right].spacing(28)).push(self.points_view(&key)).push(more);
        look::scroll(page.spacing(18))
    }

    /// The last picture of the screen; a click starts the machine or shows its window.
    fn preview<'a>(&'a self, key: &str, kind: Icon, status: &Status) -> Element<'a, Message> {
        let picture = self.previews.get(key).map(|(_, picture)| picture);
        let content: Element<'a, Message> = match picture {
            Some(picture) if status.is_live() => {
                image(picture.clone()).width(Length::Fill).height(Length::Fill).content_fit(ContentFit::Contain).into()
            }
            _ => {
                let what = if status.is_live() { kind } else { Icon::Play };
                let words = match status {
                    Status::Suspended => "Click to resume",
                    live if live.is_live() => "Click to open",
                    _ => "Click to start",
                };
                column![icon(what, 40.0, look::ORANGE), text(words).size(12).style(look::silver)]
                    .spacing(12)
                    .align_x(Alignment::Center)
                    .into()
            }
        };
        let message = if status.is_live() { Message::OpenWindow(key.into()) } else { Message::Start(key.into()) };
        let screen = container(content).center_x(PREVIEW).center_y(PREVIEW * 0.6).padding(8).style(look::dark_screen);
        mouse_area(screen).on_press(message).interaction(mouse::Interaction::Pointer).into()
    }

    fn android_machine<'a>(&'a self, spec: &'a DeviceSpec) -> Machine<'a> {
        let host = self.hosts.get(&spec.name);
        let graphics = if spec.host_graphics { "This PC's graphics card" } else { "Drawn by the processor" };
        let network = match spec.adb_port {
            0 => "Internet".into(),
            port => format!("Internet, adb on 127.0.0.1:{port}"),
        };
        let memory = util::host_memory_estimate_mib(spec.ram_mib, spec.ai_testing, spec.host_graphics);
        let mut details = vec![
            ("System", "Android 12".into()),
            ("On this PC", format!("about {} of memory", util::gib(memory))),
        ];
        if let Some(ms) = host.and_then(|h| h.state().boot_ms) {
            details.push(("Started in", format!("{:.1} s", ms as f64 / 1000.0)));
        }
        details.push(("Stored in", self.store.disk_path(&spec.name).display().to_string()));
        let mut hardware = vec![
            (Icon::Memory, "Memory", util::gib(spec.ram_mib)),
            (Icon::Processor, "Processors", spec.vcpus.to_string()),
            (Icon::Display, "Screen", format!("{} x {}", spec.width, spec.height)),
            (Icon::Graphics, "Graphics", graphics.into()),
            (Icon::Disk, "Disk", disk_of(self.store.disk_size(&spec.name), if spec.ai_testing { "every start is fresh" } else { "changes stay" })),
            (Icon::Network, "Network", network),
        ];
        if let Some(folder) = &spec.pc_folder {
            hardware.push((Icon::Folder, "Folder", folder_line(&folder.path, "PC", folder.read_only)));
        }
        Machine {
            key: spec.name.clone(),
            name: &spec.name,
            kind: Icon::Phone,
            can_reset: spec.ai_testing,
            can_suspend: self.can_suspend(&spec.name),
            hardware,
            details,
            more: self.agents_view(spec),
        }
    }

    /// For people who let AI agents or scripts use the device; closed until asked for.
    fn agents_view<'a>(&'a self, spec: &'a DeviceSpec) -> Element<'a, Message> {
        let arrow = if self.agents_open { "▾" } else { "▸" };
        let title = row![icon(Icon::Spark, 18.0, look::BLACK), text("AI agents and testing").size(14), text(arrow).size(14)];
        let title = button(title.spacing(10).align_y(Alignment::Center)).padding([6, 0]).style(button::text);
        let title = title.on_press(Message::ToggleAgents);
        if !self.agents_open {
            return column![look::thin(), title].spacing(6).into();
        }
        let name = &spec.name;
        let live = self.status_of(name).is_live();
        let fixed = live || self.is_suspended(name);
        let testing = toggler(spec.ai_testing)
            .label("Testing mode: every start is the same, and Reset undoes all changes")
            .text_size(13)
            .on_toggle_maybe((!fixed).then(|| move |on| Message::SetAiTesting(name.clone(), on)))
            .style(look::switch);
        let mut body = column![look::thin(), title, testing].spacing(10);
        if !live && self.store.has_quickboot(name) {
            let forget = button(text("Forget the saved start").size(13)).style(look::plain_button);
            let about = text("It makes starting take seconds; the next start makes a new one.").size(12).style(look::grey);
            let forget = forget.on_press(Message::ClearQuickBoot(name.clone()));
            body = body.push(row![forget, about].spacing(10).align_y(Alignment::Center));
        }
        let api = self.hosts.get(name).and_then(|h| h.state().api.clone());
        body.push(match api {
            Some(api) => {
                let copy = |label, message| button(text(label).size(13)).style(look::plain_button).on_press(message);
                Element::from(
                    row![
                        copy("Copy MCP config", Message::CopyMcpConfig),
                        copy("Copy token", Message::CopyToken(api.token)),
                        text(api.url).size(12).style(look::grey),
                    ]
                    .spacing(10)
                    .align_y(Alignment::Center),
                )
            }
            None => text("Agents can connect while the device runs.").size(12).style(look::grey).into(),
        })
        .into()
    }

    fn linux_machine<'a>(&'a self, vm: &'a ManagedVmSpec) -> Machine<'a> {
        let key = linux::key(&vm.name);
        let system = match (vm.root_on_disk || vm.installed, &vm.initrd) {
            (true, _) => "changes stay",
            (false, Some(_)) => "the system runs from memory, fresh after every start",
            (false, None) => "no system",
        };
        let mut hardware = vec![
            (Icon::Memory, "Memory", util::gib(vm.ram_mib)),
            (Icon::Processor, "Processors", vm.vcpus.to_string()),
            (Icon::Disk, "Disk", disk_of(self.vm_store.as_ref().and_then(|store| store.disk_size(vm)), system)),
        ];
        if let Some(d) = vm.desktop {
            hardware.push((Icon::Display, "Screen", format!("{} x {}", d.width, d.height)));
            let graphics = if d.host_graphics { "This PC's graphics card" } else { "Drawn by the processor" };
            hardware.push((Icon::Graphics, "Graphics", graphics.into()));
        }
        for share in &vm.shared_dirs {
            hardware.push((Icon::Folder, "Folder", folder_line(&share.host_path, "/mnt/host", share.read_only)));
        }
        if let Some(name) = vm.iso.as_ref().and_then(|iso| iso.file_name()) {
            hardware.push((Icon::Install, "ISO file", name.to_string_lossy().into_owned()));
        }
        for p in &vm.net_sim.port_forwards {
            hardware.push((Icon::Network, "Port", format!("127.0.0.1:{} to {} inside", p.host_port, p.guest_port)));
        }
        let mut details = vec![("System", "Linux".into())];
        if let Some(ms) = self.hosts.get(&key).and_then(|h| h.state().boot_ms) {
            details.push(("Started in", format!("{:.1} s", ms as f64 / 1000.0)));
        }
        if let Some(disk) = &vm.disk_path {
            details.push(("Stored in", disk.display().to_string()));
        }
        let command = format!("For scripts and agents: ordovm agent --to {key} shell \"…\"");
        let more = column![look::thin(), text(command).size(12).style(look::grey)].spacing(10).into();
        let can_suspend = self.can_suspend(&key);
        Machine { key, name: &vm.name, kind: Icon::Terminal, can_reset: false, can_suspend, hardware, details, more }
    }
}

const LIBRARY: f32 = 236.0;
const PREVIEW: f32 = 290.0;

fn folder_line(path: &std::path::Path, place: &str, read_only: bool) -> String {
    format!("{} ({place}{})", path.display(), if read_only { ", read-only" } else { "" })
}

/// The size of a disk, and what becomes of its content.
fn disk_of(bytes: Option<u64>, about: &str) -> String {
    match bytes {
        Some(bytes) => format!("{}, {about}", util::gib((bytes >> 20) as usize)),
        None => about[..1].to_uppercase() + &about[1..],
    }
}

/// Whether a machine is about to be gone.
fn ends(status: &Status) -> bool {
    matches!(status, Status::Stopping | Status::Suspending)
}

fn confirm<'a>(question: String, yes: &'a str, message: Message) -> Element<'a, Message> {
    let question = row![
        text(question).size(14).width(Length::Fill),
        button(text("Keep it").size(14)).style(look::plain_button).on_press(Message::CancelDelete),
        button(text(yes).size(14)).style(look::danger_button).on_press(message),
    ];
    container(question.spacing(8).align_y(Alignment::Center)).padding(12).style(look::alert).into()
}
