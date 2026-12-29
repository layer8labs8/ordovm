//! The window with the graphical desktop of a Linux VM: its screen, with this computer's mouse
//! and keyboard in it, and a line with tools below.

use std::time::{Duration, Instant};

use iced::advanced::image::{FilterMethod, Image, Renderer as _};
use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{Tree, tree};
use iced::advanced::{Clipboard, Renderer as _, Shell, Widget};
use iced::keyboard::key::{Code, Physical};
use iced::widget::{button, column, container, image, row, space, text};
use iced::{Alignment, Element, Event, Length, Point, Rectangle, Size, Task, Theme, keyboard, mouse, window};
use ordovm_lab::watch::Input;

use crate::host::{Command, Cursor, Status};
use crate::look::{self, Icon};
use crate::{App, Message, PREVIEW_AGE, SCREEN_MAX_H, SCREEN_MAX_W, session, util};

/// Height of the line below the screen.
const BAR: f32 = 30.0;
/// Of this computer's screen, for the frame of the window and the taskbar.
const AROUND: Size = Size::new(24.0, 96.0);

pub struct DesktopWindow {
    pub device: String,
    pub picture: Option<image::Handle>,
    pub size: (u32, u32),
    cursor: Option<Cursor>,
    seen_seq: u64,
    pub full_screen: bool,
    room: Size,
    /// Pixels of this computer's screen in one unit of `room`.
    scale: f32,
    /// Since when the desktop may have another size than the window.
    resized: Option<Instant>,
    focused: bool,
    /// The text that is copied on both sides.
    shared: Option<String>,
    /// Without an agent inside, the desktop is only told what room it has.
    has_agent: bool,
}

impl DesktopWindow {
    /// Pixels of this computer's screen for one of the desktop, in each direction: one, or more on
    /// a screen whose pixels are too small to be used one by one.
    fn magnified(&self) -> f32 {
        self.scale.floor().max(1.0)
    }

    #[cfg(test)]
    pub fn shared(&self) -> Option<&str> {
        self.shared.as_deref()
    }

    /// Its machine does not know yet how large it is.
    pub fn is_resized(&self) -> bool {
        self.resized.is_some() && self.picture.is_some()
    }

    /// The size of the desktop that fills the window.
    fn wanted_size(&self) -> (u32, u32) {
        let bar = if self.full_screen { 0.0 } else { BAR };
        let pixels = |length: f32| ((length * self.scale + 0.01) / self.magnified()).max(0.0) as u32;
        session::possible_size((pixels(self.room.width), pixels(self.room.height - bar)))
    }
}

/// A window that is being resized gets one size at its end.
const RESIZED: Duration = Duration::from_millis(300);

impl App {
    pub(crate) fn open_desktop(&mut self, key: &str, size: (u32, u32)) -> Task<Message> {
        if let Some((&id, _)) = self.desktops.iter().find(|(_, w)| w.device == key) {
            return window::gain_focus(id);
        }
        let (width, height) = util::display_size(size.0, size.1, SCREEN_MAX_W, SCREEN_MAX_H);
        let (id, open) = window::open(window::Settings {
            size: Size::new(width, height + BAR),
            icon: look::window_icon(),
            min_size: Some(Size::new(400.0, 280.0)),
            position: window::Position::Centered,
            ..Default::default()
        });
        let device = key.into();
        let desktop = DesktopWindow {
            device,
            picture: None,
            size,
            cursor: None,
            seen_seq: 0,
            full_screen: false,
            room: Size::new(width, height + BAR),
            scale: 1.0,
            resized: None,
            focused: true,
            shared: None,
            has_agent: self.vm(key).is_none_or(|vm| !vm.installed),
        };
        self.desktops.insert(id, desktop);
        if let Some(host) = self.hosts.get(key) {
            host.send(Command::Frames(true));
        }
        open.then(|id| {
            let scale = window::scale_factor(id).map(move |scale| Message::DesktopScale(id, scale));
            scale.chain(window::monitor_size(id).map(move |monitor| Message::DesktopMonitor(id, monitor)))
        })
    }

    /// Shows the desktop pixel by pixel, or as much of its size as this computer's screen has room for.
    pub(crate) fn fit_desktop(&self, id: window::Id, monitor: Option<Size>) -> Task<Message> {
        let (Some(w), Some(monitor)) = (self.desktops.get(&id), monitor) else { return Task::none() };
        let room = Size::new(monitor.width - AROUND.width, monitor.height - AROUND.height - BAR);
        if room.width < 400.0 || room.height < 280.0 {
            return Task::none();
        }
        let unit = w.magnified() / w.scale;
        let (width, height) = ((w.size.0 as f32 * unit).min(room.width), (w.size.1 as f32 * unit).min(room.height));
        let place = Point::new((monitor.width - width) / 2.0, ((room.height - height) / 2.0).max(0.0));
        Task::batch([window::resize(id, Size::new(width, height + BAR)), window::move_to(id, place)])
    }

    pub(crate) fn toggle_full_screen(&mut self, id: window::Id) -> Task<Message> {
        let Some(w) = self.desktops.get_mut(&id) else { return Task::none() };
        w.full_screen = !w.full_screen;
        window::set_mode(id, if w.full_screen { window::Mode::Fullscreen } else { window::Mode::Windowed })
    }

    pub(crate) fn desktop_resized(&mut self, id: window::Id, size: Size) {
        if let Some(w) = self.desktops.get_mut(&id).filter(|_| size.width > 0.0 && size.height > 0.0) {
            (w.room, w.resized) = (size, Some(Instant::now()));
        }
    }

    pub(crate) fn desktop_scaled(&mut self, id: window::Id, scale: f32) {
        if let Some(w) = self.desktops.get_mut(&id).filter(|_| scale > 0.0) {
            (w.scale, w.resized) = (scale, Some(Instant::now()));
        }
    }

    fn shares_clipboard(&self, id: window::Id) -> bool {
        let vm = self.desktops.get(&id).and_then(|w| self.vm(&w.device));
        vm.and_then(|vm| vm.desktop).is_some_and(|d| d.shared_clipboard)
    }

    /// Copied text goes in when the window is entered, and comes out when it is left.
    pub(crate) fn desktop_focus(&mut self, id: window::Id, focused: bool) -> Task<Message> {
        let Some(w) = self.desktops.get_mut(&id) else { return Task::none() };
        w.focused = focused;
        if !self.shares_clipboard(id) {
            return Task::none();
        }
        if focused {
            return iced::clipboard::read().map(move |text| Message::DesktopCopied(id, text));
        }
        self.send_to_window(id, Command::ReadCopied);
        Task::none()
    }

    pub(crate) fn copied_outside(&mut self, id: window::Id, text: Option<String>) {
        let Some(text) = text.and_then(|text| session::to_share(&text)) else { return };
        let Some(w) = self.desktops.get_mut(&id) else { return };
        if w.picture.is_some() && w.shared.as_ref() != Some(&text) {
            w.shared = Some(text.clone());
            self.send_to_window(id, Command::CopyIn(text));
        }
    }

    pub(crate) fn update_desktops(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        for (&id, w) in &mut self.desktops {
            let Some(host) = self.hosts.get(&w.device) else {
                w.picture = None;
                continue;
            };
            let mut state = host.state();
            let started = w.picture.is_none();
            w.cursor.clone_from(&state.cursor);
            if state.frame_seq != w.seen_seq {
                w.seen_seq = state.frame_seq;
                w.picture.clone_from(&state.frame_handle);
                if state.frame_size.0 > 0 && state.frame_size.1 > 0 {
                    w.size = state.frame_size;
                }
                let old = self.previews.get(&w.device).is_none_or(|(at, _)| at.elapsed() >= PREVIEW_AGE);
                if let Some(picture) = w.picture.clone().filter(|_| old) {
                    self.previews.insert(w.device.clone(), (Instant::now(), picture));
                }
            }
            if !state.status.as_ref().is_some_and(Status::is_live) {
                w.picture = None;
            }
            if let Some(text) = state.copied.take().filter(|text| w.shared.as_ref() != Some(text)) {
                tasks.push(iced::clipboard::write(session::for_this_computer(&text)));
                w.shared = Some(text);
            }
            if w.picture.is_none() {
                continue;
            }
            if started {
                (w.resized, w.shared) = (Some(Instant::now()), None);
                if w.focused {
                    tasks.push(Task::done(Message::Focus(id, true)));
                }
            }
            if w.resized.is_some_and(|since| since.elapsed() >= RESIZED) {
                w.resized = None;
                let touch = state.touch.clone();
                drop(state);
                let (width, height) = w.wanted_size();
                if (width, height) != w.size {
                    match touch.filter(|_| !w.has_agent) {
                        Some(touch) => touch.send(Input::Room { width: width as i32, height: height as i32 }),
                        None => host.send(Command::DesktopSize((width, height))),
                    }
                }
            }
        }
        Task::batch(tasks)
    }

    pub(crate) fn desktop_view<'a>(&'a self, id: window::Id, w: &'a DesktopWindow) -> Element<'a, Message> {
        let status = self.status_of(&w.device);
        let host = self.hosts.get(&w.device);
        let running = status == Status::Running;
        let screen: Element<'a, Message> = match w.picture.as_ref().filter(|_| running) {
            Some(picture) => {
                let touch = host.and_then(|h| h.touch());
                let send = move |input| {
                    if let Some(touch) = &touch {
                        touch.send(input);
                    }
                };
                let unit = w.magnified() / w.scale;
                DesktopView::new(picture, w.size, unit, w.cursor.as_ref(), send, Message::FullScreen(id)).into()
            }
            None => {
                let words = match &status {
                    Status::Failed(e) => format!("Start failed:\n{e}"),
                    Status::Running => "The desktop is starting…".into(),
                    other => other.label().to_string(),
                };
                let content = column![look::icon(Icon::Logo, 56.0, look::ORANGE), text(words).center()];
                let start = button(look::labelled(Icon::Play, "Start", look::BLACK)).padding([8, 14]).style(look::main_button);
                let start = (!status.is_live()).then(|| start.on_press(Message::Start(w.device.clone())));
                let content = content.push(start).spacing(16).align_x(Alignment::Center);
                container(content).center(Length::Fill).style(look::black_area).into()
            }
        };
        if w.full_screen {
            return screen;
        }
        let message = host.and_then(|h| h.state().message.clone());
        let tool = |label, message| {
            let label = text(label).size(12).wrapping(text::Wrapping::None);
            button(label).padding([3, 10]).style(look::bar_button).on_press(message)
        };
        let words = message.unwrap_or_else(|| status.label().to_string());
        let mut bar = row![text(words).size(12).wrapping(text::Wrapping::None), space::horizontal()];
        if running {
            let paste = (!self.shares_clipboard(id)).then(|| tool("Type what is copied", Message::DesktopPaste(id)));
            bar = bar
                .push(paste)
                .push(tool("Save picture", Message::SaveScreenshot(id)))
                .push(tool("Text console", Message::OpenConsole(w.device.clone())))
                .push(tool("Full screen (F11)", Message::FullScreen(id)));
        }
        let bar = container(bar.spacing(6).align_y(Alignment::Center));
        column![screen, bar.padding([0, 10]).center_y(BAR).style(look::black_area).clip(true)].into()
    }
}

#[derive(Default)]
struct State {
    /// Where the mouse is on the desktop.
    at: Option<(i32, i32)>,
    /// Buttons that went down on the desktop, and are followed outside of it as well.
    held: Vec<u16>,
    /// Parts of steps of the wheel that are left, to the right and up.
    wheel: (f32, f32),
}

/// The screen pixel by pixel if it has the size of the window, else as large as fits.
struct DesktopView<'a, Message> {
    picture: &'a image::Handle,
    size: (u32, u32),
    /// What one of its pixels measures if the screen has the size of the window.
    unit: f32,
    cursor: Option<&'a Cursor>,
    send: Box<dyn Fn(Input) + 'a>,
    on_full_screen: Message,
}

impl<'a, Message> DesktopView<'a, Message> {
    fn new(
        picture: &'a image::Handle,
        size: (u32, u32),
        unit: f32,
        cursor: Option<&'a Cursor>,
        send: impl Fn(Input) + 'a,
        on_full_screen: Message,
    ) -> Self {
        Self { picture, size, unit, cursor, send: Box::new(send), on_full_screen }
    }

    /// Where the screen is drawn, and how much larger than it is.
    fn place(&self, bounds: Rectangle) -> (Rectangle, f32) {
        let (width, height) = (self.size.0.max(1) as f32, self.size.1.max(1) as f32);
        let missing = Size::new(bounds.width - width * self.unit, bounds.height - height * self.unit);
        if missing.width.abs() < 2.0 && missing.height.abs() < 2.0 {
            return (Rectangle::new(bounds.position(), Size::new(width * self.unit, height * self.unit)), self.unit);
        }
        let scale = (bounds.width / width).min(bounds.height / height);
        let size = Size::new((width * scale).round(), (height * scale).round());
        let left = ((bounds.width - size.width) / 2.0).floor();
        let top = ((bounds.height - size.height) / 2.0).floor();
        (Rectangle::new(Point::new(bounds.x + left, bounds.y + top), size), scale)
    }

    fn pixel(&self, screen: Rectangle, p: Point) -> (i32, i32) {
        let index = |v: f32, len: f32, count: u32| ((v / len * count as f32).floor() as i32).clamp(0, count as i32 - 1);
        (index(p.x - screen.x, screen.width, self.size.0), index(p.y - screen.y, screen.height, self.size.1))
    }
}

impl<Message: Clone> Widget<Message, Theme, iced::Renderer> for DesktopView<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(&mut self, _: &mut Tree, _: &iced::Renderer, limits: &layout::Limits) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn draw(
        &self,
        _: &Tree,
        renderer: &mut iced::Renderer,
        _: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        mouse: mouse::Cursor,
        _: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let (screen, scale) = self.place(bounds);
        if screen != bounds {
            renderer.fill_quad(renderer::Quad { bounds, ..Default::default() }, look::BLACK);
        }
        let filter = if scale == self.unit { FilterMethod::Nearest } else { FilterMethod::Linear };
        renderer.draw_image(Image::new(self.picture.clone()).filter_method(filter), screen, screen);
        // The system inside draws no pointer: this one is where the mouse is, without any delay.
        let (Some(cursor), Some(p)) = (self.cursor, mouse.position_over(screen)) else { return };
        let corner = Point::new(p.x - cursor.hot.0 as f32 * scale, p.y - cursor.hot.1 as f32 * scale);
        let size = Size::new(cursor.size.0 as f32 * scale, cursor.size.1 as f32 * scale);
        renderer.with_layer(screen, |renderer| {
            let picture = Image::new(cursor.picture.clone()).filter_method(filter);
            renderer.draw_image(picture, Rectangle::new(corner, size), screen);
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        mouse: mouse::Cursor,
        _: &iced::Renderer,
        _: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _: &Rectangle,
    ) {
        let (screen, _) = self.place(layout.bounds());
        let state: &mut State = tree.state.downcast_mut();
        match event {
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                shell.request_redraw();
                let position = if state.held.is_empty() { mouse.position_over(screen) } else { mouse.position() };
                let at = position.map(|p| self.pixel(screen, p));
                if let Some((x, y)) = at.filter(|_| at != state.at) {
                    (self.send)(Input::Pointer { x, y });
                }
                state.at = at;
            }
            Event::Mouse(mouse::Event::CursorLeft) => shell.request_redraw(),
            Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                let (Some(p), Some(code)) = (mouse.position_over(screen), button_code(*button)) else { return };
                let (x, y) = self.pixel(screen, p);
                (self.send)(Input::Pointer { x, y });
                (self.send)(Input::Press { code, down: true });
                (state.at, state.held) = (Some((x, y)), [&state.held[..], &[code]].concat());
                shell.capture_event();
            }
            Event::Mouse(mouse::Event::ButtonReleased(button)) => {
                let Some(code) = button_code(*button).filter(|code| state.held.contains(code)) else { return };
                state.held.retain(|held| *held != code);
                (self.send)(Input::Press { code, down: false });
                shell.capture_event();
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) if mouse.is_over(screen) => {
                let (right, up) = match *delta {
                    mouse::ScrollDelta::Lines { x, y } => (x, y),
                    mouse::ScrollDelta::Pixels { x, y } => (x / 40.0, y / 40.0),
                };
                state.wheel = (state.wheel.0 - right, state.wheel.1 + up);
                let (right, up) = (state.wheel.0.trunc(), state.wheel.1.trunc());
                state.wheel = (state.wheel.0 - right, state.wheel.1 - up);
                if (right, up) != (0.0, 0.0) {
                    (self.send)(Input::Wheel { right: right as i32, up: up as i32 });
                }
                shell.capture_event();
            }
            Event::Keyboard(keyboard::Event::KeyPressed { physical_key, repeat, .. }) => {
                shell.capture_event();
                // The system inside repeats held keys by itself.
                match physical_key {
                    _ if *repeat => {}
                    Physical::Code(Code::F11) => shell.publish(self.on_full_screen.clone()),
                    key => {
                        if let Some(code) = key_code(*key) {
                            (self.send)(Input::Press { code, down: true });
                        }
                    }
                }
            }
            Event::Keyboard(keyboard::Event::KeyReleased { physical_key, .. }) => {
                shell.capture_event();
                if let Some(code) = key_code(*physical_key).filter(|_| *physical_key != Physical::Code(Code::F11)) {
                    (self.send)(Input::Press { code, down: false });
                }
            }
            // Whatever is let go from now on is not seen here.
            Event::Window(window::Event::Unfocused) => {
                *state = State::default();
                (self.send)(Input::ReleaseAll);
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        _: &Tree,
        layout: Layout<'_>,
        mouse: mouse::Cursor,
        _: &Rectangle,
        _: &iced::Renderer,
    ) -> mouse::Interaction {
        let (screen, _) = self.place(layout.bounds());
        if self.cursor.is_some() && mouse.is_over(screen) { mouse::Interaction::Hidden } else { mouse::Interaction::None }
    }
}

impl<'a, Message: Clone + 'a> From<DesktopView<'a, Message>> for Element<'a, Message> {
    fn from(view: DesktopView<'a, Message>) -> Self {
        Element::new(view)
    }
}

/// The Linux input event code of a mouse button.
fn button_code(button: mouse::Button) -> Option<u16> {
    Some(match button {
        mouse::Button::Left => 0x110,
        mouse::Button::Right => 0x111,
        mouse::Button::Middle => 0x112,
        mouse::Button::Back => 0x113,
        mouse::Button::Forward => 0x114,
        mouse::Button::Other(_) => return None,
    })
}

/// The Linux input event code of a key: of its place on the keyboard, whatever is printed on it.
fn key_code(key: Physical) -> Option<u16> {
    let Physical::Code(code) = key else { return None };
    Some(match code {
        Code::Escape => 1,
        Code::Digit1 => 2,
        Code::Digit2 => 3,
        Code::Digit3 => 4,
        Code::Digit4 => 5,
        Code::Digit5 => 6,
        Code::Digit6 => 7,
        Code::Digit7 => 8,
        Code::Digit8 => 9,
        Code::Digit9 => 10,
        Code::Digit0 => 11,
        Code::Minus => 12,
        Code::Equal => 13,
        Code::Backspace => 14,
        Code::Tab => 15,
        Code::KeyQ => 16,
        Code::KeyW => 17,
        Code::KeyE => 18,
        Code::KeyR => 19,
        Code::KeyT => 20,
        Code::KeyY => 21,
        Code::KeyU => 22,
        Code::KeyI => 23,
        Code::KeyO => 24,
        Code::KeyP => 25,
        Code::BracketLeft => 26,
        Code::BracketRight => 27,
        Code::Enter => 28,
        Code::ControlLeft => 29,
        Code::KeyA => 30,
        Code::KeyS => 31,
        Code::KeyD => 32,
        Code::KeyF => 33,
        Code::KeyG => 34,
        Code::KeyH => 35,
        Code::KeyJ => 36,
        Code::KeyK => 37,
        Code::KeyL => 38,
        Code::Semicolon => 39,
        Code::Quote => 40,
        Code::Backquote => 41,
        Code::ShiftLeft => 42,
        Code::Backslash => 43,
        Code::KeyZ => 44,
        Code::KeyX => 45,
        Code::KeyC => 46,
        Code::KeyV => 47,
        Code::KeyB => 48,
        Code::KeyN => 49,
        Code::KeyM => 50,
        Code::Comma => 51,
        Code::Period => 52,
        Code::Slash => 53,
        Code::ShiftRight => 54,
        Code::NumpadMultiply => 55,
        Code::AltLeft => 56,
        Code::Space => 57,
        Code::CapsLock => 58,
        Code::F1 => 59,
        Code::F2 => 60,
        Code::F3 => 61,
        Code::F4 => 62,
        Code::F5 => 63,
        Code::F6 => 64,
        Code::F7 => 65,
        Code::F8 => 66,
        Code::F9 => 67,
        Code::F10 => 68,
        Code::NumLock => 69,
        Code::ScrollLock => 70,
        Code::Numpad7 => 71,
        Code::Numpad8 => 72,
        Code::Numpad9 => 73,
        Code::NumpadSubtract => 74,
        Code::Numpad4 => 75,
        Code::Numpad5 => 76,
        Code::Numpad6 => 77,
        Code::NumpadAdd => 78,
        Code::Numpad1 => 79,
        Code::Numpad2 => 80,
        Code::Numpad3 => 81,
        Code::Numpad0 => 82,
        Code::NumpadDecimal => 83,
        Code::IntlBackslash => 86,
        Code::F11 => 87,
        Code::F12 => 88,
        Code::IntlRo => 89,
        Code::NumpadEnter => 96,
        Code::ControlRight => 97,
        Code::NumpadDivide => 98,
        Code::PrintScreen => 99,
        Code::AltRight => 100,
        Code::Home => 102,
        Code::ArrowUp => 103,
        Code::PageUp => 104,
        Code::ArrowLeft => 105,
        Code::ArrowRight => 106,
        Code::End => 107,
        Code::ArrowDown => 108,
        Code::PageDown => 109,
        Code::Insert => 110,
        Code::Delete => 111,
        Code::NumpadEqual => 117,
        Code::Pause => 119,
        Code::NumpadComma => 121,
        Code::IntlYen => 124,
        Code::SuperLeft => 125,
        Code::SuperRight => 126,
        Code::ContextMenu => 127,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    fn key(code: Code, down: bool, repeat: bool) -> Event {
        let key = keyboard::Key::Unidentified;
        let (modified_key, physical_key) = (key.clone(), Physical::Code(code));
        let (location, modifiers) = (keyboard::Location::Standard, keyboard::Modifiers::empty());
        Event::Keyboard(match down {
            true => keyboard::Event::KeyPressed { key, modified_key, physical_key, location, modifiers, text: None, repeat },
            false => keyboard::Event::KeyReleased { key, modified_key, physical_key, location, modifiers },
        })
    }

    /// The processor draws the window: `cargo test -p ordovm-gui -- --ignored --nocapture drawn`
    #[test]
    #[ignore = "measures"]
    fn a_large_screen_is_drawn_fast() {
        use iced::advanced::renderer::Headless;
        let (width, height) = (1920u32, 1080u32);
        for scale in [1.0, 1.25] {
            let screen = Size::new((width as f32 * scale) as u32, (height as f32 * scale) as u32);
            let bounds = Rectangle::with_size(Size::new(screen.width as f32, screen.height as f32));
            let new = <iced::Renderer as Headless>::new(iced::Font::DEFAULT, iced::Pixels(16.0), None);
            let mut renderer = iced_test::futures::futures::executor::block_on(new).unwrap();
            let filter = if scale == 1.0 { FilterMethod::Nearest } else { FilterMethod::Linear };
            let mut times: Vec<_> = (0..12u8)
                .map(|n| {
                    let picture = image::Handle::from_rgba(width, height, [n * 20, n, 0, 255].repeat((width * height) as usize));
                    let begin = Instant::now();
                    renderer.reset(bounds);
                    renderer.draw_image(Image::new(picture).filter_method(filter), bounds, bounds);
                    let drawn = renderer.screenshot(screen, 1.0, look::BLACK);
                    assert_eq!(drawn.len(), (screen.width * screen.height * 4) as usize);
                    begin.elapsed()
                })
                .collect();
            times.sort();
            println!("{screen:?}: {:?}", times[6]);
            // Half of it is the way back from the picture. With room for slow or busy computers.
            assert!(cfg!(debug_assertions) || times[6].as_millis() < 150);
        }
    }

    /// A window of twice the size, with black at the left and the right.
    #[test]
    fn mouse_and_keyboard_reach_the_desktop() {
        let picture = image::Handle::from_rgba(100, 50, vec![200u8; 100 * 50 * 4]);
        let sent = RefCell::new(Vec::new());
        let view = DesktopView::new(&picture, (100, 50), 1.0, None, |input| sent.borrow_mut().push(input), "full screen");
        let mut ui = iced_test::Simulator::with_size(look::settings(), Size::new(240.0, 100.0), view);
        let to = |ui: &mut iced_test::Simulator<'_, &'static str>, x: f32, y: f32| {
            let position = Point::new(x, y);
            ui.point_at(position);
            let _ = ui.simulate([Event::Mouse(mouse::Event::CursorMoved { position })]);
        };
        let left = mouse::Button::Left;
        to(&mut ui, 10.0, 50.0); // beside the screen
        to(&mut ui, 20.0, 0.0);
        to(&mut ui, 20.4, 0.4); // the same pixel
        to(&mut ui, 121.0, 51.0);
        let _ = ui.simulate([Event::Mouse(mouse::Event::ButtonPressed(left))]);
        to(&mut ui, 239.0, 50.0); // out of the screen, but with the button held
        let _ = ui.simulate([Event::Mouse(mouse::Event::ButtonReleased(left))]);
        assert_eq!(
            sent.take(),
            [
                Input::Pointer { x: 0, y: 0 },
                Input::Pointer { x: 50, y: 25 },
                Input::Pointer { x: 50, y: 25 },
                Input::Press { code: 0x110, down: true },
                Input::Pointer { x: 99, y: 25 },
                Input::Press { code: 0x110, down: false },
            ]
        );

        to(&mut ui, 121.0, 51.0);
        sent.take();
        let half = Event::Mouse(mouse::Event::WheelScrolled { delta: mouse::ScrollDelta::Lines { x: 0.0, y: -0.5 } });
        let _ = ui.simulate([half.clone(), half]);
        let _ = ui.simulate([key(Code::KeyE, true, false), key(Code::KeyE, true, true), key(Code::KeyE, false, false)]);
        let _ = ui.simulate([key(Code::F11, true, false), key(Code::F11, false, false)]);
        let _ = ui.simulate([Event::Window(window::Event::Unfocused)]);
        assert_eq!(
            sent.take(),
            [
                Input::Wheel { right: 0, up: -1 },
                Input::Press { code: 18, down: true },
                Input::Press { code: 18, down: false },
                Input::ReleaseAll,
            ]
        );
        assert_eq!(ui.into_messages().collect::<Vec<_>>(), ["full screen"]);
    }
}
