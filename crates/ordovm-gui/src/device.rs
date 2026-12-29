//! The window of an Android device: its screen, a black bar with keys and tools, and next to
//! it, when asked for, what agents do or the log of the system.

use ordovm_proto::AndroidKey;
use iced::widget::{button, column, container, image, mouse_area, row, space, text};
use iced::{Alignment, Element, Length, Size, mouse, window};

use crate::host::{HostState, Status};
use crate::look::{self, Icon};
use crate::{App, DeviceWindow, Message, SCREEN_MAX_H, SCREEN_MAX_W, SideTab, clock, util};

const TOOLS: f32 = 68.0;
const PANEL: f32 = 320.0;
/// The line with messages at the bottom.
const LINE: f32 = 28.0;
/// The tools need this much.
const MIN_HEIGHT: f32 = 592.0;

/// Size of the window for a device screen.
pub(crate) fn window_size((width, height): (u32, u32), panel: bool) -> Size {
    let (w, h) = util::display_size(width, height, SCREEN_MAX_W, SCREEN_MAX_H);
    Size::new(w + TOOLS + if panel { PANEL } else { 0.0 }, h.max(MIN_HEIGHT) + LINE)
}

impl App {
    pub(crate) fn device_view<'a>(&'a self, id: window::Id, w: &'a DeviceWindow) -> Element<'a, Message> {
        let status = self.status_of(&w.device);
        let host = self.hosts.get(&w.device);
        let screen = container(self.device_screen(id, w, &status)).center(Length::Fill).style(look::black_area);
        let mut content = row![screen, self.device_tools(id, w, &status)].height(Length::Fill);
        let mut line = row![text(status.label().to_string())].spacing(12).align_y(Alignment::Center);
        if let Some(host) = host {
            let state = host.state();
            if let Some(tab) = w.tab {
                let page = match tab {
                    SideTab::Activity => activity(&state),
                    SideTab::Logcat => log(id, &state, status == Status::Running),
                };
                content = content.push(container(page).padding(14).width(PANEL).height(Length::Fill));
            }
            if let Some(message) = &state.message {
                line = line.push(text(message.clone()).wrapping(text::Wrapping::None).style(look::silver));
            } else if status == Status::Running {
                line = line.push(text("Right-click goes back, a dropped .apk is installed").style(look::silver));
            }
            line = line.push(space::horizontal());
            if status == Status::Running && state.live_fps >= 1.0 {
                line = line.push(text(format!("{:.0} pictures/s", state.live_fps)).style(look::silver));
            }
        }
        let line = container(line).padding([0, 10]).width(Length::Fill).center_y(LINE).style(look::black_area).clip(true);
        column![content, line].into()
    }

    fn device_screen<'a>(&'a self, id: window::Id, w: &'a DeviceWindow, status: &Status) -> Element<'a, Message> {
        let (width, height) = util::display_size(w.device_size.0, w.device_size.1, SCREEN_MAX_W, SCREEN_MAX_H);
        if let Some(handle) = w.image.as_ref().filter(|_| *status == Status::Running) {
            let picture = image(handle.clone()).width(width).height(height).filter_method(image::FilterMethod::Linear);
            return mouse_area(picture)
                .on_enter(Message::ScreenEnter(id))
                .on_exit(Message::ScreenExit(id))
                .on_move(move |p| Message::ScreenMoved(id, p))
                .on_press(Message::ScreenPressed(id))
                .on_release(Message::ScreenReleased(id))
                .on_right_press(Message::DeviceKey(id, AndroidKey::Back))
                .interaction(mouse::Interaction::Pointer)
                .into();
        }
        let words = match status {
            Status::Failed(e) => format!("Start failed:\n{e}"),
            Status::Running => "Waiting for the screen…".into(),
            other => other.label().to_string(),
        };
        let mut content = column![look::icon(Icon::Logo, 56.0, look::ORANGE), text(words).center()];
        if !status.is_live() {
            let start = button(look::labelled(Icon::Play, "Start", look::BLACK)).padding([8, 14]).style(look::main_button);
            content = content.push(start.on_press(Message::Start(w.device.clone())));
        }
        container(content.spacing(16).align_x(Alignment::Center)).center_x(width).center_y(height).padding(12).into()
    }

    fn device_tools<'a>(&'a self, id: window::Id, w: &DeviceWindow, status: &Status) -> Element<'a, Message> {
        let running = *status == Status::Running;
        let tool = |what, name, message| look::side_tool(what, name, false, Some(message).filter(|_| running));
        let key = |what, name, key| tool(what, name, Message::DeviceKey(id, key));
        let side = |what, name, tab| look::side_tool(what, name, w.tab == Some(tab), Some(Message::SwitchTab(id, tab)));
        let tools = column![
            key(Icon::Back, "Back", AndroidKey::Back),
            key(Icon::Circle, "Home", AndroidKey::Home),
            key(Icon::Square, "Recents", AndroidKey::AppSwitch),
            key(Icon::VolumeUp, "Louder", AndroidKey::VolumeUp),
            key(Icon::VolumeDown, "Quieter", AndroidKey::VolumeDown),
            key(Icon::Power, "Power", AndroidKey::Power),
            tool(Icon::Rotate, "Rotate", Message::DeviceRotate(id)),
            tool(Icon::Camera, "Picture", Message::SaveScreenshot(id)),
            tool(Icon::Install, "Install app", Message::InstallApk(id)),
        ];
        let resettable = self.spec(&w.device).is_some_and(|s| s.ai_testing);
        let tools = tools
            .push(resettable.then(|| tool(Icon::Reset, "Reset", Message::DeviceReset(id))))
            .push(space::vertical())
            .push(side(Icon::Spark, "Agents", SideTab::Activity))
            .push(side(Icon::List, "Log", SideTab::Logcat));
        container(tools).padding([4, 4]).width(TOOLS).height(Length::Fill).style(look::coal_area).into()
    }
}

fn activity<'a>(state: &HostState) -> Element<'a, Message> {
    let mut lines = column![].spacing(4).width(Length::Fill);
    if state.activity.is_empty() {
        lines = lines.push(text("No AI agent has used this device yet.").size(12).style(look::grey));
    }
    for e in state.activity.iter().rev().take(80) {
        let line = text(format!("{}  {}", clock(e.at_unix_ms), e.summary)).size(12);
        lines = lines.push(if e.ok { line } else { line.color(look::RED) });
    }
    column![text("What agents did").font(look::BOLD), look::scroll(lines)].spacing(10).into()
}

fn log<'a>(id: window::Id, state: &HostState, running: bool) -> Element<'a, Message> {
    let refresh = button(text("Refresh").size(12)).style(look::plain_button);
    let title = row![
        text("Log").font(look::BOLD),
        space::horizontal(),
        refresh.on_press_maybe(running.then_some(Message::RefreshLogcat(id))),
    ];
    let count = format!(
        "{} lines, {} crashes, {} apps not answering",
        state.logcat_lines.len(),
        state.logcat_crashes,
        state.logcat_anrs
    );
    let mut lines = column![].spacing(2).width(Length::Fill);
    for l in state.logcat_lines.iter().rev() {
        let bad = [" E ", " F ", "FATAL", "ANR in"].iter().any(|mark| l.contains(mark));
        let line = text(l.clone()).size(11).wrapping(text::Wrapping::WordOrGlyph);
        lines = lines.push(if bad { line.color(look::RED) } else { line });
    }
    column![title.align_y(Alignment::Center), text(count).size(12).style(look::grey), look::scroll(lines)]
        .spacing(10)
        .into()
}
