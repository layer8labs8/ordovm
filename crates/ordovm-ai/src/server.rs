//! Zero-dependency pure-Rust HTTP/1.1 API server for Stage 2 AI Phone Agents.
//!
//! Endpoints:
//! - `GET  /health`
//! - `GET  /instances/default/stats`
//! - `POST /instances/default/ui-tree`
//! - `POST /instances/default/screenshot`  (JSON `{ "format": "webp"|"jpeg"|"png", "max_width": 540 }`)
//! - `POST /instances/default/act`         (`AgentAction` JSON)
//! - `POST /instances/default/reset`       (Hardware Dirty-Page Snapshot reset `< 50 ms`)
//! - `POST /instances/default/install`     (`{ "path": "<host .apk path>" }`)
//! - `POST /instances/default/shell`       (`{ "command": "...", "timeout_ms": 30000 }`, root in guest)
//!
//! Every endpoint except `GET /health` requires `Authorization: Bearer <token>`, and
//! requests carrying a browser `Origin` header are refused (see [`authorize`]).

use crate::session::AgentRuntime;
use ordovm_dev::virtio::gpu::ScreenshotFormat;
use ordovm_proto::AgentAction;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Deserialize, Default)]
struct ScreenshotReq {
    #[serde(default = "default_fmt")]
    format: String,
    max_width: Option<u32>,
}

/// Body of `POST /instances/default/shell`.
#[derive(Debug, Deserialize)]
struct ShellReq {
    command: String,
    timeout_ms: Option<u64>,
}

/// Body of `POST /instances/default/install`.
#[derive(Debug, Deserialize)]
struct InstallReq {
    /// Host path of the APK.
    path: String,
}

/// Body of `POST /instances/default/logcat`.
#[derive(Debug, Deserialize, Default)]
struct LogcatReq {
    #[serde(default = "default_logcat_lines")]
    max_lines: usize,
}

fn default_logcat_lines() -> usize {
    200
}

fn default_fmt() -> String {
    "webp".into()
}

fn parse_format(s: &str) -> ScreenshotFormat {
    match s.to_ascii_lowercase().as_str() {
        "png" => ScreenshotFormat::Png,
        "jpg" | "jpeg" => ScreenshotFormat::Jpeg,
        _ => ScreenshotFormat::Webp,
    }
}

/// Handle a single HTTP/1.1 request against `runtime` and return `(status_code, json_body)`.
pub fn dispatch_http(
    method: &str,
    path: &str,
    body: &[u8],
    runtime: &mut dyn AgentRuntime,
) -> (u16, Value) {
    match (method, path) {
        ("GET", "/health") => (200, json!({ "status": "ok", "engine": "ordovm-ai" })),
        ("GET", "/instances/default/stats") => match runtime.stats() {
            Ok(s) => (200, json!(s)),
            Err(e) => (500, json!({ "error": e.to_string() })),
        },
        ("POST", "/instances/default/ui-tree") => match runtime.ui_tree() {
            Ok(tree) => {
                let prompt = tree.to_compact_prompt();
                (200, json!({ "tree": tree, "compact_prompt": prompt }))
            }
            Err(e) => (500, json!({ "error": e.to_string() })),
        },
        ("POST", "/instances/default/screenshot") => {
            let req: ScreenshotReq = if body.is_empty() {
                ScreenshotReq::default()
            } else {
                serde_json::from_slice(body).unwrap_or_default()
            };
            match runtime.screenshot(parse_format(&req.format), req.max_width) {
                Ok(res) => (200, json!(res)),
                Err(e) => (500, json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/instances/default/act") => {
            let action: AgentAction = match serde_json::from_slice(body) {
                Ok(a) => a,
                Err(e) => return (400, json!({ "error": format!("invalid action JSON: {e}") })),
            };
            match runtime.act(action) {
                Ok(msg) => (200, json!({ "ok": true, "result": msg })),
                Err(e) => (400, json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/instances/default/reset") => match runtime.reset() {
            Ok(m) => (200, json!({ "ok": true, "metrics": m })),
            Err(e) => (500, json!({ "error": e.to_string() })),
        },
        ("POST", "/instances/default/shell") => {
            let req: ShellReq = match serde_json::from_slice(body) {
                Ok(r) => r,
                Err(e) => return (400, json!({ "error": format!("invalid shell JSON: {e}") })),
            };
            let args = ["-c".to_string(), req.command];
            match runtime.exec("sh", &args, command_time(req.timeout_ms)) {
                Ok((exit_code, stdout, stderr)) => (
                    200,
                    json!({ "exit_code": exit_code, "stdout": stdout, "stderr": stderr }),
                ),
                Err(e) => (500, json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/instances/default/install") => {
            let req: InstallReq = match serde_json::from_slice(body) {
                Ok(r) => r,
                Err(e) => return (400, json!({ "error": format!("invalid install JSON: {e}") })),
            };
            match runtime.install_apk(std::path::Path::new(&req.path)) {
                Ok(msg) => (200, json!({ "ok": true, "result": msg })),
                Err(e) => (400, json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/instances/default/logcat") => {
            let req: LogcatReq = if body.is_empty() {
                LogcatReq::default()
            } else {
                serde_json::from_slice(body).unwrap_or_default()
            };
            match runtime.logcat(req.max_lines) {
                Ok(res) => (200, json!(res)),
                Err(e) => (500, json!({ "error": e.to_string() })),
            }
        }
        _ => (404, json!({ "error": format!("not found: {method} {path}") })),
    }
}

/// Maximum request body accepted by the API.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum number of header lines / bytes per header line.
const MAX_HEADER_LINES: usize = 64;
const MAX_LINE_BYTES: u64 = 8 * 1024;
/// Socket read/write timeout so idle or slow clients cannot pin threads forever.
const IO_TIMEOUT: Duration = Duration::from_secs(15);

/// Milliseconds that a command may take: nobody waits longer for the answer, and nothing else can
/// be asked of the machine meanwhile. For the agent in the machine 0 would be without end.
pub(crate) fn command_time(wanted: Option<u64>) -> u64 {
    const MOST: u64 = 165_000;
    match wanted {
        None => 30_000,
        Some(0) => MOST,
        Some(ms) => ms.min(MOST),
    }
}
/// Upper bound on concurrently handled connections.
const MAX_CONNECTIONS: usize = 32;

/// Access policy for the HTTP API.
#[derive(Clone, Debug)]
pub struct HttpAuth {
    /// Required `Authorization: Bearer <token>`; `None` disables authentication.
    pub token: Option<String>,
}

impl HttpAuth {
    pub fn with_token(token: impl Into<String>) -> Self {
        Self {
            token: Some(token.into()),
        }
    }

    pub fn disabled() -> Self {
        Self { token: None }
    }
}

/// Generate a random 128-bit hex API token from the OS-seeded std hasher keys.
pub fn generate_api_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::with_capacity(32);
    for salt in 0u64..2 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(salt);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// Parsed request head fields relevant to routing and security checks.
#[derive(Debug, Default)]
pub struct RequestHead {
    pub method: String,
    pub path: String,
    pub content_length: usize,
    pub content_type: Option<String>,
    pub authorization: Option<String>,
    pub origin: Option<String>,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Decide whether a request may reach the agent runtime. Returns the HTTP error otherwise.
///
/// - Browsers attach `Origin` to cross-site requests, so any request carrying one is refused:
///   this blocks CSRF and DNS-rebinding attacks from web pages against the local API.
/// - Every endpoint except `GET /health` requires the bearer token when one is configured.
/// - Bodies must be declared as JSON, which a page cannot send cross-origin without a
///   CORS preflight that this server never approves.
pub fn authorize(head: &RequestHead, auth: &HttpAuth) -> Result<(), (u16, &'static str)> {
    if head.origin.is_some() {
        return Err((403, "browser-originated requests are not allowed"));
    }
    if head.method == "GET" && head.path == "/health" {
        return Ok(());
    }
    if let Some(expected) = &auth.token {
        let presented = head
            .authorization
            .as_deref()
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .unwrap_or("");
        if !constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
            return Err((401, "missing or invalid bearer token"));
        }
    }
    if head.method == "POST" && head.content_length > 0 {
        let is_json = head
            .content_type
            .as_deref()
            .map(|ct| ct.trim().to_ascii_lowercase().starts_with("application/json"))
            .unwrap_or(false);
        if !is_json {
            return Err((415, "request body must be application/json"));
        }
    }
    Ok(())
}

fn read_limited_line<R: BufRead>(reader: &mut R) -> Option<String> {
    let mut line = String::new();
    let n = reader.by_ref().take(MAX_LINE_BYTES).read_line(&mut line).ok()?;
    if n == 0 || !line.ends_with('\n') {
        return None;
    }
    Some(line)
}

fn read_request_head<R: BufRead>(reader: &mut R) -> Option<RequestHead> {
    let request_line = read_limited_line(reader)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?;
    let path = target.split('?').next().unwrap_or(target).to_string();

    let mut head = RequestHead {
        method,
        path,
        ..Default::default()
    };
    for _ in 0..MAX_HEADER_LINES {
        let line = read_limited_line(reader)?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Some(head);
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let v = v.trim();
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => head.content_length = v.parse().ok()?,
                "content-type" => head.content_type = Some(v.to_string()),
                "authorization" => head.authorization = Some(v.to_string()),
                "origin" => head.origin = Some(v.to_string()),
                _ => {}
            }
        }
    }
    None
}

fn write_response(stream: &mut TcpStream, status: u16, body: &Value) {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    // One write, so that no part waits for an acknowledgement of the other.
    response.extend_from_slice(&payload);
    let _ = stream.write_all(&response);
    let _ = stream.flush();
}

/// What a server does with authorized requests.
pub trait HttpHandler: Send + Sync + 'static {
    /// Answer a request with `(status_code, json_body)`.
    fn handle(&self, method: &str, path: &str, body: &[u8]) -> (u16, Value);

    /// Take over the connection of a request for something other than a JSON answer. Returns
    /// `false` when the request is an ordinary one for [`Self::handle`].
    fn stream(&self, _method: &str, _path: &str, _stream: &TcpStream) -> bool {
        false
    }
}

/// Serves one agent session as `/instances/default`.
struct SingleSession(Mutex<Box<dyn AgentRuntime>>);

impl HttpHandler for SingleSession {
    fn handle(&self, method: &str, path: &str, body: &[u8]) -> (u16, Value) {
        let mut runtime = self.0.lock().unwrap_or_else(|e| e.into_inner());
        dispatch_http(method, path, body, runtime.as_mut())
    }
}

fn handle_connection(
    mut stream: TcpStream,
    handler: &dyn HttpHandler,
    auth: &HttpAuth,
) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let Some(head) = read_request_head(&mut reader) else {
        write_response(&mut stream, 400, &json!({ "error": "malformed request head" }));
        return;
    };
    if head.content_length > MAX_BODY_BYTES {
        write_response(&mut stream, 413, &json!({ "error": "request body too large" }));
        return;
    }
    if let Err((status, msg)) = authorize(&head, auth) {
        write_response(&mut stream, status, &json!({ "error": msg }));
        return;
    }

    let mut body = vec![0u8; head.content_length];
    if !body.is_empty() && reader.read_exact(&mut body).is_err() {
        return;
    }

    if handler.stream(&head.method, &head.path, &stream) {
        return;
    }
    let (status, json_body) = handler.handle(&head.method, &head.path, &body);
    write_response(&mut stream, status, &json_body);
}

/// Start serving HTTP/1.1 requests on `bind_addr` (e.g. `"127.0.0.1:8080"`).
pub fn serve_http(
    bind_addr: &str,
    runtime: Box<dyn AgentRuntime>,
    auth: HttpAuth,
) -> std::io::Result<()> {
    serve_http_listener(TcpListener::bind(bind_addr)?, runtime, auth)
}

/// Serve HTTP/1.1 requests on an already bound listener.
pub fn serve_http_listener(
    listener: TcpListener,
    runtime: Box<dyn AgentRuntime>,
    auth: HttpAuth,
) -> std::io::Result<()> {
    serve_http_until(listener, runtime, auth, Arc::new(AtomicBool::new(false)))
}

/// `accept` blocks, so that a request is served the moment it arrives; once `stop` is set,
/// wake it with a connection of our own.
fn wake_on_stop(listener: &TcpListener, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    let mut addr = listener.local_addr()?;
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr {
            std::net::SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
            std::net::SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        });
    }
    std::thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = TcpStream::connect_timeout(&addr, Duration::from_secs(1));
    });
    Ok(())
}

/// Serve HTTP/1.1 requests on `listener` until `stop` is set (noticed within 50 ms).
/// Requests already being handled finish on their own threads.
pub fn serve_http_until(
    listener: TcpListener,
    runtime: Box<dyn AgentRuntime>,
    auth: HttpAuth,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    serve_handler_until(listener, Arc::new(SingleSession(Mutex::new(runtime))), auth, stop)
}

/// Like [`serve_http_until`], for any [`HttpHandler`].
pub fn serve_handler_until(
    listener: TcpListener,
    handler: Arc<dyn HttpHandler>,
    auth: HttpAuth,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    listener.set_nonblocking(false)?;
    wake_on_stop(&listener, Arc::clone(&stop))?;
    let auth = Arc::new(auth);
    let active = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::Acquire) {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                tracing::warn!("accept failed: {e}");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        if stop.load(Ordering::Acquire) {
            break;
        }
        if active.load(Ordering::Acquire) >= MAX_CONNECTIONS {
            write_response(&mut stream, 503, &json!({ "error": "too many connections" }));
            continue;
        }
        active.fetch_add(1, Ordering::AcqRel);
        let handler = Arc::clone(&handler);
        let auth = Arc::clone(&auth);
        let active = Arc::clone(&active);
        std::thread::spawn(move || {
            handle_connection(stream, handler.as_ref(), &auth);
            active.fetch_sub(1, Ordering::AcqRel);
        });
    }
    Ok(())
}
