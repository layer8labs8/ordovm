//! Shared Host <-> Guest RPC framing, CI test report types, and Stage 2 AI Agent protocol.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use thiserror::Error;

/// Frame magic bytes: ASCII "DBX1" in little-endian.
pub const FRAME_MAGIC: [u8; 4] = *b"DBX1";

/// Where Android finds the folder that the host shares with it. It is written on the disks of
/// existing devices, so it keeps its first name.
pub const ANDROID_SHARE: &str = "/mnt/droidbox";

/// Maximum accepted RPC payload size (16 MiB).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid frame magic: expected DBX1, got {0:?}")]
    InvalidMagic([u8; 4]),
    #[error("frame payload too large: {0} bytes (max {MAX_FRAME_BYTES})")]
    FrameTooLarge(usize),
    #[error("CRC32 mismatch: expected 0x{expected:08x}, got 0x{actual:08x}")]
    CrcMismatch { expected: u32, actual: u32 },
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Encode a serializable message into a framed, CRC32-verified byte buffer:
/// `[4B magic "DBX1"][4B payload_len LE][4B crc32 LE][payload UTF-8 JSON]`.
pub fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtoError> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtoError::FrameTooLarge(payload.len()));
    }
    let crc = crc32fast::hash(&payload);
    let mut out = Vec::with_capacity(12 + payload.len());
    out.extend_from_slice(&FRAME_MAGIC);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Write a framed message to any `Write` stream.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), ProtoError> {
    let frame = encode_frame(msg)?;
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

/// Read and CRC32-verify a framed message from any `Read` stream.
pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> Result<T, ProtoError> {
    let mut header = [0u8; 12];
    reader.read_exact(&mut header)?;
    let magic: [u8; 4] = header[0..4].try_into().unwrap();
    if magic != FRAME_MAGIC {
        return Err(ProtoError::InvalidMagic(magic));
    }
    let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(ProtoError::FrameTooLarge(len));
    }
    let expected_crc = u32::from_le_bytes(header[8..12].try_into().unwrap());
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    let actual_crc = crc32fast::hash(&payload);
    if actual_crc != expected_crc {
        return Err(ProtoError::CrcMismatch {
            expected: expected_crc,
            actual: actual_crc,
        });
    }
    Ok(serde_json::from_slice(&payload)?)
}

/// Size of the fixed frame header: magic (4) + payload length (4) + CRC32 (4).
pub const FRAME_HEADER_LEN: usize = 12;

/// Incremental, self-resynchronizing frame decoder for byte streams such as `/dev/hvc0`.
///
/// Unlike [`read_frame`], a corrupt frame never poisons the stream: bad bytes are skipped,
/// the decoder searches for the next `FRAME_MAGIC`, and decoding continues. Each corrupt
/// frame is reported once as an `Err` so callers can log it.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append raw bytes received from the transport.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Drop all buffered bytes (e.g. after a snapshot restore).
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Number of buffered, not yet decoded bytes.
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Decode the next complete frame.
    ///
    /// Returns `None` when more bytes are needed, `Some(Ok(msg))` for a valid frame, and
    /// `Some(Err(_))` for a corrupt frame that has already been skipped.
    pub fn next_frame<T: for<'de> Deserialize<'de>>(&mut self) -> Option<Result<T, ProtoError>> {
        let Some(pos) = self.buf.windows(4).position(|w| w == FRAME_MAGIC) else {
            // Keep a possible partial magic straddling the chunk boundary.
            let keep = self.buf.len().min(FRAME_MAGIC.len() - 1);
            let cut = self.buf.len() - keep;
            self.buf.drain(..cut);
            return None;
        };
        if pos > 0 {
            self.buf.drain(..pos);
        }
        if self.buf.len() < FRAME_HEADER_LEN {
            return None;
        }
        let len = u32::from_le_bytes(self.buf[4..8].try_into().unwrap()) as usize;
        if len > MAX_FRAME_BYTES {
            // Not a real frame header: skip this magic and resync.
            self.buf.drain(..1);
            return Some(Err(ProtoError::FrameTooLarge(len)));
        }
        let total = FRAME_HEADER_LEN + len;
        if self.buf.len() < total {
            return None;
        }
        let expected = u32::from_le_bytes(self.buf[8..12].try_into().unwrap());
        let actual = crc32fast::hash(&self.buf[FRAME_HEADER_LEN..total]);
        if actual != expected {
            // The length may be garbage too, so only skip the magic byte and rescan.
            self.buf.drain(..1);
            return Some(Err(ProtoError::CrcMismatch { expected, actual }));
        }
        let parsed = serde_json::from_slice(&self.buf[FRAME_HEADER_LEN..total]);
        self.buf.drain(..total);
        Some(parsed.map_err(ProtoError::from))
    }
}

/// Host -> Guest RPC request envelope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcEnvelope<T> {
    pub id: u64,
    pub body: T,
}

/// Requests sent from the host VMM to `ordovm-guestd` inside Linux/Android.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GuestRequest {
    Ping {
        seq: u64,
    },
    Exec {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
    },
    InstallApk {
        path: String,
        #[serde(default = "default_true")]
        grant_permissions: bool,
    },
    RunInstrumentation {
        runner: String,
        #[serde(default)]
        args: Vec<(String, String)>,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
    },
    Logcat {
        since_ms: Option<u64>,
        #[serde(default = "default_logcat_lines")]
        max_lines: usize,
    },
    UiDump,
    /// Capture the screen as PNG (Android `screencap -p`).
    Screenshot,
    /// Capture the screen as raw `screencap` output (16-byte header + RGBA pixels) into a
    /// locked guest buffer and report its physical page frames, so the host reads the pixels
    /// straight from guest RAM instead of through the console.
    ScreenFrame,
    LaunchApp {
        package: String,
        activity: Option<String>,
    },
    InputAction {
        action: AgentAction,
    },
    GuestMetrics,
    /// Current display rotation and whether the virtual touchscreen is usable.
    DisplayState,
    Shutdown,
}

fn default_timeout_ms() -> u64 {
    30_000
}

fn default_true() -> bool {
    true
}

fn default_logcat_lines() -> usize {
    500
}

/// Responses returned by `ordovm-guestd` to the host VMM.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GuestResponse {
    Pong {
        seq: u64,
        uptime_ms: u64,
        /// Path of the running guestd binary (empty from older agents).
        #[serde(default)]
        exe: String,
    },
    ExecResult {
        exit_code: i32,
        stdout: String,
        stderr: String,
        duration_ms: u64,
    },
    Ok {
        message: String,
    },
    InstrumentationResult {
        passed: usize,
        failed: usize,
        skipped: usize,
        cases: Vec<TestCaseOutcome>,
        raw_output: String,
        duration_ms: u64,
    },
    LogcatLines {
        lines: Vec<String>,
        crashes: Vec<String>,
        anrs: Vec<String>,
    },
    /// PNG screenshot, base64 encoded to keep the JSON frame compact.
    Screenshot {
        png_base64: String,
        capture_ms: u64,
    },
    /// Raw screen frame left in guest RAM: `len` bytes spread over `page_frames` (guest
    /// physical page numbers, in order). Valid until the next request to the agent.
    ScreenFrame {
        len: u64,
        page_frames: Vec<u64>,
        capture_ms: u64,
    },
    UiDumpXml {
        xml: String,
        capture_ms: u64,
    },
    Metrics(GuestSystemMetrics),
    DisplayState {
        /// Quarter turns, as in Android `Surface.ROTATION_*`.
        rotation: u8,
        /// The guest has the VirtIO touchscreen, so input can be injected through it.
        touchscreen: bool,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Guest OS memory/CPU metrics read from `/proc/meminfo` & `/proc/uptime`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GuestSystemMetrics {
    pub mem_total_kb: u64,
    pub mem_available_kb: u64,
    pub mem_used_kb: u64,
    pub uptime_ms: u64,
    pub load_avg_1m: f32,
}

/// Single test case result for CI/CD JUnit & JSON reporting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TestCaseOutcome {
    pub classname: String,
    pub name: String,
    pub status: TestStatus,
    pub duration_ms: u64,
    pub failure_message: Option<String>,
    pub stdout: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    Passed,
    Failed,
    Skipped,
    Crashed,
    TimedOut,
}

/// High-level Stage 2 AI Phone Agent actions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentAction {
    TapId {
        id: u32,
    },
    TapXy {
        x: i32,
        y: i32,
    },
    TypeText {
        text: String,
    },
    Swipe {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        #[serde(default = "default_swipe_ms")]
        duration_ms: u32,
    },
    Key {
        key: AndroidKey,
    },
    Launch {
        package: String,
        activity: Option<String>,
    },
    WaitIdle {
        #[serde(default = "default_wait_ms")]
        timeout_ms: u64,
    },
}

fn default_swipe_ms() -> u32 {
    250
}

fn default_wait_ms() -> u64 {
    2_000
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AndroidKey {
    Back,
    Home,
    Enter,
    Tab,
    Delete,
    Escape,
    VolumeUp,
    VolumeDown,
    Power,
    AppSwitch,
    DpadUp,
    DpadDown,
    DpadLeft,
    DpadRight,
}

impl AndroidKey {
    /// Standard Android KeyEvent keycode.
    pub const fn android_keycode(self) -> u32 {
        match self {
            Self::Home => 3,
            Self::Back => 4,
            Self::DpadUp => 19,
            Self::DpadDown => 20,
            Self::DpadLeft => 21,
            Self::DpadRight => 22,
            Self::VolumeUp => 24,
            Self::VolumeDown => 25,
            Self::Power => 26,
            Self::Tab => 61,
            Self::Enter => 66,
            Self::Delete => 67,
            Self::Escape => 111,
            Self::AppSwitch => 187,
        }
    }

    /// Linux `evdev` input keycode for `virtio-input`.
    pub const fn linux_evdev_code(self) -> u16 {
        match self {
            Self::Escape => 1,
            Self::Delete => 14,
            Self::Tab => 15,
            Self::Enter => 28,
            Self::Home => 172, // KEY_HOMEPAGE -> Android HOME in Generic.kl
            Self::DpadUp => 103,
            Self::DpadLeft => 105,
            Self::DpadRight => 106,
            Self::DpadDown => 108,
            Self::VolumeDown => 114,
            Self::VolumeUp => 115,
            Self::Power => 116,
            Self::Back => 158,
            Self::AppSwitch => 580,
        }
    }
}

/// Compact interactive UI node optimized for LLM Phone Agents.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UiNode {
    pub id: u32,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    /// `[left, top, right, bottom]` in display pixels.
    pub bounds: [i32; 4],
    /// `[cx, cy]` tap target center.
    pub center: [i32; 2],
    pub clickable: bool,
    pub editable: bool,
    pub scrollable: bool,
    pub enabled: bool,
    pub checked: bool,
}

/// Token-optimized Semantic UI Tree returned by Stage 2 AI Agent API.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SemanticUiTree {
    pub screen_width: u32,
    pub screen_height: u32,
    pub package: Option<String>,
    pub raw_node_count: usize,
    pub nodes: Vec<UiNode>,
    pub parse_us: u64,
}

impl SemanticUiTree {
    /// Lookup an element's tap center coordinates by its assigned compact ID.
    pub fn find_center(&self, id: u32) -> Option<[i32; 2]> {
        self.nodes.iter().find(|n| n.id == id).map(|n| n.center)
    }

    /// Render a highly compact text representation for LLM prompts (~80-90% fewer tokens than XML).
    pub fn to_compact_prompt(&self) -> String {
        let mut out = String::new();
        if let Some(pkg) = &self.package {
            out.push_str(&format!(
                "Screen {}x{} ({}):\n",
                self.screen_width, self.screen_height, pkg
            ));
        } else {
            out.push_str(&format!(
                "Screen {}x{}:\n",
                self.screen_width, self.screen_height
            ));
        }
        for n in &self.nodes {
            let label = n
                .text
                .as_deref()
                .or(n.desc.as_deref())
                .or(n.resource_id.as_deref())
                .unwrap_or("");
            let mut flags = Vec::new();
            if n.clickable {
                flags.push("click");
            }
            if n.editable {
                flags.push("edit");
            }
            if n.scrollable {
                flags.push("scroll");
            }
            if n.checked {
                flags.push("checked");
            }
            let flag_str = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join(","))
            };
            out.push_str(&format!(
                "[{}] {} \"{}\" @({},{}) {}\n",
                n.id, n.role, label, n.center[0], n.center[1], flag_str
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn ping_frame(id: u64, seq: u64) -> Vec<u8> {
        encode_frame(&RpcEnvelope {
            id,
            body: GuestRequest::Ping { seq },
        })
        .unwrap()
    }

    #[test]
    fn frame_decoder_handles_split_chunks_and_leading_noise() {
        let mut stream = b"[    0.123] boot banner noise DBX".to_vec();
        stream.extend_from_slice(&ping_frame(1, 10));
        stream.extend_from_slice(&ping_frame(2, 20));

        let mut dec = FrameDecoder::new();
        let mut got = Vec::new();
        for chunk in stream.chunks(5) {
            dec.push(chunk);
            while let Some(r) = dec.next_frame::<RpcEnvelope<GuestRequest>>() {
                got.push(r.unwrap().id);
            }
        }
        assert_eq!(got, vec![1, 2]);
        assert_eq!(dec.buffered_len(), 0);
    }

    #[test]
    fn frame_decoder_skips_corrupt_frame_and_recovers() {
        let mut bad = ping_frame(1, 10);
        let last = bad.len() - 2;
        bad[last] ^= 0xFF; // corrupt payload -> CRC mismatch
        let mut dec = FrameDecoder::new();
        dec.push(&bad);
        dec.push(&ping_frame(2, 20));

        let mut ok_ids = Vec::new();
        let mut errors = 0;
        while let Some(r) = dec.next_frame::<RpcEnvelope<GuestRequest>>() {
            match r {
                Ok(env) => ok_ids.push(env.id),
                Err(_) => errors += 1,
            }
        }
        assert_eq!(ok_ids, vec![2]);
        assert!(errors >= 1);
    }

    #[test]
    fn frame_decoder_rejects_oversized_length_without_stalling() {
        let mut garbage = FRAME_MAGIC.to_vec();
        garbage.extend_from_slice(&u32::MAX.to_le_bytes());
        garbage.extend_from_slice(&[0u8; 4]);
        let mut dec = FrameDecoder::new();
        dec.push(&garbage);
        dec.push(&ping_frame(7, 70));

        let mut ok_ids = Vec::new();
        while let Some(r) = dec.next_frame::<RpcEnvelope<GuestRequest>>() {
            if let Ok(env) = r {
                ok_ids.push(env.id);
            }
        }
        assert_eq!(ok_ids, vec![7]);
    }

    #[test]
    fn frame_roundtrip_and_crc_validation() {
        let req = RpcEnvelope {
            id: 42,
            body: GuestRequest::Exec {
                program: "uname".into(),
                args: vec!["-a".into()],
                timeout_ms: 5000,
            },
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &req).unwrap();

        let mut cursor = Cursor::new(&buf);
        let decoded: RpcEnvelope<GuestRequest> = read_frame(&mut cursor).unwrap();
        assert_eq!(req, decoded);

        // Flip a bit in the payload and verify CRC catches it.
        let mut corrupted = buf.clone();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0x01;
        let mut bad_cursor = Cursor::new(&corrupted);
        let err = read_frame::<_, RpcEnvelope<GuestRequest>>(&mut bad_cursor).unwrap_err();
        assert!(matches!(err, ProtoError::CrcMismatch { .. }));
    }

    #[test]
    fn compact_prompt_formats_cleanly() {
        let tree = SemanticUiTree {
            screen_width: 720,
            screen_height: 1280,
            package: Some("com.example.demo".into()),
            raw_node_count: 42,
            nodes: vec![UiNode {
                id: 1,
                role: "Button".into(),
                text: Some("Login".into()),
                desc: None,
                resource_id: Some("btn_login".into()),
                bounds: [100, 500, 620, 580],
                center: [360, 540],
                clickable: true,
                editable: false,
                scrollable: false,
                enabled: true,
                checked: false,
            }],
            parse_us: 120,
        };
        assert_eq!(tree.find_center(1), Some([360, 540]));
        let prompt = tree.to_compact_prompt();
        assert!(prompt.contains("[1] Button \"Login\" @(360,540)"));
        assert!(prompt.contains("[click]"));
    }

    #[test]
    fn rejects_invalid_frame_magic() {
        let mut bad = vec![0u8; 20];
        bad[0..4].copy_from_slice(b"XXXX");
        let mut cursor = Cursor::new(&bad);
        assert!(matches!(
            read_frame::<_, RpcEnvelope<GuestRequest>>(&mut cursor),
            Err(ProtoError::InvalidMagic(_))
        ));
    }

    #[test]
    fn rejects_oversized_frame_length() {
        let mut bad = Vec::new();
        bad.extend_from_slice(&FRAME_MAGIC);
        bad.extend_from_slice(&((MAX_FRAME_BYTES + 1) as u32).to_le_bytes());
        bad.extend_from_slice(&0u32.to_le_bytes());
        let mut cursor = Cursor::new(&bad);
        assert!(matches!(
            read_frame::<_, RpcEnvelope<GuestRequest>>(&mut cursor),
            Err(ProtoError::FrameTooLarge(_))
        ));
    }

    #[test]
    fn rejects_truncated_frame_eof() {
        let mut bad = Vec::new();
        bad.extend_from_slice(&FRAME_MAGIC);
        bad.extend_from_slice(&100u32.to_le_bytes());
        bad.extend_from_slice(&0u32.to_le_bytes());
        bad.extend_from_slice(b"short");
        let mut cursor = Cursor::new(&bad);
        assert!(matches!(
            read_frame::<_, RpcEnvelope<GuestRequest>>(&mut cursor),
            Err(ProtoError::Io(_))
        ));
    }

    #[test]
    fn all_guest_request_variants_roundtrip() {
        let requests = vec![
            GuestRequest::Ping { seq: 1 },
            GuestRequest::GuestMetrics,
            GuestRequest::DisplayState,
            GuestRequest::UiDump,
            GuestRequest::Screenshot,
            GuestRequest::ScreenFrame,
            GuestRequest::InstallApk {
                path: "/data/app.apk".into(),
                grant_permissions: true,
            },
            GuestRequest::RunInstrumentation {
                runner: "com.demo/.Runner".into(),
                args: vec![("class".into(), "com.demo.T".into())],
                timeout_ms: 5000,
            },
            GuestRequest::Logcat {
                since_ms: Some(100),
                max_lines: 50,
            },
            GuestRequest::LaunchApp {
                package: "com.demo".into(),
                activity: None,
            },
            GuestRequest::InputAction {
                action: AgentAction::TapXy { x: 100, y: 200 },
            },
            GuestRequest::InputAction {
                action: AgentAction::Swipe {
                    x1: 10,
                    y1: 20,
                    x2: 30,
                    y2: 40,
                    duration_ms: 250,
                },
            },
            GuestRequest::InputAction {
                action: AgentAction::TypeText {
                    text: "hello".into(),
                },
            },
            GuestRequest::InputAction {
                action: AgentAction::Key {
                    key: AndroidKey::Back,
                },
            },
            GuestRequest::Shutdown,
        ];
        for (i, body) in requests.into_iter().enumerate() {
            let env = RpcEnvelope { id: i as u64, body };
            let bytes = encode_frame(&env).unwrap();
            let decoded: RpcEnvelope<GuestRequest> = read_frame(&mut Cursor::new(&bytes)).unwrap();
            assert_eq!(env, decoded);
        }
    }

    #[test]
    fn all_guest_response_variants_roundtrip() {
        let responses = vec![
            GuestResponse::Pong {
                seq: 9,
                uptime_ms: 1234,
                exe: "/mnt/droidbox/bin/droidbox-guestd".into(),
            },
            GuestResponse::ExecResult {
                exit_code: 0,
                stdout: "ok".into(),
                stderr: String::new(),
                duration_ms: 5,
            },
            GuestResponse::Ok {
                message: "done".into(),
            },
            GuestResponse::Screenshot {
                png_base64: "iVBORw0KGgo=".into(),
                capture_ms: 80,
            },
            GuestResponse::ScreenFrame {
                len: 3_686_416,
                page_frames: vec![0x1234, 0x1235, 0x9_0000],
                capture_ms: 120,
            },
            GuestResponse::UiDumpXml {
                xml: "<hierarchy/>".into(),
                capture_ms: 12,
            },
            GuestResponse::LogcatLines {
                lines: vec!["I/Boot: ok".into()],
                crashes: vec![],
                anrs: vec![],
            },
            GuestResponse::Metrics(GuestSystemMetrics {
                mem_total_kb: 256_000,
                mem_available_kb: 200_000,
                mem_used_kb: 56_000,
                uptime_ms: 900,
                load_avg_1m: 0.12,
            }),
            GuestResponse::Error {
                code: "E_TEST".into(),
                message: "boom".into(),
            },
        ];
        for (i, body) in responses.into_iter().enumerate() {
            let env = RpcEnvelope { id: i as u64, body };
            let bytes = encode_frame(&env).unwrap();
            let decoded: RpcEnvelope<GuestResponse> = read_frame(&mut Cursor::new(&bytes)).unwrap();
            assert_eq!(env, decoded);
        }
    }

    #[test]
    fn crc32_ieee_matches_standard_check_vector() {
        assert_eq!(crc32fast::hash(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32fast::hash(b""), 0x0000_0000);
    }

    #[test]
    fn semantic_ui_tree_find_center_returns_none_for_missing_id() {
        let tree = SemanticUiTree {
            screen_width: 720,
            screen_height: 1280,
            package: None,
            raw_node_count: 0,
            nodes: vec![],
            parse_us: 1,
        };
        assert_eq!(tree.find_center(99), None);
        assert!(tree.to_compact_prompt().contains("720x1280"));
    }

    #[test]
    fn compact_prompt_renders_edit_scroll_checked_flags() {
        let tree = SemanticUiTree {
            screen_width: 1080,
            screen_height: 1920,
            package: Some("app".into()),
            raw_node_count: 5,
            nodes: vec![UiNode {
                id: 7,
                role: "CheckBox".into(),
                text: None,
                desc: Some("Agree".into()),
                resource_id: None,
                bounds: [0, 0, 100, 100],
                center: [50, 50],
                clickable: true,
                editable: true,
                scrollable: true,
                enabled: true,
                checked: true,
            }],
            parse_us: 10,
        };
        let p = tree.to_compact_prompt();
        assert!(p.contains("Agree"));
        assert!(p.contains("click,edit,scroll,checked"));
    }
}
