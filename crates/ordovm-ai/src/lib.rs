//! Stage 2: AI Phone Agent Runtime ("Phone Use" Engine) — Semantic UI Tree, 0-FPS Display,
//! pure-Rust HTTP/1.1 API, and MCP JSON-RPC 2.0 Server.

pub mod client;
pub mod mcp;
pub mod server;
pub mod session;
pub mod shared;
pub mod ui_tree;

pub use client::{LiveApiInfo, RemoteHttpRuntime};
pub use session::{
    AgentRuntime, AgentStats, AiError, DeferredRuntime, LiveAgentSession, LiveFrameReader,
    LiveTouchHandle, LogcatResult, RgbaFrame, ScreenSource, ScreenshotResult, StreamPoll,
    parse_screencap_raw,
};
pub use shared::{ActivityEntry, ActivityLog, RecordingRuntime, SharedRuntime};
pub use ui_tree::parse_android_ui_xml;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::handle_mcp_request;
    use crate::server::dispatch_http;
    use ordovm_boot::CpioBuilder;
    use ordovm_dev::virtio::gpu::{DisplayHandle, ScreenshotFormat};
    use ordovm_hv::regs::VmCounters;
    use ordovm_proto::{AgentAction, GuestSystemMetrics, SemanticUiTree};
    use ordovm_snap::RestoreMetrics;
    use ordovm_vmm::{MicroVm, MicroVmConfig};
    use serde_json::json;
    use std::time::Duration;

    const SAMPLE_ANDROID_XML: &str = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?>
<hierarchy rotation="0">
  <node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.demo.bank" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" scrollable="false" bounds="[0,0][720,1280]">
    <node index="0" text="" resource-id="" class="android.widget.LinearLayout" package="com.demo.bank" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" scrollable="false" bounds="[0,0][720,1280]">
      <node index="0" text="" resource-id="" class="android.view.ViewGroup" package="com.demo.bank" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" scrollable="false" bounds="[0,0][720,200]" />
      <node index="1" text="" resource-id="com.demo.bank:id/input_email" class="android.widget.EditText" package="com.demo.bank" content-desc="Email address" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" scrollable="false" bounds="[60,300][660,390]" />
      <node index="2" text="Sign In" resource-id="com.demo.bank:id/btn_login" class="android.widget.Button" package="com.demo.bank" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" scrollable="false" bounds="[60,440][660,520]" />
    </node>
  </node>
</hierarchy>"#;

    #[test]
    fn ui_tree_reports_the_size_of_the_rotated_screen() {
        for (rotation, size) in [(0, (720, 1280)), (1, (1280, 720)), (2, (720, 1280)), (3, (1280, 720))] {
            let tree = parse_android_ui_xml(&format!("<hierarchy rotation=\"{rotation}\"></hierarchy>"), 720, 1280);
            assert_eq!((tree.screen_width, tree.screen_height), size);
        }
    }

    #[test]
    fn semantic_ui_tree_strips_wrappers_and_cuts_tokens() {
        let tree = parse_android_ui_xml(SAMPLE_ANDROID_XML, 720, 1280);
        assert_eq!(tree.raw_node_count, 5);
        assert_eq!(tree.nodes.len(), 2, "must drop 3 non-interactive layout wrappers");
        assert_eq!(tree.package.as_deref(), Some("com.demo.bank"));

        assert_eq!(tree.nodes[0].id, 1);
        assert_eq!(tree.nodes[0].role, "EditText");
        assert!(tree.nodes[0].editable);
        assert_eq!(tree.nodes[0].center, [360, 345]);

        assert_eq!(tree.nodes[1].id, 2);
        assert_eq!(tree.nodes[1].role, "Button");
        assert_eq!(tree.nodes[1].text.as_deref(), Some("Sign In"));
        assert_eq!(tree.nodes[1].center, [360, 480]);

        let compact = tree.to_compact_prompt();
        assert!(
            compact.len() * 4 < SAMPLE_ANDROID_XML.len(),
            "compact prompt ({} B) should be >75% smaller than raw XML ({} B)",
            compact.len(),
            SAMPLE_ANDROID_XML.len()
        );
        assert!(tree.parse_us < 10_000);
    }

    struct MockAgent {
        display: DisplayHandle,
        last_tree: Option<SemanticUiTree>,
        actions: Vec<AgentAction>,
        resets: u64,
    }

    impl MockAgent {
        fn new() -> Self {
            let disp = DisplayHandle::new(16, 16);
            disp.set_rgba_frame(16, 16, vec![200u8; 16 * 16 * 4]);
            Self {
                display: disp,
                last_tree: None,
                actions: Vec::new(),
                resets: 0,
            }
        }
    }

    impl AgentRuntime for MockAgent {
        fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
            let t = parse_android_ui_xml(SAMPLE_ANDROID_XML, 720, 1280);
            self.last_tree = Some(t.clone());
            Ok(t)
        }
        fn screenshot(
            &mut self,
            format: ScreenshotFormat,
            max_width: Option<u32>,
        ) -> Result<ScreenshotResult, AiError> {
            use base64::Engine;
            let bytes = self
                .display
                .capture_encoded(format, max_width)
                .map_err(AiError::Screenshot)?;
            Ok(ScreenshotResult {
                format: "webp".into(),
                width: 16,
                height: 16,
                bytes_len: bytes.len(),
                elapsed_us: 100,
                flush_count: self.display.flush_count(),
                base64_data: base64::engine::general_purpose::STANDARD.encode(bytes),
            })
        }
        fn act(&mut self, action: AgentAction) -> Result<String, AiError> {
            if let AgentAction::TapId { id } = action {
                let c = self
                    .last_tree
                    .as_ref()
                    .and_then(|t| t.find_center(id))
                    .ok_or(AiError::UnknownElementId(id))?;
                self.actions.push(AgentAction::TapXy { x: c[0], y: c[1] });
                return Ok(format!("tapped_id:{id}@({},{})", c[0], c[1]));
            }
            self.actions.push(action);
            Ok("ok".into())
        }
        fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
            self.resets += 1;
            Ok(RestoreMetrics {
                restored_pages: 42,
                restored_bytes: 42 * 4096,
                elapsed_us: 1200,
                dirty_bitmap_used: true,
            })
        }
        fn stats(&mut self) -> Result<AgentStats, AiError> {
            Ok(AgentStats {
                host_counters: VmCounters::default(),
                guest_metrics: GuestSystemMetrics::default(),
                display_width: 16,
                display_height: 16,
                display_flushes: self.display.flush_count(),
                actions_executed: self.actions.len() as u64,
                resets_executed: self.resets,
                last_reset_us: Some(1200),
                host: Default::default(),
            })
        }
    }

    #[test]
    fn deferred_runtime_answers_handshake_before_the_guest_is_ready() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let mut deferred = DeferredRuntime::spawn(move || {
            release_rx.recv().map_err(|e| e.to_string())?;
            Ok(MockAgent::new())
        });
        // The boot thread is blocked, yet the handshake still gets answered.
        let init = handle_mcp_request(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            &mut deferred,
        )
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "ordovm-mcp");
        let list = handle_mcp_request(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}), &mut deferred)
            .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 12);

        release_tx.send(()).unwrap();
        let tree = handle_mcp_request(
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"android_ui_tree","arguments":{}}}),
            &mut deferred,
        )
        .unwrap();
        assert!(tree.get("result").is_some(), "{tree}");

        let mut failed = DeferredRuntime::<MockAgent>::spawn(|| Err("no kernel".into()));
        let err = failed.stats().err().unwrap().to_string();
        assert!(err.contains("no kernel"), "{err}");
    }

    #[test]
    fn http_and_mcp_server_end_to_end() {
        let mut agent = MockAgent::new();

        // HTTP API check
        let (code, body) = dispatch_http("GET", "/health", &[], &mut agent);
        assert_eq!(code, 200);
        assert_eq!(body["status"], "ok");

        let (code, body) = dispatch_http("POST", "/instances/default/ui-tree", &[], &mut agent);
        assert_eq!(code, 200);
        assert_eq!(body["tree"]["nodes"].as_array().unwrap().len(), 2);

        let (code, body) = dispatch_http(
            "POST",
            "/instances/default/act",
            br#"{"kind":"tap_id","id":2}"#,
            &mut agent,
        );
        assert_eq!(code, 200);
        assert!(body["result"].as_str().unwrap().contains("360,480"));

        let (code, body) = dispatch_http(
            "POST",
            "/instances/default/screenshot",
            br#"{"format":"webp"}"#,
            &mut agent,
        );
        assert_eq!(code, 200);
        assert!(body["bytes_len"].as_u64().unwrap() > 16);

        // MCP JSON-RPC 2.0 check
        let init = handle_mcp_request(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            &mut agent,
        )
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "ordovm-mcp");

        let list = handle_mcp_request(
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            &mut agent,
        )
        .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 12);

        let reset = handle_mcp_request(
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"android_reset","arguments":{}}}),
            &mut agent,
        )
        .unwrap();
        assert!(reset["result"]["content"][0]["text"].as_str().unwrap().contains("restored_pages"));
    }

    #[test]
    fn http_api_enforces_token_origin_and_content_type_over_tcp() {
        use crate::server::{HttpAuth, serve_http_listener};
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let _ = serve_http_listener(
                listener,
                Box::new(MockAgent::new()),
                HttpAuth::with_token("s3cret"),
            );
        });

        let send = |raw: String| -> String {
            let mut s = TcpStream::connect(addr).unwrap();
            s.write_all(raw.as_bytes()).unwrap();
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out
        };
        let status = |resp: &str| resp.split_whitespace().nth(1).unwrap_or("").to_string();

        // Health stays public.
        let r = send("GET /health HTTP/1.1\r\nHost: x\r\n\r\n".into());
        assert_eq!(status(&r), "200");

        // No / wrong token -> 401.
        let r = send("POST /instances/default/reset HTTP/1.1\r\nHost: x\r\n\r\n".into());
        assert_eq!(status(&r), "401");
        let r = send(
            "POST /instances/default/reset HTTP/1.1\r\nAuthorization: Bearer nope\r\n\r\n".into(),
        );
        assert_eq!(status(&r), "401");

        // Correct token -> 200.
        let r = send(
            "POST /instances/default/reset HTTP/1.1\r\nAuthorization: Bearer s3cret\r\n\r\n".into(),
        );
        assert_eq!(status(&r), "200", "{r}");

        // Browser-originated request is refused even with the token (CSRF / DNS rebinding).
        let r = send(
            "POST /instances/default/reset HTTP/1.1\r\nAuthorization: Bearer s3cret\r\nOrigin: http://evil.example\r\n\r\n"
                .into(),
        );
        assert_eq!(status(&r), "403");

        // Bodies must be JSON.
        let body = r#"{"kind":"tap_xy","x":1,"y":2}"#;
        let r = send(format!(
            "POST /instances/default/act HTTP/1.1\r\nAuthorization: Bearer s3cret\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ));
        assert_eq!(status(&r), "415");
        let r = send(format!(
            "POST /instances/default/act HTTP/1.1\r\nAuthorization: Bearer s3cret\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ));
        assert_eq!(status(&r), "200", "{r}");
    }

    #[test]
    fn generated_api_tokens_are_long_and_unique() {
        let a = crate::server::generate_api_token();
        let b = crate::server::generate_api_token();
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }

    #[test]
    fn live_microvm_stage2_agent_flow_with_snapshot_reset() {
        let kernel = ordovm_vmm::paths::kernel();
        let guestd = ordovm_vmm::paths::guestd();
        if !kernel.exists() || !guestd.exists() {
            return;
        }
        let kernel_bytes = std::fs::read(&kernel).unwrap();
        let guestd_bytes = std::fs::read(&guestd).unwrap();
        let mut cpio = CpioBuilder::new();
        for d in ["dev", "proc", "sys", "tmp", "run", "data", "data/local", "data/local/tmp"] {
            cpio.add_dir(d, 0o755);
        }
        cpio.add_file("init", 0o755, &guestd_bytes);
        let initrd = cpio.finish();

        let mut vm = MicroVm::new(MicroVmConfig {
            ram_mib: 256,
            enable_local_apic: true,
            display_width: 720,
            display_height: 1280,
            ..Default::default()
        })
        .expect("create MicroVm");
        vm.load_linux(
            &kernel_bytes,
            Some(&initrd),
            "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1",
        )
        .unwrap();
        let boot = vm
            .run_until(Duration::from_secs(6), Some("RPC_LISTENING"))
            .unwrap();
        assert!(boot.serial_output.contains("RPC_LISTENING"));

        let mut session = LiveAgentSession::new(vm, true).expect("create LiveAgentSession");
        session.set_fallback_ui_xml(SAMPLE_ANDROID_XML.to_string());
        // Seed a 32x32 frame in DisplayHandle to verify on-demand WebP capture latency.
        session
            .display_handle()
            .set_rgba_frame(32, 32, vec![0x44; 32 * 32 * 4]);

        // 1. UI Tree (< 100 ms)
        let tree = session.ui_tree().unwrap();
        assert_eq!(tree.nodes.len(), 2);
        assert!(tree.parse_us < 100_000);

        // 2. Act by compact element ID (resolves [2] "Sign In" -> @(360, 480) & injects VirtIO-Input!)
        let act_res = session.act(AgentAction::TapId { id: 2 }).unwrap();
        assert!(!act_res.is_empty());

        // 3. On-demand 0-FPS Screenshot (< 250 ms)
        let shot = session.screenshot(ScreenshotFormat::Webp, None).unwrap();
        assert!(shot.bytes_len > 16);
        assert!(shot.elapsed_us < 250_000);

        // 4. Hardware Dirty-Page Snapshot Reset (< 50 ms)
        let reset = session.reset().unwrap();
        println!(
            "=== STAGE 2 LIVE AI AGENT ===\nui_tree={} us | screenshot={} us ({} B WebP) | reset={} us ({} pages)",
            tree.parse_us, shot.elapsed_us, shot.bytes_len, reset.elapsed_us, reset.restored_pages
        );
        assert!(reset.elapsed_us < 50_000);
    }

    #[test]
    fn parse_android_ui_xml_handles_empty_and_malformed_xml_safely() {
        let empty = parse_android_ui_xml("", 720, 1280);
        assert_eq!(empty.nodes.len(), 0);
        assert_eq!(empty.raw_node_count, 0);

        let malformed = parse_android_ui_xml("<hierarchy><node text=\"Broken\"", 720, 1280);
        assert!(malformed.nodes.len() <= 1);
    }

    #[test]
    fn http_server_returns_404_for_unknown_routes_and_handles_act_and_stats() {
        let mut agent = MockAgent::new();
        let (code404, _) = dispatch_http("GET", "/does/not/exist", &[], &mut agent);
        assert_eq!(code404, 404);

        let (code_health, health) = dispatch_http("GET", "/health", &[], &mut agent);
        assert_eq!(code_health, 200);
        assert_eq!(health["status"], "ok");

        let (code_stats, stats) =
            dispatch_http("GET", "/instances/default/stats", &[], &mut agent);
        assert_eq!(code_stats, 200);
        assert!(stats.is_object());

        let (code_act, act) = dispatch_http(
            "POST",
            "/instances/default/act",
            br#"{"kind":"tap_xy","x":100,"y":200}"#,
            &mut agent,
        );
        assert_eq!(code_act, 200);
        assert!(act["result"].as_str().is_some());

        let (code_bad_json, _) = dispatch_http(
            "POST",
            "/instances/default/act",
            b"{invalid json",
            &mut agent,
        );
        assert_eq!(code_bad_json, 400);
    }

    #[test]
    fn mcp_server_handles_all_tools_and_unknown_methods() {
        let mut agent = MockAgent::new();
        // Unknown method -> JSON-RPC -32601
        let err = handle_mcp_request(
            &json!({"jsonrpc":"2.0","id":10,"method":"nonexistent/method"}),
            &mut agent,
        )
        .unwrap();
        assert_eq!(err["error"]["code"], -32601);

        // Notification (no id) -> None
        let notif = handle_mcp_request(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            &mut agent,
        );
        assert!(notif.is_none());

        // Exercise all 9 MCP tools!
        for (name, args) in [
            ("android_ui_tree", json!({})),
            ("android_screenshot", json!({"format": "png"})),
            ("android_tap", json!({"x": 120, "y": 240})),
            ("android_type", json!({"text": "ordovm"})),
            ("android_swipe", json!({"x1": 10, "y1": 20, "x2": 300, "y2": 400})),
            ("android_key", json!({"key": "back"})),
            ("android_launch", json!({"package": "com.example.demo"})),
            ("android_reset", json!({})),
            ("android_stats", json!({})),
        ] {
            let r = handle_mcp_request(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}),
                &mut agent,
            )
            .unwrap();
            assert!(
                r.get("result").is_some(),
                "MCP tool {name} failed: {r}"
            );
        }

        // Unknown tool -> JSON-RPC error
        let bad_tool = handle_mcp_request(
            &json!({"jsonrpc":"2.0","id":99,"method":"tools/call","params":{"name":"unknown_tool","arguments":{}}}),
            &mut agent,
        )
        .unwrap();
        assert!(bad_tool.get("error").is_some());
    }
}
