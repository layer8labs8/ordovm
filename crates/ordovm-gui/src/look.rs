//! How OrdoVM looks: orange, black and white, and icons drawn here.

use std::cell::RefCell;
use std::collections::HashMap;

use iced::theme::Palette;
use iced::widget::{button, column, container, image, pick_list, row, rule, scrollable, text, text_input, toggler, tooltip};
use iced::{Alignment, Background, Border, Color, Element, Font, Length, Theme, font};
use tiny_skia::{FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

pub const ORANGE: Color = Color::from_rgb8(0xF9, 0x73, 0x16);
/// Orange that can be read on white.
pub const ORANGE_DARK: Color = Color::from_rgb8(0xC2, 0x4E, 0x00);
const ORANGE_LIGHT: Color = Color::from_rgb8(0xFF, 0x8F, 0x3F);
pub const BLACK: Color = Color::from_rgb8(0x14, 0x14, 0x14);
/// Fields and marked lines on black.
const COAL: Color = Color::from_rgb8(0x2A, 0x2A, 0x2A);
/// What the pointer is over, on black.
const SOOT: Color = Color::from_rgb8(0x3D, 0x3D, 0x3D);
/// What is there but cannot be used on black.
const ASH: Color = Color::from_rgb8(0x66, 0x66, 0x66);
/// Less important text on black.
pub const SILVER: Color = Color::from_rgb8(0xA6, 0xA6, 0xA6);
/// Less important text on white.
pub const GREY: Color = Color::from_rgb8(0x6B, 0x6B, 0x6B);
const LINE: Color = Color::from_rgb8(0xDC, 0xDC, 0xDC);
const MIST: Color = Color::from_rgb8(0xF4, 0xF4, 0xF4);
pub const RED: Color = Color::from_rgb8(0xC6, 0x28, 0x28);

pub fn theme() -> Theme {
    Theme::custom(
        "OrdoVM",
        Palette {
            background: Color::WHITE,
            text: BLACK,
            primary: ORANGE,
            success: ORANGE,
            warning: ORANGE_LIGHT,
            danger: RED,
        },
    )
}

/// The font of the system's own windows. Where it is missing, the default one is taken.
pub const FONT: Font = if cfg!(windows) { Font::with_name("Segoe UI") } else { Font::DEFAULT };
pub const BOLD: Font = Font { weight: font::Weight::Bold, ..FONT };

// ----- Buttons ------------------------------------------------------------------------

fn button_style(background: Option<Color>, text_color: Color, border: Color) -> button::Style {
    button::Style {
        background: background.map(Background::Color),
        text_color,
        border: Border { color: border, width: 1.0, radius: 5.0.into() },
        ..button::Style::default()
    }
}

/// The one thing to do here.
pub fn main_button(_: &Theme, status: button::Status) -> button::Style {
    match status {
        button::Status::Hovered => button_style(Some(ORANGE_LIGHT), BLACK, ORANGE_LIGHT),
        button::Status::Disabled => button_style(Some(LINE), GREY, LINE),
        _ => button_style(Some(ORANGE), BLACK, ORANGE),
    }
}

pub fn plain_button(_: &Theme, status: button::Status) -> button::Style {
    match status {
        button::Status::Hovered => button_style(Some(MIST), BLACK, BLACK),
        button::Status::Pressed => button_style(Some(LINE), BLACK, BLACK),
        button::Status::Disabled => button_style(None, SILVER, LINE),
        button::Status::Active => button_style(Some(Color::WHITE), BLACK, SILVER),
    }
}

pub fn black_button(_: &Theme, status: button::Status) -> button::Style {
    match status {
        button::Status::Hovered => button_style(Some(COAL), Color::WHITE, COAL),
        button::Status::Disabled => button_style(Some(LINE), GREY, LINE),
        _ => button_style(Some(BLACK), Color::WHITE, BLACK),
    }
}

pub fn danger_button(_: &Theme, _: button::Status) -> button::Style {
    button_style(Some(RED), Color::WHITE, RED)
}

/// Buttons in the black bars.
pub fn bar_button(_: &Theme, status: button::Status) -> button::Style {
    let none = Color::TRANSPARENT;
    match status {
        button::Status::Hovered | button::Status::Pressed => button_style(Some(SOOT), Color::WHITE, none),
        button::Status::Disabled => button_style(None, ASH, none),
        button::Status::Active => button_style(None, Color::WHITE, none),
    }
}

/// A line of the library, orange at its left if it is the selected one.
pub fn library_button(selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme, status| {
        let mut style = bar_button(theme, status);
        if selected {
            style.background = Some(COAL.into());
        }
        style
    }
}

pub fn tab_button(open: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let background = match (open, status) {
            (true, _) => Color::WHITE,
            (_, button::Status::Hovered) => MIST,
            _ => LINE,
        };
        let style = button_style(Some(background), if open { BLACK } else { GREY }, background);
        button::Style { border: Border::default(), ..style }
    }
}

/// The large squares of the home page.
pub fn tile_button(_: &Theme, status: button::Status) -> button::Style {
    match status {
        button::Status::Hovered | button::Status::Pressed => button_style(Some(Color::WHITE), BLACK, ORANGE),
        button::Status::Disabled => button_style(Some(MIST), SILVER, MIST),
        button::Status::Active => button_style(Some(MIST), BLACK, MIST),
    }
}

/// An icon and a word.
pub fn labelled<'a, M: 'a>(what: Icon, label: &'a str, colour: Color) -> Element<'a, M> {
    row![icon(what, 16.0, colour), text(label).size(14)].spacing(8).align_y(Alignment::Center).into()
}

/// An icon in a black bar that tells its name when the pointer is over it.
pub fn tool<'a, M: Clone + 'a>(what: Icon, name: &'a str, message: Option<M>) -> Element<'a, M> {
    let colour = if message.is_some() { Color::WHITE } else { ASH };
    let button = button(icon(what, 18.0, colour)).padding(7).style(bar_button).on_press_maybe(message);
    let tip = container(text(name).size(12)).padding([4, 8]).style(tip);
    tooltip(button, tip, tooltip::Position::Bottom).into()
}

/// An icon above its name, for the bar next to a device screen.
pub fn side_tool<'a, M: Clone + 'a>(what: Icon, name: &'a str, on: bool, message: Option<M>) -> Element<'a, M> {
    let colour = match (on, message.is_some()) {
        (true, _) => ORANGE,
        (_, true) => Color::WHITE,
        _ => ASH,
    };
    let content = column![icon(what, 18.0, colour), text(name).size(10)].spacing(3).align_x(Alignment::Center);
    button(content.width(Length::Fill)).padding([6, 0]).width(Length::Fill).style(bar_button).on_press_maybe(message).into()
}

// ----- Areas --------------------------------------------------------------------------

pub fn black_area(_: &Theme) -> container::Style {
    container::Style { background: Some(BLACK.into()), text_color: Some(Color::WHITE), ..Default::default() }
}

fn tip(_: &Theme) -> container::Style {
    container::Style {
        background: Some(Color::WHITE.into()),
        text_color: Some(BLACK),
        border: Border { color: ORANGE, width: 1.0, radius: 4.0.into() },
        ..Default::default()
    }
}

/// The tools next to a device screen.
pub fn coal_area(_: &Theme) -> container::Style {
    container::Style { background: Some(COAL.into()), ..black_area(&Theme::Light) }
}

/// The black picture of a machine that shows nothing.
pub fn dark_screen(_: &Theme) -> container::Style {
    container::Style { border: Border { radius: 6.0.into(), ..Default::default() }, ..black_area(&Theme::Light) }
}

/// The line that the tabs stand on.
pub fn tab_area(_: &Theme) -> container::Style {
    container::Style { background: Some(LINE.into()), ..Default::default() }
}

/// A question or a mistake that needs an answer.
pub fn alert(_: &Theme) -> container::Style {
    container::Style {
        background: Some(Color::from_rgb8(0xFF, 0xF4, 0xEB).into()),
        border: Border { color: ORANGE, width: 1.0, radius: 5.0.into() },
        ..Default::default()
    }
}

pub fn thin<'a, M: 'a>() -> Element<'a, M> {
    rule::horizontal(1).style(|_| rule_style(LINE)).into()
}

/// Between groups of tools in a black bar.
pub fn gap<'a, M: 'a>() -> Element<'a, M> {
    container(rule::vertical(1).style(|_| rule_style(ASH))).height(20).padding([0, 6]).into()
}

fn rule_style(color: Color) -> rule::Style {
    rule::Style { color, radius: 0.0.into(), fill_mode: rule::FillMode::Full, snap: true }
}

pub fn search_field(_: &Theme, status: text_input::Status) -> text_input::Style {
    let focused = matches!(status, text_input::Status::Focused { .. });
    text_input::Style {
        background: COAL.into(),
        border: Border { color: if focused { ORANGE } else { COAL }, width: 1.0, radius: 5.0.into() },
        icon: SILVER,
        placeholder: SILVER,
        value: Color::WHITE,
        selection: ORANGE,
    }
}

pub fn grey(_: &Theme) -> text::Style {
    text::Style { color: Some(GREY) }
}

pub fn silver(_: &Theme) -> text::Style {
    text::Style { color: Some(SILVER) }
}

// ----- Icons --------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Icon {
    Logo,
    Home,
    Phone,
    Terminal,
    Play,
    Pause,
    Stop,
    Reset,
    Window,
    Settings,
    Trash,
    Memory,
    Processor,
    Display,
    Graphics,
    Disk,
    Network,
    Folder,
    Spark,
    Back,
    Circle,
    Square,
    VolumeUp,
    VolumeDown,
    Power,
    Rotate,
    Install,
    Camera,
    List,
    Copy,
}

/// A picture of 24 by 24 units.
struct Pen {
    picture: Pixmap,
    paint: Paint<'static>,
    scale: Transform,
}

impl Pen {
    const UNITS: f32 = 24.0;

    fn new(pixels: u32, colour: Color) -> Self {
        let mut paint = Paint { anti_alias: true, ..Paint::default() };
        let [r, g, b, a] = colour.into_rgba8();
        paint.set_color_rgba8(r, g, b, a);
        let scale = pixels as f32 / Self::UNITS;
        Self {
            picture: Pixmap::new(pixels, pixels).expect("a size that is not zero"),
            paint,
            scale: Transform::from_scale(scale, scale),
        }
    }

    fn draw(&mut self, path: Option<Path>) -> &mut Self {
        if let Some(path) = path {
            let stroke = Stroke { width: 1.8, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Stroke::default() };
            self.picture.stroke_path(&path, &self.paint, &stroke, self.scale, None);
        }
        self
    }

    fn fill(&mut self, path: Option<Path>) -> &mut Self {
        if let Some(path) = path {
            self.picture.fill_path(&path, &self.paint, FillRule::Winding, self.scale, None);
        }
        self
    }

    fn line(&mut self, points: &[(f32, f32)]) -> &mut Self {
        self.draw(line(points, false))
    }

    fn shape(&mut self, points: &[(f32, f32)]) -> &mut Self {
        self.draw(line(points, true))
    }

    fn solid(&mut self, points: &[(f32, f32)]) -> &mut Self {
        self.fill(line(points, true))
    }

    fn circle(&mut self, x: f32, y: f32, radius: f32) -> &mut Self {
        self.draw(PathBuilder::from_circle(x, y, radius))
    }

    fn dot(&mut self, x: f32, y: f32, radius: f32) -> &mut Self {
        self.fill(PathBuilder::from_circle(x, y, radius))
    }

    fn frame(&mut self, x: f32, y: f32, width: f32, height: f32, radius: f32) -> &mut Self {
        self.draw(rounded(x, y, width, height, radius))
    }

    fn block(&mut self, x: f32, y: f32, width: f32, height: f32, radius: f32) -> &mut Self {
        self.fill(rounded(x, y, width, height, radius))
    }

    /// Part of a circle; angles in degrees, with the clock from the right.
    fn arc(&mut self, x: f32, y: f32, radius: f32, from: f32, to: f32) -> &mut Self {
        let steps = 32;
        let at = |i: i32| (from + (to - from) * i as f32 / steps as f32).to_radians();
        let points: Vec<_> = (0..=steps).map(|i| (x + radius * at(i).cos(), y + radius * at(i).sin())).collect();
        self.line(&points)
    }

    fn colour(&mut self, colour: Color) -> &mut Self {
        let [r, g, b, a] = colour.into_rgba8();
        self.paint.set_color_rgba8(r, g, b, a);
        self
    }
}

fn line(points: &[(f32, f32)], closed: bool) -> Option<Path> {
    let mut path = PathBuilder::new();
    for (i, &(x, y)) in points.iter().enumerate() {
        if i == 0 { path.move_to(x, y) } else { path.line_to(x, y) }
    }
    if closed {
        path.close();
    }
    path.finish()
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let mut p = PathBuilder::new();
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.quad_to(x + w, y, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.quad_to(x + w, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.quad_to(x, y + h, x, y + h - r);
    p.line_to(x, y + r);
    p.quad_to(x, y, x + r, y);
    p.close();
    p.finish()
}

fn draw(what: Icon, p: &mut Pen) {
    match what {
        // A tent: "ordo" was the camp from which a khan ruled.
        Icon::Logo => {
            p.colour(ORANGE).block(1.0, 1.0, 22.0, 22.0, 5.0).colour(BLACK);
            let tent = [(12.0, 6.8), (19.0, 17.9), (5.0, 17.9)];
            p.line(&[(10.4, 4.3), (12.0, 6.8), (13.6, 4.3)]).solid(&tent).shape(&tent);
            p.colour(ORANGE).solid(&[(12.0, 11.4), (15.0, 18.9), (9.0, 18.9)]);
        }
        Icon::Home => {
            p.shape(&[(3.5, 11.5), (12.0, 4.0), (20.5, 11.5)]).line(&[(6.0, 10.0), (6.0, 20.0), (18.0, 20.0), (18.0, 10.0)]);
        }
        Icon::Phone => {
            p.frame(6.5, 2.5, 11.0, 19.0, 2.4).line(&[(10.8, 18.4), (13.2, 18.4)]);
        }
        Icon::Terminal => {
            p.frame(2.5, 4.0, 19.0, 16.0, 2.4).line(&[(6.5, 9.0), (9.8, 12.0), (6.5, 15.0)]).line(&[(12.0, 15.4), (16.5, 15.4)]);
        }
        Icon::Play => {
            p.solid(&[(7.0, 4.5), (19.5, 12.0), (7.0, 19.5)]).shape(&[(7.0, 4.5), (19.5, 12.0), (7.0, 19.5)]);
        }
        Icon::Pause => {
            p.block(6.0, 5.0, 4.5, 14.0, 1.2).block(13.5, 5.0, 4.5, 14.0, 1.2);
        }
        Icon::Stop => {
            p.block(5.5, 5.5, 13.0, 13.0, 2.0);
        }
        Icon::Reset => {
            p.arc(12.0, 12.5, 7.8, -30.0, -320.0).line(&[(19.6, 4.2), (19.2, 8.6), (14.8, 8.2)]);
        }
        Icon::Window => {
            p.line(&[(11.0, 5.0), (4.0, 5.0), (4.0, 20.0), (19.0, 20.0), (19.0, 13.0)]);
            p.line(&[(14.5, 3.8), (20.2, 3.8), (20.2, 9.5)]).line(&[(20.0, 4.0), (11.5, 12.5)]);
        }
        Icon::Settings => {
            for (y, knob) in [(6.0, 15.5), (12.0, 8.5), (18.0, 14.0)] {
                p.line(&[(3.5, y), (knob - 2.4, y)]).line(&[(knob + 2.4, y), (20.5, y)]).circle(knob, y, 2.3);
            }
        }
        Icon::Trash => {
            p.line(&[(4.0, 6.5), (20.0, 6.5)]).line(&[(9.0, 6.0), (9.5, 3.5), (14.5, 3.5), (15.0, 6.0)]);
            p.line(&[(6.0, 7.0), (7.0, 20.5), (17.0, 20.5), (18.0, 7.0)]);
            p.line(&[(10.2, 10.5), (10.5, 16.8)]).line(&[(13.8, 10.5), (13.5, 16.8)]);
        }
        Icon::Memory => {
            p.frame(2.5, 6.5, 19.0, 9.5, 1.4);
            for x in [6.0, 10.0, 14.0, 18.0] {
                p.line(&[(x, 16.2), (x, 19.0)]).line(&[(x, 9.5), (x, 13.0)]);
            }
        }
        Icon::Processor => {
            p.frame(5.5, 5.5, 13.0, 13.0, 1.8).frame(9.5, 9.5, 5.0, 5.0, 0.6);
            for a in [9.0, 15.0] {
                p.line(&[(a, 2.5), (a, 5.3)]).line(&[(a, 18.7), (a, 21.5)]);
                p.line(&[(2.5, a), (5.3, a)]).line(&[(18.7, a), (21.5, a)]);
            }
        }
        Icon::Display => {
            p.frame(2.5, 4.0, 19.0, 12.5, 1.8).line(&[(12.0, 16.8), (12.0, 20.0)]).line(&[(8.0, 20.4), (16.0, 20.4)]);
        }
        Icon::Graphics => {
            p.line(&[(2.8, 4.0), (2.8, 20.5)]).frame(5.0, 6.5, 16.5, 10.5, 1.6).circle(13.2, 11.8, 2.8);
            p.line(&[(8.0, 17.4), (8.0, 19.6)]).line(&[(12.0, 17.4), (12.0, 19.6)]);
        }
        Icon::Disk => {
            p.frame(3.0, 4.5, 18.0, 15.0, 2.0).line(&[(3.2, 13.5), (20.8, 13.5)]).dot(17.2, 16.6, 1.1).line(&[(6.6, 16.6), (11.0, 16.6)]);
        }
        Icon::Network => {
            p.frame(9.0, 3.0, 6.0, 5.0, 1.0).frame(3.0, 16.0, 6.0, 5.0, 1.0).frame(15.0, 16.0, 6.0, 5.0, 1.0);
            p.line(&[(12.0, 8.2), (12.0, 12.0)]).line(&[(6.0, 15.8), (6.0, 12.0), (18.0, 12.0), (18.0, 15.8)]);
        }
        Icon::Folder => {
            p.shape(&[(3.0, 5.0), (9.5, 5.0), (11.5, 7.5), (21.0, 7.5), (21.0, 19.0), (3.0, 19.0)]);
        }
        Icon::Spark => {
            let star = |x: f32, y: f32, long: f32| {
                let short = long * 0.26;
                [(0.0, -long), (short, -short), (long, 0.0), (short, short), (0.0, long), (-short, short), (-long, 0.0), (-short, -short)]
                    .map(|(a, b)| (x + a, y + b))
            };
            p.solid(&star(10.0, 13.5, 8.0)).solid(&star(18.8, 5.4, 3.8));
        }
        Icon::Back => {
            p.shape(&[(17.0, 4.5), (6.0, 12.0), (17.0, 19.5)]);
        }
        Icon::Circle => {
            p.circle(12.0, 12.0, 7.5);
        }
        Icon::Square => {
            p.frame(5.0, 5.0, 14.0, 14.0, 1.6);
        }
        Icon::VolumeUp | Icon::VolumeDown => {
            p.shape(&[(3.0, 9.3), (6.5, 9.3), (11.0, 5.0), (11.0, 19.0), (6.5, 14.7), (3.0, 14.7)]).line(&[(14.8, 12.0), (21.2, 12.0)]);
            if what == Icon::VolumeUp {
                p.line(&[(18.0, 8.8), (18.0, 15.2)]);
            }
        }
        Icon::Power => {
            p.arc(12.0, 13.0, 7.8, -55.0, 235.0).line(&[(12.0, 3.2), (12.0, 11.5)]);
        }
        Icon::Rotate => {
            p.frame(3.0, 9.5, 10.5, 11.0, 1.6).arc(12.0, 12.0, 8.6, -85.0, 5.0).line(&[(17.6, 10.2), (20.6, 13.2), (22.8, 9.6)]);
        }
        Icon::Install => {
            p.line(&[(12.0, 3.0), (12.0, 14.5)]).line(&[(7.2, 10.0), (12.0, 14.8), (16.8, 10.0)]);
            p.line(&[(3.5, 15.5), (3.5, 20.5), (20.5, 20.5), (20.5, 15.5)]);
        }
        Icon::Camera => {
            p.shape(&[(2.8, 7.0), (7.4, 7.0), (9.0, 4.4), (15.0, 4.4), (16.6, 7.0), (21.2, 7.0), (21.2, 19.4), (2.8, 19.4)]).circle(12.0, 12.8, 3.6);
        }
        Icon::Copy => {
            p.line(&[(15.5, 8.5), (15.5, 3.5), (3.5, 3.5), (3.5, 15.5), (8.5, 15.5)]);
            p.line(&[(8.5, 8.5), (20.5, 8.5), (20.5, 20.5), (8.5, 20.5), (8.5, 8.5)]);
        }
        Icon::List => {
            for y in [6.0, 12.0, 18.0] {
                p.dot(4.6, y, 1.4).line(&[(9.0, y), (20.5, y)]);
            }
        }
    }
}

/// The pixels, red, green, blue and alpha, with colours that are not multiplied by alpha.
fn pixels(what: Icon, size: u32, colour: Color) -> Vec<u8> {
    let mut pen = Pen::new(size, colour);
    draw(what, &mut pen);
    let straight = |p: &tiny_skia::PremultipliedColorU8| {
        let c = p.demultiply();
        [c.red(), c.green(), c.blue(), c.alpha()]
    };
    pen.picture.pixels().iter().flat_map(straight).collect()
}

pub fn icon<'a, M: 'a>(what: Icon, size: f32, colour: Color) -> Element<'a, M> {
    thread_local! {
        /// The toolkit keeps what it has prepared for a picture as long as it is the same one.
        static DRAWN: RefCell<HashMap<(Icon, u32, [u8; 4]), image::Handle>> = RefCell::default();
    }
    // Twice the size, for screens with small pixels.
    let real = (size * 2.0).round() as u32;
    let handle = DRAWN.with_borrow_mut(|drawn| {
        let new = || image::Handle::from_rgba(real, real, pixels(what, real, colour));
        drawn.entry((what, real, colour.into_rgba8())).or_insert_with(new).clone()
    });
    image(handle).width(size).height(size).filter_method(image::FilterMethod::Linear).into()
}

/// `assets/ordovm.ico`: the icon of the programs in Explorer.
#[cfg(test)]
pub fn icon_file() -> Vec<u8> {
    use ordovm_dev::virtio::gpu::{ScreenshotFormat, encode_rgba};
    const SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];
    let picture = |size| encode_rgba(size, size, pixels(Icon::Logo, size, ORANGE), ScreenshotFormat::Png, None);
    let mut head = vec![0, 0, 1, 0, SIZES.len() as u8, 0];
    let mut pictures = Vec::new();
    for size in SIZES {
        let png = picture(size).expect("a picture");
        let offset = 6 + 16 * SIZES.len() + pictures.len();
        // 256 is written as 0; one plane, 32 bits for each pixel.
        head.extend_from_slice(&[size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
        head.extend_from_slice(&(png.len() as u32).to_le_bytes());
        head.extend_from_slice(&(offset as u32).to_le_bytes());
        pictures.extend_from_slice(&png);
    }
    [head, pictures].concat()
}

/// For the title bar and the task bar.
pub fn window_icon() -> Option<iced::window::Icon> {
    iced::window::icon::from_rgba(pixels(Icon::Logo, 64, ORANGE), 64, 64).ok()
}

pub fn settings() -> iced::Settings {
    iced::Settings { default_font: FONT, default_text_size: 14.into(), ..iced::Settings::default() }
}

/// On is orange, also while it cannot be changed.
pub fn switch(_: &Theme, status: toggler::Status) -> toggler::Style {
    let (on, fixed) = match status {
        toggler::Status::Active { is_toggled } | toggler::Status::Hovered { is_toggled } => (is_toggled, false),
        toggler::Status::Disabled { is_toggled } => (is_toggled, true),
    };
    let background = match (on, fixed) {
        (true, false) => ORANGE,
        (true, true) => Color { a: 0.5, ..ORANGE },
        (false, false) => SILVER,
        (false, true) => LINE,
    };
    toggler::Style {
        background: background.into(),
        background_border_width: 0.0,
        background_border_color: Color::TRANSPARENT,
        foreground: Color::WHITE.into(),
        foreground_border_width: 0.0,
        foreground_border_color: Color::TRANSPARENT,
        text_color: Some(if fixed { GREY } else { BLACK }),
        border_radius: None,
        padding_ratio: 0.1,
    }
}

/// A page that can be longer than its window.
pub fn scroll<'a, M: 'a>(content: impl Into<Element<'a, M>>) -> Element<'a, M> {
    let bar = scrollable::Scrollbar::new().width(6).scroller_width(6).spacing(8);
    scrollable(content).direction(scrollable::Direction::Vertical(bar)).height(Length::Fill).into()
}

/// A list to choose from, white like the other fields.
pub fn choice(_: &Theme, status: pick_list::Status) -> pick_list::Style {
    let border = if status == pick_list::Status::Active { SILVER } else { ORANGE };
    pick_list::Style {
        text_color: BLACK,
        placeholder_color: GREY,
        handle_color: ORANGE_DARK,
        background: Color::WHITE.into(),
        border: Border { color: border, width: 1.0, radius: 3.0.into() },
    }
}
