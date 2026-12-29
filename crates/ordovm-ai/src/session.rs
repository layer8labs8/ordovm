//! Live AI Phone Agent session wrapping a `MicroVm`, post-boot `VmSnapshot`,
//! `VirtioInput`, 0-FPS `VirtioGpu`, and cached `SemanticUiTree`.

use crate::ui_tree::parse_android_ui_xml;
use ordovm_dev::virtio::gpu::{DisplayHandle, ScreenshotFormat, decode_png, encode_rgba};
use ordovm_dev::virtio::input::{InputInjector, KEY_LEFTSHIFT, key_of};
use ordovm_hv::regs::VmCounters;
use ordovm_mem::GuestMemory;
use ordovm_proto::{
    AgentAction, AndroidKey, GuestRequest, GuestResponse, GuestSystemMetrics, SemanticUiTree,
};
use ordovm_snap::{RestoreMetrics, VmSnapshot};
use serde_json::Value;
use ordovm_vmm::points::{DiskPoints, Point};
use ordovm_vmm::{MicroVm, VmmError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AiError {
    #[error("VMM error: {0}")]
    Vmm(#[from] VmmError),
    #[error("element id {0} not found in cached UI tree (call ui_tree first)")]
    UnknownElementId(u32),
    #[error("screenshot error: {0}")]
    Screenshot(String),
    #[error("guest error: {0}")]
    Guest(String),
    #[error("reset is not available: no reset snapshot was taken (started with --no-reset?)")]
    NoBaseSnapshot,
}

/// On-demand screenshot capture output (0-FPS idle CPU).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenshotResult {
    pub format: String,
    pub width: u32,
    pub height: u32,
    pub bytes_len: usize,
    pub elapsed_us: u64,
    pub flush_count: u64,
    pub base64_data: String,
}

/// What a running VM costs the host computer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostLoad {
    pub threads: Vec<ordovm_vmm::host_load::ThreadLoad>,
    pub private_mib: Option<usize>,
    /// Physical memory in use, of what `private_mib` counts and shared code.
    #[serde(default)]
    pub resident_mib: Option<usize>,
    pub vm_exits: u64,
}

/// Combined host + guest telemetry returned by `AgentRuntime::stats`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStats {
    pub host_counters: VmCounters,
    pub guest_metrics: GuestSystemMetrics,
    pub display_width: u32,
    pub display_height: u32,
    pub display_flushes: u64,
    pub actions_executed: u64,
    pub resets_executed: u64,
    pub last_reset_us: Option<u64>,
    /// Load of the process that runs the VM.
    #[serde(default)]
    pub host: HostLoad,
}

/// Guest logcat snapshot with crash/ANR anomaly lists.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogcatResult {
    pub lines: Vec<String>,
    pub crashes: Vec<String>,
    pub anrs: Vec<String>,
}

/// Core Stage 2 AI Phone Agent interface consumed by HTTP Server (`server.rs`), MCP (`mcp.rs`),
/// Desktop GUI (`ordovm-gui`), and remote HTTP clients (`client.rs`).
pub trait AgentRuntime: Send {
    fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError>;
    fn screenshot(
        &mut self,
        format: ScreenshotFormat,
        max_width: Option<u32>,
    ) -> Result<ScreenshotResult, AiError>;
    fn act(&mut self, action: AgentAction) -> Result<String, AiError>;
    fn reset(&mut self) -> Result<RestoreMetrics, AiError>;
    fn stats(&mut self) -> Result<AgentStats, AiError>;
    /// Run a program inside the guest (Android: as root); returns `(exit_code, stdout, stderr)`.
    fn exec(&mut self, program: &str, args: &[String], timeout_ms: u64) -> Result<(i32, String, String), AiError> {
        let _ = (program, args, timeout_ms);
        Err(AiError::Guest("command execution is not supported by this runtime".into()))
    }

    /// Install an APK from a host path into the guest.
    fn install_apk(&mut self, host_path: &Path) -> Result<String, AiError> {
        Err(AiError::Guest(format!(
            "APK install is not supported by this runtime ({})",
            host_path.display()
        )))
    }

    /// Freeze the guest and keep its state in the file `to`. This runtime is of no use afterwards.
    fn suspend(&mut self, to: &Path) -> Result<u64, AiError> {
        Err(AiError::Guest(format!("this runtime cannot be suspended to {}", to.display())))
    }

    /// Make a restore point of the machine, which runs on.
    fn add_point(&mut self, points: &DiskPoints, name: &str, settings: Value) -> Result<Point, AiError> {
        let _ = (points, settings);
        Err(AiError::Guest(format!("this runtime cannot make the restore point `{name}`")))
    }

    /// Capture recent logcat lines plus detected crashes and ANRs.
    fn logcat(&mut self, max_lines: usize) -> Result<LogcatResult, AiError> {
        let _ = max_lines;
        Err(AiError::Guest("logcat is not supported by this runtime".into()))
    }

    /// The current screen as raw RGBA, without image encoding; used by live displays.
    fn frame_rgba(&mut self) -> Result<RgbaFrame, AiError> {
        Err(AiError::Screenshot("raw frames are not supported by this runtime".into()))
    }
}

impl AgentRuntime for Box<dyn AgentRuntime> {
    fn add_point(&mut self, points: &DiskPoints, name: &str, settings: Value) -> Result<Point, AiError> {
        (**self).add_point(points, name, settings)
    }
    fn suspend(&mut self, to: &Path) -> Result<u64, AiError> {
        (**self).suspend(to)
    }
    fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
        (**self).ui_tree()
    }
    fn screenshot(
        &mut self,
        format: ScreenshotFormat,
        max_width: Option<u32>,
    ) -> Result<ScreenshotResult, AiError> {
        (**self).screenshot(format, max_width)
    }
    fn act(&mut self, action: AgentAction) -> Result<String, AiError> {
        (**self).act(action)
    }
    fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
        (**self).reset()
    }
    fn stats(&mut self) -> Result<AgentStats, AiError> {
        (**self).stats()
    }
    fn exec(
        &mut self,
        program: &str,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<(i32, String, String), AiError> {
        (**self).exec(program, args, timeout_ms)
    }
    fn install_apk(&mut self, host_path: &Path) -> Result<String, AiError> {
        (**self).install_apk(host_path)
    }
    fn logcat(&mut self, max_lines: usize) -> Result<LogcatResult, AiError> {
        (**self).logcat(max_lines)
    }
    fn frame_rgba(&mut self) -> Result<RgbaFrame, AiError> {
        (**self).frame_rgba()
    }
}

/// An uncompressed screen frame: `rgba.len() == width * height * 4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Magic bytes written at offset 0 of a guest's locked `DBXF` seqlock framebuffer.
pub const DBXF_MAGIC: [u8; 4] = *b"DBXF";
pub const DBXF_HEADER_LEN: usize = 64;

/// Lock-free real-time VirtIO-Input handle allowing a desktop GUI to inject touch presses,
/// smooth finger drags, and hardware keys directly into Android (< 1 ms) without waiting
/// for the `SharedRuntime` RPC lock.
#[derive(Clone)]
pub struct LiveTouchHandle {
    input: InputInjector,
    kick: Arc<dyn Fn() + Send + Sync>,
}

impl LiveTouchHandle {
    /// `kick` tells the guest that there is new input.
    pub fn new(input: InputInjector, kick: impl Fn() + Send + Sync + 'static) -> Self {
        Self { input, kick: Arc::new(kick) }
    }

    pub fn touch_down(&self, x: i32, y: i32) {
        self.input.touch_down(x, y);
        (self.kick)();
    }

    pub fn touch_move(&self, x: i32, y: i32) {
        self.input.touch_move(x, y);
        (self.kick)();
    }

    pub fn touch_up(&self) {
        self.input.touch_up();
        (self.kick)();
    }

    pub fn inject_tap(&self, x: i32, y: i32) {
        self.input.inject_tap(x, y);
        (self.kick)();
    }

    pub fn inject_swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, steps: u32) {
        self.input.inject_swipe(x1, y1, x2, y2, steps);
        (self.kick)();
    }

    /// Move the mouse, on a desktop.
    pub fn pointer_move(&self, x: i32, y: i32) {
        self.input.pointer_move(x, y);
        (self.kick)();
    }

    /// Press or release a key or mouse button by its Linux input event code.
    pub fn press(&self, evdev_code: u16, down: bool) {
        self.input.key(evdev_code, down);
        (self.kick)();
    }

    /// Let the guest see what has changed around it.
    pub fn wake(&self) {
        (self.kick)();
    }

    pub fn wheel(&self, right: i32, up: i32) {
        self.input.wheel(right, up);
        (self.kick)();
    }

    /// Let go of the screen and of every key.
    pub fn release_all(&self) {
        self.input.release_all();
        (self.kick)();
    }

    /// Press and release a key by its Linux input event code.
    pub fn inject_code(&self, evdev_code: u16) {
        self.input.inject_key(evdev_code);
        (self.kick)();
    }

    pub fn inject_key(&self, key: AndroidKey) {
        self.input.inject_key(key.linux_evdev_code());
        (self.kick)();
    }

    pub fn is_touch_active(&self) -> bool {
        self.input.is_touch_active()
    }
}

/// Outcome of polling the zero-copy `DBXF` seqlock shared framebuffer in guest RAM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamPoll {
    /// Guest HWC stream has not been discovered/attached yet.
    NotAttached,
    /// Attached, and the guest has not produced a new frame since `last_seq` (0.0% work).
    Unchanged,
    /// A brand-new tear-free RGBA frame was read directly out of guest RAM.
    Frame(RgbaFrame),
}

/// Thread-safe zero-copy reader for the guest's locked `DBXF` seqlock framebuffer.
///
/// Once the guest's physical page list (`page_frames`) is discovered via a single
/// `GuestRequest::ScreenFrame` RPC, every subsequent frame check reads 32 header bytes
/// straight out of `GuestMemory` (~10 ns when idle, ~0.3 ms on frame update) with zero
/// guest RPCs and without blocking `SharedRuntime`.
#[derive(Clone)]
pub struct LiveFrameReader {
    mem: Arc<GuestMemory>,
    pfns: Arc<Mutex<Option<Vec<u64>>>>,
}

impl LiveFrameReader {
    pub fn new(mem: Arc<GuestMemory>) -> Self {
        Self {
            mem,
            pfns: Arc::new(Mutex::new(None)),
        }
    }

    pub fn is_attached(&self) -> bool {
        self.pfns.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    pub fn attach_pfns(&self, page_frames: Vec<u64>) {
        *self.pfns.lock().unwrap_or_else(|e| e.into_inner()) = Some(page_frames);
    }

    pub fn detach(&self) {
        *self.pfns.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Sequence number of the current frame, without reading its pixels. `None` when not
    /// attached or while the guest is writing a frame.
    pub fn sequence(&self) -> Option<u32> {
        let first = *self.pfns.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.first()?;
        let mut hdr = [0u8; 12];
        self.mem.read_slice(first * 4096, &mut hdr).ok()?;
        let seq = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        (hdr[0..4] == DBXF_MAGIC && seq != 0 && seq & 1 == 0).then_some(seq)
    }

    /// Poll guest RAM for a new frame whose seqlock sequence differs from `*last_seq`.
    /// Using `!=` also refreshes automatically after a dirty-page snapshot reset!
    pub fn poll_if_newer(&self, last_seq: &mut u32) -> Result<StreamPoll, String> {
        let pfns = match self.pfns.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            Some(p) if !p.is_empty() => p,
            _ => return Ok(StreamPoll::NotAttached),
        };
        const PAGE: usize = 4096;
        let hdr_gpa = pfns[0] * PAGE as u64;

        for _attempt in 0..4 {
            let mut hdr = [0u8; 32];
            self.mem
                .read_slice(hdr_gpa, &mut hdr)
                .map_err(|e| format!("read DBXF header: {e}"))?;
            if hdr[0..4] != DBXF_MAGIC {
                return Ok(StreamPoll::NotAttached);
            }
            let version = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
            if version != 1 {
                return Err(format!("unsupported DBXF version {version}"));
            }
            let seq1 = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
            if seq1 == 0 {
                return Ok(StreamPoll::Unchanged);
            }
            // Odd sequence means guest writer is currently updating pixels: spin briefly.
            if seq1 & 1 != 0 {
                std::thread::yield_now();
                continue;
            }
            if seq1 == *last_seq {
                return Ok(StreamPoll::Unchanged);
            }

            let width = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
            let height = u32::from_le_bytes(hdr[16..20].try_into().unwrap());
            let format = u32::from_le_bytes(hdr[20..24].try_into().unwrap());
            let pixel_bytes = (width as usize)
                .checked_mul(height as usize)
                .and_then(|p| p.checked_mul(4))
                .ok_or("DBXF dimensions overflow")?;
            let total_needed = DBXF_HEADER_LEN + pixel_bytes;
            if width == 0 || height == 0 || total_needed > pfns.len() * PAGE {
                return Err(format!(
                    "DBXF frame {width}x{height} ({total_needed} B) exceeds {} mapped pages",
                    pfns.len()
                ));
            }

            let mut rgba = vec![0u8; pixel_bytes];
            let mut dst_off = 0usize;
            let mut src_off = DBXF_HEADER_LEN;
            while dst_off < pixel_bytes {
                let page_idx = src_off / PAGE;
                let page_off = src_off % PAGE;
                let take = (PAGE - page_off).min(pixel_bytes - dst_off);
                let gpa = pfns[page_idx] * PAGE as u64 + page_off as u64;
                self.mem
                    .read_slice(gpa, &mut rgba[dst_off..dst_off + take])
                    .map_err(|e| format!("read DBXF pixel page {page_idx}: {e}"))?;
                dst_off += take;
                src_off += take;
            }

            // Re-read sequence words to guarantee tear-free atomic snapshot.
            let mut check = [0u8; 32];
            self.mem
                .read_slice(hdr_gpa, &mut check)
                .map_err(|e| format!("recheck DBXF header: {e}"))?;
            let seq2 = u32::from_le_bytes(check[8..12].try_into().unwrap());
            let seq_end = u32::from_le_bytes(check[24..28].try_into().unwrap());
            if seq1 == seq2 && seq1 == seq_end {
                if format == 2 {
                    rgba.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                }
                *last_seq = seq1;
                return Ok(StreamPoll::Frame(RgbaFrame { width, height, rgba }));
            }
            std::thread::yield_now();
        }
        Ok(StreamPoll::Unchanged)
    }

    /// Always read the latest frame unconditionally (used for on-demand `screenshot()`).
    pub fn read_latest(&self) -> Result<Option<RgbaFrame>, String> {
        let mut seq = 0u32;
        match self.poll_if_newer(&mut seq)? {
            StreamPoll::Frame(frame) => Ok(Some(frame)),
            _ => Ok(None),
        }
    }
}

/// Decode raw `screencap` output (`width, height, format[, dataspace]` as little-endian
/// `u32`s, then pixels). Supports RGBA_8888 (1) and RGBX_8888 (2).
pub fn parse_screencap_raw(raw: &[u8]) -> Result<RgbaFrame, String> {
    let word = |i: usize| -> Option<u32> {
        raw.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let (Some(width), Some(height), Some(format)) = (word(0), word(1), word(2)) else {
        return Err(format!("screencap output too short ({} bytes)", raw.len()));
    };
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or("screencap dimensions overflow")?;
    // Android 12 writes a 16-byte header (with dataspace), older releases 12 bytes.
    let header = raw
        .len()
        .checked_sub(pixels)
        .filter(|h| *h == 12 || *h == 16)
        .ok_or_else(|| format!("unexpected screencap size {} for {width}x{height}", raw.len()))?;
    let mut rgba = raw[header..].to_vec();
    match format {
        1 => {}
        2 => rgba.chunks_exact_mut(4).for_each(|p| p[3] = 255),
        other => return Err(format!("unsupported screencap pixel format {other}")),
    }
    Ok(RgbaFrame { width, height, rgba })
}

/// Map a point of the rotated screen to the panel, which the touchscreen and the frame stream
/// use. `width` and `height` are those of the panel (rotation 0).
pub fn screen_to_panel(x: i32, y: i32, rotation: u8, width: u32, height: u32) -> (i32, i32) {
    let (w, h) = (width as i32, height as i32);
    match rotation {
        1 => (w - 1 - y, x),
        2 => (w - 1 - x, h - 1 - y),
        3 => (y, h - 1 - x),
        _ => (x, y),
    }
}

/// Turn a frame of the panel into the picture the user sees at `rotation`.
pub fn rotate_to_screen(frame: RgbaFrame, rotation: u8) -> RgbaFrame {
    if !(1..=3).contains(&rotation) {
        return frame;
    }
    let (w, h) = (frame.width, frame.height);
    let (out_w, out_h) = if rotation == 2 { (w, h) } else { (h, w) };
    let mut rgba = Vec::with_capacity(frame.rgba.len());
    for y in 0..out_h as i32 {
        for x in 0..out_w as i32 {
            let (px, py) = screen_to_panel(x, y, rotation, w, h);
            let at = (py as usize * w as usize + px as usize) * 4;
            rgba.extend_from_slice(&frame.rgba[at..at + 4]);
        }
    }
    RgbaFrame { width: out_w, height: out_h, rgba }
}

/// How long the screen may take to react to an action before it counts as "nothing changed".
const REACTION_TIME: Duration = Duration::from_millis(200);
/// Reuse a UI tree at most this long: some changes are not visible in the picture.
const TREE_MAX_AGE: Duration = Duration::from_secs(3);

/// A UI tree together with the frame it belongs to.
struct CachedTree {
    seq: u32,
    at: Instant,
    tree: SemanticUiTree,
}

/// Where screenshots come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenSource {
    /// The VirtIO-GPU 2D scanout the guest kernel draws into.
    VirtioGpu,
    /// `screencap` run inside the guest (Android composes its screen in userspace).
    GuestScreencap,
}

/// Live MicroVM-backed AI Phone Agent session.
pub struct LiveAgentSession {
    vm: MicroVm,
    /// Whether an agent of OrdoVM is inside; a system from an ISO file has none.
    has_agent: bool,
    base_snapshot: Option<VmSnapshot>,
    display: DisplayHandle,
    input: InputInjector,
    last_tree: Option<SemanticUiTree>,
    fallback_ui_xml: Option<String>,
    actions_executed: u64,
    resets_executed: u64,
    last_reset_us: Option<u64>,
    screen: ScreenSource,
    /// Budget for guest-side tools (`uiautomator`, `input`, `screencap` start a JVM on Android).
    guest_timeout: Duration,
    /// Allow raw VirtIO-Input injection when the guest cannot run an action itself.
    virtio_input_fallback: bool,
    /// Host directory shared with the guest (and its mount point inside the guest), used to
    /// hand files such as APKs to the guest.
    share: Option<(PathBuf, String)>,
    /// Whether the guest agent can hand out frames through guest RAM (`ScreenFrame`);
    /// `None` until first tried. Older agents only support PNG screenshots.
    raw_frames: Option<bool>,
    /// Zero-copy `DBXF` seqlock reader attached once the guest's HWC stream starts.
    frame_reader: LiveFrameReader,
    /// Whether input goes through the VirtIO touchscreen on Android; `None` until first tried.
    direct_input: Option<bool>,
    /// When the last action was sent, and the frame that was on the screen then.
    last_action: Option<(Instant, Option<u32>)>,
    tree_cache: Option<CachedTree>,
}

impl LiveAgentSession {
    /// For a system without an agent inside: there are its screen, its mouse and its keyboard.
    pub fn without_agent(mut self) -> Self {
        self.has_agent = false;
        self
    }

    /// Ask the agent inside.
    fn ask(&mut self, request: GuestRequest, patience: Duration) -> Result<GuestResponse, VmmError> {
        if !self.has_agent {
            return Err(VmmError::Rpc("this system has no agent of OrdoVM inside; only its screen, mouse and keyboard can be used".into()));
        }
        self.vm.rpc_call(request, patience)
    }

    /// Session for a booted Android guest: screenshots via `screencap`, all input through
    /// Android's own tools (Redroid removes `/dev/input`, so no raw evdev fallback), and
    /// generous timeouts for JVM-based tools. With `reset_snapshot` the reset snapshot is
    /// captured immediately (call this once Android has finished booting); without it the
    /// session uses no extra host memory for a RAM copy and `reset` is unavailable.
    pub fn new_android(vm: MicroVm, reset_snapshot: bool) -> Result<Self, AiError> {
        let mut session = Self::new(vm, reset_snapshot)?;
        session.screen = ScreenSource::GuestScreencap;
        session.guest_timeout = Duration::from_secs(30);
        session.virtio_input_fallback = false;
        Ok(session)
    }

    /// Like [`Self::new_android`], reusing a pre-captured or Quick-Boot-loaded base snapshot
    /// instead of capturing RAM a second time.
    pub fn new_android_with_snapshot(
        vm: MicroVm,
        base_snapshot: Option<VmSnapshot>,
    ) -> Result<Self, AiError> {
        let display = vm
            .display_handle()
            .unwrap_or_else(|| DisplayHandle::new(720, 1280));
        let input = vm
            .input_injector()
            .unwrap_or_else(|| InputInjector::new(720, 1280));
        let frame_reader = LiveFrameReader::new(vm.mem_arc());
        Ok(Self {
            vm,
            has_agent: true,
            base_snapshot,
            display,
            input,
            last_tree: None,
            fallback_ui_xml: None,
            actions_executed: 0,
            resets_executed: 0,
            last_reset_us: None,
            screen: ScreenSource::GuestScreencap,
            guest_timeout: Duration::from_secs(30),
            virtio_input_fallback: false,
            share: None,
            raw_frames: None,
            frame_reader,
            direct_input: None,
            last_action: None,
            tree_cache: None,
        })
    }

    /// Wrap a booted `MicroVm`, optionally capturing its base Dirty-Page Snapshot right away.
    pub fn new(vm: MicroVm, capture_base_snapshot: bool) -> Result<Self, AiError> {
        let display = vm
            .display_handle()
            .unwrap_or_else(|| DisplayHandle::new(720, 1280));
        let input = vm
            .input_injector()
            .unwrap_or_else(|| InputInjector::new(720, 1280));
        let base_snapshot = if capture_base_snapshot {
            Some(vm.capture_snapshot()?)
        } else {
            None
        };
        let frame_reader = LiveFrameReader::new(vm.mem_arc());
        Ok(Self {
            vm,
            has_agent: true,
            base_snapshot,
            display,
            input,
            last_tree: None,
            fallback_ui_xml: None,
            actions_executed: 0,
            resets_executed: 0,
            last_reset_us: None,
            screen: ScreenSource::VirtioGpu,
            guest_timeout: Duration::from_secs(5),
            virtio_input_fallback: true,
            share: None,
            raw_frames: None,
            frame_reader,
            direct_input: None,
            last_action: None,
            tree_cache: None,
        })
    }

    /// Non-blocking VirtIO-Input handle for real-time live touch/drag/keys in desktop GUIs.
    pub fn touch_handle(&self) -> LiveTouchHandle {
        LiveTouchHandle {
            input: self.input.clone(),
            kick: self.vm.kick_handle(),
        }
    }

    /// The virtual screen that the guest's kernel draws on.
    pub fn display(&self) -> DisplayHandle {
        self.display.clone()
    }

    /// Zero-copy shared guest-RAM frame reader for 60 FPS live GUI rendering without RPCs.
    pub fn frame_reader(&self) -> LiveFrameReader {
        self.frame_reader.clone()
    }

    /// Declare a host directory that the guest sees at `guest_mount` (9P share).
    pub fn with_share(mut self, host_dir: PathBuf, guest_mount: impl Into<String>) -> Self {
        self.share = Some((host_dir, guest_mount.into()));
        self
    }

    /// `(stored_bytes, uncompressed_bytes)` of the reset snapshot's RAM, if one was taken.
    pub fn reset_snapshot_size(&self) -> Option<(usize, usize)> {
        self.base_snapshot
            .as_ref()
            .map(|s| (s.ram.resident_bytes(), s.ram.uncompressed_bytes()))
    }

    pub fn screen_source(&self) -> ScreenSource {
        self.screen
    }

    /// The stream always shows the panel; turn a frame the way the user sees it, so that
    /// positions in it are the ones `act` and `ui_tree` use.
    fn upright(&mut self, frame: RgbaFrame) -> RgbaFrame {
        let rotation = self.display_rotation().unwrap_or(0);
        rotate_to_screen(frame, rotation)
    }

    /// Screen frame read straight from guest RAM: prefers the lock-free `DBXF` HWC stream
    /// (zero RPC per frame once attached), falling back to `GuestRequest::ScreenFrame`.
    fn guest_frame(&mut self) -> Result<RgbaFrame, AiError> {
        if let Ok(Some(frame)) = self.frame_reader.read_latest() {
            return Ok(self.upright(frame));
        }
        let (len, page_frames) = match self.ask(GuestRequest::ScreenFrame, self.guest_timeout)? {
            GuestResponse::ScreenFrame { len, page_frames, .. } => (len as usize, page_frames),
            GuestResponse::Error { code, message } => {
                return Err(AiError::Screenshot(format!("{code}: {message}")));
            }
            other => return Err(AiError::Screenshot(format!("unexpected reply: {other:?}"))),
        };
        const PAGE: usize = 4096;
        if page_frames.is_empty() || page_frames.len() != len.div_ceil(PAGE) {
            return Err(AiError::Screenshot(format!(
                "frame of {len} bytes came with {} pages",
                page_frames.len()
            )));
        }
        // Check if guest handed us a persistent `DBXF` seqlock HWC stream buffer.
        let mut magic = [0u8; 4];
        if self.vm.mem().read_slice(page_frames[0] * PAGE as u64, &mut magic).is_ok()
            && magic == DBXF_MAGIC
        {
            self.frame_reader.attach_pfns(page_frames);
            if let Some(frame) = self.frame_reader.read_latest().map_err(AiError::Screenshot)? {
                return Ok(self.upright(frame));
            }
            return Err(AiError::Screenshot("DBXF stream buffer had no ready frame".into()));
        }
        let mut raw = vec![0u8; len];
        for (chunk, pfn) in raw.chunks_mut(PAGE).zip(&page_frames) {
            self.vm
                .mem()
                .read_slice(pfn * PAGE as u64, chunk)
                .map_err(|e| AiError::Screenshot(format!("frame page {pfn:#x}: {e}")))?;
        }
        parse_screencap_raw(&raw).map_err(AiError::Screenshot)
    }

    /// Raw frame when the guest agent supports it, else a decoded PNG screenshot.
    fn guest_rgba(&mut self) -> Result<RgbaFrame, AiError> {
        if self.raw_frames != Some(false) {
            match self.guest_frame() {
                Ok(frame) => {
                    self.raw_frames = Some(true);
                    return Ok(frame);
                }
                // An older agent cannot parse the request: remember and use PNGs.
                Err(e) if self.raw_frames.is_none() => {
                    tracing::info!("raw screen frames unavailable ({e}); using PNG screenshots");
                    self.raw_frames = Some(false);
                }
                Err(e) => return Err(e),
            }
        }
        let (width, height, rgba) = self.guest_png()?;
        Ok(RgbaFrame { width, height, rgba })
    }

    fn guest_screencap(
        &mut self,
        format: ScreenshotFormat,
        max_width: Option<u32>,
    ) -> Result<(u32, u32, Vec<u8>), AiError> {
        let RgbaFrame { width: w, height: h, rgba } = self.guest_rgba()?;
        let bytes = encode_rgba(w, h, rgba, format, max_width).map_err(AiError::Screenshot)?;
        let (out_w, out_h) = match max_width {
            Some(mw) if mw > 0 && mw < w => (mw, ((h as u64 * mw as u64) / w as u64).max(1) as u32),
            _ => (w, h),
        };
        Ok((out_w, out_h, bytes))
    }

    /// PNG screenshot from `screencap -p`, decoded to RGBA.
    fn guest_png(&mut self) -> Result<(u32, u32, Vec<u8>), AiError> {
        use base64::Engine;
        let png_b64 = match self.ask(GuestRequest::Screenshot, self.guest_timeout)? {
            GuestResponse::Screenshot { png_base64, .. } => png_base64,
            GuestResponse::Error { code, message } => {
                return Err(AiError::Screenshot(format!("{code}: {message}")));
            }
            other => {
                return Err(AiError::Screenshot(format!("unexpected reply: {other:?}")));
            }
        };
        let png = base64::engine::general_purpose::STANDARD
            .decode(png_b64)
            .map_err(|e| AiError::Screenshot(format!("bad base64 from guest: {e}")))?;
        decode_png(&png).map_err(AiError::Screenshot)
    }

    /// Provide a fallback XML hierarchy when running minimal Linux guest without Android `uiautomator`.
    pub fn set_fallback_ui_xml(&mut self, xml: String) {
        self.fallback_ui_xml = Some(xml);
    }

    pub fn display_handle(&self) -> DisplayHandle {
        self.display.clone()
    }

    pub fn vm_mut(&mut self) -> &mut MicroVm {
        &mut self.vm
    }

    /// Remember that the screen is about to change.
    fn note_action(&mut self) {
        self.last_action = Some((Instant::now(), self.frame_reader.sequence()));
        self.tree_cache = None;
    }

    /// Give the screen time to react to the last action, so that what follows does not see
    /// the state before it.
    fn wait_for_reaction(&mut self) {
        let Some((at, seq)) = self.last_action.take() else { return };
        while at.elapsed() < REACTION_TIME {
            let now = self.frame_reader.sequence();
            if seq.is_some() && now.is_some() && now != seq {
                return;
            }
            std::thread::sleep(Duration::from_millis(4).min(REACTION_TIME.saturating_sub(at.elapsed())));
        }
    }

    /// Rotation of the Android display. `None` when the guest agent cannot tell, which also
    /// means that touches cannot be mapped to the panel.
    fn display_rotation(&mut self) -> Option<u8> {
        if self.screen != ScreenSource::GuestScreencap || self.direct_input == Some(false) {
            return None;
        }
        match self.ask(GuestRequest::DisplayState, Duration::from_secs(3)) {
            Ok(GuestResponse::DisplayState { rotation, touchscreen }) => {
                self.direct_input = Some(touchscreen);
                Some(rotation)
            }
            other => {
                // An older agent does not answer this request at all: ask only once.
                if self.direct_input.is_none() {
                    tracing::info!("no direct touch input ({other:?}); using the guest's `input` tool");
                    self.direct_input = Some(false);
                }
                None
            }
        }
    }

    /// Send an action through the virtual touchscreen, without any process in the guest.
    /// `None` means it cannot be sent that way and nothing was sent.
    fn inject_direct(&mut self, action: &AgentAction) -> Option<Result<String, AiError>> {
        if !matches!(
            action,
            AgentAction::TapXy { .. } | AgentAction::Swipe { .. } | AgentAction::Key { .. }
        ) {
            return None;
        }
        // Keys need no mapping, only a touchscreen that is known to work.
        let rotation = match (action, self.direct_input) {
            (AgentAction::Key { .. }, Some(true)) => 0,
            _ if self.input.is_mouse() => 0,
            _ => self.display_rotation()?,
        };
        if self.direct_input != Some(true) && !self.input.is_mouse() {
            return None;
        }
        let (w, h) = self.input.dimensions();
        let to_panel = |x: i32, y: i32| screen_to_panel(x, y, rotation, w, h);
        match *action {
            AgentAction::TapXy { x, y } => {
                let (x, y) = to_panel(x, y);
                self.input.inject_tap(x, y);
            }
            AgentAction::Swipe { x1, y1, x2, y2, duration_ms } => {
                let duration = Duration::from_millis(u64::from(duration_ms.max(1)));
                let (x, y) = to_panel(x1, y1);
                self.input.touch_down(x, y);
                self.vm.kick();
                let start = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_millis(8).min(duration));
                    let done = (start.elapsed().as_secs_f64() / duration.as_secs_f64()).min(1.0);
                    let at = |a: i32, b: i32| a + (f64::from(b - a) * done).round() as i32;
                    let (x, y) = to_panel(at(x1, x2), at(y1, y2));
                    self.input.touch_move(x, y);
                    self.vm.kick();
                    if done >= 1.0 {
                        break;
                    }
                }
                self.input.touch_up();
            }
            AgentAction::Key { key } => self.input.inject_key(key.linux_evdev_code()),
            _ => return None,
        }
        let queued = self.input.pending_count();
        self.vm.kick();
        let start = Instant::now();
        loop {
            match self.input.pending_count() {
                0 => return Some(Ok("ok".into())),
                left if start.elapsed() > Duration::from_millis(500) => {
                    self.input.clear();
                    self.direct_input = Some(false);
                    // Nothing taken at all: the guest does not serve the device.
                    if left >= queued && !matches!(action, AgentAction::Swipe { .. }) {
                        tracing::warn!("the guest ignores the virtual touchscreen; using its `input` tool");
                        return None;
                    }
                    return Some(Err(AiError::Guest(format!("{action:?} was only partly delivered"))));
                }
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// What needs a program in the session of a Linux desktop: it knows the keyboard layout.
    fn desktop_action(&mut self, action: &AgentAction) -> Option<Result<String, AiError>> {
        let args: Vec<&str> = match action {
            _ if !self.input.is_mouse() => return None,
            AgentAction::TypeText { text } if !self.has_agent => return Some(self.type_on_keyboard(text)),
            AgentAction::TypeText { text } => vec!["xdotool", "type", "--clearmodifiers", "--", text],
            AgentAction::Launch { package, .. } => vec!["setsid", "-f", package],
            _ => return None,
        };
        let args: Vec<String> = args.into_iter().map(String::from).collect();
        Some(match self.exec("ordovm-desktop", &args, 20_000) {
            Ok((0, _, _)) => Ok("ok".into()),
            Ok((code, _, stderr)) => Err(AiError::Guest(format!("{action:?} failed with exit={code}: {stderr}"))),
            Err(e) => Err(e),
        })
    }

    /// Press the keys that write `text`, on an American keyboard: the system may not be told
    /// what else to do with them.
    fn type_on_keyboard(&self, text: &str) -> Result<String, AiError> {
        let keys = text.chars().map(|c| key_of(c).ok_or(c)).collect::<Result<Vec<_>, _>>();
        let keys = keys.map_err(|c| AiError::Guest(format!("`{c}` is not on the American keyboard, and this system has no agent inside")))?;
        for (code, shift) in keys {
            if shift {
                self.input.key(KEY_LEFTSHIFT, true);
            }
            self.input.inject_key(code);
            if shift {
                self.input.key(KEY_LEFTSHIFT, false);
            }
            self.vm.kick();
            let begin = Instant::now();
            // Programs have to follow: what comes too fast is lost on its way to them.
            std::thread::sleep(Duration::from_millis(4));
            while self.input.pending_count() > 0 {
                if begin.elapsed() > Duration::from_millis(500) {
                    self.input.clear();
                    return Err(AiError::Guest("the system does not listen to its keyboard".into()));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok("ok".into())
    }

    /// Inject an action as raw evdev events over VirtIO-Input (used only when the guest
    /// cannot execute it natively).
    fn inject_virtio_fallback(&self, action: &AgentAction) -> Result<String, AiError> {
        match action {
            AgentAction::TapXy { x, y } => self.input.inject_tap(*x, *y),
            AgentAction::Swipe { x1, y1, x2, y2, .. } => {
                self.input.inject_swipe(*x1, *y1, *x2, *y2, 8)
            }
            AgentAction::Key { key } => self.input.inject_key(key.linux_evdev_code()),
            other => {
                return Err(AiError::Guest(format!(
                    "guest cannot execute {other:?} and it has no VirtIO-Input equivalent"
                )));
            }
        }
        // Push the queued evdev events into the running guest right away.
        self.vm.kick();
        Ok(format!("injected_virtio_input:{action:?}"))
    }
}

impl AgentRuntime for LiveAgentSession {
    fn add_point(&mut self, points: &DiskPoints, name: &str, settings: Value) -> Result<Point, AiError> {
        Ok(self.vm.add_point(points, name, settings)?)
    }

    fn suspend(&mut self, to: &Path) -> Result<u64, AiError> {
        Ok(self.vm.suspend(to)?)
    }

    fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
        self.wait_for_reaction();
        if self.screen == ScreenSource::GuestScreencap
            && !self.frame_reader.is_attached()
            && self.raw_frames != Some(false)
        {
            // Attaches the frame stream, which tells whether the screen changed.
            let _ = self.guest_frame();
        }
        let seq = self.frame_reader.sequence();
        if let Some(cached) = &self.tree_cache {
            if Some(cached.seq) == seq && cached.at.elapsed() < TREE_MAX_AGE {
                self.last_tree = Some(cached.tree.clone());
                return Ok(cached.tree.clone());
            }
        }
        let (w, h) = self.display.dimensions();
        let xml = match self.ask(GuestRequest::UiDump, self.guest_timeout) {
            Ok(GuestResponse::UiDumpXml { xml, .. }) => xml,
            Ok(GuestResponse::Error { message, .. }) => {
                if let Some(ref fb) = self.fallback_ui_xml {
                    fb.clone()
                } else {
                    return Err(AiError::Guest(message));
                }
            }
            Ok(other) => return Err(AiError::Guest(format!("unexpected UiDump reply: {other:?}"))),
            Err(e) => {
                if let Some(ref fb) = self.fallback_ui_xml {
                    fb.clone()
                } else {
                    return Err(AiError::Vmm(e));
                }
            }
        };
        let tree = parse_android_ui_xml(&xml, w, h);
        // Only a tree read while the picture stood still belongs to that picture.
        self.tree_cache = seq
            .filter(|_| self.frame_reader.sequence() == seq)
            .map(|seq| CachedTree { seq, at: Instant::now(), tree: tree.clone() });
        self.last_tree = Some(tree.clone());
        Ok(tree)
    }

    fn screenshot(
        &mut self,
        format: ScreenshotFormat,
        max_width: Option<u32>,
    ) -> Result<ScreenshotResult, AiError> {
        use base64::Engine;
        let t0 = Instant::now();
        let (width, height, bytes) = match self.screen {
            ScreenSource::VirtioGpu => {
                let (w, h) = self.display.dimensions();
                let bytes = self
                    .display
                    .capture_encoded(format, max_width)
                    .map_err(AiError::Screenshot)?;
                (max_width.map(|mw| mw.min(w)).unwrap_or(w), h, bytes)
            }
            ScreenSource::GuestScreencap => self.guest_screencap(format, max_width)?,
        };
        let elapsed_us = t0.elapsed().as_micros() as u64;
        let fmt_name = match format {
            ScreenshotFormat::Png => "png",
            ScreenshotFormat::Jpeg => "jpeg",
            ScreenshotFormat::Webp => "webp",
        };
        Ok(ScreenshotResult {
            format: fmt_name.into(),
            width,
            height,
            bytes_len: bytes.len(),
            elapsed_us,
            flush_count: self.display.flush_count(),
            base64_data: base64::engine::general_purpose::STANDARD.encode(&bytes),
        })
    }

    fn act(&mut self, action: AgentAction) -> Result<String, AiError> {
        let resolved = match action {
            AgentAction::TapId { id } => {
                let center = self
                    .last_tree
                    .as_ref()
                    .and_then(|t| t.find_center(id))
                    .ok_or(AiError::UnknownElementId(id))?;
                AgentAction::TapXy {
                    x: center[0],
                    y: center[1],
                }
            }
            other => other,
        };

        self.note_action();
        if let Some(done) = self.desktop_action(&resolved) {
            self.actions_executed += 1;
            return done;
        }
        if let Some(sent) = self.inject_direct(&resolved) {
            let summary = sent?;
            self.actions_executed += 1;
            // Measured from the end of the gesture.
            self.last_action = Some((Instant::now(), self.last_action.and_then(|(_, seq)| seq)));
            return Ok(summary);
        }

        // Deliver every action through exactly one channel; two would tap twice. What the
        // touchscreen cannot do (text, or a guest without it) goes to the guest's `input` /
        // `am` tools. Plain Linux guests have no such tools and get raw evdev events.
        let reply = self.ask(
            GuestRequest::InputAction {
                action: resolved.clone(),
            },
            self.guest_timeout,
        );
        let summary = match reply {
            Ok(GuestResponse::Ok { message }) => message,
            Ok(GuestResponse::ExecResult {
                exit_code: 0,
                stdout,
                ..
            }) => format!("ok {stdout}").trim_end().to_string(),
            Ok(GuestResponse::ExecResult {
                exit_code: 127, ..
            })
            | Err(_)
                if self.virtio_input_fallback =>
            {
                self.inject_virtio_fallback(&resolved)?
            }
            Err(e) => return Err(AiError::Vmm(e)),
            Ok(GuestResponse::ExecResult {
                exit_code, stderr, ..
            }) => {
                return Err(AiError::Guest(format!(
                    "action {resolved:?} failed with exit={exit_code}: {stderr}"
                )));
            }
            Ok(GuestResponse::Error { code, message }) => {
                return Err(AiError::Guest(format!("{code}: {message}")));
            }
            Ok(other) => {
                return Err(AiError::Guest(format!("unexpected InputAction reply: {other:?}")));
            }
        };

        self.actions_executed += 1;
        Ok(summary)
    }

    fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
        let Some(ref snap) = self.base_snapshot else {
            return Err(AiError::NoBaseSnapshot);
        };
        let metrics = self.vm.restore_snapshot_dirty(snap)?;
        self.last_action = None;
        self.tree_cache = None;
        self.last_tree = None;
        self.resets_executed += 1;
        self.last_reset_us = Some(metrics.elapsed_us);
        Ok(metrics)
    }

    fn stats(&mut self) -> Result<AgentStats, AiError> {
        let host_counters = self.vm.counters().unwrap_or_default();
        let guest_metrics = match self.ask(GuestRequest::GuestMetrics, Duration::from_secs(2)) {
            Ok(GuestResponse::Metrics(m)) => m,
            _ => GuestSystemMetrics::default(),
        };
        let (w, h) = self.display.dimensions();
        Ok(AgentStats {
            host_counters,
            guest_metrics,
            display_width: w,
            display_height: h,
            display_flushes: self.display.flush_count(),
            actions_executed: self.actions_executed,
            resets_executed: self.resets_executed,
            last_reset_us: self.last_reset_us,
            host: HostLoad {
                threads: ordovm_vmm::host_load::thread_loads(),
                private_mib: ordovm_vmm::host_load::private_memory_mib(),
                resident_mib: ordovm_vmm::host_load::resident_memory_mib(),
                vm_exits: self.vm.exits(),
            },
        })
    }

    fn exec(&mut self, program: &str, args: &[String], timeout_ms: u64) -> Result<(i32, String, String), AiError> {
        self.note_action();
        let seq = self.last_action.and_then(|(_, seq)| seq);
        let reply = self.ask(
            GuestRequest::Exec {
                program: program.to_string(),
                args: args.to_vec(),
                timeout_ms,
            },
            Duration::from_millis(timeout_ms) + Duration::from_secs(10),
        )?;
        self.last_action = Some((Instant::now(), seq));
        match reply {
            GuestResponse::ExecResult { exit_code, stdout, stderr, .. } => Ok((exit_code, stdout, stderr)),
            other => Err(AiError::Guest(format!("unexpected Exec reply: {other:?}"))),
        }
    }

    fn install_apk(&mut self, host_path: &Path) -> Result<String, AiError> {
        self.tree_cache = None;
        let Some((share_dir, guest_mount)) = self.share.clone() else {
            return Err(AiError::Guest("this session has no shared folder for APKs".into()));
        };
        let name = host_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| n.to_ascii_lowercase().ends_with(".apk"))
            .ok_or_else(|| AiError::Guest(format!("{} is not an .apk file", host_path.display())))?;
        let apk_dir = share_dir.join("apk");
        let target = apk_dir.join(&name);
        let already_shared = matches!(
            (host_path.canonicalize(), target.canonicalize()),
            (Ok(a), Ok(b)) if a == b
        );
        if !already_shared {
            std::fs::create_dir_all(&apk_dir)
                .and_then(|_| std::fs::copy(host_path, &target))
                .map_err(|e| AiError::Guest(format!("copying {} to the share: {e}", host_path.display())))?;
        }
        let guest_path = format!("{}/apk/{name}", guest_mount.trim_end_matches('/'));
        let reply = self.ask(
            GuestRequest::InstallApk {
                path: guest_path,
                grant_permissions: true,
            },
            Duration::from_secs(150),
        )?;
        match reply {
            GuestResponse::ExecResult { exit_code: 0, stdout, .. } => Ok(stdout.trim().to_string()),
            GuestResponse::ExecResult { exit_code, stdout, stderr, .. } => Err(AiError::Guest(format!(
                "pm install failed (exit {exit_code}): {} {}",
                stdout.trim(),
                stderr.trim()
            ))),
            other => Err(AiError::Guest(format!("unexpected InstallApk reply: {other:?}"))),
        }
    }

    fn logcat(&mut self, max_lines: usize) -> Result<LogcatResult, AiError> {
        let max_lines = max_lines.clamp(1, 5000);
        match self.ask(
            GuestRequest::Logcat {
                since_ms: None,
                max_lines,
            },
            self.guest_timeout,
        )? {
            GuestResponse::LogcatLines { lines, crashes, anrs } => {
                Ok(LogcatResult { lines, crashes, anrs })
            }
            GuestResponse::Error { message, .. } => Err(AiError::Guest(message)),
            other => Err(AiError::Guest(format!("unexpected Logcat reply: {other:?}"))),
        }
    }

    fn frame_rgba(&mut self) -> Result<RgbaFrame, AiError> {
        match self.screen {
            ScreenSource::GuestScreencap => self.guest_rgba(),
            ScreenSource::VirtioGpu => {
                let (width, height, rgba) =
                    self.display.get_rgba_frame().ok_or_else(|| AiError::Screenshot("nothing has been drawn yet".into()))?;
                Ok(RgbaFrame { width, height, rgba })
            }
        }
    }
}

/// Runtime whose real session is still being created on a background thread (an Android
/// boot takes about half a minute). Protocol handshakes such as MCP `initialize` and
/// `tools/list` do not need the guest and are answered right away; the first call that does
/// need it waits for the boot to finish.
pub struct DeferredRuntime<R: AgentRuntime> {
    pending: Option<std::sync::mpsc::Receiver<Result<R, String>>>,
    ready: Result<Option<R>, String>,
}

impl<R: AgentRuntime + 'static> DeferredRuntime<R> {
    /// Run `start` on a new thread; its result becomes the session.
    pub fn spawn<F>(start: F) -> Self
    where
        F: FnOnce() -> Result<R, String> + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(start());
        });
        Self { pending: Some(rx), ready: Ok(None) }
    }

    fn session(&mut self) -> Result<&mut R, AiError> {
        if let Some(rx) = self.pending.take() {
            self.ready = match rx.recv() {
                Ok(Ok(session)) => Ok(Some(session)),
                Ok(Err(e)) => Err(e),
                Err(_) => Err("the guest boot thread exited without a result".into()),
            };
        }
        match &mut self.ready {
            Ok(Some(session)) => Ok(session),
            Ok(None) => Err(AiError::Guest("guest session is not available".into())),
            Err(e) => Err(AiError::Guest(format!("guest failed to start: {e}"))),
        }
    }
}

impl<R: AgentRuntime + 'static> AgentRuntime for DeferredRuntime<R> {
    fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
        self.session()?.ui_tree()
    }
    fn screenshot(
        &mut self,
        format: ScreenshotFormat,
        max_width: Option<u32>,
    ) -> Result<ScreenshotResult, AiError> {
        self.session()?.screenshot(format, max_width)
    }
    fn act(&mut self, action: AgentAction) -> Result<String, AiError> {
        self.session()?.act(action)
    }
    fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
        self.session()?.reset()
    }
    fn stats(&mut self) -> Result<AgentStats, AiError> {
        self.session()?.stats()
    }
    fn exec(&mut self, program: &str, args: &[String], timeout_ms: u64) -> Result<(i32, String, String), AiError> {
        self.session()?.exec(program, args, timeout_ms)
    }
    fn install_apk(&mut self, host_path: &Path) -> Result<String, AiError> {
        self.session()?.install_apk(host_path)
    }
    fn logcat(&mut self, max_lines: usize) -> Result<LogcatResult, AiError> {
        self.session()?.logcat(max_lines)
    }
    fn frame_rgba(&mut self) -> Result<RgbaFrame, AiError> {
        self.session()?.frame_rgba()
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;

    fn raw(width: u32, height: u32, format: u32, header_words: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for w in [width, height, format, 0].into_iter().take(header_words) {
            out.extend_from_slice(&w.to_le_bytes());
        }
        for i in 0..width * height {
            out.extend_from_slice(&[i as u8, 2, 3, 0]);
        }
        out
    }

    #[test]
    fn screen_points_map_to_the_panel_in_every_rotation() {
        // A 2x3 panel whose pixels hold their own index.
        let frame = RgbaFrame { width: 2, height: 3, rgba: (0..6u8).flat_map(|i| [i; 4]).collect() };
        let pixels = |rotation| {
            let f = rotate_to_screen(frame.clone(), rotation);
            (f.width, f.height, f.rgba.chunks(4).map(|p| p[0]).collect::<Vec<_>>())
        };
        assert_eq!(pixels(0), (2, 3, vec![0, 1, 2, 3, 4, 5]));
        assert_eq!(pixels(1), (3, 2, vec![1, 3, 5, 0, 2, 4]));
        assert_eq!(pixels(2), (2, 3, vec![5, 4, 3, 2, 1, 0]));
        assert_eq!(pixels(3), (3, 2, vec![4, 2, 0, 5, 3, 1]));
        // Corners of a landscape phone.
        assert_eq!(screen_to_panel(0, 0, 1, 720, 1280), (719, 0));
        assert_eq!(screen_to_panel(1279, 719, 1, 720, 1280), (0, 1279));
        assert_eq!(screen_to_panel(0, 0, 3, 720, 1280), (0, 1279));
    }

    #[test]
    fn parses_android_12_and_older_screencap_headers() {
        let f = parse_screencap_raw(&raw(3, 2, 1, 4)).unwrap();
        assert_eq!((f.width, f.height, f.rgba.len()), (3, 2, 24));
        assert_eq!(&f.rgba[4..8], &[1, 2, 3, 0]);
        let f = parse_screencap_raw(&raw(3, 2, 1, 3)).unwrap();
        assert_eq!(f.rgba.len(), 24);
    }

    #[test]
    fn rgbx_frames_become_opaque_and_bad_input_is_rejected() {
        let f = parse_screencap_raw(&raw(2, 2, 2, 4)).unwrap();
        assert!(f.rgba.chunks_exact(4).all(|p| p[3] == 255));
        assert!(parse_screencap_raw(&raw(2, 2, 4, 4)).is_err());
        assert!(parse_screencap_raw(&[1, 2, 3]).is_err());
        let mut short = raw(2, 2, 1, 4);
        short.pop();
        assert!(parse_screencap_raw(&short).is_err());
    }

    #[test]
    fn dbxf_seqlock_reader_handles_updates_idle_tears_and_snapshot_reset() {
        let mem = Arc::new(GuestMemory::new(4 * 4096).unwrap());
        let reader = LiveFrameReader::new(Arc::clone(&mem));
        let mut last_seq = 0u32;
        assert_eq!(reader.poll_if_newer(&mut last_seq).unwrap(), StreamPoll::NotAttached);

        let write_frame = |seq_begin: u32, seq_end: u32, r: u8| {
            let mut hdr = [0u8; DBXF_HEADER_LEN];
            hdr[0..4].copy_from_slice(&DBXF_MAGIC);
            hdr[4..8].copy_from_slice(&1u32.to_le_bytes());
            hdr[8..12].copy_from_slice(&seq_begin.to_le_bytes());
            hdr[12..16].copy_from_slice(&2u32.to_le_bytes()); // width
            hdr[16..20].copy_from_slice(&2u32.to_le_bytes()); // height
            hdr[20..24].copy_from_slice(&1u32.to_le_bytes()); // RGBA8888
            hdr[24..28].copy_from_slice(&seq_end.to_le_bytes());
            mem.write_slice(4096, &hdr).unwrap();
            let px = [r, 10, 20, 255].repeat(4);
            mem.write_slice(4096 + DBXF_HEADER_LEN as u64, &px).unwrap();
        };

        reader.attach_pfns(vec![1, 2]);
        write_frame(2, 2, 0xAA);
        match reader.poll_if_newer(&mut last_seq).unwrap() {
            StreamPoll::Frame(f) => {
                assert_eq!((f.width, f.height), (2, 2));
                assert_eq!(f.rgba[0], 0xAA);
            }
            other => panic!("expected frame, got {other:?}"),
        }
        assert_eq!(last_seq, 2);
        assert_eq!(reader.sequence(), Some(2));
        // Same seq -> zero-copy Unchanged
        assert_eq!(reader.poll_if_newer(&mut last_seq).unwrap(), StreamPoll::Unchanged);

        // Odd seq (writer active) -> skipped cleanly without tearing
        write_frame(3, 2, 0xBB);
        assert_eq!(reader.poll_if_newer(&mut last_seq).unwrap(), StreamPoll::Unchanged);
        assert_eq!(reader.sequence(), None);

        // Next even seq -> delivered cleanly
        write_frame(4, 4, 0xCC);
        match reader.poll_if_newer(&mut last_seq).unwrap() {
            StreamPoll::Frame(f) => assert_eq!(f.rgba[0], 0xCC),
            other => panic!("expected frame 4, got {other:?}"),
        }
        assert_eq!(last_seq, 4);

        // Snapshot reset restores an older seq (2 < 4) -> still detected and refreshed!
        write_frame(2, 2, 0xAA);
        match reader.poll_if_newer(&mut last_seq).unwrap() {
            StreamPoll::Frame(f) => assert_eq!(f.rgba[0], 0xAA),
            other => panic!("expected snapshot-restored frame 2, got {other:?}"),
        }
        assert_eq!(last_seq, 2);
    }
}
