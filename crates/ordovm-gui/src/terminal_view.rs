//! Draws a [`Picture`] of a terminal cell by cell, and lets the mouse select text in it.

use std::sync::OnceLock;

use iced::advanced::graphics::text::Paragraph as Measured;
use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer::{self, Quad};
use iced::advanced::text::{self, Paragraph as _, Renderer as _};
use iced::advanced::widget::{Tree, tree};
use iced::advanced::{Clipboard, Renderer as _, Shell, Widget};
use iced::{Color, Element, Event, Font, Length, Pixels, Point, Rectangle, Size, Theme, font, mouse};

use crate::terminal::{Cell, Colour, Picture, Style};

const FONT_SIZE: f32 = 14.0;
const LINE_HEIGHT: f32 = 18.0;
/// Space around the text.
pub const MARGIN: f32 = 6.0;

const BACKGROUND: Color = Color::from_rgb8(0x16, 0x18, 0x1d);
const FOREGROUND: Color = Color::from_rgb8(0xd8, 0xdb, 0xe2);
const SELECTION: Color = Color::from_rgb8(0x35, 0x4a, 0x6e);
const PALETTE: [(u8, u8, u8); 16] = [
    (0x2a, 0x2d, 0x35),
    (0xe0, 0x5f, 0x65),
    (0x7f, 0xc0, 0x6e),
    (0xe0, 0xb0, 0x5c),
    (0x6b, 0xa1, 0xf0),
    (0xc6, 0x80, 0xe0),
    (0x56, 0xb9, 0xc4),
    (0xc4, 0xc8, 0xd0),
    (0x6a, 0x70, 0x7e),
    (0xff, 0x7b, 0x81),
    (0x9a, 0xdc, 0x88),
    (0xff, 0xcf, 0x78),
    (0x8c, 0xba, 0xff),
    (0xde, 0x9c, 0xf6),
    (0x74, 0xd6, 0xe2),
    (0xff, 0xff, 0xff),
];

/// Size of one character cell.
pub fn cell_size() -> Size {
    static WIDTH: OnceLock<f32> = OnceLock::new();
    let width = *WIDTH.get_or_init(|| {
        const SAMPLE: &str = "MMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMM";
        let line = Measured::with_text(content(SAMPLE, false, 10_000.0));
        let width = line.min_width() / SAMPLE.len() as f32;
        if width > 1.0 { width } else { FONT_SIZE * 0.6 }
    });
    Size::new(width, LINE_HEIGHT)
}

/// Columns and lines that fit into an area.
pub fn grid(area: Size) -> (usize, usize) {
    let cell = cell_size();
    let count = |space: f32, cell: f32| ((space - 2.0 * MARGIN) / cell + 0.01).max(2.0) as usize;
    (count(area.width, cell.width), count(area.height, cell.height))
}

/// Area for a number of columns and lines.
pub fn area(cols: usize, rows: usize) -> Size {
    let cell = cell_size();
    Size::new(cols as f32 * cell.width + 2.0 * MARGIN, rows as f32 * cell.height + 2.0 * MARGIN)
}

/// Text for `width` pixels. The renderer places glyphs relative to the width, so it is finite.
fn content<T>(content: T, bold: bool, width: f32) -> text::Text<T> {
    text::Text {
        content,
        bounds: Size::new(width, LINE_HEIGHT),
        size: Pixels(FONT_SIZE),
        line_height: text::LineHeight::Absolute(Pixels(LINE_HEIGHT)),
        font: Font { weight: if bold { font::Weight::Bold } else { font::Weight::Normal }, ..Font::MONOSPACE },
        align_x: text::Alignment::Left,
        align_y: iced::alignment::Vertical::Top,
        shaping: text::Shaping::Advanced,
        wrapping: text::Wrapping::None,
    }
}

fn colour(colour: Colour, default: Color) -> Color {
    let (r, g, b) = match colour {
        Colour::Default => return default,
        Colour::Rgb(r, g, b) => (r, g, b),
        Colour::Indexed(n @ 0..=15) => PALETTE[n as usize],
        Colour::Indexed(n @ 16..=231) => {
            let level = |i: u8| if i == 0 { 0 } else { 55 + 40 * i };
            let n = n - 16;
            (level(n / 36), level(n / 6 % 6), level(n % 6))
        }
        Colour::Indexed(n) => {
            let grey = 8 + 10 * (n - 232);
            (grey, grey, grey)
        }
    };
    Color::from_rgb8(r, g, b)
}

/// Text and background colour.
fn colours(style: Style) -> (Color, Color) {
    let fg = match style.fg {
        // Bold also means bright for the eight basic colours.
        Colour::Indexed(n @ 0..=7) if style.bold => Colour::Indexed(n + 8),
        other => other,
    };
    let (mut fg, mut bg) = (colour(fg, FOREGROUND), colour(style.bg, BACKGROUND));
    if style.inverse {
        std::mem::swap(&mut fg, &mut bg);
    }
    if style.dim {
        fg = Color::from_rgb((fg.r + bg.r) / 2.0, (fg.g + bg.g) / 2.0, (fg.b + bg.b) / 2.0);
    }
    if style.hidden {
        fg = bg;
    }
    (fg, bg)
}

/// Column and line.
type Place = (usize, usize);

#[derive(Default)]
struct State {
    /// Where the mouse button went down, until it is released.
    anchor: Option<Place>,
    selection: Option<(Place, Place)>,
    /// What the selection was made in.
    seen: u64,
}

pub struct TerminalView<'a, Message> {
    picture: &'a Picture,
    /// Changes with the picture.
    version: u64,
    on_select: Box<dyn Fn(String) -> Message + 'a>,
    on_paste: Message,
}

impl<'a, Message> TerminalView<'a, Message> {
    pub fn new(
        picture: &'a Picture,
        version: u64,
        on_select: impl Fn(String) -> Message + 'a,
        on_paste: Message,
    ) -> Self {
        Self { picture, version, on_select: Box::new(on_select), on_paste }
    }

    fn place(&self, bounds: Rectangle, p: Point) -> Place {
        let cell = cell_size();
        let index = |v: f32, cell: f32, len: usize| ((v / cell).max(0.0) as usize).min(len.saturating_sub(1));
        (
            index(p.x - bounds.x - MARGIN, cell.width, self.picture.cols),
            index(p.y - bounds.y - MARGIN, cell.height, self.picture.lines.len()),
        )
    }
}

/// Selected columns of line `y`.
fn selected(selection: Option<(Place, Place)>, y: usize, cols: usize) -> std::ops::Range<usize> {
    let Some((a, b)) = selection else { return 0..0 };
    let ((x1, y1), (x2, y2)) = if (a.1, a.0) <= (b.1, b.0) { (a, b) } else { (b, a) };
    if y < y1 || y > y2 {
        return 0..0;
    }
    (if y == y1 { x1 } else { 0 })..(if y == y2 { (x2 + 1).min(cols) } else { cols })
}

fn selected_text(picture: &Picture, selection: Option<(Place, Place)>) -> String {
    let lines: Vec<String> = (0..picture.lines.len())
        .map(|y| (y, selected(selection, y, picture.cols)))
        .filter(|(_, range)| !range.is_empty())
        .map(|(y, range)| {
            let text: String = picture.lines[y][range].iter().map(|c| c.ch).filter(|&c| c != '\0').collect();
            text.trim_end().to_string()
        })
        .collect();
    lines.join("\n")
}

impl<Message: Clone> Widget<Message, Theme, iced::Renderer> for TerminalView<'_, Message> {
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
        tree: &Tree,
        renderer: &mut iced::Renderer,
        _: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let state: &State = tree.state.downcast_ref();
        let selection = state.selection.filter(|_| state.anchor.is_some() || state.seen == self.version);
        let cell = cell_size();
        let quad = |x: f32, y: f32, w: f32, h: f32| Quad {
            bounds: Rectangle { x, y, width: w, height: h },
            snap: true,
            ..Quad::default()
        };
        renderer.fill_quad(quad(bounds.x, bounds.y, bounds.width, bounds.height), BACKGROUND);

        for (y, line) in self.picture.lines.iter().enumerate() {
            let top = bounds.y + MARGIN + y as f32 * cell.height;
            let marked = selected(selection, y, self.picture.cols);
            let look = |x: usize, c: &Cell| {
                let (fg, bg) = colours(c.style);
                let is_cursor = self.picture.cursor.is_some_and(|(cx, cy)| cy == y && (cx == x || (c.ch == '\0' && cx + 1 == x)));
                match (is_cursor, marked.contains(&x)) {
                    (true, _) => (bg, fg),
                    (false, true) => (fg, SELECTION),
                    (false, false) => (fg, bg),
                }
            };
            let mut x = 0;
            while x < line.len() {
                let first = line[x];
                let (fg, bg) = look(x, &first);
                // Plain characters of one look are drawn at once; others may come from another
                // font with other widths, so each is put into its own cell.
                let mut end = x + 1;
                if first.ch.is_ascii() && first.ch != '\0' {
                    while line.get(end).is_some_and(|c| {
                        c.ch.is_ascii()
                            && c.ch != '\0'
                            && look(end, c) == (fg, bg)
                            && (c.style.bold, c.style.underline) == (first.style.bold, first.style.underline)
                    }) {
                        end += 1;
                    }
                } else {
                    while line.get(end).is_some_and(|c| c.ch == '\0') {
                        end += 1;
                    }
                }
                let left = bounds.x + MARGIN + x as f32 * cell.width;
                let width = (end - x) as f32 * cell.width;
                if bg != BACKGROUND {
                    renderer.fill_quad(quad(left, top, width, cell.height), bg);
                }
                if first.style.underline {
                    renderer.fill_quad(quad(left, top + cell.height - 2.0, width, 1.0), fg);
                }
                let run: String = line[x..end].iter().map(|c| c.ch).filter(|&c| c != '\0').collect();
                if !run.trim().is_empty() && fg != bg {
                    renderer.fill_text(content(run, first.style.bold, width + cell.width), Point::new(left, top), fg, bounds);
                }
                x = end;
            }
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _: &iced::Renderer,
        _: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let state: &mut State = tree.state.downcast_mut();
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let Some(p) = cursor.position_over(bounds) else { return };
                let place = self.place(bounds, p);
                // Nothing is selected before the mouse has moved.
                *state = State { anchor: Some(place), selection: None, seen: self.version };
                shell.capture_event();
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let (Some(anchor), Some(p)) = (state.anchor, cursor.position()) else { return };
                let place = self.place(bounds, p);
                if place != anchor || state.selection.is_some() {
                    state.selection = Some((anchor, place));
                }
                shell.request_redraw();
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.anchor.is_some() => {
                state.anchor = None;
                state.seen = self.version;
                let text = selected_text(self.picture, state.selection);
                if !text.is_empty() {
                    shell.publish((self.on_select)(text));
                }
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) if cursor.is_over(bounds) => {
                shell.publish(self.on_paste.clone());
                shell.capture_event();
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        _: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _: &Rectangle,
        _: &iced::Renderer,
    ) -> mouse::Interaction {
        if cursor.is_over(layout.bounds()) { mouse::Interaction::Text } else { mouse::Interaction::None }
    }
}

impl<'a, Message: Clone + 'a> From<TerminalView<'a, Message>> for Element<'a, Message> {
    fn from(view: TerminalView<'a, Message>) -> Self {
        Element::new(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Terminal;

    #[test]
    fn selected_text_runs_from_line_to_line() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"first line\r\nab\r\nthird");
        let picture = t.picture(0);
        assert_eq!(selected_text(&picture, Some(((6, 0), (2, 2)))), "line\nab\nthi");
        assert_eq!(selected_text(&picture, Some(((2, 2), (6, 0)))), "line\nab\nthi");
        assert_eq!(selected_text(&picture, Some(((1, 1), (1, 1)))), "b");
        assert_eq!(selected_text(&picture, None), "");
    }

    #[test]
    fn the_grid_fills_its_area() {
        assert_eq!(grid(area(80, 24)), (80, 24));
        assert_eq!(grid(area(132, 50)), (132, 50));
        assert_eq!(grid(Size::new(1.0, 1.0)), (2, 2));
        assert_eq!(colour(Colour::Indexed(16), FOREGROUND), Color::BLACK);
        assert_eq!(colour(Colour::Indexed(231), FOREGROUND), Color::WHITE);
    }

    /// Every letter with a colour of its own is a text of its own.
    #[test]
    #[ignore = "a measurement"]
    fn what_coloured_text_costs() {
        use iced::advanced::renderer::Headless;
        let (cols, rows) = (200, 50);
        for coloured in [false, true] {
            let new = <iced::Renderer as Headless>::new(iced::Font::DEFAULT, iced::Pixels(16.0), None);
            let mut renderer = iced_test::futures::futures::executor::block_on(new).unwrap();
            let mut t = Terminal::new(cols, rows);
            for n in 0..cols * rows {
                let colour = if coloured { format!("\x1b[38;5;{}m", n * 7 % 256) } else { String::new() };
                t.feed(format!("{colour}{}", (b'a' + (n * 11 % 26) as u8) as char).as_bytes());
            }
            let (picture, size) = (t.picture(0), area(cols, rows));
            let mut view = TerminalView::new(&picture, 1, |_| (), ());
            let mut tree = Tree::new(&view as &dyn Widget<(), Theme, iced::Renderer>);
            let node = view.layout(&mut tree, &renderer, &layout::Limits::new(Size::ZERO, size));
            let bounds = Rectangle::with_size(size);
            for _ in 0..2 {
                let begin = std::time::Instant::now();
                renderer.reset(bounds);
                let style = renderer::Style::default();
                view.draw(&tree, &mut renderer, &Theme::Light, &style, Layout::new(&node), mouse::Cursor::Unavailable, &bounds);
                let pixels = renderer.screenshot(Size::new(size.width as u32, size.height as u32), 1.0, BACKGROUND);
                let sum = pixels.iter().fold(7u64, |sum, &b| sum.wrapping_mul(31).wrapping_add(u64::from(b)));
                println!("coloured {coloured}: {:?}, picture {sum:x}", begin.elapsed());
            }
        }
    }
}
