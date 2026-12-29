//! The window of the installer. A setup file is this program with the other files behind it;
//! the installed program removes OrdoVM when it is started with `--uninstall`.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use iced::widget::{Column, button, column, container, row, space, text, toggler};
use iced::{Alignment, Element, Length, Size, Task, window};
use ordovm_lab::LabClient;
use ordovm_setup::{Options, Places, Removed};

use crate::look::{self, Icon, icon};
use crate::ready::{Ready, ReadyMessage, in_background};

/// `None`: this is neither a setup file nor asked to remove OrdoVM.
pub fn run(args: &[String]) -> Option<iced::Result> {
    let program = std::env::current_exe().ok()?;
    let uninstall = args.iter().any(|a| a == "--uninstall");
    if !uninstall && !ordovm_setup::package::is_setup(&program) {
        if let Some(dir) = program.parent() {
            ordovm_setup::clear_replaced(dir);
        }
        return None;
    }
    if args.iter().any(|a| a == "--quiet") {
        let result = if uninstall { quiet_uninstall(&program) } else { quiet_install(&program, args) };
        if let Err(e) = result {
            eprintln!("OrdoVM setup: {e}");
            std::process::exit(1);
        }
        return Some(Ok(()));
    }
    let settings = window::Settings {
        size: Size::new(560.0, 500.0),
        icon: look::window_icon(),
        resizable: false,
        position: window::Position::Centered,
        ..Default::default()
    };
    let start = move || SetupWindow::new(program.clone(), uninstall);
    let app = iced::application(start, SetupWindow::update, SetupWindow::view);
    Some(app.title("OrdoVM Setup").settings(look::settings()).theme(|_: &SetupWindow| look::theme()).window(settings).run())
}

/// `--folder=…` and `--data=…` choose the folders; `--no-shortcuts` and `--no-path` leave out
/// what they say. Machines are not turned off without asking: then this fails.
fn quiet_install(setup: &Path, args: &[String]) -> io::Result<()> {
    let places = Places::of_user()?;
    let mut options = Options::suggested(&places)?;
    let has = |what: &str| args.iter().any(|a| a == what);
    let value = |what: &str| args.iter().find_map(|a| a.strip_prefix(what)).map(PathBuf::from);
    if let Some(folder) = value("--folder=") {
        options.data_folder = ordovm_vmm::paths::chosen_data_dir(&folder).unwrap_or(options.data_folder);
        options.folder = folder;
    }
    options.data_folder = value("--data=").unwrap_or(options.data_folder);
    if has("--no-shortcuts") {
        (options.start_menu, options.desktop) = (false, false);
    }
    options.command &= !has("--no-path");
    end_lab(&options.data_folder, false)?;
    ordovm_setup::install(&std::fs::read(setup)?, &options, &places).map(drop)
}

fn quiet_uninstall(program: &Path) -> io::Result<()> {
    let removed = remove(program, false)?;
    // Whoever started this may wait for the helper, too.
    ordovm_setup::finish_after_exit(&removed, Duration::from_secs(20))
}

fn remove(program: &Path, turn_off: bool) -> io::Result<Removed> {
    let dir = program.parent().ok_or_else(|| io::Error::other("this program has no folder"))?;
    end_lab(&ordovm_vmm::paths::data_dir(), turn_off)?;
    ordovm_setup::uninstall(dir, &Places::of_user()?)
}

/// Names of the machines that run now.
fn running(data_folder: &Path) -> Vec<String> {
    let view = LabClient::connect(&data_folder.join("android")).and_then(|lab| lab.view());
    let machines = view.map(|v| v.devices.into_iter().chain(v.vms)).into_iter().flatten();
    machines
        .filter(|m| crate::host::Status::of(m).is_live())
        .map(|m| ordovm_lab::linux::vm_name(&m.name).unwrap_or(&m.name).to_string())
        .collect()
}

/// End the background service, which is a part of the version that goes.
fn end_lab(data_folder: &Path, turn_off_machines: bool) -> io::Result<()> {
    let lab_dir = data_folder.join("android");
    let Ok(lab) = LabClient::connect(&lab_dir) else { return Ok(()) };
    let machines = running(data_folder);
    if !turn_off_machines && !machines.is_empty() {
        return Err(io::Error::other(format!("turn off the machines first: {}", machines.join(", "))));
    }
    lab.shut_down().map_err(|e| io::Error::other(e.to_string()))?;
    for _ in 0..600 {
        if LabClient::connect(&lab_dir).is_err() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::other("the machines did not turn off within a minute"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Page {
    Install,
    Uninstall,
    /// What is being done.
    Working(&'static str),
    Installed(PathBuf),
    Removed(Removed),
    Failed(String),
}

pub struct SetupWindow {
    /// The setup file, or the installed program.
    program: PathBuf,
    pub page: Page,
    pub options: Options,
    /// An older version is there: its folders stay.
    pub update: bool,
    pub running: Vec<String>,
    pub ready: Ready,
}

#[derive(Debug, Clone)]
pub enum SetupMessage {
    Desktop(bool),
    Command(bool),
    ChooseDataFolder,
    DataFolder(Option<PathBuf>),
    Install,
    Installed(Result<PathBuf, String>),
    Uninstall,
    Removed(Result<Removed, String>),
    Ready(ReadyMessage),
    Open,
    Close,
}

impl SetupWindow {
    fn new(program: PathBuf, uninstall: bool) -> Self {
        let places = Places::of_user();
        let update = places.as_ref().is_ok_and(|p| p.installed().is_some());
        let options = places.and_then(|p| Options::suggested(&p));
        let page = match &options {
            Err(e) => Page::Failed(e.to_string()),
            Ok(_) if uninstall => Page::Uninstall,
            Ok(_) => Page::Install,
        };
        let options = options.unwrap_or_else(|_| Options {
            folder: PathBuf::new(),
            data_folder: ordovm_vmm::paths::data_dir(),
            start_menu: true,
            desktop: true,
            command: true,
        });
        let running = running(&options.data_folder);
        Self { program, page, options, update, running, ready: Ready::check() }
    }

    /// With everything given, for tests.
    #[cfg(test)]
    pub fn at(page: Page, options: Options, ready: Ready) -> Self {
        Self { program: PathBuf::new(), page, options, update: false, running: Vec::new(), ready }
    }

    pub fn update(&mut self, message: SetupMessage) -> Task<SetupMessage> {
        match message {
            SetupMessage::Desktop(on) => self.options.desktop = on,
            SetupMessage::Command(on) => self.options.command = on,
            SetupMessage::ChooseDataFolder => {
                let dialog = rfd::AsyncFileDialog::new().set_title("Where should the machines be kept?");
                return Task::perform(dialog.pick_folder(), |f| {
                    SetupMessage::DataFolder(f.map(|f| f.path().to_path_buf()))
                });
            }
            SetupMessage::DataFolder(Some(folder)) => {
                // Machines get a folder of their own, not a place among other files.
                let own = folder.file_name().is_some_and(|n| n.eq_ignore_ascii_case("OrdoVM"));
                self.options.data_folder = if own || folder.join("android").is_dir() { folder } else { folder.join("OrdoVM") };
                self.running = running(&self.options.data_folder);
            }
            SetupMessage::DataFolder(None) => {}
            SetupMessage::Install => {
                self.page = Page::Working("Installing OrdoVM…");
                let (setup, options) = (self.program.clone(), self.options.clone());
                let work = move || {
                    end_lab(&options.data_folder, true)?;
                    ordovm_setup::install(&std::fs::read(setup)?, &options, &Places::of_user()?)
                };
                return in_background(move || work().map_err(|e| e.to_string()), SetupMessage::Installed);
            }
            SetupMessage::Installed(result) => {
                self.page = result.map_or_else(Page::Failed, Page::Installed);
            }
            SetupMessage::Uninstall => {
                self.page = Page::Working("Removing OrdoVM…");
                let program = self.program.clone();
                return in_background(move || remove(&program, true).map_err(|e| e.to_string()), SetupMessage::Removed);
            }
            SetupMessage::Removed(result) => {
                if let Ok(removed) = &result {
                    // The rest goes when this window, or whatever else uses it, is closed.
                    let _ = ordovm_setup::finish_after_exit(removed, Duration::from_secs(24 * 60 * 60));
                }
                self.page = result.map_or_else(Page::Failed, Page::Removed);
            }
            SetupMessage::Ready(message) => return self.ready.update(message).map(SetupMessage::Ready),
            SetupMessage::Open => {
                if let Page::Installed(program) = &self.page
                    && let Err(e) = std::process::Command::new(program).spawn()
                {
                    self.page = Page::Failed(format!("OrdoVM is installed, but did not start: {e}"));
                    return Task::none();
                }
                return iced::exit();
            }
            SetupMessage::Close => return iced::exit(),
        }
        Task::none()
    }

    pub fn view(&self) -> Element<'_, SetupMessage> {
        let head = row![
            icon(Icon::Logo, 40.0, look::ORANGE),
            text("OrdoVM").size(28).font(look::BOLD),
            space::horizontal(),
            text(concat!("Version ", env!("CARGO_PKG_VERSION"))).size(13).style(look::silver),
        ];
        let head = container(head.spacing(14).align_y(Alignment::Center)).padding([18, 28]).style(look::black_area);
        let body = container(self.body().spacing(16)).padding([22, 28]).height(Length::Fill);
        let buttons = container(self.buttons().spacing(8)).padding([16, 28]).align_right(Length::Fill);
        column![head.width(Length::Fill), body, look::thin(), buttons].into()
    }

    fn body(&self) -> Column<'_, SetupMessage> {
        let title = |words| text(words).size(20).font(look::BOLD);
        let grey = |words: String| text(words).size(13).style(look::grey);
        let missing = || self.ready.view().map(|v| v.map(SetupMessage::Ready));
        match &self.page {
            Page::Install => {
                let switch = |on, label| toggler(on).label(label).text_size(14).style(look::switch);
                let folder = |label, path: &Path| {
                    let path = text(path.display().to_string()).size(13).width(Length::Fill);
                    row![text(label).size(13).width(84).style(look::grey), path].spacing(8).align_y(Alignment::Center)
                };
                let mut machines = folder("Machines", &self.options.data_folder);
                if !self.update {
                    let change = button(text("Change…").size(13)).padding([4, 12]).style(look::plain_button);
                    machines = machines.push(change.on_press(SetupMessage::ChooseDataFolder));
                }
                let folders = column![folder("Program", &self.options.folder), machines].spacing(8);
                column![
                    title(if self.update { "Update OrdoVM" } else { "Install OrdoVM" }),
                    text("Android and Linux machines on this computer. No administrator is needed."),
                    folders,
                    switch(self.options.desktop, "Shortcut on the desktop").on_toggle(SetupMessage::Desktop),
                    switch(self.options.command, "The command `ordovm` in terminals").on_toggle(SetupMessage::Command),
                ]
                .push(self.turned_off_first())
            }
            Page::Uninstall => column![
                title("Remove OrdoVM?"),
                text("The program, its shortcuts and its command are removed."),
                grey(format!("Your machines stay in {}.", self.options.data_folder.display())),
            ]
            .push(self.turned_off_first()),
            Page::Working(what) => column![title(what), grey("This takes a moment.".into())],
            Page::Installed(_) => column![title("OrdoVM is installed")].push(match self.ready.view() {
                Some(_) => missing(),
                None => Some(text("This computer is ready to run machines.").into()),
            }),
            Page::Removed(_) => column![
                title("OrdoVM is removed"),
                text("Your machines are still here. Delete this folder if you do not need them any more:"),
                text(self.options.data_folder.display().to_string()).font(look::BOLD),
            ],
            Page::Failed(e) => column![
                title("That did not work"),
                container(text(e).color(look::RED)).padding(12).width(Length::Fill).style(look::alert),
            ],
        }
    }

    fn turned_off_first(&self) -> Option<Element<'_, SetupMessage>> {
        let words = format!("These machines run now and are turned off first: {}.", self.running.join(", "));
        let alert = container(text(words).size(13)).padding(12).width(Length::Fill).style(look::alert);
        (!self.running.is_empty()).then(|| alert.into())
    }

    fn buttons(&self) -> iced::widget::Row<'_, SetupMessage> {
        let press = |label, message| button(text(label)).padding([8, 22]).on_press(message);
        let close = |label| press(label, SetupMessage::Close).style(look::plain_button);
        match &self.page {
            Page::Install => {
                let label = if self.update { "Update" } else { "Install" };
                row![press(label, SetupMessage::Install).style(look::main_button), close("Cancel")]
            }
            Page::Uninstall => {
                row![press("Remove", SetupMessage::Uninstall).style(look::danger_button), close("Cancel")]
            }
            Page::Working(_) => row![button(text("Please wait")).padding([8, 22]).style(look::plain_button)],
            Page::Installed(_) => {
                row![press("Open OrdoVM", SetupMessage::Open).style(look::main_button), close("Close")]
            }
            Page::Removed(_) | Page::Failed(_) => row![close("Close")],
        }
    }
}
