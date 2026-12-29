//! The pages where machines are made and changed.

use ordovm_android::boot::MIN_RAM_MIB;
use ordovm_android::system::DOWNLOAD_MIB;
use ordovm_vmm::manager::MAX_RAM_MIB;
use iced::widget::{Column, button, column, container, pick_list, progress_bar, row, slider, space, text, text_input, toggler};
use iced::{Alignment, Element, Length};

use crate::linux::{self, FolderInput, FormInput, SharedFolder, VmForm};
use crate::look::{self, Icon, icon};
use crate::{App, DeviceForm, Message, screens, util};

impl App {
    pub(crate) fn form_view<'a>(&'a self, form: &'a DeviceForm) -> Element<'a, Message> {
        let max_ram = (self.host_ram_mib.saturating_sub(1024) as u32).max(1024) / 256 * 256;
        let estimate = util::host_memory_estimate_mib(form.ram_mib as usize, form.ai_testing, form.host_graphics);
        let title = match &form.editing {
            Some(_) => format!("Settings of {}", form.name),
            None => "New Android device".into(),
        };
        let mut body = page(Icon::Phone, title);
        if form.editing.is_none() {
            let name = text_input("android-1", &form.name).on_input(Message::FormName).width(WIDTH);
            body = body.push(setting(Icon::Phone, "Name", name));
        }
        let memory = slider(MIN_RAM_MIB as u32..=max_ram, form.ram_mib.min(max_ram), Message::FormRam).step(128u32);
        let port = |hint, value, message: fn(String) -> Message| text_input(hint, value).on_input(message).width(76);
        let ports = row![
            text("adb"),
            port("5555", &form.adb_port, Message::FormAdb),
            space().width(8),
            text("AI agents"),
            port("8080", &form.api_port, Message::FormApi),
        ];
        body = body
            .push(setting(Icon::Memory, "Memory", measured(memory, util::gib(form.ram_mib as usize))))
            .push(note(format!("Takes about {} of this PC's {}.", util::gib(estimate), util::gib(self.host_ram_mib))))
            .push(self.processors(form.vcpus, Message::FormVcpus))
            .push(larger_disk(form.disk_gib, form.disk_now_gib, form.disk_fixed, Message::FormDisk))
            .push(setting(Icon::Display, "Screen", pick_list(screens(), Some(form.screen), Message::FormScreen).width(WIDTH).style(look::choice)))
            .push(setting(
                Icon::Graphics,
                "Graphics",
                switch(form.host_graphics, "Use this PC's graphics card (experimental)").on_toggle(Message::FormHostGraphics),
            ))
            .push(setting(
                Icon::Reset,
                "Testing",
                switch(form.ai_testing, "Every start is fresh, and Reset undoes all changes").on_toggle(Message::FormAiTesting),
            ))
            .push(shared_folder(&form.folder, "PC, in Android's storage", Message::FormFolder))
            .push(setting(Icon::Network, "Ports", ports.spacing(8).align_y(Alignment::Center)));

        let doing = self.creating.as_ref().map(|c| format!("{}…", c.doing.lock().unwrap_or_else(|e| e.into_inner())));
        if doing.is_none() && form.editing.is_none() && !self.store.base_disk().is_file() {
            body = body.push(note(format!(
                "Android is not on this PC yet. Create downloads it once: about {DOWNLOAD_MIB} MB from Docker Hub."
            )));
        }
        self.finish(body, doing, form.error.as_deref(), form.editing.is_some(), Message::SubmitForm)
    }

    pub(crate) fn vm_form_view<'a>(&'a self, form: &'a VmForm) -> Element<'a, Message> {
        let on = |input: FormInput| Message::VmForm(input);
        let title = match &form.editing {
            Some(vm) => format!("Settings of {}", vm.name),
            None => "New Linux VM".into(),
        };
        let mut body = page(Icon::Terminal, title);
        if form.editing.is_none() {
            let name = text_input("linux-1", &form.name).on_input(move |v| on(FormInput::Name(v))).width(WIDTH);
            body = body.push(setting(Icon::Terminal, "Name", name));
            body = body.push(if form.images.is_empty() {
                let help = "There is no Linux to choose from.";
                setting(Icon::Install, "System", text(help).size(13).width(WIDTH))
            } else {
                let list = pick_list(form.images.as_slice(), form.image.clone(), move |i| on(FormInput::Image(i)));
                setting(Icon::Install, "System", list.width(WIDTH).style(look::choice))
            });
        }
        let max_ram = (self.host_ram_mib.saturating_sub(1024) as u32).clamp(1024, MAX_RAM_MIB as u32) / 128 * 128;
        let memory = slider(linux::MIN_RAM_MIB..=max_ram, form.ram_mib.min(max_ram), move |v| on(FormInput::Ram(v)));
        body = body
            .push(setting(Icon::Memory, "Memory", measured(memory.step(128u32), util::gib(form.ram_mib as usize))))
            .push(note(format!("This PC has {}.", util::gib(self.host_ram_mib))))
            .push(self.processors(form.vcpus, move |v| on(FormInput::Vcpus(v))));
        if form.editing.is_none() && form.is_installer() {
            let screen = switch(form.desktop, "A screen and a mouse, for a graphical installer");
            let size = slider(1..=128u32, form.disk_gib, move |v| on(FormInput::Disk(v)));
            body = body
                .push(setting(Icon::Disk, "Disk", measured(size, format!("{} GB", form.disk_gib))))
                .push(setting(Icon::Display, "Window", screen.on_toggle(move |v| on(FormInput::Desktop(v)))));
            if form.desktop {
                body = body.push(desktop_screen(form));
            }
            let begins = if form.desktop { "on its screen" } else { "in the terminal" };
            body = body
                .push(note(format!("The installer on this file begins {begins}. Let it use the whole disk, /dev/vda.")))
                .push(note("After that, the machine starts the system that you have installed.".into()));
        } else if form.editing.is_none() {
            let to_disk = form.image.as_ref().is_some_and(|i| i.to_disk);
            let keep = switch(form.on_disk && to_disk, "Keep what I install and change")
                .on_toggle_maybe(to_disk.then_some(move |v| on(FormInput::OnDisk(v))));
            let size = slider(1..=128u32, form.disk_gib, move |v| on(FormInput::Disk(v)));
            body = body
                .push(setting(Icon::Disk, "Disk", measured(size, format!("{} GB", form.disk_gib))))
                .push(setting(Icon::Folder, "Changes", keep))
                .push(note(match (to_disk, form.on_disk) {
                    (true, true) => "The system is on its disk.".into(),
                    (true, false) => "The system runs from memory: it is fresh after every start.".into(),
                    (false, _) => "This system runs from memory: it is fresh after every start. Its disk is /dev/vda.".into(),
                }));
            if form.on_disk && form.image.as_ref().is_some_and(|i| i.catalog.is_some()) {
                let complete = switch(form.complete, "Services, tools and a user with sudo");
                body = body.push(setting(Icon::Install, "Complete", complete.on_toggle(move |v| on(FormInput::Complete(v)))));
                if form.complete {
                    let user = text_input("user", &form.user).on_input(move |v| on(FormInput::User(v))).width(WIDTH);
                    let desktop = switch(form.desktop, "A graphical desktop with a browser");
                    body = body
                        .push(setting(Icon::Terminal, "User", user))
                        .push(setting(Icon::Display, "Desktop", desktop.on_toggle(move |v| on(FormInput::Desktop(v)))));
                }
                body = body.push(note(match (form.complete, form.desktop) {
                    (true, true) => "Downloads about 340 MB, once for this VM.".into(),
                    (true, false) => "Downloads about 100 MB, once for this VM.".into(),
                    (false, _) => "Only the bare system: you are root, and nothing runs in the background.".into(),
                }));
            }
        } else {
            if form.disk_now_gib > 0 {
                body = body.push(larger_disk(form.disk_gib, form.disk_now_gib, form.disk_fixed, move |v| on(FormInput::Disk(v))));
                if form.editing.as_ref().is_some_and(|vm| vm.installed) {
                    body = body.push(note("The system that you installed has to enlarge its partition itself.".into()));
                }
            }
            if form.desktop {
                body = body.push(desktop_screen(form));
            }
            if let Some((iso, keep)) = &form.drive {
                let name = iso.file_name().unwrap_or(iso.as_os_str()).to_string_lossy();
                let keep = switch(*keep, "Stays in its drive");
                body = body.push(setting(Icon::Install, "ISO file", keep.on_toggle(move |v| on(FormInput::KeepIso(v)))));
                body = body.push(note(name.into_owned()));
            }
        }
        body = body
            .push(shared_folder(&form.folder, "/mnt/host", move |input| on(FormInput::Folder(input))))
            .push(ports_of(form));
        let words = match (form.complete, form.desktop) {
                (true, true) => "Setting up Linux and its desktop… this takes some minutes, most of them for the download.",
                (true, false) => "Setting up Linux… this takes a minute or two.",
                (false, _) => "Preparing the disk…",
            };
        let doing = self.creating.as_ref().map(|_| words.to_string());
        self.finish(body, doing, form.error.as_deref(), form.editing.is_some(), Message::SubmitVmForm)
    }

    fn processors<'a>(&self, count: u32, message: impl Fn(u32) -> Message + 'a) -> Element<'a, Message> {
        let of = format!("{count} of {}", self.host_threads);
        setting(Icon::Processor, "Processors", measured(slider(1..=self.host_threads, count, message), of))
    }

    /// The end of a form, always in sight: what is wrong with it or happens now, and its buttons.
    fn finish<'a>(
        &self,
        body: Column<'a, Message>,
        doing: Option<String>,
        error: Option<&str>,
        edit: bool,
        submit: Message,
    ) -> Element<'a, Message> {
        let mistake = error.map(|e| container(text(e.to_string()).color(look::RED)).padding(12).style(look::alert));
        let progress = self.creating.as_ref().zip(doing).map(|(c, doing)| {
            let (done, total) = *c.progress.lock().unwrap_or_else(|e| e.into_inner());
            let bar = progress_bar(0.0..=1.0, done as f32 / total.max(1) as f32).girth(8);
            column![text(doing).size(13), bar].spacing(6).width(WIDTH)
        });
        let press = |label, message| button(text(label)).padding([8, 22]).on_press_maybe(self.creating.is_none().then_some(message));
        let buttons = row![
            press(if edit { "Save" } else { "Create" }, submit).style(look::main_button),
            press("Cancel", Message::CancelForm).style(look::plain_button),
        ];
        let end = column![look::thin()].push(mistake).push(progress).push(buttons.spacing(8));
        column![look::scroll(body), end.spacing(12)].spacing(12).into()
    }
}

/// A folder of this PC that the system inside finds at `place`.
fn shared_folder<'a>(folder: &'a SharedFolder, place: &'a str, message: impl Fn(FolderInput) -> Message + Copy + 'a) -> Element<'a, Message> {
    let on = switch(folder.on, "Share a folder of this PC").on_toggle(move |on| message(FolderInput::On(on)));
    let mut part = column![setting(Icon::Folder, "Folder", on)].spacing(8);
    if let Some(path) = folder.path.as_ref().filter(|_| folder.on) {
        let choose = button(text("Choose…").size(13)).style(look::plain_button).on_press(message(FolderInput::Choose));
        let path = text(path.display().to_string()).size(13).wrapping(text::Wrapping::WordOrGlyph).width(Length::Fill);
        let read_only = switch(folder.read_only, "It cannot be changed from inside");
        part = part
            .push(indented(row![path, choose].spacing(8).align_y(Alignment::Center)))
            .push(indented(read_only.on_toggle(move |on| message(FolderInput::ReadOnly(on)))))
            .push(note(format!("Inside it is {place}.")));
    }
    part.into()
}

/// Ports of this PC that lead into a VM.
fn ports_of(form: &VmForm) -> Element<'_, Message> {
    let on = |input| Message::VmForm(input);
    let add = button(text("Add a port").size(13)).style(look::plain_button).on_press(on(FormInput::AddPort));
    let mut part = column![setting(Icon::Network, "Ports", add)].spacing(8);
    for (i, (outside, inside)) in form.ports.iter().enumerate() {
        let port = |hint, value| text_input(hint, value).size(13).width(76);
        let remove = button(text("×").size(14)).padding([2, 8]).style(button::text).on_press(on(FormInput::RemovePort(i)));
        let line = row![
            text("127.0.0.1:").size(13),
            port("8080", outside).on_input(move |v| on(FormInput::PortOutside(i, v))),
            text("leads to port").size(13),
            port("80", inside).on_input(move |v| on(FormInput::PortInside(i, v))),
            text("inside").size(13),
            remove,
        ];
        part = part.push(indented(line.spacing(8).align_y(Alignment::Center)));
    }
    if form.ports.is_empty() {
        part = part.push(note("For programs on this PC that are to reach a server inside, such as SSH.".into()));
    }
    part.into()
}

/// Under a setting that it belongs to.
fn indented<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    row![space().width(LABEL + 18.0 + 24.0), container(content.into()).width(WIDTH)].into()
}

/// The size of a disk that there is already.
fn larger_disk<'a>(gib: u32, now: u32, fixed: bool, message: impl Fn(u32) -> Message + 'a) -> Element<'a, Message> {
    let (control, about) = if fixed {
        (text(format!("{now} GB")).into(), "It can become larger when the machine has no restore points.")
    } else {
        let size = slider(now..=now.max(LARGEST_DISK_GIB), gib, message);
        (measured(size, format!("{gib} GB")), "It can only become larger. It takes space on this PC as it fills up.")
    };
    column![setting(Icon::Disk, "Disk", control), note(about.into())].spacing(16).into()
}

fn desktop_screen(form: &VmForm) -> Element<'_, Message> {
    let list = pick_list(linux::SCREENS, Some(form.screen), |s| Message::VmForm(FormInput::Screen(s)));
    let share = switch(form.shared_clipboard, "Copied text is shared with this PC");
    let share = share.on_toggle(|on| Message::VmForm(FormInput::SharedClipboard(on)));
    let card = switch(form.host_graphics, "Use this PC's graphics card, for 3D and videos");
    let card = card.on_toggle(|on| Message::VmForm(FormInput::HostGraphics(on)));
    let screen = column![
        setting(Icon::Display, "Screen", list.width(WIDTH).style(look::choice)),
        note("The size it starts with; its window gives it its own.".into()),
        setting(Icon::Graphics, "Graphics", card),
    ];
    // That is work of the agent inside.
    let share = (!form.is_installer()).then(|| setting(Icon::List, "Copying", share));
    screen.push(share).spacing(16).into()
}

const LARGEST_DISK_GIB: u32 = 256;
/// Width of what is changed.
const WIDTH: f32 = 420.0;
const LABEL: f32 = 104.0;

fn page<'a>(kind: Icon, title: String) -> Column<'a, Message> {
    let title = row![icon(kind, 30.0, look::ORANGE), text(title).size(24).font(look::BOLD)];
    column![title.spacing(12).align_y(Alignment::Center), look::thin()].spacing(16)
}

fn setting<'a>(what: Icon, label: &'a str, control: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    row![icon(what, 18.0, look::BLACK), text(label).width(LABEL), control.into()]
        .spacing(12)
        .align_y(Alignment::Center)
        .into()
}

/// A slider and what it stands at.
fn measured<'a>(slider: impl Into<Element<'a, Message>>, value: String) -> Element<'a, Message> {
    let value = text(value).font(look::BOLD).width(72).align_x(Alignment::End);
    row![slider.into(), value].spacing(12).width(WIDTH).align_y(Alignment::Center).into()
}

/// Below the setting it is about.
fn note<'a>(words: String) -> Element<'a, Message> {
    let words = text(words).size(12).style(look::grey);
    row![space().width(LABEL + 18.0 + 24.0), words].width(Length::Fill).into()
}

fn switch<'a>(on: bool, label: &'a str) -> iced::widget::Toggler<'a, Message> {
    toggler(on).label(label).text_size(14).style(look::switch)
}
