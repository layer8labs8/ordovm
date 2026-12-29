//! A text terminal that understands what Linux programs print: the common part of VT220 and
//! xterm. It holds the screen only; `terminal_view` draws it.

use std::collections::VecDeque;

use iced::keyboard::key::{Named, Physical};
use iced::keyboard::{Key, Modifiers};
use unicode_width::UnicodeWidthChar;

/// Lines kept after they have left the screen at the top.
const SCROLLBACK: usize = 5_000;
/// Longest control sequence that is kept; the rest of a longer one is dropped.
const SEQUENCE_MAX: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Colour {
    #[default]
    Default,
    /// Of the 256-colour palette.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Colour,
    pub bg: Colour,
    pub bold: bool,
    pub dim: bool,
    pub underline: bool,
    pub inverse: bool,
    pub hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    /// `'\0'` for the second half of a wide character.
    pub ch: char,
    pub style: Style,
}

impl Cell {
    const BLANK: Cell = Cell { ch: ' ', style: Style {
        fg: Colour::Default,
        bg: Colour::Default,
        bold: false,
        dim: false,
        underline: false,
        inverse: false,
        hidden: false,
    } };
}

pub type Line = Vec<Cell>;

/// A copy of what is visible.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Picture {
    pub cols: usize,
    pub lines: Vec<Line>,
    /// Column and line, unless the cursor is hidden or scrolled away.
    pub cursor: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Cursor {
    x: usize,
    y: usize,
    /// The last column was written: the next character goes to the next line.
    wrap: bool,
    style: Style,
    graphics: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Parser {
    Text,
    Escape,
    /// `ESC` with an intermediate character, as in `ESC ( 0`.
    Charset(u8),
    Csi(Vec<u8>),
    /// Operating system commands and other strings; `true` after an `ESC` in them.
    Text8(bool),
}

pub struct Terminal {
    cols: usize,
    rows: usize,
    screen: Vec<Line>,
    history: VecDeque<Line>,
    /// The normal screen while a full-screen program shows the alternate one.
    normal: Option<(Vec<Line>, Cursor)>,
    cursor: Cursor,
    saved: Cursor,
    /// First and last line of the part that scrolls.
    region: (usize, usize),
    autowrap: bool,
    origin: bool,
    insert: bool,
    cursor_visible: bool,
    app_cursor: bool,
    bracketed_paste: bool,
    parser: Parser,
    /// Bytes of an unfinished UTF-8 character.
    partial: Vec<u8>,
    last: char,
    replies: Vec<u8>,
}

impl Terminal {
    pub fn new(cols: usize, rows: usize) -> Self {
        let (cols, rows) = (cols.max(2), rows.max(2));
        Self {
            cols,
            rows,
            screen: vec![vec![Cell::BLANK; cols]; rows],
            history: VecDeque::new(),
            normal: None,
            cursor: Cursor::default(),
            saved: Cursor::default(),
            region: (0, rows - 1),
            autowrap: true,
            origin: false,
            insert: false,
            cursor_visible: true,
            app_cursor: false,
            bracketed_paste: false,
            parser: Parser::Text,
            partial: Vec::new(),
            last: ' ',
            replies: Vec::new(),
        }
    }

    /// Lines that can be scrolled back to.
    pub fn history_len(&self) -> usize {
        // Full-screen programs have no history.
        if self.normal.is_some() { 0 } else { self.history.len() }
    }

    /// Answers to questions of the program, to be sent back to it.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.replies)
    }

    /// What is visible after scrolling back by `back` lines.
    pub fn picture(&self, back: usize) -> Picture {
        let back = back.min(self.history_len());
        let clip = |line: &Line| {
            let mut line = line.clone();
            line.resize(self.cols, Cell::BLANK);
            line
        };
        let past = self.history.iter().skip(self.history.len() - back).take(self.rows);
        let lines: Vec<Line> = past.chain(&self.screen).take(self.rows).map(clip).collect();
        let cursor = (self.cursor.x.min(self.cols - 1), self.cursor.y + back);
        Picture { cols: self.cols, lines, cursor: (self.cursor_visible && cursor.1 < self.rows).then_some(cursor) }
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let (cols, rows) = (cols.max(2), rows.max(2));
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        let fit = |screen: &mut Vec<Line>, cursor: &mut Cursor, mut history: Option<&mut VecDeque<Line>>| {
            // Keep the line with the cursor: first give up empty lines below it.
            while screen.len() > rows {
                if screen.len() - 1 > cursor.y {
                    screen.pop();
                } else {
                    let line = screen.remove(0);
                    if let Some(history) = &mut history {
                        history.push_back(line);
                    }
                    cursor.y = cursor.y.saturating_sub(1);
                }
            }
            while screen.len() < rows {
                match history.as_mut().and_then(|h| h.pop_back()) {
                    Some(line) => {
                        screen.insert(0, line);
                        cursor.y += 1;
                    }
                    None => screen.push(Vec::new()),
                }
            }
            for line in screen {
                // Longer lines keep their end, in case the window grows again.
                if line.len() < cols {
                    line.resize(cols, Cell::BLANK);
                }
            }
            cursor.x = cursor.x.min(cols - 1);
            cursor.wrap = false;
        };
        match &mut self.normal {
            Some((screen, cursor)) => {
                fit(screen, cursor, Some(&mut self.history));
                fit(&mut self.screen, &mut self.cursor, None);
            }
            None => fit(&mut self.screen, &mut self.cursor, Some(&mut self.history)),
        }
        (self.cols, self.rows) = (cols, rows);
        self.region = (0, rows - 1);
    }

    /// Show output of the program.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.byte(b);
        }
    }

    fn byte(&mut self, b: u8) {
        match std::mem::replace(&mut self.parser, Parser::Text) {
            Parser::Text => match b {
                0x1b => {
                    self.partial.clear();
                    self.parser = Parser::Escape;
                }
                0..=0x1f | 0x7f => {
                    self.partial.clear();
                    self.control(b);
                }
                _ => self.text_byte(b),
            },
            Parser::Escape => self.escape(b),
            Parser::Charset(which) => {
                if which == b'(' {
                    self.cursor.graphics = b == b'0';
                }
            }
            Parser::Csi(mut seq) => match b {
                0x1b => self.parser = Parser::Escape,
                0x18 | 0x1a => {}
                0..=0x1f => {
                    // Control characters work even inside a sequence.
                    self.control(b);
                    self.parser = Parser::Csi(seq);
                }
                0x40..=0x7e => self.csi(&seq, b),
                _ => {
                    if seq.len() < SEQUENCE_MAX {
                        seq.push(b);
                    }
                    self.parser = Parser::Csi(seq);
                }
            },
            Parser::Text8(escaped) => match b {
                0x07 | 0x18 | 0x1a => {}
                b'\\' if escaped => {}
                _ => self.parser = Parser::Text8(b == 0x1b),
            },
        }
    }

    fn text_byte(&mut self, b: u8) {
        self.partial.push(b);
        match std::str::from_utf8(&self.partial) {
            Ok(s) => {
                let ch = s.chars().next().unwrap_or(' ');
                self.partial.clear();
                self.print(ch);
            }
            Err(e) if e.error_len().is_none() => {} // more to come
            Err(_) => {
                let broken = self.partial.len() > 1;
                self.partial.clear();
                self.print('\u{fffd}');
                if broken {
                    self.text_byte(b);
                }
            }
        }
    }

    fn control(&mut self, b: u8) {
        match b {
            0x08 => {
                self.cursor.x = self.cursor.x.saturating_sub(1);
                self.cursor.wrap = false;
            }
            b'\t' => {
                self.cursor.x = ((self.cursor.x / 8 + 1) * 8).min(self.cols - 1);
                self.cursor.wrap = false;
            }
            b'\n' | 0x0b | 0x0c => self.line_feed(),
            b'\r' => {
                self.cursor.x = 0;
                self.cursor.wrap = false;
            }
            _ => {}
        }
    }

    fn print(&mut self, ch: char) {
        let ch = if self.cursor.graphics { line_drawing(ch) } else { ch };
        let width = ch.width().unwrap_or(0);
        if width == 0 {
            return; // combining marks are not shown
        }
        self.last = ch;
        if self.cursor.wrap || self.cursor.x + width > self.cols {
            if self.autowrap {
                self.cursor.x = 0;
                self.cursor.wrap = false;
                self.line_feed();
            } else {
                self.cursor.x = self.cols - width;
            }
        }
        let Cursor { x, y, style, .. } = self.cursor;
        let cols = self.cols;
        let blank = self.blank();
        let line = &mut self.screen[y];
        if self.insert {
            for _ in 0..width {
                line.insert(x, blank);
            }
            line.truncate(cols);
        }
        // Overwriting one half of a wide character removes the other.
        if line[x].ch == '\0' && x > 0 {
            line[x - 1].ch = ' ';
        }
        if let Some(next) = line.get_mut(x + width) {
            if next.ch == '\0' {
                next.ch = ' ';
            }
        }
        line[x] = Cell { ch, style };
        if width == 2 {
            line[x + 1] = Cell { ch: '\0', style };
        }
        self.cursor.x += width;
        if self.cursor.x >= self.cols {
            self.cursor.x = self.cols - 1;
            self.cursor.wrap = true;
        }
    }

    /// An empty cell in the current background colour.
    fn blank(&self) -> Cell {
        Cell { ch: ' ', style: Style { bg: self.cursor.style.bg, ..Style::default() } }
    }

    fn line_feed(&mut self) {
        self.cursor.wrap = false;
        if self.cursor.y == self.region.1 {
            self.scroll_up(1);
        } else if self.cursor.y + 1 < self.rows {
            self.cursor.y += 1;
        }
    }

    fn scroll_up(&mut self, n: usize) {
        let (top, bottom) = self.region;
        for _ in 0..n.min(bottom - top + 1) {
            let line = self.screen.remove(top);
            if top == 0 && self.normal.is_none() {
                self.history.push_back(line);
                if self.history.len() > SCROLLBACK {
                    self.history.pop_front();
                }
            }
            self.screen.insert(bottom, vec![self.blank(); self.cols]);
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let (top, bottom) = self.region;
        for _ in 0..n.min(bottom - top + 1) {
            self.screen.remove(bottom);
            self.screen.insert(top, vec![self.blank(); self.cols]);
        }
    }

    fn escape(&mut self, b: u8) {
        match b {
            b'[' => self.parser = Parser::Csi(Vec::new()),
            b']' | b'P' | b'X' | b'^' | b'_' => self.parser = Parser::Text8(false),
            b'(' | b')' | b'*' | b'+' | b'#' | b'%' | b' ' => self.parser = Parser::Charset(b),
            b'7' => self.saved = self.cursor,
            b'8' => self.restore_cursor(),
            b'D' => self.line_feed(),
            b'E' => {
                self.cursor.x = 0;
                self.line_feed();
            }
            b'M' if self.cursor.y == self.region.0 => self.scroll_down(1),
            b'M' => self.cursor.y = self.cursor.y.saturating_sub(1),
            b'c' => {
                let history = std::mem::take(&mut self.history);
                *self = Self { history, ..Self::new(self.cols, self.rows) };
            }
            _ => {}
        }
    }

    fn restore_cursor(&mut self) {
        self.cursor = self.saved;
        self.cursor.x = self.cursor.x.min(self.cols - 1);
        self.cursor.y = self.cursor.y.min(self.rows - 1);
    }

    fn move_to(&mut self, x: usize, y: usize) {
        let (top, bottom) = if self.origin { self.region } else { (0, self.rows - 1) };
        self.cursor.x = x.min(self.cols - 1);
        self.cursor.y = (top + y).min(bottom);
        self.cursor.wrap = false;
    }

    fn csi(&mut self, seq: &[u8], action: u8) {
        let private = seq.first().copied().filter(|b| (0x3c..=0x3f).contains(b));
        let rest = &seq[usize::from(private.is_some())..];
        let digits = rest.iter().position(|b| (0x20..=0x2f).contains(b)).unwrap_or(rest.len());
        let (params, intermediate) = (&rest[..digits], rest.get(digits).copied());
        let params: Vec<Vec<u16>> = params
            .split(|&b| b == b';')
            .map(|p| p.split(|&b| b == b':').map(number).collect())
            .collect();
        let arg = |i: usize| params.get(i).and_then(|p| p.first()).copied().unwrap_or(0) as usize;
        let count = arg(0).max(1);
        let Cursor { x, y, .. } = self.cursor;

        match (private, intermediate, action) {
            (Some(b'?'), None, b'h' | b'l') => {
                for p in &params {
                    self.private_mode(p[0], action == b'h');
                }
            }
            (None, Some(b'!'), b'p') => {
                self.region = (0, self.rows - 1);
                self.cursor.style = Style::default();
                self.cursor.graphics = false;
                (self.autowrap, self.origin, self.insert) = (true, false, false);
                (self.cursor_visible, self.app_cursor) = (true, false);
            }
            (Some(b'>'), None, b'c') => self.replies.extend_from_slice(b"\x1b[>1;10;0c"),
            (None, None, _) => match action {
                b'A' => {
                    let top = if y >= self.region.0 { self.region.0 } else { 0 };
                    self.cursor.y = y.saturating_sub(count).max(top);
                    self.cursor.wrap = false;
                }
                b'B' | b'e' => {
                    let bottom = if y <= self.region.1 { self.region.1 } else { self.rows - 1 };
                    self.cursor.y = (y + count).min(bottom);
                    self.cursor.wrap = false;
                }
                b'C' | b'a' => {
                    self.cursor.x = (x + count).min(self.cols - 1);
                    self.cursor.wrap = false;
                }
                b'D' => {
                    self.cursor.x = x.saturating_sub(count);
                    self.cursor.wrap = false;
                }
                b'E' | b'F' => {
                    let y = if action == b'E' { y + count } else { y.saturating_sub(count) };
                    self.cursor.y = y.min(self.rows - 1);
                    self.cursor.x = 0;
                    self.cursor.wrap = false;
                }
                b'G' | b'`' => {
                    self.cursor.x = (count - 1).min(self.cols - 1);
                    self.cursor.wrap = false;
                }
                b'H' | b'f' => self.move_to(arg(1).max(1) - 1, count - 1),
                b'd' => {
                    self.move_to(x, count - 1);
                }
                b'J' => self.erase_display(arg(0)),
                b'K' => match arg(0) {
                    0 => self.erase(y, x, self.cols),
                    1 => self.erase(y, 0, x + 1),
                    2 => self.erase(y, 0, self.cols),
                    _ => {}
                },
                b'X' => self.erase(y, x, x + count),
                b'P' | b'@' => {
                    let blank = self.blank();
                    let (cols, n) = (self.cols, count.min(self.cols - x));
                    let line = &mut self.screen[y];
                    line.truncate(cols);
                    if action == b'P' {
                        line.drain(x..x + n);
                    } else {
                        line.splice(x..x, std::iter::repeat_n(blank, n));
                    }
                    line.resize(cols, blank);
                    self.cursor.wrap = false;
                }
                b'L' | b'M' if (self.region.0..=self.region.1).contains(&y) => {
                    // Like scrolling the part of the region below the cursor, without history.
                    for _ in 0..count.min(self.region.1 - y + 1) {
                        let (from, to) = if action == b'L' { (self.region.1, y) } else { (y, self.region.1) };
                        self.screen.remove(from);
                        self.screen.insert(to, vec![self.blank(); self.cols]);
                    }
                    self.cursor.x = 0;
                    self.cursor.wrap = false;
                }
                b'S' => self.scroll_up(count),
                b'T' => self.scroll_down(count),
                b'b' => {
                    for _ in 0..count.min(self.cols * self.rows) {
                        self.print(self.last);
                    }
                }
                b'm' => self.colours(&params),
                b'r' => {
                    let bottom = if arg(1) == 0 { self.rows } else { arg(1).min(self.rows) };
                    if count < bottom {
                        self.region = (count - 1, bottom - 1);
                        self.move_to(0, 0);
                    }
                }
                b's' => self.saved = self.cursor,
                b'u' => self.restore_cursor(),
                b'h' | b'l' if arg(0) == 4 => self.insert = action == b'h',
                b'n' if arg(0) == 5 => self.replies.extend_from_slice(b"\x1b[0n"),
                b'n' if arg(0) == 6 => {
                    let line = if self.origin { y - self.region.0.min(y) } else { y };
                    self.replies.extend_from_slice(format!("\x1b[{};{}R", line + 1, x + 1).as_bytes());
                }
                b'c' => self.replies.extend_from_slice(b"\x1b[?62;22c"),
                _ => {}
            },
            _ => {}
        }
    }

    fn private_mode(&mut self, mode: u16, on: bool) {
        match mode {
            1 => self.app_cursor = on,
            6 => {
                self.origin = on;
                self.move_to(0, 0);
            }
            7 => self.autowrap = on,
            25 => self.cursor_visible = on,
            47 | 1047 | 1049 => {
                if on && self.normal.is_none() {
                    let empty = vec![vec![Cell::BLANK; self.cols]; self.rows];
                    self.normal = Some((std::mem::replace(&mut self.screen, empty), self.cursor));
                } else if !on {
                    if let Some((screen, cursor)) = self.normal.take() {
                        self.screen = screen;
                        if mode == 1049 {
                            self.cursor = cursor;
                        }
                    }
                }
                self.region = (0, self.rows - 1);
            }
            1048 if on => self.saved = self.cursor,
            1048 => self.restore_cursor(),
            2004 => self.bracketed_paste = on,
            _ => {}
        }
    }

    fn erase(&mut self, y: usize, from: usize, to: usize) {
        let blank = self.blank();
        let line = &mut self.screen[y];
        if to >= self.cols {
            line.truncate(self.cols);
        }
        let to = to.min(self.cols);
        line[from.min(to)..to].fill(blank);
        self.cursor.wrap = false;
    }

    fn erase_display(&mut self, what: usize) {
        let Cursor { x, y, .. } = self.cursor;
        let lines = match what {
            0 => {
                self.erase(y, x, self.cols);
                y + 1..self.rows
            }
            1 => {
                self.erase(y, 0, x + 1);
                0..y
            }
            2 => 0..self.rows,
            3 => {
                self.history.clear();
                0..0
            }
            _ => 0..0,
        };
        for y in lines {
            self.erase(y, 0, self.cols);
        }
    }

    fn colours(&mut self, params: &[Vec<u16>]) {
        let style = &mut self.cursor.style;
        let mut i = 0;
        while let Some(p) = params.get(i) {
            i += 1;
            match p[0] {
                0 => *style = Style::default(),
                1 => style.bold = true,
                2 => style.dim = true,
                4 => style.underline = p.get(1) != Some(&0),
                7 => style.inverse = true,
                8 => style.hidden = true,
                22 => (style.bold, style.dim) = (false, false),
                24 => style.underline = false,
                27 => style.inverse = false,
                28 => style.hidden = false,
                n @ 30..=37 => style.fg = Colour::Indexed(n as u8 - 30),
                n @ 40..=47 => style.bg = Colour::Indexed(n as u8 - 40),
                n @ 90..=97 => style.fg = Colour::Indexed(n as u8 - 90 + 8),
                n @ 100..=107 => style.bg = Colour::Indexed(n as u8 - 100 + 8),
                39 => style.fg = Colour::Default,
                49 => style.bg = Colour::Default,
                n @ (38 | 48) => {
                    // `38;5;n`, `38;2;r;g;b`, and the same with colons in one parameter.
                    let (values, used): (Vec<u16>, usize) = if p.len() > 1 {
                        let mut values = p[1..].to_vec();
                        if values[0] == 2 && values.len() > 4 {
                            values.remove(1); // colour space
                        }
                        (values, 0)
                    } else {
                        let values: Vec<u16> = params[i..].iter().take(4).map(|p| p[0]).collect();
                        let used = match values.first() {
                            Some(5) => 2,
                            Some(2) => 4,
                            _ => 1,
                        };
                        (values, used)
                    };
                    i += used;
                    let colour = match values[..] {
                        [5, n, ..] => Colour::Indexed(n as u8),
                        [2, r, g, b, ..] => Colour::Rgb(r as u8, g as u8, b as u8),
                        _ => continue,
                    };
                    if n == 38 { style.fg = colour } else { style.bg = colour }
                }
                _ => {}
            }
        }
    }

    /// What to send for text from the clipboard.
    pub fn paste(&self, text: &str) -> Vec<u8> {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        let clean: String = text.chars().filter(|&c| c == '\r' || c == '\t' || !c.is_control()).collect();
        match self.bracketed_paste {
            true => format!("\x1b[200~{clean}\x1b[201~").into_bytes(),
            false => clean.into_bytes(),
        }
    }

    /// What to send for a key press.
    pub fn key(&self, key: &Key, physical: Physical, modifiers: Modifiers, text: Option<&str>) -> Option<Vec<u8>> {
        let (ctrl, alt, shift) = (modifiers.control(), modifiers.alt(), modifiers.shift());
        // AltGr arrives as Ctrl+Alt and types characters.
        if let Some(text) = text.filter(|t| ctrl == alt && !t.is_empty() && !t.chars().any(char::is_control)) {
            return Some(text.as_bytes().to_vec());
        }
        if let Key::Named(named) = key {
            // xterm: a parameter tells which modifiers were held.
            let held = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
            let letter = |c: char| match (held, self.app_cursor) {
                (1, true) => format!("\x1bO{c}"),
                (1, false) => format!("\x1b[{c}"),
                _ => format!("\x1b[1;{held}{c}"),
            };
            let number = |n: u8| if held == 1 { format!("\x1b[{n}~") } else { format!("\x1b[{n};{held}~") };
            let function = |c: char| if held == 1 { format!("\x1bO{c}") } else { format!("\x1b[1;{held}{c}") };
            let plain = |s: &str| if alt { format!("\x1b{s}") } else { s.into() };
            let sequence = match named {
                Named::Enter => plain("\r"),
                Named::Backspace => plain(if ctrl { "\x08" } else { "\x7f" }),
                Named::Tab if shift => "\x1b[Z".into(),
                Named::Tab => plain("\t"),
                Named::Escape => plain("\x1b"),
                Named::Space if ctrl => plain("\0"),
                Named::Space => plain(" "),
                Named::ArrowUp => letter('A'),
                Named::ArrowDown => letter('B'),
                Named::ArrowRight => letter('C'),
                Named::ArrowLeft => letter('D'),
                Named::Home => letter('H'),
                Named::End => letter('F'),
                Named::Insert => number(2),
                Named::Delete => number(3),
                Named::PageUp => number(5),
                Named::PageDown => number(6),
                Named::F1 => function('P'),
                Named::F2 => function('Q'),
                Named::F3 => function('R'),
                Named::F4 => function('S'),
                Named::F5 => number(15),
                Named::F6 => number(17),
                Named::F7 => number(18),
                Named::F8 => number(19),
                Named::F9 => number(20),
                Named::F10 => number(21),
                Named::F11 => number(23),
                Named::F12 => number(24),
                _ => return None,
            };
            return Some(sequence.into_bytes());
        }
        let ch = key.to_latin(physical).or_else(|| match key {
            Key::Character(c) => c.chars().next(),
            _ => None,
        })?;
        let mut bytes = Vec::new();
        if alt {
            bytes.push(0x1b);
        }
        match ch.to_ascii_uppercase() {
            c @ ('@'..='_') if ctrl => bytes.push(c as u8 & 0x1f),
            '2' if ctrl => bytes.push(0),
            '/' if ctrl => bytes.push(0x1f),
            _ if ctrl => return None,
            _ => bytes.extend(text.map_or_else(|| ch.to_string(), Into::into).bytes()),
        }
        Some(bytes)
    }
}

fn number(digits: &[u8]) -> u16 {
    digits.iter().fold(0u16, |n, d| n.saturating_mul(10).saturating_add(u16::from(d.wrapping_sub(b'0').min(9))))
}

/// The DEC line drawing characters, which menus use for their frames.
fn line_drawing(ch: char) -> char {
    const LINES: &str = "◆▒␉␌␍␊°±␤␋┘┐┌└┼⎺⎻─⎼⎽├┤┴┬│≤≥π≠£·";
    match ch {
        '`'..='~' => LINES.chars().nth(ch as usize - '`' as usize).unwrap_or(ch),
        _ => ch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::keyboard::key::Code;

    fn shown(t: &Terminal) -> Vec<String> {
        let text = |l: &Line| l.iter().map(|c| c.ch).filter(|&c| c != '\0').collect::<String>().trim_end().to_string();
        t.picture(0).lines.iter().map(text).collect()
    }

    fn after(cols: usize, rows: usize, output: &str) -> Terminal {
        let mut t = Terminal::new(cols, rows);
        t.feed(output.as_bytes());
        t
    }

    #[test]
    fn text_wraps_scrolls_and_stays_in_the_history() {
        let mut t = after(5, 2, "abcdefg\r\nx\r\ny");
        assert_eq!(shown(&t), ["x", "y"]);
        assert_eq!(t.history_len(), 2);
        let back = t.picture(2);
        assert_eq!(back.lines[0].iter().map(|c| c.ch).collect::<String>(), "abcde");
        assert_eq!(back.cursor, None);
        // Exactly full lines do not leave an empty one behind.
        t.feed(b"\x1b[2J\x1b[Habcde\r\nf");
        assert_eq!(shown(&t), ["abcde", "f"]);
    }

    #[test]
    fn cursor_movement_and_erasing() {
        let t = after(10, 4, "0123456789\x1b[2;3Hab\x1b[Ac\x1b[1;1H\x1b[2X\x1b[1;7H\x1b[K\x1b[4Gz\x1b[2P");
        assert_eq!(shown(&t), ["  2z", "  ab", "", ""]);
        let t = after(6, 3, "abc\x1b[2D\x1b[2@\r\nx\x1b[J\x1b[1;1H\x1b[L");
        assert_eq!(shown(&t), ["", "a  bc", "x"]);
        let t = after(6, 4, "1\r\n2\r\n3\r\n4\x1b[2;3r\x1b[3;1H\n\x1b[r\x1b[4;2H!");
        assert_eq!(shown(&t), ["1", "3", "", "4!"]);
        assert_eq!(t.history_len(), 0); // only whole-screen scrolling makes history
    }

    #[test]
    fn colours_are_understood_in_all_notations() {
        let t = after(9, 2, "\x1b[1;31ma\x1b[0mb\x1b[38;5;200mc\x1b[48;2;1;2;3md\x1b[38:2::9:8:7me\x1b[97;7mf\x1b[mg");
        let line = &t.picture(0).lines[0];
        assert_eq!((line[0].style.fg, line[0].style.bold), (Colour::Indexed(1), true));
        assert_eq!(line[1].style, Style::default());
        assert_eq!(line[2].style.fg, Colour::Indexed(200));
        assert_eq!((line[3].style.fg, line[3].style.bg), (Colour::Indexed(200), Colour::Rgb(1, 2, 3)));
        assert_eq!(line[4].style.fg, Colour::Rgb(9, 8, 7));
        assert_eq!((line[5].style.fg, line[5].style.inverse), (Colour::Indexed(15), true));
        assert_eq!(line[6].style, Style::default());
    }

    #[test]
    fn full_screen_programs_leave_the_shell_as_it_was() {
        let mut t = after(8, 3, "$ vi\x1b[?1049h\x1b[H\x1b[2J~\r\n~\x1b[?25l\x1b[?1h");
        assert_eq!(shown(&t), ["~", "~", ""]);
        assert_eq!((t.picture(0).cursor, t.history_len()), (None, 0));
        let up = |t: &Terminal| t.key(&Key::Named(Named::ArrowUp), Physical::Code(Code::ArrowUp), Modifiers::empty(), None);
        assert_eq!(up(&t).unwrap(), b"\x1bOA");
        t.feed(b"\x1b[?1l\x1b[?25h\x1b[?1049l");
        assert_eq!(shown(&t), ["$ vi", "", ""]);
        assert_eq!(t.picture(0).cursor, Some((4, 0)));
        assert_eq!(up(&t).unwrap(), b"\x1b[A");
    }

    #[test]
    fn unicode_wide_characters_and_line_drawing() {
        let mut t = Terminal::new(6, 2);
        for b in "ə漢\u{301}".bytes() {
            t.feed(&[b]); // characters arrive in pieces
        }
        t.feed(b"\xff\x1b(0lqk\x1b(B");
        assert_eq!(shown(&t), ["ə漢\u{fffd}┌─", "┐"]);
        // A wide character does not fit into the last column.
        assert_eq!(shown(&after(3, 2, "ab漢")), ["ab", "漢"]);
        assert_eq!(shown(&after(4, 2, "漢b\x1b[2G!")), [" !b", ""]);
    }

    #[test]
    fn questions_are_answered_and_strings_are_not_shown() {
        let mut t = after(20, 3, "\x1b]0;title\x07a\x1b]8;;http://x\x1b\\b\x1bPq#0\x1b\\c\x1b[6n\x1b[5n\x1b[c");
        assert_eq!(shown(&t)[0], "abc");
        assert_eq!(t.take_replies(), b"\x1b[1;4R\x1b[0n\x1b[?62;22c");
        assert!(t.take_replies().is_empty());
        // Nonsense does no harm.
        t.feed(b"\x1b[999999999999;5H\x1b[0;0r\x1b[99999S\x1b[99999L\x1b[99999@\x1b[99999P\x1b[;;;m\x1b[38m\x1b[38;5m\x1b[99999b");
        for seed in 0..60_000u32 {
            t.feed(&[(seed.wrapping_mul(2_654_435_761) >> 23) as u8]);
            if seed % 997 == 0 {
                t.resize(2 + seed as usize % 31, 2 + seed as usize % 7);
            }
        }
        t.picture(3);
    }

    #[test]
    fn resizing_keeps_the_cursor_line_and_the_history() {
        let mut t = after(10, 4, "1\r\n2\r\n3\r\nprompt$ ");
        t.resize(5, 2);
        assert_eq!(shown(&t), ["3", "promp"]);
        assert_eq!(t.history_len(), 2);
        t.resize(10, 4);
        assert_eq!(shown(&t), ["1", "2", "3", "prompt$"]);
        assert_eq!(t.picture(0).cursor.unwrap().1, 3);
        let mut t = after(10, 4, "$ ");
        t.resize(12, 2);
        assert_eq!((shown(&t), t.history_len()), (vec!["$".to_string(), String::new()], 0));
    }

    #[test]
    fn keys_are_sent_like_xterm_does() {
        let t = Terminal::new(80, 24);
        let ch = |c: &str, code, m, text| t.key(&Key::Character(c.into()), Physical::Code(code), m, text);
        assert_eq!(ch("a", Code::KeyA, Modifiers::empty(), Some("a")).unwrap(), b"a");
        assert_eq!(ch("c", Code::KeyC, Modifiers::CTRL, None).unwrap(), [3]);
        assert_eq!(ch("c", Code::KeyC, Modifiers::CTRL, Some("\u{3}")).unwrap(), [3]);
        // The same key on a Cyrillic layout.
        assert_eq!(ch("с", Code::KeyC, Modifiers::CTRL, None).unwrap(), [3]);
        assert_eq!(ch("b", Code::KeyB, Modifiers::ALT, Some("b")).unwrap(), b"\x1bb");
        assert_eq!(ch("q", Code::KeyQ, Modifiers::CTRL | Modifiers::ALT, Some("@")).unwrap(), b"@");
        let named = |n, m| t.key(&Key::Named(n), Physical::Code(Code::Enter), m, None);
        assert_eq!(named(Named::Enter, Modifiers::empty()).unwrap(), b"\r");
        assert_eq!(named(Named::Backspace, Modifiers::empty()).unwrap(), b"\x7f");
        assert_eq!(named(Named::ArrowLeft, Modifiers::CTRL).unwrap(), b"\x1b[1;5D");
        assert_eq!(named(Named::Delete, Modifiers::empty()).unwrap(), b"\x1b[3~");
        assert_eq!(named(Named::Shift, Modifiers::SHIFT), None);
        let mut t = t;
        assert_eq!(t.paste("a\r\nb\x1b\n"), b"a\rb\r");
        t.feed(b"\x1b[?2004h");
        assert_eq!(t.paste("x"), b"\x1b[200~x\x1b[201~");
    }
}
