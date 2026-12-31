//! VirtIO-GPU (`DeviceID = 16`) — 0-FPS On-Demand Virtual Display for Stage 2 AI Agents.
//!
//! When the guest is idle, zero rendering work happens on the host (0.0% render CPU).
//! When a screenshot is requested, the active RGBA scanout surface is encoded on demand
//! into PNG, JPEG, or WebP in pure Rust via the `image` crate.

use crate::virtio::gpu3d::{Accelerator, CAPSETS, Wake};
use crate::virtio::mmio::{DeviceState, GpuResourceState, VirtioDevice};
use crate::virtio::queue::{VIRTIO_F_INDIRECT_DESC, VirtQueue};
use ordovm_mem::GuestMemory;
use image::{ImageBuffer, ImageFormat, Rgba};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex};

pub const VIRTIO_ID_GPU: u32 = 16;

/// The guest can draw in 3D with commands for the "virgl" driver.
const VIRTIO_GPU_F_VIRGL: u64 = 1;

pub(crate) const CTRL_HDR_LEN: usize = 24;

// VirtIO GPU 2D command IDs (VirtIO Spec 1.2 Section 5.7.6.7)
const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const CMD_UPDATE_CURSOR: u32 = 0x0300;
const CMD_MOVE_CURSOR: u32 = 0x0301;

const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1202;

const FMT_B8G8R8A8_UNORM: u32 = 1;
const FMT_B8G8R8X8_UNORM: u32 = 2;

#[derive(Debug, Clone, Copy)]
pub enum ScreenshotFormat {
    Png,
    Jpeg,
    Webp,
}

#[derive(Clone)]
struct BackingEntry {
    /// Where it begins in the picture, in bytes.
    start: usize,
    gpa: u64,
    len: u32,
}

/// The pieces of guest memory that make up a picture, in order.
fn backing(pieces: impl Iterator<Item = (u64, u32)>) -> Vec<BackingEntry> {
    let mut start = 0;
    pieces
        .map(|(gpa, len)| {
            let entry = BackingEntry { start, gpa, len };
            start += len as usize;
            entry
        })
        .collect()
}

/// Nothing shines through a screen, whatever the guest leaves in the last byte of a pixel.
fn make_opaque(rgba: &mut [u8]) {
    rgba.chunks_exact_mut(4).for_each(|p| p[3] = 255);
}

struct Resource2D {
    width: u32,
    height: u32,
    format: u32,
    backing: Vec<BackingEntry>,
    rgba: Vec<u8>,
}

impl Resource2D {
    fn new(width: u32, height: u32, format: u32) -> Self {
        Self {
            width,
            height,
            format,
            backing: Vec::new(),
            rgba: vec![0u8; (width as usize) * (height as usize) * 4],
        }
    }

    /// Bytes of the picture from `start` on, out of guest memory. What is missing stays as it is.
    fn read_backing(&self, mem: &GuestMemory, mut start: usize, mut out: &mut [u8]) {
        let first = self.backing.partition_point(|b| b.start + b.len as usize <= start);
        for piece in &self.backing[first..] {
            let within = start - piece.start;
            let take = out.len().min(piece.len as usize - within);
            let (now, rest) = out.split_at_mut(take);
            let _ = mem.read_slice(piece.gpa.wrapping_add(within as u64), now);
            (start, out) = (start + take, rest);
            if out.is_empty() {
                break;
            }
        }
    }

    /// Copy a rectangle from the guest backing pages into the host RGBA surface. Only its rows are
    /// read: most changes of a desktop are small.
    fn transfer_rect(&mut self, mem: &GuestMemory, rect: Rect) {
        let Some(rect) = rect.within(self.width, self.height) else { return };
        let stride = self.width as usize * 4;
        let mut row = vec![0u8; rect.width as usize * 4];
        for y in rect.y..rect.y + rect.height {
            let at = y as usize * stride + rect.x as usize * 4;
            self.read_backing(mem, at, &mut row);
            match self.format {
                // Mouse pointers have their opacity in the last byte even when they come as X8.
                FMT_B8G8R8A8_UNORM | FMT_B8G8R8X8_UNORM => row.chunks_exact_mut(4).for_each(|p| p.swap(0, 2)),
                _ => {}
            }
            self.rgba[at..at + row.len()].copy_from_slice(&row);
        }
    }

    /// An opaque copy of a part that is inside.
    fn cut(&self, rect: Rect) -> Vec<u8> {
        let (stride, len) = (self.width as usize * 4, rect.width as usize * 4);
        let mut part = Vec::with_capacity(len * rect.height as usize);
        for y in rect.y..rect.y + rect.height {
            part.extend_from_slice(&self.rgba[y as usize * stride + rect.x as usize * 4..][..len]);
        }
        make_opaque(&mut part);
        part
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn read(request: &[u8], at: usize) -> Self {
        let word = |i: usize| u32::from_le_bytes(request[at + i..at + i + 4].try_into().unwrap());
        Self { x: word(0), y: word(4), width: word(8), height: word(12) }
    }

    pub fn whole(width: u32, height: u32) -> Self {
        Self { x: 0, y: 0, width, height }
    }

    /// The part inside of a picture of this size.
    pub fn within(self, width: u32, height: u32) -> Option<Self> {
        self.both(Self::whole(width, height))
    }

    /// What two of them have in common.
    pub fn both(self, other: Self) -> Option<Self> {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        let right = self.x.saturating_add(self.width).min(other.x.saturating_add(other.width));
        let bottom = self.y.saturating_add(self.height).min(other.y.saturating_add(other.height));
        (x < right && y < bottom).then(|| Self { x, y, width: right - x, height: bottom - y })
    }
}

/// The mouse pointer as the guest wants it to look.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MouseCursor {
    pub width: u32,
    pub height: u32,
    /// The point of the picture that is at the position of the mouse.
    pub hot: (u32, u32),
    /// Colours are not multiplied with the opacity.
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for MouseCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MouseCursor({} x {}, hot at {:?})", self.width, self.height, self.hot)
    }
}

/// Thread-safe handle to read the latest on-demand display framebuffer & metrics.
#[derive(Clone)]
pub struct DisplayHandle {
    state: Arc<Mutex<DisplayState>>,
}

struct DisplayState {
    width: u32,
    height: u32,
    active_scanout_res: u32,
    flush_count: u64,
    rgba_frame: Vec<u8>,
    /// The resource that `rgba_frame` was copied from, and which part of it that is.
    frame_of: u32,
    frame_part: Rect,
    /// The part of a resource that the guest wants on the screen; empty for all of it.
    part: Rect,
    /// `None` until the guest shows a pointer, or when it hides it.
    cursor: Option<MouseCursor>,
    /// Counts the changes of the pointer; 0 when the guest has never set any.
    cursor_seq: u64,
    /// The size that the guest is to give its screen, once somebody has asked for one.
    wanted: Option<(u32, u32)>,
    /// The guest has not been told yet that `wanted` is new, and has not looked yet.
    tell: bool,
    unseen: bool,
}

impl DisplayState {
    /// The part of a picture of this size that is on the screen. Desktops may make their pictures
    /// a little larger than that.
    fn part_of(&self, (width, height): (u32, u32)) -> Rect {
        self.part.within(width, height).unwrap_or(Rect::whole(width, height))
    }

    /// Which part of a picture the screen needs when `changed` has changed: all that it shows of it
    /// if it has shown something else so far.
    fn needs(&self, resource: u32, size: (u32, u32), changed: Rect) -> Option<Rect> {
        let part = self.part_of(size);
        let known = (self.frame_of, self.frame_part) == (resource, part)
            && (self.width, self.height) == (part.width, part.height)
            && self.rgba_frame.len() == part.width as usize * part.height as usize * 4;
        if known { changed.both(part) } else { Some(part) }
    }

    /// Put a part of a picture on the screen, as [`Self::needs`] has asked for it. It is opaque.
    fn show(&mut self, resource: u32, size: (u32, u32), rect: Rect, rgba: Vec<u8>) {
        let part = self.part_of(size);
        if rect == part {
            (self.width, self.height, self.rgba_frame) = (part.width, part.height, rgba);
            (self.frame_of, self.frame_part) = (resource, part);
        } else {
            let line = rect.width as usize * 4;
            for (y, row) in ((rect.y - part.y) as usize..).zip(rgba.chunks_exact(line)) {
                let at = (y * part.width as usize + (rect.x - part.x) as usize) * 4;
                self.rgba_frame[at..at + line].copy_from_slice(row);
            }
        }
        self.flush_count += 1;
    }
}

impl DisplayHandle {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            state: Arc::new(Mutex::new(DisplayState {
                width,
                height,
                active_scanout_res: 0,
                flush_count: 0,
                // Lazy allocation: 0 bytes allocated until a guest GPU resource flushes or a frame is set!
                rgba_frame: Vec::new(),
                frame_of: 0,
                frame_part: Rect::default(),
                part: Rect::default(),
                cursor: None,
                cursor_seq: 0,
                wanted: None,
                tell: false,
                unseen: false,
            })),
        }
    }

    /// Current resident heap bytes held by the display framebuffer (`0` when headless/unused).
    pub fn allocated_bytes(&self) -> usize {
        self.state.lock().unwrap().rgba_frame.capacity()
    }

    pub fn dimensions(&self) -> (u32, u32) {
        let s = self.state.lock().unwrap();
        (s.width, s.height)
    }

    /// Ask the guest for a screen of this size, as if another monitor had been connected. It is up
    /// to its desktop whether it follows.
    pub fn ask_for_size(&self, width: u32, height: u32) {
        let mut s = self.state.lock().unwrap();
        let size = (width.clamp(320, 4096), height.clamp(200, 4096));
        if s.wanted.unwrap_or((s.width, s.height)) != size {
            (s.wanted, s.tell, s.unseen) = (Some(size), true, true);
        }
    }

    pub fn flush_count(&self) -> u64 {
        self.state.lock().unwrap().flush_count
    }

    /// Directly seed an RGBA frame (used for tests or headless synthetic frames).
    pub fn set_rgba_frame(&self, width: u32, height: u32, rgba: Vec<u8>) {
        let mut s = self.state.lock().unwrap();
        s.width = width;
        s.height = height;
        s.rgba_frame = rgba;
        s.frame_of = 0;
        s.flush_count += 1;
    }

    /// The picture on the screen if it has changed since `seen`, which starts at 0 and is moved
    /// to the present.
    pub fn frame_since(&self, seen: &mut u64) -> Option<(u32, u32, Vec<u8>)> {
        if std::mem::replace(seen, self.flush_count()) == *seen {
            return None;
        }
        self.get_rgba_frame()
    }

    /// The mouse pointer if it has changed since `seen`, in the same way.
    pub fn cursor_since(&self, seen: &mut u64) -> Option<Option<MouseCursor>> {
        let s = self.state.lock().unwrap();
        (std::mem::replace(seen, s.cursor_seq) != s.cursor_seq).then(|| s.cursor.clone())
    }

    /// Return a copy of the latest flushed RGBA scanout frame if one has been produced.
    pub fn get_rgba_frame(&self) -> Option<(u32, u32, Vec<u8>)> {
        let s = self.state.lock().unwrap();
        let expected = (s.width as usize) * (s.height as usize) * 4;
        if s.flush_count > 0 && s.rgba_frame.len() == expected {
            Some((s.width, s.height, s.rgba_frame.clone()))
        } else {
            None
        }
    }

    /// Encode the current active scanout frame on demand into PNG, JPEG, or WebP bytes.
    pub fn capture_encoded(
        &self,
        format: ScreenshotFormat,
        max_width: Option<u32>,
    ) -> Result<Vec<u8>, String> {
        let (w, h, pixels) = {
            let s = self.state.lock().unwrap();
            let expected = (s.width as usize) * (s.height as usize) * 4;
            let px = if s.rgba_frame.len() == expected {
                s.rgba_frame.clone()
            } else {
                vec![0u8; expected]
            };
            (s.width, s.height, px)
        };
        encode_rgba(w, h, pixels, format, max_width)
    }
}

/// Encode an RGBA8 frame as PNG/JPEG/WebP, optionally downscaled to `max_width` (aspect kept).
pub fn encode_rgba(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    format: ScreenshotFormat,
    max_width: Option<u32>,
) -> Result<Vec<u8>, String> {
    let img = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(width, height, rgba)
        .ok_or_else(|| "invalid framebuffer dimensions".to_string())?;

    let dyn_img = match max_width {
        Some(mw) if mw > 0 && mw < width => {
            let nh = ((height as u64 * mw as u64) / width as u64).max(1) as u32;
            image::DynamicImage::ImageRgba8(img).resize_exact(
                mw,
                nh,
                image::imageops::FilterType::Triangle,
            )
        }
        _ => image::DynamicImage::ImageRgba8(img),
    };

    let mut out = Cursor::new(Vec::new());
    match format {
        ScreenshotFormat::Png => {
            dyn_img
                .write_to(&mut out, ImageFormat::Png)
                .map_err(|e| format!("PNG encode failed: {e}"))?;
        }
        ScreenshotFormat::Jpeg => {
            let rgb = dyn_img.to_rgb8();
            rgb.write_to(&mut out, ImageFormat::Jpeg)
                .map_err(|e| format!("JPEG encode failed: {e}"))?;
        }
        ScreenshotFormat::Webp => {
            dyn_img
                .write_to(&mut out, ImageFormat::WebP)
                .map_err(|e| format!("WebP encode failed: {e}"))?;
        }
    }
    Ok(out.into_inner())
}

/// Decode a PNG into `(width, height, rgba8)`.
pub fn decode_png(png: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let img = image::load_from_memory_with_format(png, ImageFormat::Png)
        .map_err(|e| format!("PNG decode failed: {e}"))?
        .to_rgba8();
    Ok((img.width(), img.height(), img.into_raw()))
}

#[cfg(test)]
mod encode_tests {
    use super::*;

    #[test]
    fn png_roundtrip_and_downscaled_reencode() {
        let mut rgba = vec![0u8; 8 * 4 * 4];
        rgba[..4].copy_from_slice(&[255, 0, 0, 255]);
        let png = encode_rgba(8, 4, rgba.clone(), ScreenshotFormat::Png, None).unwrap();
        let (w, h, back) = decode_png(&png).unwrap();
        assert_eq!((w, h), (8, 4));
        assert_eq!(back, rgba);

        let small = encode_rgba(w, h, back, ScreenshotFormat::Png, Some(4)).unwrap();
        let (w2, h2, _) = decode_png(&small).unwrap();
        assert_eq!((w2, h2), (4, 2));
        assert!(decode_png(b"not a png").is_err());
    }

    /// A guest with one picture whose rows are spread over two pieces of memory.
    fn guest(format: u32) -> (Surfaces, GuestMemory) {
        let mem = GuestMemory::new(1 << 20).unwrap();
        let mut surfaces = Surfaces::new(DisplayHandle::new(64, 64));
        ask(&mut surfaces, &mem, CMD_RESOURCE_CREATE_2D, &[1, format, 8, 4]);
        // 128 bytes: 40 at 0x1000, the rest at 0x3000.
        ask(&mut surfaces, &mem, CMD_RESOURCE_ATTACH_BACKING, &[1, 2, 0x1000, 0, 40, 0, 0x3000, 0, 88, 0]);
        let bytes: Vec<u8> = (0..128).collect();
        mem.write_slice(0x1000, &bytes[..40]).unwrap();
        mem.write_slice(0x3000, &bytes[40..]).unwrap();
        (surfaces, mem)
    }

    fn request(command: u32, body: &[u32]) -> Vec<u8> {
        let mut request = vec![0; CTRL_HDR_LEN];
        request[..4].copy_from_slice(&command.to_le_bytes());
        request.extend(body.iter().flat_map(|w| w.to_le_bytes()));
        request
    }

    fn ask(surfaces: &mut Surfaces, mem: &GuestMemory, command: u32, body: &[u32]) {
        let answer = surfaces.command(&request(command, body), mem);
        assert_eq!(answer[..4], RESP_OK_NODATA.to_le_bytes(), "command {command:#x}");
    }

    #[test]
    fn only_the_changed_rectangle_is_taken_over() {
        let (mut surfaces, mem) = guest(FMT_B8G8R8X8_UNORM);
        let display = surfaces.display.clone();
        let mut seen = 0;
        ask(&mut surfaces, &mem, CMD_SET_SCANOUT, &[0, 0, 8, 4, 0, 1]);
        assert_eq!(display.frame_since(&mut seen), None);
        ask(&mut surfaces, &mem, CMD_TRANSFER_TO_HOST_2D, &[0, 0, 8, 4, 0, 0, 1, 0]);
        ask(&mut surfaces, &mem, CMD_RESOURCE_FLUSH, &[0, 0, 8, 4, 1, 0]);
        let (width, height, first) = display.frame_since(&mut seen).unwrap();
        assert_eq!((width, height), (8, 4));
        // The pixels 9 and 10 are on both sides of the gap.
        assert_eq!(first[36..44], [38, 37, 36, 255, 42, 41, 40, 255]);
        assert_eq!(display.frame_since(&mut seen), None);

        mem.write_slice(0x1000, &[200; 40]).unwrap();
        mem.write_slice(0x3000, &[200; 88]).unwrap();
        ask(&mut surfaces, &mem, CMD_TRANSFER_TO_HOST_2D, &[1, 1, 2, 2, 36, 0, 1, 0]);
        ask(&mut surfaces, &mem, CMD_RESOURCE_FLUSH, &[1, 1, 2, 2, 1, 0]);
        let (_, _, second) = display.frame_since(&mut seen).unwrap();
        let changed: Vec<usize> = (0..32).filter(|p| first[p * 4..p * 4 + 4] != second[p * 4..p * 4 + 4]).collect();
        assert_eq!(changed, [9, 10, 17, 18]);
        // Rectangles outside of the picture, as a broken guest may send them.
        for rect in [[8, 0, 1, 1], [0, 0, u32::MAX, u32::MAX], [u32::MAX, u32::MAX, 2, 2]] {
            let [x, y, w, h] = rect;
            ask(&mut surfaces, &mem, CMD_TRANSFER_TO_HOST_2D, &[x, y, w, h, 0, 0, 1, 0]);
            ask(&mut surfaces, &mem, CMD_RESOURCE_FLUSH, &[x, y, w, h, 1, 0]);
        }
    }

    #[test]
    fn a_screen_may_be_a_part_of_a_larger_picture() {
        let (mut surfaces, mem) = guest(FMT_B8G8R8X8_UNORM);
        let display = surfaces.display.clone();
        let mut seen = 0;
        ask(&mut surfaces, &mem, CMD_SET_SCANOUT, &[2, 1, 5, 2, 0, 1]);
        ask(&mut surfaces, &mem, CMD_TRANSFER_TO_HOST_2D, &[0, 0, 8, 4, 0, 0, 1, 0]);
        ask(&mut surfaces, &mem, CMD_RESOURCE_FLUSH, &[0, 0, 8, 4, 1, 0]);
        let (width, height, first) = display.frame_since(&mut seen).unwrap();
        assert_eq!((width, height, display.dimensions()), (5, 2, (5, 2)));
        // The first pixel is number 10 of the picture, and the second row begins with number 18.
        assert_eq!((&first[..4], &first[20..24]), (&[42, 41, 40, 255][..], &[74, 73, 72, 255][..]));

        // Of a change, only what is on the screen.
        mem.write_slice(0x3000, &[200; 88]).unwrap();
        ask(&mut surfaces, &mem, CMD_TRANSFER_TO_HOST_2D, &[0, 2, 4, 2, 64, 0, 1, 0]);
        ask(&mut surfaces, &mem, CMD_RESOURCE_FLUSH, &[0, 2, 4, 2, 1, 0]);
        let (_, _, second) = display.frame_since(&mut seen).unwrap();
        let changed: Vec<usize> = (0..10).filter(|p| first[p * 4..p * 4 + 4] != second[p * 4..p * 4 + 4]).collect();
        assert_eq!(changed, [5, 6]);
        ask(&mut surfaces, &mem, CMD_RESOURCE_FLUSH, &[0, 3, 8, 1, 1, 0]);
        assert_eq!(display.frame_since(&mut seen), None);

        let other = DisplayHandle::new(1, 1);
        Surfaces::new(other.clone()).restore(&surfaces.save(), &mem);
        assert_eq!(other.dimensions(), (5, 2));
        // The same picture with another part of it.
        ask(&mut surfaces, &mem, CMD_SET_SCANOUT, &[0, 0, 8, 4, 0, 1]);
        ask(&mut surfaces, &mem, CMD_RESOURCE_FLUSH, &[0, 0, 1, 1, 1, 0]);
        assert_eq!(display.frame_since(&mut seen).map(|(w, h, _)| (w, h)), Some((8, 4)));
        // An empty one, as a broken guest may have it.
        ask(&mut surfaces, &mem, CMD_RESOURCE_CREATE_2D, &[2, FMT_B8G8R8X8_UNORM, 0, 4]);
        ask(&mut surfaces, &mem, CMD_SET_SCANOUT, &[0, 0, 8, 4, 0, 2]);
        ask(&mut surfaces, &mem, CMD_RESOURCE_FLUSH, &[0, 0, 8, 4, 2, 0]);
        assert_eq!(display.dimensions(), (0, 4));
    }

    #[test]
    fn the_mouse_pointer_of_the_guest_is_known_outside() {
        let (mut surfaces, mem) = guest(FMT_B8G8R8X8_UNORM); // as Linux makes them
        let display = surfaces.display.clone();
        let mut seen = 0;
        assert_eq!(display.cursor_since(&mut seen), None);
        // Half transparent red, as the guest writes it: multiplied with the opacity.
        mem.write_slice(0x1000, &[0, 0, 64, 128]).unwrap();
        ask(&mut surfaces, &mem, CMD_TRANSFER_TO_HOST_2D, &[0, 0, 8, 4, 0, 0, 1, 0]);
        surfaces.cursor(&request(CMD_UPDATE_CURSOR, &[0, 5, 5, 0, 1, 3, 2, 0]));
        let cursor = display.cursor_since(&mut seen).unwrap().unwrap();
        assert_eq!((cursor.width, cursor.height, cursor.hot), (8, 4, (3, 2)));
        assert_eq!(cursor.rgba[..4], [127, 0, 0, 128]);

        // A machine that goes on from a file shows both at once.
        ask(&mut surfaces, &mem, CMD_SET_SCANOUT, &[0, 0, 8, 4, 0, 1]);
        let other = DisplayHandle::new(1, 1);
        Surfaces::new(other.clone()).restore(&surfaces.save(), &mem);
        assert_eq!(other.frame_since(&mut 0).map(|(w, h, _)| (w, h)), Some((8, 4)));
        assert_eq!(other.cursor_since(&mut 0), Some(Some(cursor)));

        surfaces.cursor(&request(CMD_MOVE_CURSOR, &[0, 9, 9, 0, 1, 0, 0, 0]));
        assert_eq!(display.cursor_since(&mut seen), None);
        surfaces.cursor(&request(CMD_UPDATE_CURSOR, &[0, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(display.cursor_since(&mut seen), Some(None));
        surfaces.cursor(&[0; 3]);
    }
}

/// Pictures in host memory and the commands that need nothing else.
pub(crate) struct Surfaces {
    display: DisplayHandle,
    resources: HashMap<u32, Resource2D>,
}

/// The start of every answer.
pub(crate) fn header(resp_type: u32, req_hdr: &[u8]) -> [u8; CTRL_HDR_LEN] {
    let mut h = [0u8; CTRL_HDR_LEN];
    h[0..4].copy_from_slice(&resp_type.to_le_bytes());
    // Preserve flags (bit 0 = FENCE) and fence_id (bytes 8..16) from request.
    if req_hdr.len() >= 16 {
        let flags = u32::from_le_bytes(req_hdr[4..8].try_into().unwrap());
        h[4..8].copy_from_slice(&(flags & 1).to_le_bytes());
        h[8..16].copy_from_slice(&req_hdr[8..16]);
    }
    h
}

pub(crate) fn nodata(request: &[u8]) -> Vec<u8> {
    header(RESP_OK_NODATA, request).to_vec()
}

impl Surfaces {
    pub(crate) fn new(display: DisplayHandle) -> Self {
        Self { display, resources: HashMap::new() }
    }

    /// Whether the guest shows this picture on its screen.
    pub(crate) fn shows(&self, resource: u32) -> bool {
        let shown = self.display.state.lock().unwrap().active_scanout_res;
        shown == 0 || shown == resource
    }

    /// The picture on the screen, or 0.
    pub(crate) fn shown(&self) -> u32 {
        self.display.state.lock().unwrap().active_scanout_res
    }

    /// Which part of a picture of the graphics card the screen needs when `changed` has changed.
    pub(crate) fn needs(&self, resource: u32, size: (u32, u32), changed: Rect) -> Option<Rect> {
        self.display.state.lock().unwrap().needs(resource, size, changed)
    }

    /// Put a part of a picture on the screen, as [`Self::needs`] has asked for it. It is opaque.
    pub(crate) fn show(&self, resource: u32, size: (u32, u32), rect: Rect, rgba: Vec<u8>) {
        self.display.state.lock().unwrap().show(resource, size, rect, rgba);
    }

    /// The number may come back for a different picture.
    pub(crate) fn forget(&self, resource: u32) {
        let mut s = self.display.state.lock().unwrap();
        if s.frame_of == resource {
            s.frame_of = 0;
        }
    }

    /// What comes through the queue of the mouse pointer. The position is that of the mouse
    /// outside, which knows it already.
    pub(crate) fn cursor(&self, req: &[u8]) {
        if req.len() < 56 {
            return;
        }
        let word = |i: usize| u32::from_le_bytes(req[i..i + 4].try_into().unwrap());
        let (command, resource, hot) = (word(0), word(40), (word(44), word(48)));
        if command != CMD_UPDATE_CURSOR && !(command == CMD_MOVE_CURSOR && resource == 0) {
            return;
        }
        let cursor = self.resources.get(&resource).map(|r| {
            let mut rgba = r.rgba.clone();
            for p in rgba.chunks_exact_mut(4).filter(|p| p[3] != 0 && p[3] != 255) {
                let opacity = u16::from(p[3]);
                p[..3].iter_mut().for_each(|c| *c = (u16::from(*c) * 255 / opacity).min(255) as u8);
            }
            MouseCursor { width: r.width, height: r.height, hot, rgba }
        });
        let mut s = self.display.state.lock().unwrap();
        if s.cursor != cursor || s.cursor_seq == 0 {
            s.cursor = cursor;
            s.cursor_seq += 1;
        }
    }

    pub(crate) fn command(&mut self, req: &[u8], mem: &GuestMemory) -> Vec<u8> {
        if req.len() < CTRL_HDR_LEN {
            return header(RESP_ERR_INVALID_RESOURCE_ID, req).to_vec();
        }
        let cmd_type = u32::from_le_bytes(req[0..4].try_into().unwrap());
        match cmd_type {
            CMD_GET_DISPLAY_INFO => {
                // Header (24B) + 16 display_one entries (24B each = 384B) = 408B
                let mut resp = vec![0u8; CTRL_HDR_LEN + 16 * 24];
                resp[..CTRL_HDR_LEN].copy_from_slice(&header(RESP_OK_DISPLAY_INFO, req));
                let wanted = self.display.state.lock().unwrap().wanted;
                let (w, h) = wanted.unwrap_or_else(|| self.display.dimensions());
                // Scanout 0: rect(x=0,y=0,w,h), enabled=1, flags=0
                let base = CTRL_HDR_LEN;
                resp[base + 8..base + 12].copy_from_slice(&w.to_le_bytes());
                resp[base + 12..base + 16].copy_from_slice(&h.to_le_bytes());
                resp[base + 16..base + 20].copy_from_slice(&1u32.to_le_bytes());
                resp
            }
            CMD_RESOURCE_CREATE_2D if req.len() >= 40 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let format = u32::from_le_bytes(req[28..32].try_into().unwrap());
                let width = u32::from_le_bytes(req[32..36].try_into().unwrap()).min(4096);
                let height = u32::from_le_bytes(req[36..40].try_into().unwrap()).min(4096);
                self.resources
                    .insert(res_id, Resource2D::new(width, height, format));
                header(RESP_OK_NODATA, req).to_vec()
            }
            CMD_RESOURCE_UNREF if req.len() >= 28 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                self.resources.remove(&res_id);
                self.forget(res_id);
                header(RESP_OK_NODATA, req).to_vec()
            }
            CMD_RESOURCE_ATTACH_BACKING if req.len() >= 32 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                let nr_entries = u32::from_le_bytes(req[28..32].try_into().unwrap()) as usize;
                if let Some(res) = self.resources.get_mut(&res_id) {
                    res.backing = backing(req[32..].chunks_exact(16).take(nr_entries).map(|entry| {
                        let gpa = u64::from_le_bytes(entry[..8].try_into().unwrap());
                        (gpa, u32::from_le_bytes(entry[8..12].try_into().unwrap()))
                    }));
                    header(RESP_OK_NODATA, req).to_vec()
                } else {
                    header(RESP_ERR_INVALID_RESOURCE_ID, req).to_vec()
                }
            }
            CMD_RESOURCE_DETACH_BACKING if req.len() >= 28 => {
                let res_id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                if let Some(res) = self.resources.get_mut(&res_id) {
                    res.backing.clear();
                }
                header(RESP_OK_NODATA, req).to_vec()
            }
            CMD_SET_SCANOUT if req.len() >= 48 => {
                let res_id = u32::from_le_bytes(req[44..48].try_into().unwrap());
                let mut s = self.display.state.lock().unwrap();
                (s.active_scanout_res, s.part) = (res_id, Rect::read(req, 24));
                header(RESP_OK_NODATA, req).to_vec()
            }
            CMD_TRANSFER_TO_HOST_2D if req.len() >= 56 => {
                let res_id = u32::from_le_bytes(req[48..52].try_into().unwrap());
                if let Some(res) = self.resources.get_mut(&res_id) {
                    res.transfer_rect(mem, Rect::read(req, 24));
                    header(RESP_OK_NODATA, req).to_vec()
                } else {
                    header(RESP_ERR_INVALID_RESOURCE_ID, req).to_vec()
                }
            }
            CMD_RESOURCE_FLUSH if req.len() >= 44 => {
                let res_id = u32::from_le_bytes(req[40..44].try_into().unwrap());
                if let Some(res) = self.resources.get(&res_id) {
                    let mut s = self.display.state.lock().unwrap();
                    if s.active_scanout_res == 0 || s.active_scanout_res == res_id {
                        let size = (res.width, res.height);
                        if let Some(rect) = s.needs(res_id, size, Rect::read(req, 24)) {
                            s.show(res_id, size, rect, res.cut(rect));
                        }
                    }
                }
                header(RESP_OK_NODATA, req).to_vec()
            }
            _ => header(RESP_OK_NODATA, req).to_vec(),
        }
    }

    pub(crate) fn save(&self) -> DeviceState {
        let mut resources: Vec<GpuResourceState> = self
            .resources
            .iter()
            .map(|(&id, r)| GpuResourceState {
                id,
                width: r.width,
                height: r.height,
                format: r.format,
                backing: r.backing.iter().map(|b| (b.gpa, b.len)).collect(),
            })
            .collect();
        resources.sort_by_key(|r| r.id);
        let display = self.display.state.lock().unwrap();
        DeviceState::Gpu {
            resources,
            active_scanout: display.active_scanout_res,
            part: display.part,
            cursor: display.cursor.clone(),
            graphics: None,
        }
    }

    pub(crate) fn restore(&mut self, state: &DeviceState, mem: &GuestMemory) {
        self.resources.clear();
        let DeviceState::Gpu {
            resources,
            active_scanout,
            part,
            cursor,
            ..
        } = state
        else {
            return;
        };
        for saved in resources {
            let mut res = Resource2D::new(saved.width.min(4096), saved.height.min(4096), saved.format);
            res.backing = backing(saved.backing.iter().copied());
            // Guest RAM is already restored, so the framebuffer pages hold snapshot-time pixels.
            res.transfer_rect(mem, Rect::whole(res.width, res.height));
            self.resources.insert(saved.id, res);
        }
        let mut s = self.display.state.lock().unwrap();
        (s.active_scanout_res, s.part) = (*active_scanout, *part);
        if let Some(res) = self.resources.get(active_scanout) {
            // The guest draws again only when something changes.
            let (size, rect) = ((res.width, res.height), s.part_of((res.width, res.height)));
            s.show(*active_scanout, size, rect, res.cut(rect));
        }
        if cursor.is_some() {
            s.cursor.clone_from(cursor);
            s.cursor_seq += 1;
        }
    }
}

enum Engine {
    /// Pictures only, right where the guest asks for them.
    Here(Surfaces),
    /// Everything, on a thread that has the host's graphics card.
    Card(Accelerator),
}

pub struct VirtioGpu {
    display: DisplayHandle,
    engine: Engine,
    queue_sizes: [u16; 2],
}

impl VirtioGpu {
    /// A screen without 3D: the guest draws on its CPU.
    pub fn new(display: DisplayHandle) -> Self {
        Self { engine: Engine::Here(Surfaces::new(display.clone())), display, queue_sizes: [64, 16] }
    }

    /// The guest draws on the host's graphics card. `wake` is called when an answer waits for
    /// the next [`VirtioDevice::poll_host_events`].
    pub fn accelerated(display: DisplayHandle, mem: Arc<GuestMemory>, wake: Wake) -> Result<Self, String> {
        let engine = Engine::Card(Accelerator::new(display.clone(), mem, wake)?);
        Ok(Self { engine, display, queue_sizes: [256, 16] })
    }

    pub fn is_accelerated(&self) -> bool {
        matches!(self.engine, Engine::Card(_))
    }

    pub fn display_handle(&self) -> DisplayHandle {
        self.display.clone()
    }
}

impl VirtioDevice for VirtioGpu {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_GPU
    }

    fn save_state(&self) -> DeviceState {
        match &self.engine {
            Engine::Here(surfaces) => surfaces.save(),
            Engine::Card(card) => card.save(),
        }
    }

    fn restore_state(&mut self, state: &DeviceState, mem: &GuestMemory) {
        match &mut self.engine {
            Engine::Here(surfaces) => surfaces.restore(state, mem),
            Engine::Card(card) => card.restore(state),
        }
    }

    fn finish_work(&mut self) {
        if let Engine::Card(card) = &self.engine {
            card.finish();
        }
    }

    fn reset(&mut self) {
        if let Engine::Card(card) = &self.engine {
            card.reset();
        }
    }

    fn poll_host_events(&mut self, queues: &mut [VirtQueue], mem: &GuestMemory) -> bool {
        match (&self.engine, queues.first_mut()) {
            (Engine::Card(card), Some(queue)) => card.deliver(queue, mem),
            _ => false,
        }
    }

    fn features(&self) -> u64 {
        // The list of the pages of a large texture does not fit in the queue. Linux would wait for
        // room in it forever.
        VIRTIO_F_INDIRECT_DESC | if self.is_accelerated() { VIRTIO_GPU_F_VIRGL } else { 0 }
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // virtio_gpu_config: events_read, events_clear, num_scanouts, num_capsets (all u32)
        let capsets = if self.is_accelerated() { CAPSETS.len() as u32 } else { 0 };
        let mut cfg = [0u8; 16];
        cfg[0] = u8::from(self.display.state.lock().unwrap().unseen);
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes());
        cfg[12..16].copy_from_slice(&capsets.to_le_bytes());
        let off = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        if offset == 4 && data.first().is_some_and(|b| b & 1 != 0) {
            self.display.state.lock().unwrap().unseen = false;
        }
    }

    fn config_changed(&mut self) -> bool {
        std::mem::take(&mut self.display.state.lock().unwrap().tell)
    }

    fn process_queue(&mut self, queue_idx: usize, queue: &mut VirtQueue, mem: &GuestMemory) -> bool {
        if queue_idx > 1 {
            return false;
        }
        let mut used_any = false;
        while let Some(chain) = queue.pop(mem) {
            let written = match &mut self.engine {
                Engine::Card(card) if queue_idx == 0 => {
                    card.command(chain);
                    continue;
                }
                Engine::Here(surfaces) if queue_idx == 0 => match chain.read_all(mem) {
                    Some(req) => chain.write_all(mem, &surfaces.command(&req, mem)).unwrap_or(0),
                    None => 0,
                },
                Engine::Here(surfaces) => {
                    surfaces.cursor(&chain.read_all(mem).unwrap_or_default());
                    0
                }
                Engine::Card(card) => {
                    card.cursor(chain.read_all(mem).unwrap_or_default());
                    0
                }
            };
            queue.add_used(mem, chain.head_index, written);
            used_any = true;
        }
        used_any
    }
}
