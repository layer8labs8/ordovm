//! Pure-Rust Model Context Protocol (MCP 2024-11-05) JSON-RPC 2.0 server over `stdio`.
//!
//! Exposes OrdoVM's Stage 2 AI Phone Agent primitives directly as universal MCP tools for any
//! AI client or coding agent (Antigravity, Claude, Cursor, Windsurf, Gemini CLI, Codex, Ollama,
//! or custom HTTP/MCP automation).

use crate::server::command_time;
use crate::session::AgentRuntime;
use ordovm_dev::virtio::gpu::ScreenshotFormat;
use ordovm_proto::{AgentAction, AndroidKey};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

fn mcp_tools_schema() -> Value {
    json!([
        {
            "name": "android_ui_tree",
            "description": "Capture a compact, LLM-optimized semantic UI tree with element IDs and tap coordinates.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "android_screenshot",
            "description": "Capture a screenshot of the device screen (base64 PNG/JPEG/WebP). Use max_width to downscale.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "format": { "type": "string", "enum": ["webp", "jpeg", "png"], "default": "webp" },
                    "max_width": { "type": "integer" }
                }
            }
        },
        {
            "name": "android_tap",
            "description": "Tap a UI element by its compact `id` from `android_ui_tree` or by explicit `(x, y)` coordinates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" }
                }
            }
        },
        {
            "name": "android_type",
            "description": "Type text into the currently focused Android input field.",
            "inputSchema": {
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }
        },
        {
            "name": "android_swipe",
            "description": "Perform a touch swipe gesture from (x1, y1) to (x2, y2).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x1": { "type": "integer" },
                    "y1": { "type": "integer" },
                    "x2": { "type": "integer" },
                    "y2": { "type": "integer" },
                    "duration_ms": { "type": "integer", "default": 250 }
                },
                "required": ["x1", "y1", "x2", "y2"]
            }
        },
        {
            "name": "android_key",
            "description": "Press an Android navigation/hardware key (back, home, enter, tab, delete, escape, app_switch, volume_up, volume_down, power, dpad_up, dpad_down, dpad_left, dpad_right).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string", "enum": ["back", "home", "enter", "tab", "delete", "escape", "app_switch", "volume_up", "volume_down", "power", "dpad_up", "dpad_down", "dpad_left", "dpad_right"] }
                },
                "required": ["key"]
            }
        },
        {
            "name": "android_launch",
            "description": "Launch an Android application package (and optional activity).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "package": { "type": "string" },
                    "activity": { "type": "string" }
                },
                "required": ["package"]
            }
        },
        {
            "name": "android_shell",
            "description": "Run a shell command inside the device as root (e.g. `pm list packages`, `logcat -d -t 50`, `getprop`). Returns exit code, stdout and stderr.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout_ms": { "type": "integer", "default": 30000, "maximum": 165000 }
                },
                "required": ["command"]
            }
        },
        {
            "name": "android_install_apk",
            "description": "Install an APK file from the host filesystem into Android (permissions granted).",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string", "description": "Host path of the .apk file" } },
                "required": ["path"]
            }
        },
        {
            "name": "android_logcat",
            "description": "Read recent Android logcat lines plus detected native/Java crashes and ANRs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "max_lines": { "type": "integer", "default": 200 },
                    "crashes_only": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "android_reset",
            "description": "Instantly reset the MicroVM back to its clean post-boot snapshot (< 50 ms via hardware dirty-page tracking).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "android_stats",
            "description": "Query live host WHPX/KVM counters, guest RAM usage, display flush count, and reset telemetry.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

/// Process a single MCP JSON-RPC 2.0 request object and return an optional JSON-RPC response.
pub fn handle_mcp_request(req: &Value, runtime: &mut dyn AgentRuntime) -> Option<Value> {
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = req.get("id").cloned();

    // JSON-RPC notifications have no `id` and expect no reply.
    if method.starts_with("notifications/") || id.is_none() {
        return None;
    }
    let id = id.unwrap();

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "ordovm-mcp", "version": env!("CARGO_PKG_VERSION") }
        })),
        "tools/list" => Ok(json!({ "tools": mcp_tools_schema() })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            let tool = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            dispatch_tool_call(tool, &args, runtime)
        }
        other => Err((-32601, format!("method not found: {other}"))),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, msg)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        }),
    })
}

fn dispatch_tool_call(
    tool: &str,
    args: &Value,
    runtime: &mut dyn AgentRuntime,
) -> Result<Value, (i32, String)> {
    match tool {
        "android_ui_tree" => {
            let tree = runtime.ui_tree().map_err(|e| (-32000, e.to_string()))?;
            let compact = tree.to_compact_prompt();
            Ok(json!({
                "content": [
                    { "type": "text", "text": compact },
                    { "type": "text", "text": serde_json::to_string(&tree).unwrap_or_default() }
                ]
            }))
        }
        "android_screenshot" => {
            let fmt_str = args.get("format").and_then(|v| v.as_str()).unwrap_or("webp");
            let fmt = match fmt_str {
                "png" => ScreenshotFormat::Png,
                "jpeg" | "jpg" => ScreenshotFormat::Jpeg,
                _ => ScreenshotFormat::Webp,
            };
            let max_w = args.get("max_width").and_then(|v| v.as_u64()).map(|v| v as u32);
            let shot = runtime
                .screenshot(fmt, max_w)
                .map_err(|e| (-32000, e.to_string()))?;
            let mime = match shot.format.as_str() {
                "png" => "image/png",
                "jpeg" => "image/jpeg",
                _ => "image/webp",
            };
            Ok(json!({
                "content": [
                    { "type": "image", "data": shot.base64_data, "mimeType": mime },
                    { "type": "text", "text": format!("Captured {}x{} {} ({} bytes in {} us, flushes={})", shot.width, shot.height, shot.format, shot.bytes_len, shot.elapsed_us, shot.flush_count) }
                ]
            }))
        }
        "android_tap" => {
            let action = if let Some(id) = args.get("id").and_then(|v| v.as_u64()) {
                AgentAction::TapId { id: id as u32 }
            } else {
                let x = args.get("x").and_then(|v| v.as_i64()).ok_or((-32602, "provide `id` or `x`,`y`".into()))? as i32;
                let y = args.get("y").and_then(|v| v.as_i64()).ok_or((-32602, "provide `y`".into()))? as i32;
                AgentAction::TapXy { x, y }
            };
            let msg = runtime.act(action).map_err(|e| (-32000, e.to_string()))?;
            Ok(json!({ "content": [{ "type": "text", "text": msg }] }))
        }
        "android_type" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "missing `text`".into()))?
                .to_string();
            let msg = runtime
                .act(AgentAction::TypeText { text })
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(json!({ "content": [{ "type": "text", "text": msg }] }))
        }
        "android_swipe" => {
            let x1 = args.get("x1").and_then(|v| v.as_i64()).ok_or((-32602, "missing x1".into()))? as i32;
            let y1 = args.get("y1").and_then(|v| v.as_i64()).ok_or((-32602, "missing y1".into()))? as i32;
            let x2 = args.get("x2").and_then(|v| v.as_i64()).ok_or((-32602, "missing x2".into()))? as i32;
            let y2 = args.get("y2").and_then(|v| v.as_i64()).ok_or((-32602, "missing y2".into()))? as i32;
            let duration_ms = args.get("duration_ms").and_then(|v| v.as_u64()).unwrap_or(250) as u32;
            let msg = runtime
                .act(AgentAction::Swipe {
                    x1,
                    y1,
                    x2,
                    y2,
                    duration_ms,
                })
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(json!({ "content": [{ "type": "text", "text": msg }] }))
        }
        "android_key" => {
            let k = args.get("key").and_then(|v| v.as_str()).unwrap_or("back");
            let key: AndroidKey = serde_json::from_value(json!(k))
                .map_err(|_| (-32602, format!("unknown key: {k}")))?;
            let msg = runtime
                .act(AgentAction::Key { key })
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(json!({ "content": [{ "type": "text", "text": msg }] }))
        }
        "android_launch" => {
            let package = args
                .get("package")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "missing `package`".into()))?
                .to_string();
            let activity = args
                .get("activity")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let msg = runtime
                .act(AgentAction::Launch { package, activity })
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(json!({ "content": [{ "type": "text", "text": msg }] }))
        }
        "android_shell" => {
            let command = args
                .get("command")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "missing `command`".into()))?;
            let timeout_ms = command_time(args.get("timeout_ms").and_then(|v| v.as_u64()));
            let (code, stdout, stderr) = runtime
                .exec("sh", &["-c".to_string(), command.to_string()], timeout_ms)
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": format!("exit={code}\n{stdout}{stderr}") }],
                "isError": code != 0
            }))
        }
        "android_install_apk" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "missing `path`".into()))?;
            let msg = runtime
                .install_apk(std::path::Path::new(path))
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(json!({ "content": [{ "type": "text", "text": msg }] }))
        }
        "android_logcat" => {
            let max_lines = args.get("max_lines").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
            let crashes_only = args.get("crashes_only").and_then(|v| v.as_bool()).unwrap_or(false);
            let log = runtime.logcat(max_lines).map_err(|e| (-32000, e.to_string()))?;
            let text = if crashes_only {
                format!(
                    "crashes ({}):\n{}\nanrs ({}):\n{}",
                    log.crashes.len(),
                    log.crashes.join("\n"),
                    log.anrs.len(),
                    log.anrs.join("\n")
                )
            } else {
                format!(
                    "lines={} crashes={} anrs={}\n{}",
                    log.lines.len(),
                    log.crashes.len(),
                    log.anrs.len(),
                    log.lines.join("\n")
                )
            };
            Ok(json!({ "content": [{ "type": "text", "text": text }] }))
        }
        "android_reset" => {
            let m = runtime.reset().map_err(|e| (-32000, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": serde_json::to_string(&m).unwrap_or_default() }]
            }))
        }
        "android_stats" => {
            let s = runtime.stats().map_err(|e| (-32000, e.to_string()))?;
            Ok(json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&s).unwrap_or_default() }]
            }))
        }
        other => Err((-32602, format!("unknown tool: {other}"))),
    }
}

/// Run the MCP server loop over line-delimited JSON-RPC on `reader` / `writer` (typically stdio).
pub fn serve_mcp_stdio<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    runtime: &mut dyn AgentRuntime,
) -> std::io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(req) = serde_json::from_str::<Value>(trimmed) {
            if let Some(resp) = handle_mcp_request(&req, runtime) {
                writeln!(writer, "{}", serde_json::to_string(&resp).unwrap_or_default())?;
                writer.flush()?;
            }
        }
    }
    Ok(())
}
