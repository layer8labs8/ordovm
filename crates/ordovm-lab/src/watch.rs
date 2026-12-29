//! Live screen of a device over one TCP connection, with touch, mouse and keys going the other way.
//!
//! After the HTTP response head the service sends frames: a 24-byte header (`DBXW`, width,
//! height, first changed row, number of changed rows, compressed length; little-endian `u32`s)
//! and the changed rows as an LZ4 block of RGBA pixels. A header without rows only says that
//! the device is still there. A header with `DBXC` instead brings the mouse pointer of a desktop:
//! width, height, the hot point (x, y), and the compressed length. Clients send 12-byte messages
//! (kind, x, y).

use ordovm_ai::{AgentRuntime, LiveFrameReader, LiveTouchHandle, RgbaFrame, SharedRuntime, StreamPoll};
use ordovm_dev::virtio::gpu::{DisplayHandle, MouseCursor};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAGIC: [u8; 4] = *b"DBXW";
const CURSOR_MAGIC: [u8; 4] = *b"DBXC";
const HEADER_LEN: usize = 24;
const INPUT_LEN: usize = 12;
const ALIVE_INTERVAL: Duration = Duration::from_secs(1);
/// A side that hears nothing for this long considers the other one gone.
const SILENCE_LIMIT: Duration = Duration::from_secs(10);
const MAX_DIMENSION: u32 = 8192;
const MAX_CURSOR: u32 = 512;

/// Input sent from a viewer to the device, in pixels of the panel (rotation 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Down { x: i32, y: i32 },
    Move { x: i32, y: i32 },
    Up,
    /// Press and release a key, by Linux input event code.
    Key(u16),
    /// The mouse is here, with whatever buttons.
    Pointer { x: i32, y: i32 },
    /// A key or mouse button goes down or up, by Linux input event code.
    Press { code: u16, down: bool },
    /// Steps of the wheel.
    Wheel { right: i32, up: i32 },
    /// The viewer looks elsewhere: nothing is held any more.
    ReleaseAll,
    /// The viewer has room for a screen of this size.
    Room { width: i32, height: i32 },
}

impl Input {
    fn encode(self) -> [u8; INPUT_LEN] {
        let (kind, x, y) = match self {
            Input::Down { x, y } => (1u32, x, y),
            Input::Move { x, y } => (2, x, y),
            Input::Up => (3, 0, 0),
            Input::Key(code) => (4, i32::from(code), 0),
            Input::Pointer { x, y } => (5, x, y),
            Input::Press { code, down } => (6, i32::from(code), i32::from(down)),
            Input::Wheel { right, up } => (7, right, up),
            Input::ReleaseAll => (8, 0, 0),
            Input::Room { width, height } => (9, width, height),
        };
        let mut out = [0; INPUT_LEN];
        out[0..4].copy_from_slice(&kind.to_le_bytes());
        out[4..8].copy_from_slice(&x.to_le_bytes());
        out[8..12].copy_from_slice(&y.to_le_bytes());
        out
    }

    fn decode(raw: &[u8; INPUT_LEN]) -> Option<Self> {
        let word = |i: usize| i32::from_le_bytes(raw[i..i + 4].try_into().unwrap());
        let (x, y) = (word(4), word(8));
        match word(0) {
            1 => Some(Input::Down { x, y }),
            2 => Some(Input::Move { x, y }),
            3 => Some(Input::Up),
            4 => u16::try_from(x).ok().map(Input::Key),
            5 => Some(Input::Pointer { x, y }),
            6 => u16::try_from(x).ok().map(|code| Input::Press { code, down: y != 0 }),
            7 => Some(Input::Wheel { right: x, up: y }),
            8 => Some(Input::ReleaseAll),
            9 => Some(Input::Room { width: x, height: y }),
            _ => None,
        }
    }
}

/// Encode what changed from `previous` to `frame`; `None` when nothing did.
fn encode_changes(previous: Option<&RgbaFrame>, frame: &RgbaFrame) -> Option<Vec<u8>> {
    let row = frame.width as usize * 4;
    let same_size = previous.filter(|p| (p.width, p.height) == (frame.width, frame.height));
    let (first, last) = match same_size {
        None => (0, frame.height as usize),
        Some(p) => {
            let changed = |y: &usize| p.rgba[y * row..(y + 1) * row] != frame.rgba[y * row..(y + 1) * row];
            let first = (0..frame.height as usize).find(changed)?;
            (first, (first..frame.height as usize).rfind(changed).unwrap_or(first) + 1)
        }
    };
    let packed = lz4_flex::block::compress(&frame.rgba[first * row..last * row]);
    let mut out = header(frame.width, frame.height, first as u32, (last - first) as u32, packed.len() as u32);
    out.extend_from_slice(&packed);
    Some(out)
}

fn header(width: u32, height: u32, first: u32, rows: u32, len: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + len as usize);
    out.extend_from_slice(&MAGIC);
    for v in [width, height, first, rows, len] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// A pointer that the guest hides has no size.
fn encode_cursor(cursor: Option<&MouseCursor>) -> Vec<u8> {
    let fits = |c: &&MouseCursor| c.width.max(c.height) <= MAX_CURSOR;
    let packed = cursor.filter(fits).map(|c| (c, lz4_flex::block::compress(&c.rgba)));
    let mut out = match &packed {
        Some((c, packed)) => header(c.width, c.height, c.hot.0, c.hot.1, packed.len() as u32),
        None => header(0, 0, 0, 0, 0),
    };
    out[0..4].copy_from_slice(&CURSOR_MAGIC);
    out.extend(packed.into_iter().flat_map(|(_, packed)| packed));
    out
}

/// What a message of the service was about.
#[derive(Debug, PartialEq, Eq)]
enum News {
    Alive,
    Screen,
    Cursor(Option<MouseCursor>),
}

/// Read one message; pixels go into `screen`.
fn read_changes(reader: &mut impl Read, screen: &mut RgbaFrame) -> io::Result<News> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("screen stream: {what}"));
    let mut head = [0; HEADER_LEN];
    reader.read_exact(&mut head)?;
    let word = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
    if head[0..4] == CURSOR_MAGIC {
        let (width, height, len) = (word(4), word(8), word(20) as usize);
        if width == 0 || height == 0 {
            return Ok(News::Cursor(None));
        }
        let bytes = width as usize * height as usize * 4;
        if width.max(height) > MAX_CURSOR || len > lz4_flex::block::get_maximum_output_size(bytes) {
            return Err(bad("implausible pointer"));
        }
        let mut packed = vec![0; len];
        reader.read_exact(&mut packed)?;
        let rgba = lz4_flex::block::decompress(&packed, bytes).ok().filter(|p| p.len() == bytes);
        let rgba = rgba.ok_or_else(|| bad("damaged pointer"))?;
        return Ok(News::Cursor(Some(MouseCursor { width, height, hot: (word(12), word(16)), rgba })));
    }
    if head[0..4] != MAGIC {
        return Err(bad("wrong header"));
    }
    let (width, height, first, rows, len) = (word(4), word(8), word(12), word(16), word(20));
    if rows == 0 {
        return Ok(News::Alive);
    }
    if width > MAX_DIMENSION || height > MAX_DIMENSION || first.checked_add(rows).is_none_or(|end| end > height) {
        return Err(bad("implausible size"));
    }
    let row = width as usize * 4;
    let bytes = rows as usize * row;
    if len as usize > lz4_flex::block::get_maximum_output_size(bytes) {
        return Err(bad("implausible length"));
    }
    let mut packed = vec![0; len as usize];
    reader.read_exact(&mut packed)?;
    if (screen.width, screen.height) != (width, height) {
        if rows != height {
            return Err(bad("partial first frame"));
        }
        *screen = RgbaFrame { width, height, rgba: vec![0; height as usize * row] };
    }
    let target = &mut screen.rgba[first as usize * row..][..bytes];
    match lz4_flex::block::decompress_into(&packed, target) {
        Ok(n) if n == bytes => Ok(News::Screen),
        _ => Err(bad("damaged pixels")),
    }
}

/// What a watched device offers besides its agent runtime.
#[derive(Clone)]
pub struct Live {
    pub touch: LiveTouchHandle,
    pub frames: Frames,
}

/// Where new pictures come from without asking the guest.
#[derive(Clone)]
pub enum Frames {
    /// Android writes them into its own memory.
    Stream(LiveFrameReader),
    /// The kernel of a Linux desktop draws them on the virtual screen.
    Display(DisplayHandle),
}

impl Frames {
    fn poll(&self, seq: &mut u64) -> Result<StreamPoll, String> {
        match self {
            Frames::Stream(reader) => {
                let mut last = *seq as u32;
                let polled = reader.poll_if_newer(&mut last);
                *seq = u64::from(last);
                polled
            }
            Frames::Display(display) => Ok(match display.frame_since(seq) {
                Some((width, height, rgba)) => StreamPoll::Frame(RgbaFrame { width, height, rgba }),
                None => StreamPoll::Unchanged,
            }),
        }
    }

    fn is_attached(&self) -> bool {
        match self {
            Frames::Stream(reader) => reader.is_attached(),
            Frames::Display(_) => true,
        }
    }
}

/// Serve one viewer until it disconnects or `running` turns false.
pub(crate) fn serve(
    stream: &TcpStream,
    mut runtime: SharedRuntime,
    live: Option<Live>,
    running: &dyn Fn() -> bool,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(None)?;
    let mut out = stream.try_clone()?;
    out.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: ordovm-watch\r\n\r\n")?;

    if let Some(live) = &live {
        let (mut input, touch, frames) = (stream.try_clone()?, live.touch.clone(), live.frames.clone());
        std::thread::spawn(move || {
            let mut raw = [0; INPUT_LEN];
            while input.read_exact(&mut raw).is_ok() {
                match Input::decode(&raw) {
                    Some(Input::Down { x, y }) => touch.touch_down(x, y),
                    Some(Input::Move { x, y }) => touch.touch_move(x, y),
                    Some(Input::Up) => touch.touch_up(),
                    Some(Input::Key(code)) => touch.inject_code(code),
                    Some(Input::Pointer { x, y }) => touch.pointer_move(x, y),
                    Some(Input::Press { code, down }) => touch.press(code, down),
                    Some(Input::Wheel { right, up }) => touch.wheel(right, up),
                    Some(Input::ReleaseAll) => touch.release_all(),
                    Some(Input::Room { width, height }) => {
                        if let Frames::Display(display) = &frames {
                            display.ask_for_size(width.max(0) as u32, height.max(0) as u32);
                            touch.wake();
                        }
                    }
                    None => break,
                }
            }
            // Never leave a finger on the screen or a key down, and end the sending side as well.
            touch.release_all();
            let _ = input.shutdown(Shutdown::Both);
        });
    }

    let mut previous: Option<RgbaFrame> = None;
    let (mut seq, mut cursor_seq) = (0, 0);
    let mut last_sent = Instant::now();
    let mut last_poll: Option<Instant> = None;
    let result = loop {
        if !running() {
            break Ok(());
        }
        if let Some(Live { frames: Frames::Display(display), .. }) = &live {
            if let Some(cursor) = display.cursor_since(&mut cursor_seq) {
                if let Err(e) = out.write_all(&encode_cursor(cursor.as_ref())) {
                    break Err(e);
                }
            }
        }
        let frame = match live.as_ref().map(|l| l.frames.poll(&mut seq)) {
            Some(Ok(StreamPoll::Frame(frame))) => Some(frame),
            Some(Ok(StreamPoll::Unchanged)) => None,
            // Asking for a frame attaches the stream; without one this is the only source.
            _ if last_poll.is_none_or(|t| t.elapsed() > Duration::from_millis(250)) => {
                last_poll = Some(Instant::now());
                let frame = runtime.frame_rgba().ok();
                frame.filter(|_| !live.as_ref().is_some_and(|l| l.frames.is_attached()))
            }
            _ => None,
        };
        let message = match &frame {
            Some(frame) => encode_changes(previous.as_ref(), frame),
            None => None,
        };
        if frame.is_some() {
            previous = frame;
        }
        let message = match message {
            Some(message) => message,
            None if last_sent.elapsed() >= ALIVE_INTERVAL => header(0, 0, 0, 0, 0),
            None => {
                std::thread::sleep(Duration::from_millis(4));
                continue;
            }
        };
        if let Err(e) = out.write_all(&message) {
            break Err(e);
        }
        last_sent = Instant::now();
    };
    let _ = stream.shutdown(Shutdown::Both);
    result
}

/// Pass a watch request on to the process that owns the device, and everything back.
pub(crate) fn forward(viewer: &TcpStream, device: TcpStream, request: &str) -> io::Result<()> {
    for stream in [viewer, &device] {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(None)?;
    }
    (&device).write_all(request.as_bytes())?;
    let (mut input, mut to_device) = (viewer.try_clone()?, device.try_clone()?);
    std::thread::spawn(move || {
        let _ = io::copy(&mut input, &mut to_device);
        let _ = to_device.shutdown(Shutdown::Both);
    });
    let result = io::copy(&mut &device, &mut &*viewer);
    let _ = viewer.shutdown(Shutdown::Both);
    let _ = device.shutdown(Shutdown::Both);
    result.map(|_| ())
}

/// The request that opens a live connection: `watch` or `console`.
pub(crate) fn request(host_port: &str, token: &str, device: &str, what: &str) -> String {
    format!("GET /instances/{device}/{what} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\n\r\n")
}

/// Open a live connection to `device`; returns what the service sends after its answer, and
/// the way back.
pub(crate) fn open(host_port: &str, token: &str, device: &str, what: &str) -> io::Result<(BufReader<TcpStream>, TcpStream)> {
    let stream = TcpStream::connect(host_port)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(SILENCE_LIMIT))?;
    stream.set_write_timeout(Some(SILENCE_LIMIT))?;
    let mut out = stream.try_clone()?;
    out.write_all(request(host_port, token, device, what).as_bytes())?;
    let mut reader = BufReader::with_capacity(256 * 1024, stream);
    let mut status = String::new();
    reader.read_line(&mut status)?;
    let mut line = String::new();
    while reader.read_line(&mut line)? > 2 {
        line.clear();
    }
    if status.split_whitespace().nth(1) != Some("101") {
        let mut body = String::new();
        let _ = reader.take(4096).read_to_string(&mut body);
        return Err(io::Error::other(format!("cannot open the {what} of `{device}`: {} {body}", status.trim())));
    }
    Ok((reader, out))
}

/// Sends input of a viewer; clones share the connection.
#[derive(Clone)]
pub struct WatchInput {
    stream: Arc<Mutex<TcpStream>>,
}

impl WatchInput {
    pub fn send(&self, input: Input) -> io::Result<()> {
        self.stream.lock().unwrap_or_else(|e| e.into_inner()).write_all(&input.encode())
    }

    /// End the connection; the matching [`Watch::next`] returns an error.
    pub fn close(&self) {
        let _ = self.stream.lock().unwrap_or_else(|e| e.into_inner()).shutdown(Shutdown::Both);
    }
}

/// What [`Watch::next`] brings.
#[derive(Debug)]
pub enum Change<'a> {
    /// The device is alive and unchanged.
    Nothing,
    /// The whole screen after a change.
    Screen(&'a RgbaFrame),
    /// How the mouse pointer of the guest looks now; `None` when it is hidden.
    Cursor(Option<MouseCursor>),
}

/// Viewer side of a watch connection.
pub struct Watch {
    reader: BufReader<TcpStream>,
    input: WatchInput,
    screen: RgbaFrame,
}

impl Watch {
    /// Ask the service at `host_port` for the live screen of `device`.
    pub fn connect(host_port: &str, token: &str, device: &str) -> io::Result<Self> {
        let (reader, out) = open(host_port, token, device, "watch")?;
        Ok(Self {
            reader,
            input: WatchInput { stream: Arc::new(Mutex::new(out)) },
            screen: RgbaFrame { width: 0, height: 0, rgba: Vec::new() },
        })
    }

    pub fn input(&self) -> WatchInput {
        self.input.clone()
    }

    /// Wait for the next message.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> io::Result<Change<'_>> {
        Ok(match read_changes(&mut self.reader, &mut self.screen)? {
            News::Alive => Change::Nothing,
            News::Screen => Change::Screen(&self.screen),
            News::Cursor(cursor) => Change::Cursor(cursor),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, f: impl Fn(u32, u32) -> u8) -> RgbaFrame {
        let rgba = (0..height).flat_map(|y| (0..width).map(move |x| (x, y))).flat_map(|(x, y)| [f(x, y); 4]).collect();
        RgbaFrame { width, height, rgba }
    }

    #[test]
    fn only_changed_rows_travel_and_rebuild_the_screen() {
        let a = frame(16, 64, |x, y| (x * y) as u8);
        let b = frame(16, 64, |x, y| if (20..23).contains(&y) { 9 } else { (x * y) as u8 });
        let c = frame(64, 16, |x, _| x as u8);
        let mut wire = encode_changes(None, &a).unwrap();
        assert_eq!(encode_changes(Some(&a), &a), None);
        let delta = encode_changes(Some(&a), &b).unwrap();
        assert_eq!((delta[12], delta[16]), (20, 3)); // first row, number of rows
        wire.extend(delta);
        wire.extend(header(0, 0, 0, 0, 0));
        wire.extend(encode_changes(Some(&b), &c).unwrap());

        let mut reader = &wire[..];
        let mut screen = RgbaFrame { width: 0, height: 0, rgba: Vec::new() };
        assert_eq!(read_changes(&mut reader, &mut screen).unwrap(), News::Screen);
        assert_eq!(screen, a);
        assert_eq!(read_changes(&mut reader, &mut screen).unwrap(), News::Screen);
        assert_eq!(screen, b);
        assert_eq!(read_changes(&mut reader, &mut screen).unwrap(), News::Alive);
        assert_eq!(read_changes(&mut reader, &mut screen).unwrap(), News::Screen);
        assert_eq!(screen, c);
        assert!(read_changes(&mut reader, &mut screen).is_err());
    }

    #[test]
    fn damaged_messages_are_refused() {
        let mut screen = RgbaFrame { width: 0, height: 0, rgba: Vec::new() };
        for bad in [
            header(8, 8, 4, 8, 0),
            header(100_000, 8, 0, 8, 0),
            header(8, 8, 0, 8, u32::MAX),
            header(8, 8, 2, 2, 0),
            [header(8, 8, 0, 8, 4), vec![1, 2, 3, 4]].concat(),
            vec![0; HEADER_LEN],
        ] {
            assert!(read_changes(&mut &bad[..], &mut screen).is_err());
        }
    }

    #[test]
    fn the_mouse_pointer_travels_between_the_frames() {
        let cursor = MouseCursor { width: 2, height: 1, hot: (1, 0), rgba: vec![1, 2, 3, 4, 5, 6, 7, 8] };
        let mut screen = RgbaFrame { width: 0, height: 0, rgba: Vec::new() };
        for cursor in [Some(cursor), None] {
            let wire = encode_cursor(cursor.as_ref());
            assert_eq!(read_changes(&mut &wire[..], &mut screen).unwrap(), News::Cursor(cursor));
        }
        let mut huge = header(100_000, 100_000, 0, 0, 8);
        huge[0..4].copy_from_slice(&CURSOR_MAGIC);
        assert!(read_changes(&mut &huge[..], &mut screen).is_err());
    }

    #[test]
    fn input_messages_round_trip() {
        let desktop = [
            Input::Pointer { x: 0, y: 799 },
            Input::Press { code: 0x110, down: true },
            Input::Press { code: 30, down: false },
            Input::Wheel { right: 0, up: -3 },
            Input::ReleaseAll,
            Input::Room { width: 1366, height: 768 },
        ];
        let phone = [Input::Down { x: 5, y: -1 }, Input::Move { x: 719, y: 1279 }, Input::Up, Input::Key(580)];
        for input in phone.into_iter().chain(desktop) {
            assert_eq!(Input::decode(&input.encode()), Some(input));
        }
        assert_eq!(Input::decode(&[9; INPUT_LEN]), None);
    }
}
