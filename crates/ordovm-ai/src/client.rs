//! Zero-dependency pure-Rust HTTP/1.1 client (`RemoteHttpRuntime`) and live device API
//! discovery registry (`api.json`), allowing any MCP client (Antigravity, Claude, Cursor,
//! Gemini CLI, Codex, custom agents) or CLI tool to attach directly to a device running in
//! `ordovm-gui` or `ordovm ai-serve` with zero duplicate VM RAM.

use crate::session::{AgentRuntime, AgentStats, AiError, LogcatResult, RgbaFrame, ScreenshotResult};
use ordovm_dev::virtio::gpu::{ScreenshotFormat, decode_png};
use ordovm_proto::{AgentAction, SemanticUiTree};
use ordovm_snap::RestoreMetrics;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
const HEALTH_TIMEOUT: Duration = Duration::from_millis(350);

/// Metadata published under `<devices_root>/<device>/api.json` while a device's HTTP API is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveApiInfo {
    pub device: String,
    pub port: u16,
    pub token: String,
    pub pid: u32,
    /// Name of the device in the API paths; servers with one device call it `default`.
    #[serde(default = "default_instance")]
    pub instance: String,
}

fn default_instance() -> String {
    "default".into()
}

impl LiveApiInfo {
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

/// Path of the live API announcement file inside a device directory.
pub fn api_info_path(device_dir: &Path) -> PathBuf {
    device_dir.join("api.json")
}

/// Publish a running device's HTTP API endpoint so MCP / CLI clients can discover and attach.
pub fn write_live_api(device_dir: &Path, info: &LiveApiInfo) -> std::io::Result<()> {
    fs::create_dir_all(device_dir)?;
    let path = api_info_path(device_dir);
    let tmp = device_dir.join("api.json.tmp");
    let bytes = serde_json::to_vec_pretty(info)
        .map_err(|e| std::io::Error::other(format!("serialize api.json: {e}")))?;
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Remove the live API announcement file when the API is turned off or the device stops.
pub fn remove_live_api(device_dir: &Path) {
    let _ = fs::remove_file(api_info_path(device_dir));
}

/// Check whether a local OrdoVM HTTP API at `host_port` (e.g. `"127.0.0.1:8080"`) responds
/// `200 OK` on `GET /health`.
pub fn check_health(host_port: &str) -> bool {
    let Ok(mut addrs) = host_port.to_socket_addrs() else {
        return false;
    };
    let Some(addr) = addrs.next() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, HEALTH_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(HEALTH_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HEALTH_TIMEOUT));
    let req = format!(
        "GET /health HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut head = [0u8; 64];
    match stream.read(&mut head) {
        Ok(n) if n >= 12 => {
            let line = String::from_utf8_lossy(&head[..n]);
            line.starts_with("HTTP/1.1 200") || line.starts_with("HTTP/1.0 200")
        }
        _ => false,
    }
}

/// Discover all live, health-verified device HTTP APIs under `<devices_root>/*/api.json`.
/// Stale `api.json` files whose server no longer responds on `GET /health` are skipped.
pub fn discover_live_apis(devices_root: &Path) -> Vec<LiveApiInfo> {
    let Ok(entries) = fs::read_dir(devices_root) else {
        return Vec::new();
    };
    let mut live = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let path = api_info_path(&dir);
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(info) = serde_json::from_str::<LiveApiInfo>(&raw) else {
            continue;
        };
        if check_health(&format!("127.0.0.1:{}", info.port)) {
            live.push(info);
        }
    }
    live.sort_by(|a, b| a.device.cmp(&b.device));
    live
}

/// Find a specific live device API by name (or the first live device when `name` is `None`).
pub fn find_live_api(devices_root: &Path, name: Option<&str>) -> Option<LiveApiInfo> {
    let live = discover_live_apis(devices_root);
    match name {
        Some(target) => live.into_iter().find(|i| i.device == target),
        None => live.into_iter().next(),
    }
}

/// `AgentRuntime` backed by a live remote OrdoVM HTTP/1.1 API (`ordovm-gui` or `ai-serve`).
pub struct RemoteHttpRuntime {
    host_port: String,
    token: Option<String>,
    instance: String,
}

impl RemoteHttpRuntime {
    /// Connect to an OrdoVM HTTP API URL (e.g. `"http://127.0.0.1:8080"` or `"127.0.0.1:8080"`).
    pub fn new(base_url: &str, token: Option<String>) -> Result<Self, AiError> {
        let stripped = base_url
            .trim()
            .strip_prefix("http://")
            .unwrap_or_else(|| base_url.trim())
            .trim_end_matches('/');
        if stripped.is_empty() || stripped.contains('/') {
            return Err(AiError::Guest(format!(
                "invalid OrdoVM API address `{base_url}` (expected e.g. http://127.0.0.1:8080)"
            )));
        }
        let host_port = if stripped.contains(':') {
            stripped.to_string()
        } else {
            format!("{stripped}:8080")
        };
        Ok(Self { host_port, token, instance: default_instance() })
    }

    pub fn from_live_info(info: &LiveApiInfo) -> Self {
        Self {
            host_port: format!("127.0.0.1:{}", info.port),
            token: Some(info.token.clone()),
            instance: info.instance.clone(),
        }
    }

    /// Address another device of the same server.
    pub fn with_instance(mut self, instance: impl Into<String>) -> Self {
        self.instance = instance.into();
        self
    }

    fn path(&self, operation: &str) -> String {
        format!("/instances/{}/{operation}", self.instance)
    }

    pub fn host_port(&self) -> &str {
        &self.host_port
    }

    /// Send a request and return the JSON answer; API errors become `Err`.
    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, AiError> {
        let addr: SocketAddr = self
            .host_port
            .to_socket_addrs()
            .map_err(|e| AiError::Guest(format!("resolve {}: {e}", self.host_port)))?
            .next()
            .ok_or_else(|| AiError::Guest(format!("no address for {}", self.host_port)))?;
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|e| {
            AiError::Guest(format!("cannot reach OrdoVM API at {}: {e}", self.host_port))
        })?;
        let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
        let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));

        let payload = match body {
            Some(v) => serde_json::to_vec(v)
                .map_err(|e| AiError::Guest(format!("encode request JSON: {e}")))?,
            None => Vec::new(),
        };
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            self.host_port
        );
        if let Some(tok) = &self.token {
            head.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        if !payload.is_empty() {
            head.push_str("Content-Type: application/json\r\n");
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n", payload.len()));

        let _ = stream.set_nodelay(true);
        let mut request = head.into_bytes();
        request.extend_from_slice(&payload);
        stream
            .write_all(&request)
            .and_then(|_| stream.flush())
            .map_err(|e| AiError::Guest(format!("write HTTP request: {e}")))?;

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .map_err(|e| AiError::Guest(format!("read HTTP status: {e}")))?;
        let status_code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| AiError::Guest(format!("malformed HTTP status: {status_line:?}")))?;

        let mut content_length: Option<usize> = None;
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| AiError::Guest(format!("read HTTP header: {e}")))?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse().ok();
                }
            }
        }

        let resp_bytes = if let Some(len) = content_length {
            let mut buf = vec![0u8; len];
            reader
                .read_exact(&mut buf)
                .map_err(|e| AiError::Guest(format!("read HTTP body ({len} bytes): {e}")))?;
            buf
        } else {
            let mut buf = Vec::new();
            reader
                .read_to_end(&mut buf)
                .map_err(|e| AiError::Guest(format!("read HTTP body: {e}")))?;
            buf
        };

        let val: Value = serde_json::from_slice(&resp_bytes)
            .map_err(|e| AiError::Guest(format!("decode HTTP JSON: {e}")))?;
        if status_code >= 400 {
            let msg = val
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("remote API error");
            return Err(AiError::Guest(format!("HTTP {status_code}: {msg}")));
        }
        Ok(val)
    }
}

impl AgentRuntime for RemoteHttpRuntime {
    fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
        let v = self.request("POST", &self.path("ui-tree"), Some(&json!({})))?;
        let tree_val = v
            .get("tree")
            .cloned()
            .ok_or_else(|| AiError::Guest("missing `tree` in remote ui-tree response".into()))?;
        serde_json::from_value(tree_val)
            .map_err(|e| AiError::Guest(format!("parse remote ui-tree: {e}")))
    }

    fn screenshot(
        &mut self,
        format: ScreenshotFormat,
        max_width: Option<u32>,
    ) -> Result<ScreenshotResult, AiError> {
        let fmt = match format {
            ScreenshotFormat::Png => "png",
            ScreenshotFormat::Jpeg => "jpeg",
            ScreenshotFormat::Webp => "webp",
        };
        let v = self.request(
            "POST",
            &self.path("screenshot"),
            Some(&json!({ "format": fmt, "max_width": max_width })),
        )?;
        serde_json::from_value(v)
            .map_err(|e| AiError::Screenshot(format!("parse remote screenshot: {e}")))
    }

    fn act(&mut self, action: AgentAction) -> Result<String, AiError> {
        let body = serde_json::to_value(action)
            .map_err(|e| AiError::Guest(format!("encode action: {e}")))?;
        let v = self.request("POST", &self.path("act"), Some(&body))?;
        Ok(v.get("result")
            .and_then(|r| r.as_str())
            .unwrap_or("ok")
            .to_string())
    }

    fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
        let v = self.request("POST", &self.path("reset"), Some(&json!({})))?;
        let metrics = v
            .get("metrics")
            .cloned()
            .ok_or_else(|| AiError::Guest("missing `metrics` in remote reset response".into()))?;
        serde_json::from_value(metrics)
            .map_err(|e| AiError::Guest(format!("parse remote reset metrics: {e}")))
    }

    fn stats(&mut self) -> Result<AgentStats, AiError> {
        let v = self.request("GET", &self.path("stats"), None)?;
        serde_json::from_value(v)
            .map_err(|e| AiError::Guest(format!("parse remote stats: {e}")))
    }

    fn exec(
        &mut self,
        program: &str,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<(i32, String, String), AiError> {
        let command = if program == "sh" && args.first().is_some_and(|a| a == "-c") {
            args.get(1).cloned().unwrap_or_default()
        } else {
            let mut parts = vec![shell_quote(program)];
            parts.extend(args.iter().map(|a| shell_quote(a)));
            parts.join(" ")
        };
        let v = self.request(
            "POST",
            &self.path("shell"),
            Some(&json!({ "command": command, "timeout_ms": timeout_ms })),
        )?;
        let code = v.get("exit_code").and_then(|c| c.as_i64()).unwrap_or(-1) as i32;
        let stdout = v.get("stdout").and_then(|s| s.as_str()).unwrap_or("").to_string();
        let stderr = v.get("stderr").and_then(|s| s.as_str()).unwrap_or("").to_string();
        Ok((code, stdout, stderr))
    }

    fn install_apk(&mut self, host_path: &Path) -> Result<String, AiError> {
        let v = self.request(
            "POST",
            &self.path("install"),
            Some(&json!({ "path": host_path.to_string_lossy() })),
        )?;
        Ok(v.get("result")
            .and_then(|r| r.as_str())
            .unwrap_or("Success")
            .to_string())
    }

    fn logcat(&mut self, max_lines: usize) -> Result<LogcatResult, AiError> {
        let v = self.request(
            "POST",
            &self.path("logcat"),
            Some(&json!({ "max_lines": max_lines })),
        )?;
        serde_json::from_value(v)
            .map_err(|e| AiError::Guest(format!("parse remote logcat: {e}")))
    }

    fn frame_rgba(&mut self) -> Result<RgbaFrame, AiError> {
        use base64::Engine as _;
        let shot = self.screenshot(ScreenshotFormat::Png, None)?;
        let png = base64::engine::general_purpose::STANDARD
            .decode(&shot.base64_data)
            .map_err(|e| AiError::Screenshot(format!("decode remote png base64: {e}")))?;
        let (width, height, rgba) = decode_png(&png).map_err(AiError::Screenshot)?;
        Ok(RgbaFrame { width, height, rgba })
    }
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'='))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::handle_mcp_request;
    use crate::server::{HttpAuth, serve_http_until};
    use crate::ui_tree::parse_android_ui_xml;
    use ordovm_dev::virtio::gpu::DisplayHandle;
    use ordovm_hv::regs::VmCounters;
    use ordovm_proto::{AndroidKey, GuestSystemMetrics};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?><hierarchy rotation="0"><node index="0" text="Wi-Fi" resource-id="" class="android.widget.TextView" package="com.android.settings" content-desc="" clickable="true" enabled="true" focusable="true" scrollable="false" checkable="false" checked="false" bounds="[0,0][200,100]"/></hierarchy>"#;

    struct StubRuntime {
        display: DisplayHandle,
    }

    impl StubRuntime {
        fn new() -> Self {
            let display = DisplayHandle::new(8, 8);
            display.set_rgba_frame(8, 8, vec![120u8; 8 * 8 * 4]);
            Self { display }
        }
    }

    impl AgentRuntime for StubRuntime {
        fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
            Ok(parse_android_ui_xml(XML, 720, 1280))
        }
        fn screenshot(
            &mut self,
            format: ScreenshotFormat,
            max_width: Option<u32>,
        ) -> Result<ScreenshotResult, AiError> {
            use base64::Engine as _;
            let bytes = self
                .display
                .capture_encoded(format, max_width)
                .map_err(AiError::Screenshot)?;
            Ok(ScreenshotResult {
                format: "png".into(),
                width: 8,
                height: 8,
                bytes_len: bytes.len(),
                elapsed_us: 50,
                flush_count: 1,
                base64_data: base64::engine::general_purpose::STANDARD.encode(bytes),
            })
        }
        fn act(&mut self, action: AgentAction) -> Result<String, AiError> {
            Ok(format!("did:{action:?}"))
        }
        fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
            Ok(RestoreMetrics {
                restored_pages: 7,
                restored_bytes: 7 * 4096,
                elapsed_us: 900,
                dirty_bitmap_used: true,
            })
        }
        fn stats(&mut self) -> Result<AgentStats, AiError> {
            Ok(AgentStats {
                host_counters: VmCounters::default(),
                guest_metrics: GuestSystemMetrics::default(),
                display_width: 8,
                display_height: 8,
                display_flushes: 1,
                actions_executed: 3,
                resets_executed: 1,
                last_reset_us: Some(900),
                host: Default::default(),
            })
        }
        fn exec(
            &mut self,
            program: &str,
            args: &[String],
            _timeout_ms: u64,
        ) -> Result<(i32, String, String), AiError> {
            Ok((0, format!("{program} {}", args.join(" ")), String::new()))
        }
        fn logcat(&mut self, max_lines: usize) -> Result<LogcatResult, AiError> {
            Ok(LogcatResult {
                lines: vec![format!("I/OrdoVM: max={max_lines}")],
                crashes: vec!["FATAL EXCEPTION: main".into()],
                anrs: Vec::new(),
            })
        }
    }

    #[test]
    fn remote_http_runtime_and_live_discovery_work_end_to_end() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "test-bridge-token-9876543210".to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let tok_bg = token.clone();
        let srv = std::thread::spawn(move || {
            let _ = serve_http_until(
                listener,
                Box::new(StubRuntime::new()),
                HttpAuth::with_token(tok_bg),
                stop_bg,
            );
        });

        let root = std::env::temp_dir().join(format!("ordovm-live-api-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dev_dir = root.join("pixel");
        let stale_dir = root.join("dead-dev");
        let info = LiveApiInfo {
            device: "pixel".into(),
            port,
            token: token.clone(),
            pid: std::process::id(),
            instance: "default".into(),
        };
        write_live_api(&dev_dir, &info).unwrap();
        write_live_api(
            &stale_dir,
            &LiveApiInfo {
                device: "dead-dev".into(),
                port: 1, // unreachable
                token: "x".into(),
                pid: 0,
                instance: "default".into(),
            },
        )
        .unwrap();

        let found = discover_live_apis(&root);
        assert_eq!(found, vec![info.clone()]);
        assert_eq!(find_live_api(&root, Some("pixel")), Some(info.clone()));
        assert_eq!(find_live_api(&root, None), Some(info.clone()));

        let mut rt = RemoteHttpRuntime::from_live_info(&info);
        assert_eq!(rt.ui_tree().unwrap().package.as_deref(), Some("com.android.settings"));
        assert!(rt.act(AgentAction::Key { key: AndroidKey::DpadDown }).unwrap().contains("DpadDown"));
        assert_eq!(rt.reset().unwrap().restored_pages, 7);
        assert_eq!(rt.stats().unwrap().actions_executed, 3);
        assert_eq!(rt.logcat(50).unwrap().crashes.len(), 1);
        assert_eq!(rt.frame_rgba().unwrap().width, 8);
        let (code, out, _) = rt.exec("sh", &["-c".into(), "echo hi".into()], 5000).unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("echo hi"));

        // Drive MCP directly over RemoteHttpRuntime!
        let mcp_res = handle_mcp_request(
            &json!({
                "jsonrpc": "2.0",
                "id": 42,
                "method": "tools/call",
                "params": { "name": "android_logcat", "arguments": { "max_lines": 50, "crashes_only": true } }
            }),
            &mut rt,
        )
        .unwrap();
        let text = mcp_res["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("FATAL EXCEPTION"));

        // Wrong token must fail with HTTP 401
        let mut bad = RemoteHttpRuntime::new(&format!("http://127.0.0.1:{port}"), Some("wrong".into())).unwrap();
        assert!(bad.stats().unwrap_err().to_string().contains("401"));

        remove_live_api(&dev_dir);
        stop.store(true, Ordering::Release);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&root);
    }
}
