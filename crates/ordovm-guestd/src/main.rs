//! `ordovm-guestd` — 100% pure-Rust static guest PID 1 init & Host<->Guest RPC daemon.
//!
//! Runs inside OrdoVM MicroVMs (both minimal Linux and Stripped Mini-Android) over
//! VirtIO-Console (`/dev/hvc0`) using CRC32-verified `ordovm-proto` frames.

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod android_power;
#[cfg(target_os = "linux")]
mod disk_care;
#[cfg(target_os = "linux")]
mod binder;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod oci_apply;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod parcel;
#[cfg(target_os = "linux")]
mod host_picture;
#[cfg(target_os = "linux")]
mod paste;
mod screen_frame;
#[cfg(target_os = "linux")]
mod ui_dump;
#[cfg(target_os = "linux")]
mod zram;

use ordovm_proto::{
    AgentAction, FrameDecoder, GuestRequest, GuestResponse, GuestSystemMetrics, ProtoError, RpcEnvelope,
    TestCaseOutcome,
    TestStatus, write_frame,
};
use std::fs;
use std::io::{self, Read, Write};
use std::process::Command;
use std::time::Instant;

/// Parse Linux `/proc/meminfo`, `/proc/uptime`, and `/proc/loadavg` text into `GuestSystemMetrics`.
pub fn parse_proc_metrics(meminfo: &str, uptime: &str, loadavg: &str) -> GuestSystemMetrics {
    let mut mem_total_kb = 0u64;
    let mut mem_available_kb = 0u64;
    let mut mem_free_kb = 0u64;

    for line in meminfo.lines() {
        let mut parts = line.split_whitespace();
        let key = parts.next().unwrap_or("");
        let val = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        match key {
            "MemTotal:" => mem_total_kb = val,
            "MemAvailable:" => mem_available_kb = val,
            "MemFree:" => mem_free_kb = val,
            _ => {}
        }
    }
    if mem_available_kb == 0 {
        mem_available_kb = mem_free_kb;
    }
    let mem_used_kb = mem_total_kb.saturating_sub(mem_available_kb);

    let uptime_secs = uptime
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let load_avg_1m = loadavg
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(0.0);

    GuestSystemMetrics {
        mem_total_kb,
        mem_available_kb,
        mem_used_kb,
        uptime_ms: (uptime_secs * 1000.0) as u64,
        load_avg_1m,
    }
}

/// Parse Android `am instrument -w -r` raw output into structured `TestCaseOutcome`s.
pub fn parse_instrumentation_output(raw: &str) -> (usize, usize, usize, Vec<TestCaseOutcome>) {
    let mut cases = Vec::new();
    let mut cur_class = String::new();
    let mut cur_test = String::new();
    let mut cur_stack = String::new();

    let flush_case = |class: &mut String,
                      test: &mut String,
                      stack: &mut String,
                      c: i32,
                      out: &mut Vec<TestCaseOutcome>| {
        // Standard Android Instrumentation status codes:
        //  1 = START, 0 = OK, -1 = ERROR, -2 = FAILURE, -3 = IGNORED, -4 = ASSUMPTION_FAILURE
        if c != 1 && (!test.is_empty() || !class.is_empty()) {
            let status = match c {
                0 => TestStatus::Passed,
                -3 | -4 => TestStatus::Skipped,
                _ => TestStatus::Failed,
            };
            out.push(TestCaseOutcome {
                classname: std::mem::take(class),
                name: std::mem::take(test),
                status,
                duration_ms: 0,
                failure_message: if stack.is_empty() {
                    None
                } else {
                    Some(std::mem::take(stack))
                },
                stdout: String::new(),
            });
        }
    };

    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("INSTRUMENTATION_STATUS: ") {
            if let Some(v) = rest.strip_prefix("class=") {
                cur_class = v.to_string();
            } else if let Some(v) = rest.strip_prefix("test=") {
                cur_test = v.to_string();
            } else if let Some(v) = rest.strip_prefix("stack=") {
                cur_stack = v.to_string();
            }
        } else if let Some(rest) = trimmed.strip_prefix("INSTRUMENTATION_STATUS_CODE: ") {
            if let Ok(code) = rest.trim().parse::<i32>() {
                flush_case(
                    &mut cur_class,
                    &mut cur_test,
                    &mut cur_stack,
                    code,
                    &mut cases,
                );
            }
        }
    }

    let passed = cases.iter().filter(|c| c.status == TestStatus::Passed).count();
    let failed = cases.iter().filter(|c| c.status == TestStatus::Failed).count();
    let skipped = cases.iter().filter(|c| c.status == TestStatus::Skipped).count();
    (passed, failed, skipped, cases)
}

/// Extract FATAL EXCEPTION / SIGSEGV / ANR signatures from Android logcat output.
pub fn scan_logcat_anomalies(lines: &[String]) -> (Vec<String>, Vec<String>) {
    let mut crashes = Vec::new();
    let mut anrs = Vec::new();
    for line in lines {
        if line.contains("FATAL EXCEPTION")
            || line.contains("Fatal signal")
            || line.contains("SIGSEGV")
            || line.contains("SIGABRT")
        {
            crashes.push(line.clone());
        }
        if line.contains("ANR in ") || line.contains("Application Not Responding") {
            anrs.push(line.clone());
        }
    }
    (crashes, anrs)
}

fn read_live_metrics() -> GuestSystemMetrics {
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let uptime = fs::read_to_string("/proc/uptime").unwrap_or_default();
    let loadavg = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    parse_proc_metrics(&meminfo, &uptime, &loadavg)
}

/// A screen that has not changed for this long is considered settled.
const SETTLE_QUIET: std::time::Duration = std::time::Duration::from_millis(120);

/// Dump the UI over binder, falling back to the (much slower) `uiautomator` tool.
fn ui_dump_response() -> GuestResponse {
    let t0 = Instant::now();
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut binder_error = String::new();
    #[cfg(target_os = "linux")]
    if std::path::Path::new("/dev/binder").exists() {
        // Do not read a tree in the middle of a transition; animations that never end only
        // delay the dump, as with uiautomator.
        screen_frame::wait_settled(SETTLE_QUIET, std::time::Duration::from_millis(1000));
        match ui_dump::dump() {
            Ok(xml) => {
                return GuestResponse::UiDumpXml { xml, capture_ms: t0.elapsed().as_millis() as u64 };
            }
            Err(e) => {
                console_log(&format!("[ordovm-guestd] binder UI dump: {e}; using uiautomator"));
                binder_error = format!("; binder: {e}");
            }
        }
    }
    let error = |code: &str, message: String| GuestResponse::Error { code: code.into(), message };
    let tmp = "/data/local/tmp/ordovm_ui.xml";
    match run_capture("uiautomator", &["dump".into(), tmp.into()], UI_DUMP_TIMEOUT_MS) {
        Ok(out) if out.code == Some(0) && !out.timed_out => match fs::read_to_string(tmp) {
            Ok(xml) => GuestResponse::UiDumpXml { xml, capture_ms: t0.elapsed().as_millis() as u64 },
            Err(e) => error("UI_DUMP_READ_FAILED", e.to_string()),
        },
        Ok(out) => {
            // `uiautomator` reports its errors on either stream, or not at all.
            let said = [out.stdout, out.stderr].concat();
            let said = String::from_utf8_lossy(&said);
            let end = if out.timed_out { "timed out".into() } else { format!("exit code {:?}", out.code) };
            error("UI_DUMP_FAILED", format!("uiautomator: {} ({end}){binder_error}", said.trim()))
        }
        Err(e) => error("UIAUTOMATOR_MISSING", format!("uiautomator unavailable: {e}")),
    }
}

/// Rotation of the Android display and presence of the VirtIO touchscreen.
fn display_state() -> GuestResponse {
    #[cfg(target_os = "linux")]
    if std::path::Path::new("/dev/binder").exists() {
        return match ui_dump::rotation() {
            Ok(rotation) => GuestResponse::DisplayState { rotation, touchscreen: has_touchscreen() },
            Err(e) => GuestResponse::Error { code: "DISPLAY_STATE_FAILED".into(), message: e.to_string() },
        };
    }
    GuestResponse::Error {
        code: "DISPLAY_STATE_UNSUPPORTED".into(),
        message: "not an Android guest".into(),
    }
}

/// Whether the VirtIO touchscreen is present and has the device node Android opens.
#[cfg(target_os = "linux")]
fn has_touchscreen() -> bool {
    let Ok(entries) = fs::read_dir("/sys/class/input") else { return false };
    entries.flatten().any(|entry| {
        let node = entry.file_name();
        node.to_string_lossy().starts_with("event")
            && fs::read_to_string(entry.path().join("device/name"))
                .is_ok_and(|name| name.trim() == "OrdoVM Virtual Touchscreen")
            && std::path::Path::new("/dev/input").join(node).exists()
    })
}

/// Handle one Host -> Guest RPC request. Returns `(response, should_shutdown)`.
pub fn handle_request(req: GuestRequest, boot_instant: Instant) -> (GuestResponse, bool) {
    match req {
        GuestRequest::Ping { seq } => (
            GuestResponse::Pong {
                seq,
                uptime_ms: boot_instant.elapsed().as_millis() as u64,
                exe: std::env::current_exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            },
            false,
        ),
        GuestRequest::GuestMetrics => (GuestResponse::Metrics(read_live_metrics()), false),
        GuestRequest::DisplayState => (display_state(), false),
        GuestRequest::Exec {
            program,
            args,
            timeout_ms,
        } => (exec_command_timeout(&program, &args, timeout_ms), false),
        GuestRequest::InstallApk {
            path,
            grant_permissions,
        } => {
            let mut args = vec!["install".to_string(), "-r".to_string()];
            if grant_permissions {
                args.push("-g".to_string());
            }
            args.push(path);
            let resp = exec_command_timeout("pm", &args, APK_INSTALL_TIMEOUT_MS);
            (resp, false)
        }
        GuestRequest::RunInstrumentation {
            runner,
            args,
            timeout_ms,
        } => {
            let t0 = Instant::now();
            let mut cmd_args = vec!["instrument".to_string(), "-w".to_string(), "-r".to_string()];
            for (k, v) in args {
                cmd_args.push("-e".to_string());
                cmd_args.push(k);
                cmd_args.push(v);
            }
            cmd_args.push(runner.clone());
            match run_capture("am", &cmd_args, timeout_ms) {
                Ok(out) => {
                    let mut raw = format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    let (passed, mut failed, skipped, mut cases) =
                        parse_instrumentation_output(&raw);
                    if out.timed_out {
                        raw.push_str(&format!(
                            "\n[ordovm-guestd] `am instrument` timed out after {timeout_ms} ms"
                        ));
                        failed += 1;
                        cases.push(TestCaseOutcome {
                            classname: "instrumentation".into(),
                            name: runner,
                            status: TestStatus::TimedOut,
                            duration_ms: t0.elapsed().as_millis() as u64,
                            failure_message: Some(format!("timed out after {timeout_ms} ms")),
                            stdout: String::new(),
                        });
                    }
                    (
                        GuestResponse::InstrumentationResult {
                            passed,
                            failed,
                            skipped,
                            cases,
                            raw_output: raw,
                            duration_ms: t0.elapsed().as_millis() as u64,
                        },
                        false,
                    )
                }
                Err(e) => (
                    GuestResponse::Error {
                        code: "AM_EXEC_FAILED".into(),
                        message: format!("failed to invoke `am instrument`: {e}"),
                    },
                    false,
                ),
            }
        }
        GuestRequest::Logcat {
            since_ms: _,
            max_lines,
        } => match run_capture(
            "logcat",
            &["-d".into(), "-t".into(), max_lines.to_string()],
            LOGCAT_TIMEOUT_MS,
        ) {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout);
                let lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
                let (crashes, anrs) = scan_logcat_anomalies(&lines);
                (
                    GuestResponse::LogcatLines {
                        lines,
                        crashes,
                        anrs,
                    },
                    false,
                )
            }
            Err(e) => (
                GuestResponse::Error {
                    code: "LOGCAT_UNAVAILABLE".into(),
                    message: format!("logcat unavailable: {e}"),
                },
                false,
            ),
        },
        GuestRequest::Screenshot => (take_screenshot(), false),
        GuestRequest::ScreenFrame => (screen_frame::capture(), false),
        GuestRequest::UiDump => (ui_dump_response(), false),
        GuestRequest::LaunchApp { package, activity } => {
            let resp = exec_android_launch(&package, activity.as_deref());
            (resp, false)
        }
        GuestRequest::InputAction { action } => {
            let resp = match action {
                AgentAction::TapXy { x, y } => {
                    exec_android_input(&["tap", &x.to_string(), &y.to_string()])
                }
                #[cfg(target_os = "linux")]
                AgentAction::TypeText { text } if paste::needed(&text) => match paste::paste_with_a_program(&text) {
                    Ok(()) => GuestResponse::Ok { message: "pasted".into() },
                    Err(e) => GuestResponse::Error { code: "PASTE_FAILED".into(), message: e.to_string() },
                },
                AgentAction::TypeText { text } => {
                    // `cmd input text` receives argv directly (no shell), interpreting `%s` as space.
                    let escaped = text.replace(' ', "%s");
                    exec_android_input(&["text", &escaped])
                }
                AgentAction::Swipe {
                    x1,
                    y1,
                    x2,
                    y2,
                    duration_ms,
                } => exec_android_input(&[
                    "swipe",
                    &x1.to_string(),
                    &y1.to_string(),
                    &x2.to_string(),
                    &y2.to_string(),
                    &duration_ms.to_string(),
                ]),
                AgentAction::Key { key } => {
                    exec_android_input(&["keyevent", &key.android_keycode().to_string()])
                }
                AgentAction::Launch { package, activity } => {
                    return handle_request(GuestRequest::LaunchApp { package, activity }, boot_instant);
                }
                AgentAction::TapId { id } => GuestResponse::Error {
                    code: "UNRESOLVED_TAP_ID".into(),
                    message: format!("tap_id {id} must be resolved to (x,y) on host before sending to guest"),
                },
                AgentAction::WaitIdle { timeout_ms } => {
                    let max = std::time::Duration::from_millis(timeout_ms);
                    if !screen_frame::wait_settled(SETTLE_QUIET * 2, max) {
                        std::thread::sleep(max.min(std::time::Duration::from_millis(500)));
                    }
                    GuestResponse::Ok {
                        message: "idle".into(),
                    }
                }
            };
            (resp, false)
        }
        GuestRequest::Shutdown => (
            GuestResponse::Ok {
                message: "shutting_down".into(),
            },
            true,
        ),
    }
}

/// Launch an Android package or explicit `package/activity` cleanly.
/// Uses native Binder `cmd package resolve-activity` + `cmd activity start-activity` first
/// (fast and avoids AOSP's shebang-less `/system/bin/monkey` `ENOEXEC`), falling back to
/// `/system/bin/sh /system/bin/monkey`.
fn exec_android_launch(package: &str, activity: Option<&str>) -> GuestResponse {
    let has_cmd = std::path::Path::new("/system/bin/cmd").exists();
    if let Some(act) = activity {
        let component = format!("{package}/{act}");
        return if has_cmd {
            exec_command(
                "/system/bin/cmd",
                &[
                    "activity".into(),
                    "start-activity".into(),
                    "-n".into(),
                    component,
                ],
            )
        } else {
            exec_command("am", &["start".into(), "-n".into(), component])
        };
    }

    if has_cmd {
        if let Ok(out) = run_capture(
            "/system/bin/cmd",
            &[
                "package".into(),
                "resolve-activity".into(),
                "--brief".into(),
                "-c".into(),
                "android.intent.category.LAUNCHER".into(),
                package.into(),
            ],
            DEFAULT_CMD_TIMEOUT_MS,
        ) {
            if out.code == Some(0) {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(component) = text
                    .lines()
                    .map(str::trim)
                    .rfind(|l| l.contains('/') && !l.contains(' '))
                {
                    return exec_command(
                        "/system/bin/cmd",
                        &[
                            "activity".into(),
                            "start-activity".into(),
                            "-n".into(),
                            component.to_string(),
                        ],
                    );
                }
            }
        }
    }

    // Fallback: invoke `/system/bin/monkey` through `sh` because AOSP omits the `#!` shebang.
    let shell = if std::path::Path::new("/system/bin/sh").exists() {
        "/system/bin/sh"
    } else {
        "sh"
    };
    exec_command(
        shell,
        &[
            "/system/bin/monkey".into(),
            "-p".into(),
            package.into(),
            "-c".into(),
            "android.intent.category.LAUNCHER".into(),
            "1".into(),
        ],
    )
}

/// Invoke Android's native Binder `cmd input ...` directly (skipping the `/system/bin/sh`
/// wrapper around `/system/bin/input`), falling back to `input` on systems without `/system/bin/cmd`.
fn exec_android_input(subargs: &[&str]) -> GuestResponse {
    if std::path::Path::new("/system/bin/cmd").exists() {
        let mut args = Vec::with_capacity(subargs.len() + 1);
        args.push("input".to_string());
        args.extend(subargs.iter().map(|s| (*s).to_string()));
        exec_command("/system/bin/cmd", &args)
    } else {
        let args: Vec<String> = subargs.iter().map(|s| (*s).to_string()).collect();
        exec_command("input", &args)
    }
}

/// Execute built-in pure-Rust commands (for ultra-minimal initramfs without coreutils)
/// or spawn an external binary via `std::process::Command`.
fn exec_command(program: &str, args: &[String]) -> GuestResponse {
    exec_command_timeout(program, args, DEFAULT_CMD_TIMEOUT_MS)
}

/// Like [`exec_command`] but kills the process (and its process group) after `timeout_ms`.
fn exec_command_timeout(program: &str, args: &[String], timeout_ms: u64) -> GuestResponse {
    let t0 = Instant::now();
    match program {
        "builtin:echo" => {
            return GuestResponse::ExecResult {
                exit_code: 0,
                stdout: args.join(" "),
                stderr: String::new(),
                duration_ms: t0.elapsed().as_millis() as u64,
            };
        }
        "builtin:cat" => {
            if let Some(path) = args.first() {
                match fs::read_to_string(path) {
                    Ok(content) => {
                        return GuestResponse::ExecResult {
                            exit_code: 0,
                            stdout: content,
                            stderr: String::new(),
                            duration_ms: t0.elapsed().as_millis() as u64,
                        };
                    }
                    Err(e) => {
                        return GuestResponse::ExecResult {
                            exit_code: 1,
                            stdout: String::new(),
                            stderr: e.to_string(),
                            duration_ms: t0.elapsed().as_millis() as u64,
                        };
                    }
                }
            }
        }
        "builtin:ls" => {
            let dir = args.first().map(|s| s.as_str()).unwrap_or("/");
            match fs::read_dir(dir) {
                Ok(rd) => {
                    let mut names: Vec<String> = rd
                        .filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect();
                    names.sort();
                    return GuestResponse::ExecResult {
                        exit_code: 0,
                        stdout: names.join("\n"),
                        stderr: String::new(),
                        duration_ms: t0.elapsed().as_millis() as u64,
                    };
                }
                Err(e) => {
                    return GuestResponse::ExecResult {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: e.to_string(),
                        duration_ms: t0.elapsed().as_millis() as u64,
                    };
                }
            }
        }
        "builtin:blkread" => {
            let dev = args.first().map(|s| s.as_str()).unwrap_or("/dev/vda");
            match fs::File::open(dev) {
                Ok(mut f) => {
                    let mut buf = [0u8; 64];
                    match f.read(&mut buf) {
                        Ok(n) => {
                            return GuestResponse::ExecResult {
                                exit_code: 0,
                                stdout: String::from_utf8_lossy(&buf[..n])
                                    .trim_end_matches('\0')
                                    .to_string(),
                                stderr: String::new(),
                                duration_ms: t0.elapsed().as_millis() as u64,
                            };
                        }
                        Err(e) => {
                            return GuestResponse::ExecResult {
                                exit_code: 1,
                                stdout: String::new(),
                                stderr: e.to_string(),
                                duration_ms: t0.elapsed().as_millis() as u64,
                            };
                        }
                    }
                }
                Err(e) => {
                    return GuestResponse::ExecResult {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: e.to_string(),
                        duration_ms: t0.elapsed().as_millis() as u64,
                    };
                }
            }
        }
        "builtin:write" => {
            if args.len() >= 2 {
                match fs::write(&args[0], args[1].as_bytes()) {
                    Ok(()) => {
                        return GuestResponse::ExecResult {
                            exit_code: 0,
                            stdout: "ok".into(),
                            stderr: String::new(),
                            duration_ms: t0.elapsed().as_millis() as u64,
                        };
                    }
                    Err(e) => {
                        return GuestResponse::ExecResult {
                            exit_code: 1,
                            stdout: String::new(),
                            stderr: e.to_string(),
                            duration_ms: t0.elapsed().as_millis() as u64,
                        };
                    }
                }
            }
        }
        "builtin:oci-apply" => {
            // args: LAYER ROOT. Runs in a child that chroots into ROOT, so absolute
            // symlinks inside the image never point at the host filesystem.
            let [layer, root] = args else {
                return GuestResponse::ExecResult {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: "usage: builtin:oci-apply LAYER ROOT".into(),
                    duration_ms: 0,
                };
            };
            let exe = std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "/proc/self/exe".into());
            return exec_command_timeout(
                &exe,
                &["--oci-apply".into(), layer.clone(), root.clone()],
                timeout_ms,
            );
        }
        "builtin:mount" => {
            // args: FSTYPE SOURCE TARGET [DATA]; the target directory is created if needed.
            let (code, err) = match args {
                [fstype, source, target, rest @ ..] => {
                    match mount_fs(fstype, source, target, rest.first().map(String::as_str)) {
                        Ok(()) => (0, String::new()),
                        Err(e) => (1, format!("mount {source} on {target} ({fstype}): {e}")),
                    }
                }
                _ => (2, "usage: builtin:mount FSTYPE SOURCE TARGET [DATA]".into()),
            };
            return GuestResponse::ExecResult {
                exit_code: code,
                stdout: String::new(),
                stderr: err,
                duration_ms: t0.elapsed().as_millis() as u64,
            };
        }
        "builtin:umount" => {
            let done = args.first().ok_or(io::ErrorKind::InvalidInput.into()).and_then(|dir| unmount(dir));
            return GuestResponse::ExecResult {
                exit_code: i32::from(done.is_err()),
                stdout: String::new(),
                stderr: done.err().map(|e| e.to_string()).unwrap_or_default(),
                duration_ms: t0.elapsed().as_millis() as u64,
            };
        }
        _ => {}
    }

    match run_capture(program, args, timeout_ms) {
        Ok(out) => {
            let mut stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            let mut stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            // Some characters take more room in an answer than here.
            let mut room = MOST_IN_AN_ANSWER;
            let whole = keep(&mut stdout, &mut room) & keep(&mut stderr, &mut room);
            if !whole || out.stdout.len() == MOST_OUTPUT || out.stderr.len() == MOST_OUTPUT {
                stderr.push_str(&format!("\n[ordovm-guestd] the output is cut off; it goes on after {} bytes", stdout.len()));
            }
            let exit_code = if out.timed_out {
                stderr.push_str(&format!("\n[ordovm-guestd] `{program}` timed out after {timeout_ms} ms"));
                EXIT_CODE_TIMEOUT
            } else {
                out.code.unwrap_or(-1)
            };
            GuestResponse::ExecResult {
                exit_code,
                stdout,
                stderr,
                duration_ms: t0.elapsed().as_millis() as u64,
            }
        }
        Err(e) => GuestResponse::ExecResult {
            exit_code: 127,
            stdout: String::new(),
            stderr: format!("exec `{program}` failed: {e}"),
            duration_ms: t0.elapsed().as_millis() as u64,
        },
    }
}

const SCREENSHOT_TIMEOUT_MS: u64 = 15_000;

/// Capture the screen with Android's `screencap -p` (PNG on stdout) and base64 it.
fn take_screenshot() -> GuestResponse {
    use base64::Engine;
    let t0 = Instant::now();
    let err = |code: &str, message: String| GuestResponse::Error {
        code: code.into(),
        message,
    };
    match run_capture("screencap", &["-p".into()], SCREENSHOT_TIMEOUT_MS) {
        Ok(out) if out.timed_out => err(
            "SCREENSHOT_TIMEOUT",
            format!("screencap timed out after {SCREENSHOT_TIMEOUT_MS} ms"),
        ),
        Ok(out) if out.code == Some(0) && out.stdout.starts_with(b"\x89PNG") => {
            GuestResponse::Screenshot {
                png_base64: base64::engine::general_purpose::STANDARD.encode(&out.stdout),
                capture_ms: t0.elapsed().as_millis() as u64,
            }
        }
        Ok(out) => err(
            "SCREENSHOT_FAILED",
            format!(
                "screencap exit {:?}, {} bytes: {}",
                out.code,
                out.stdout.len(),
                String::from_utf8_lossy(&out.stderr)
            ),
        ),
        Err(e) => err("SCREENCAP_MISSING", format!("screencap unavailable: {e}")),
    }
}

/// Host-provided guestd build on the OrdoVM 9P share (Android images mount it here).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const SHARE_GUESTD: &str = "/mnt/droidbox/bin/droidbox-guestd";
/// Marks a process that was already re-executed from the share, preventing exec loops.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const FROM_SHARE_ARG: &str = "--from-share";

/// Programs of the system and who started each, without this one, the first one and those of the
/// kernel.
#[cfg(target_os = "linux")]
fn running_programs() -> Vec<(i32, i32)> {
    let me = std::process::id() as i32;
    let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
    entries
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|&pid| pid != 1 && pid != me)
        // Programs of the kernel have no command line, and neither have those that have ended.
        .filter(|pid| fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| !line.is_empty()))
        .filter_map(|pid| {
            // `pid (name) state parent …`, and the name may contain anything.
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let parent = stat.rsplit(')').next()?.split_whitespace().nth(1)?.parse().ok()?;
            Some((pid, parent))
        })
        .collect()
}

/// End all programs and switch the machine off. The disk becomes read-only first, which is only
/// possible when nobody has a file open for writing; else the next start has to repair it.
///
/// What the first program starts meanwhile is left alone: it is often a shell that waits for such
/// a command in a loop, and when it ends, so does the kernel, before the disk is safe.
#[cfg(target_os = "linux")]
fn power_off() {
    use std::time::Duration;
    const PATIENCE: Duration = Duration::from_secs(5);
    // systemd knows how to end its services, and does all that follows here as well.
    let systemd = std::path::Path::new("/run/systemd/system").exists();
    if systemd && Command::new("systemctl").arg("poweroff").status().is_ok_and(|s| s.success()) {
        return;
    }
    let send = |pid, signal| {
        // SAFETY: a plain system call; a program that has ended is an error that does not matter.
        unsafe { libc::kill(pid, signal) };
    };
    let before: Vec<i32> = running_programs().into_iter().map(|(pid, _)| pid).collect();
    // Shells ignore the first signal, but not that their terminal goes away.
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGCONT] {
        before.iter().for_each(|&pid| send(pid, signal));
    }
    let start = Instant::now();
    while start.elapsed() < PATIENCE && running_programs().iter().any(|(pid, _)| before.contains(pid)) {
        std::thread::sleep(Duration::from_millis(10));
    }
    for _ in 0..20 {
        for (pid, parent) in running_programs() {
            if parent != 1 || before.contains(&pid) {
                send(pid, libc::SIGKILL);
            }
        }
        // SAFETY: plain system calls with pointers to constant text.
        let read_only = unsafe {
            libc::sync();
            let flags = libc::MS_REMOUNT | libc::MS_RDONLY;
            libc::mount(c"none".as_ptr(), c"/".as_ptr(), std::ptr::null(), flags, std::ptr::null()) == 0
        };
        if read_only {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // SAFETY: as above.
    unsafe {
        libc::sync();
        libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF);
    }
}

#[cfg(target_os = "linux")]
const ANDROID_REBOOT: &str = "/system/bin/reboot";
#[cfg(target_os = "linux")]
const ANDROID_POWER_OFF_ARG: &str = "--android-poweroff";

/// Let the kernel call this program when it is asked to shut down. Android has nothing at the
/// usual place, so that the kernel would switch off at once, and what was written last is lost.
/// The host asks the kernel when this agent is busy with a command.
#[cfg(target_os = "linux")]
fn shut_android_down_for_the_kernel() {
    if !std::path::Path::new(ANDROID_REBOOT).exists() {
        return;
    }
    let set = std::env::current_exe()
        .and_then(|me| fs::write("/proc/sys/kernel/poweroff_cmd", format!("{} {ANDROID_POWER_OFF_ARG}", me.display())));
    if let Err(e) = set {
        console_log(&format!("[ordovm-guestd] poweroff_cmd: {e}"));
    }
}

/// When a newer guestd is offered on the host share, replace this process with it, so the
/// host can update the agent without rebuilding the guest disk. Never applies to PID 1.
#[cfg(target_os = "linux")]
fn maybe_relaunch_from_share() {
    use std::os::unix::process::CommandExt;
    if std::process::id() == 1 || std::env::args().any(|a| a == FROM_SHARE_ARG) {
        return;
    }
    let share = std::path::Path::new(SHARE_GUESTD);
    let Ok(me) = std::env::current_exe() else {
        return;
    };
    if !share.is_file() || fs::canonicalize(share).ok() == fs::canonicalize(&me).ok() {
        return;
    }
    // Only returns if exec failed; then keep running the on-disk copy.
    let err = Command::new(share).arg(FROM_SHARE_ARG).exec();
    console_log(&format!("[ordovm-guestd] relaunch from {SHARE_GUESTD} failed: {err}"));
}

/// Open `layer`, chroot into `root` and apply the layer there.
#[cfg(target_os = "linux")]
fn oci_apply_chrooted(layer: &str, root: &str) -> io::Result<oci_apply::ApplyStats> {
    use std::ffi::CString;
    // Open before chroot: the layer usually lives outside the new root (e.g. a 9P share).
    let file = fs::File::open(layer)?;
    let root_c =
        CString::new(root).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: valid NUL-terminated path; this short-lived child process owns its root.
    if unsafe { libc::chroot(root_c.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    std::env::set_current_dir("/")?;
    // Files must get exactly the modes recorded in the layer.
    unsafe { libc::umask(0) };
    oci_apply::apply_layer(&file, std::path::Path::new("/"))
}

/// Mount a filesystem without needing a `mount` binary in minimal initramfs images.
#[cfg(target_os = "linux")]
fn mount_fs(fstype: &str, source: &str, target: &str, data: Option<&str>) -> io::Result<()> {
    use std::ffi::CString;
    fs::create_dir_all(target)?;
    let c = |s: &str| CString::new(s).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e));
    let (src, tgt, fst) = (c(source)?, c(target)?, c(fstype)?);
    let data_c = data.map(c).transpose()?;
    let data_ptr = data_c
        .as_ref()
        .map_or(std::ptr::null(), |d| d.as_ptr().cast::<libc::c_void>());
    // SAFETY: all pointers are valid NUL-terminated strings (or null for no data).
    let rc = unsafe { libc::mount(src.as_ptr(), tgt.as_ptr(), fst.as_ptr(), 0, data_ptr) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(target_os = "linux")]
fn unmount(dir: &str) -> io::Result<()> {
    let dir = std::ffi::CString::new(dir)?;
    // SAFETY: a valid text that ends with 0.
    if unsafe { libc::umount(dir.as_ptr()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(not(target_os = "linux"))]
fn unmount(_dir: &str) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(target_os = "linux"))]
fn mount_fs(_fstype: &str, _source: &str, _target: &str, _data: Option<&str>) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "mount is only available in Linux guests"))
}

/// Exit code reported when a command is killed for exceeding its timeout (same as coreutils `timeout`).
pub const EXIT_CODE_TIMEOUT: i32 = 124;

/// Default timeout for host-initiated helper commands that carry no explicit timeout.
const DEFAULT_CMD_TIMEOUT_MS: u64 = 30_000;
const APK_INSTALL_TIMEOUT_MS: u64 = 120_000;
const LOGCAT_TIMEOUT_MS: u64 = 10_000;
const UI_DUMP_TIMEOUT_MS: u64 = 15_000;

/// Captured result of an external process run with a deadline.
struct CapturedOutput {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
}

/// Most that is kept of each output of a program: a picture of this size still fits into an
/// answer. The memory of the machine would hold more, but nobody could be told.
const MOST_OUTPUT: usize = ordovm_proto::MAX_FRAME_BYTES / 4 * 3 - 4096;

/// Most that the texts of an answer may take in it.
const MOST_IN_AN_ANSWER: usize = ordovm_proto::MAX_FRAME_BYTES - (64 << 10);

/// Cut `text` to what fits into `room` as JSON, and take that away. `false` if something was cut.
fn keep(text: &mut String, room: &mut usize) -> bool {
    for (at, c) in text.char_indices() {
        let size = match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if c < ' ' => 6,
            c => c.len_utf8(),
        };
        if size > *room {
            text.truncate(at);
            return false;
        }
        *room -= size;
    }
    true
}

/// What a program has printed so far; `None` once the answer is on its way.
#[derive(Clone)]
struct Output(std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>>);

impl Default for Output {
    fn default() -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(Some(Vec::new()))))
    }
}

impl Output {
    /// Read until the last program has closed the pipe: one that nobody reads stops them.
    fn follow(&self, mut pipe: impl Read) {
        let mut chunk = vec![0; 64 * 1024];
        loop {
            let n = match pipe.read(&mut chunk) {
                Ok(0) => return,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            };
            if let Some(kept) = self.0.lock().unwrap().as_mut() {
                let room = MOST_OUTPUT.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }

    fn take(&self) -> Vec<u8> {
        self.0.lock().unwrap().take().unwrap_or_default()
    }
}

/// PIDs spawned by guestd itself. The PID 1 zombie reaper must never reap these,
/// otherwise `Child::wait` would fail with `ECHILD`.
static OWN_CHILDREN: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// Spawn `program` with piped output and kill its whole process group once `timeout_ms`
/// elapses (`0` = no limit). Never blocks the RPC loop forever.
fn run_capture(program: &str, args: &[String], timeout_ms: u64) -> io::Result<CapturedOutput> {
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Duration;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // Own process group so a timeout can kill grandchildren that inherited our pipes.
        cmd.process_group(0);
    }

    let mut child = {
        let mut own = OWN_CHILDREN.lock().unwrap();
        let child = cmd.spawn()?;
        own.push(child.id());
        child
    };
    let pid = child.id();

    let pipes = [
        child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
    ];
    let outputs = [Output::default(), Output::default()];
    let (tx, rx) = mpsc::channel::<()>();
    for (pipe, output) in pipes.into_iter().zip(&outputs) {
        let (tx, output) = (tx.clone(), output.clone());
        std::thread::spawn(move || {
            if let Some(pipe) = pipe {
                output.follow(pipe);
            }
            let _ = tx.send(());
        });
    }
    drop(tx);

    let started = Instant::now();
    let deadline = (timeout_ms > 0).then(|| Duration::from_millis(timeout_ms));
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if deadline.is_some_and(|d| started.elapsed() >= d) {
            timed_out = true;
            kill_process_tree(&mut child);
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    OWN_CHILDREN.lock().unwrap().retain(|&p| p != pid);

    // Readers finish once every pipe holder exits; cap the wait in case a daemonized
    // grandchild escaped the process group and still holds a pipe open.
    // What such a program prints later is read, so that it can go on, but not kept.
    let grace = Instant::now() + Duration::from_secs(1);
    for _ in &outputs {
        if rx.recv_timeout(grace.saturating_duration_since(Instant::now())).is_err() {
            break;
        }
    }
    let [stdout, stderr] = outputs.map(|output| output.take());

    // Like a shell: 128 and the number of the signal that ended the program.
    #[cfg(target_os = "linux")]
    let ended_by = |s: std::process::ExitStatus| std::os::unix::process::ExitStatusExt::signal(&s).map(|n| 128 + n);
    #[cfg(not(target_os = "linux"))]
    let ended_by = |_: std::process::ExitStatus| None;
    Ok(CapturedOutput {
        code: status.and_then(|s| s.code().or_else(|| ended_by(s))),
        stdout,
        stderr,
        timed_out,
    })
}

#[cfg(target_os = "linux")]
fn kill_process_tree(child: &mut std::process::Child) {
    // Negative PID targets the process group created via `process_group(0)`.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
}

#[cfg(not(target_os = "linux"))]
fn kill_process_tree(child: &mut std::process::Child) {
    let _ = child.kill();
}

/// PID 1 duty: reap orphaned zombies re-parented to init, skipping guestd's own children.
#[cfg(target_os = "linux")]
fn spawn_zombie_reaper() {
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let own = OWN_CHILDREN.lock().unwrap();
            let Ok(entries) = fs::read_dir("/proc") else {
                continue;
            };
            for entry in entries.flatten() {
                let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok())
                else {
                    continue;
                };
                if own.contains(&(pid as u32)) {
                    continue;
                }
                let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
                    continue;
                };
                // Format: `pid (comm) state ppid ...`; comm may contain spaces, so split after ')'.
                let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else {
                    continue;
                };
                let mut fields = rest.split_whitespace();
                let state = fields.next();
                let ppid = fields.next().and_then(|p| p.parse::<i32>().ok());
                if state == Some("Z") && ppid == Some(1) {
                    unsafe {
                        libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
                    }
                }
            }
        }
    });
}

/// Below this much memory Android runs in its low-memory mode.
const LOW_RAM_KIB: u64 = 900 << 10;

/// Write a diagnostic line to the kernel console (COM1) or stderr when unavailable.
fn console_log(msg: &str) {
    if let Ok(mut con) = fs::OpenOptions::new().write(true).open("/dev/console") {
        let _ = writeln!(con, "{msg}");
    } else {
        eprintln!("{msg}");
    }
}

/// Serve RPC frames until EOF, a transport error, or a `Shutdown` request.
///
/// Corrupt or malformed frames are logged and skipped; they never terminate the daemon.
fn serve_stream<R: Read, W: Write>(reader: &mut R, writer: &mut W, boot_instant: Instant) {
    let mut decoder = FrameDecoder::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        while let Some(frame) = decoder.next_frame::<RpcEnvelope<serde_json::Value>>() {
            let env = match frame {
                Ok(env) => env,
                Err(e) => {
                    console_log(&format!("[ordovm-guestd] skipped corrupt RPC frame: {e}"));
                    continue;
                }
            };
            let (body, should_shutdown) = match serde_json::from_value(env.body) {
                Ok(request) => handle_request(request, boot_instant),
                // A newer host learns at once that this agent cannot do it.
                Err(e) => (GuestResponse::Error { code: "UNKNOWN_REQUEST".into(), message: e.to_string() }, false),
            };
            let reply = RpcEnvelope { id: env.id, body };
            let written = match write_frame(writer, &reply) {
                // Nothing of it has been sent.
                Err(e @ (ProtoError::FrameTooLarge(_) | ProtoError::Json(_))) => {
                    let body = GuestResponse::Error { code: "REPLY_TOO_LARGE".into(), message: e.to_string() };
                    write_frame(writer, &RpcEnvelope { id: env.id, body })
                }
                written => written,
            };
            if written.is_err() || should_shutdown {
                return;
            }
        }
        match reader.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => decoder.push(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_pid1_bootstrap() {
    use std::ffi::CString;

    let is_pid1 = std::process::id() == 1;
    if !is_pid1 {
        return;
    }

    for dir in ["/proc", "/sys", "/dev", "/tmp", "/run", "/data", "/data/local", "/data/local/tmp"] {
        let _ = fs::create_dir_all(dir);
    }

    unsafe fn do_mount(src: &str, target: &str, fstype: &str) {
        let s = CString::new(src).unwrap();
        let t = CString::new(target).unwrap();
        let f = CString::new(fstype).unwrap();
        let _ = unsafe {
            libc::mount(
                s.as_ptr(),
                t.as_ptr(),
                f.as_ptr(),
                0,
                std::ptr::null(),
            )
        };
    }

    unsafe {
        do_mount("proc", "/proc", "proc");
        do_mount("sysfs", "/sys", "sysfs");
        do_mount("devtmpfs", "/dev", "devtmpfs");
        do_mount("tmpfs", "/tmp", "tmpfs");
    }
}

#[cfg(target_os = "linux")]
fn configure_raw_tty(fd: i32) {
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut tio) == 0 {
            libc::cfmakeraw(&mut tio);
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &tio);
        }
    }
}

#[cfg(target_os = "linux")]
fn configure_linux_network() {
    use std::ffi::CString;

    const SIOCSIFFLAGS: libc::c_ulong = 0x8914;
    const SIOCSIFADDR: libc::c_ulong = 0x8916;
    const SIOCSIFNETMASK: libc::c_ulong = 0x891C;
    const SIOCADDRT: libc::c_ulong = 0x890B;
    const IFF_UP: i16 = 0x1;
    const IFF_RUNNING: i16 = 0x40;
    const RTF_UP: u16 = 0x0001;
    const RTF_GATEWAY: u16 = 0x0002;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockAddrIn {
        sin_family: u16,
        sin_port: u16,
        sin_addr: u32,
        sin_zero: [u8; 8],
    }

    #[repr(C)]
    struct IfReqAddr {
        ifr_name: [u8; 16],
        ifr_addr: SockAddrIn,
    }

    #[repr(C)]
    struct IfReqFlags {
        ifr_name: [u8; 16],
        ifr_flags: i16,
        _pad: [u8; 22],
    }

    #[repr(C)]
    struct RtEntry {
        rt_pad1: libc::c_ulong,
        rt_dst: SockAddrIn,
        rt_gateway: SockAddrIn,
        rt_genmask: SockAddrIn,
        rt_flags: u16,
        rt_pad2: i16,
        rt_pad3: libc::c_ulong,
        rt_pad4: *mut libc::c_void,
        rt_metric: i16,
        rt_dev: *mut libc::c_char,
        rt_mtu: libc::c_ulong,
        rt_window: libc::c_ulong,
        rt_irtt: u16,
    }

    let make_sa = |ip: [u8; 4]| SockAddrIn {
        sin_family: libc::AF_INET as u16,
        sin_port: 0,
        sin_addr: u32::from_ne_bytes(ip),
        sin_zero: [0; 8],
    };

    let make_name = |name: &str| {
        let mut buf = [0u8; 16];
        let b = name.as_bytes();
        let n = b.len().min(15);
        buf[..n].copy_from_slice(&b[..n]);
        buf
    };

    unsafe {
        let sock = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if sock < 0 {
            return;
        }

        // 1. Bring up `lo` (127.0.0.1/8)
        let mut lo_addr = IfReqAddr {
            ifr_name: make_name("lo"),
            ifr_addr: make_sa([127, 0, 0, 1]),
        };
        let _ = libc::ioctl(sock, SIOCSIFADDR as libc::Ioctl, &mut lo_addr);
        let mut lo_flags = IfReqFlags {
            ifr_name: make_name("lo"),
            ifr_flags: IFF_UP | IFF_RUNNING,
            _pad: [0; 22],
        };
        let _ = libc::ioctl(sock, SIOCSIFFLAGS as libc::Ioctl, &mut lo_flags);

        // 2. Bring up `eth0` (10.0.2.15/24)
        let mut eth_addr = IfReqAddr {
            ifr_name: make_name("eth0"),
            ifr_addr: make_sa([10, 0, 2, 15]),
        };
        let _ = libc::ioctl(sock, SIOCSIFADDR as libc::Ioctl, &mut eth_addr);
        let mut eth_mask = IfReqAddr {
            ifr_name: make_name("eth0"),
            ifr_addr: make_sa([255, 255, 255, 0]),
        };
        let _ = libc::ioctl(sock, SIOCSIFNETMASK as libc::Ioctl, &mut eth_mask);
        let mut eth_flags = IfReqFlags {
            ifr_name: make_name("eth0"),
            ifr_flags: IFF_UP | IFF_RUNNING,
            _pad: [0; 22],
        };
        let _ = libc::ioctl(sock, SIOCSIFFLAGS as libc::Ioctl, &mut eth_flags);

        // 3. Add default route via 10.0.2.2 on `eth0`
        let dev = CString::new("eth0").unwrap();
        let mut rt = RtEntry {
            rt_pad1: 0,
            rt_dst: make_sa([0, 0, 0, 0]),
            rt_gateway: make_sa([10, 0, 2, 2]),
            rt_genmask: make_sa([0, 0, 0, 0]),
            rt_flags: RTF_UP | RTF_GATEWAY,
            rt_pad2: 0,
            rt_pad3: 0,
            rt_pad4: std::ptr::null_mut(),
            rt_metric: 0,
            rt_dev: dev.as_ptr() as *mut libc::c_char,
            rt_mtu: 0,
            rt_window: 0,
            rt_irtt: 0,
        };
        let _ = libc::ioctl(sock, SIOCADDRT as libc::Ioctl, &mut rt);
        libc::close(sock);
    }

    let _ = fs::create_dir_all("/etc");
    let _ = fs::write("/etc/resolv.conf", "nameserver 10.0.2.3\n");
}

/// Recreate `/dev/input/event*` character device nodes from `/sys/class/input/event*/dev`
/// atomically with mode `0666` (create hidden temp node -> chmod -> rename) so Android's
/// `EventHub` inotify listener opens our VirtIO-Input touchscreen without `EACCES`.
#[cfg(target_os = "linux")]
fn ensure_virtio_input_nodes() {
    use std::ffi::CString;
    let Ok(entries) = fs::read_dir("/sys/class/input") else {
        return;
    };
    let _ = fs::create_dir_all("/dev/input");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("event") {
            continue;
        }
        let dev_path = format!("/dev/input/{name}");
        if std::path::Path::new(&dev_path).exists() {
            continue;
        }
        let Ok(dev_text) = fs::read_to_string(entry.path().join("dev")) else {
            continue;
        };
        let Some((maj_s, min_s)) = dev_text.trim().split_once(':') else {
            continue;
        };
        let (Ok(maj), Ok(min)) = (maj_s.parse::<u32>(), min_s.parse::<u32>()) else {
            continue;
        };
        let tmp_path = format!("/dev/input/.{name}.tmp");
        let Ok(c_tmp) = CString::new(tmp_path.as_str()) else {
            continue;
        };
        let dev = libc::makedev(maj, min);
        unsafe {
            let _ = libc::unlink(c_tmp.as_ptr());
            if libc::mknod(c_tmp.as_ptr(), libc::S_IFCHR | 0o666, dev) == 0 {
                let _ = libc::chmod(c_tmp.as_ptr(), 0o666);
                let _ = fs::rename(&tmp_path, &dev_path);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;

    // Lightweight distro-agnostic CLI helpers used by Ubuntu/Debian/Alpine `/init` scripts.
    if let Some(arg) = std::env::args().nth(1) {
        match arg.as_str() {
            "--net-up" => {
                configure_linux_network();
                return;
            }
            "--oci-apply" => {
                let args: Vec<String> = std::env::args().skip(2).collect();
                let [layer, root] = args.as_slice() else {
                    eprintln!("usage: ordovm-guestd --oci-apply LAYER ROOT");
                    std::process::exit(2);
                };
                std::process::exit(match oci_apply_chrooted(layer, root) {
                    Ok(stats) => {
                        println!("{stats:?}");
                        0
                    }
                    Err(e) => {
                        eprintln!("oci-apply {layer}: {e}");
                        1
                    }
                });
            }
            "--grow" | "--rename-system" => {
                let args: Vec<String> = std::env::args().skip(2).collect();
                let done = match args.as_slice() {
                    [device, dir] if arg == "--grow" => disk_care::grow(device, dir),
                    [root, name] => disk_care::rename_system(root, name),
                    _ => Err(io::Error::other("needs DEVICE DIR, or ROOT NAME")),
                };
                if let Err(e) = done {
                    eprintln!("{arg}: {e}");
                    std::process::exit(1);
                }
                return;
            }
            "--ui-dump" => {
                let t0 = Instant::now();
                match ui_dump::dump() {
                    Ok(xml) => println!("{xml}\n{} us", t0.elapsed().as_micros()),
                    Err(e) => {
                        eprintln!("ui-dump: {e}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            paste::ARG => {
                if let Err(e) = paste::run() {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
                return;
            }
            "--poweroff" => {
                power_off();
                return;
            }
            ANDROID_POWER_OFF_ARG => {
                use std::os::unix::process::CommandExt;
                // SAFETY: a plain system call.
                unsafe { libc::sync() };
                let e = Command::new(ANDROID_REBOOT).arg("-p").exec();
                console_log(&format!("[ordovm-guestd] {ANDROID_REBOOT}: {e}"));
                // The kernel switches the machine off itself then.
                std::process::exit(1);
            }
            _ => {}
        }
    }

    maybe_relaunch_from_share();

    let boot_instant = Instant::now();
    linux_pid1_bootstrap();
    if std::process::id() == 1 {
        spawn_zombie_reaper();
    } else {
        // On Android (Redroid), `init.redroid.rc` removes `/dev/input` at early-init, wiping
        // devtmpfs nodes for `virtio-input`. Recreate them atomically with 0666 so Android's
        // EventHub immediately binds our hardware touchscreen.
        ensure_virtio_input_nodes();
        shut_android_down_for_the_kernel();
        screen_frame::start_hwc_stream();
        android_power::follow();
        let mem_kib = read_live_metrics().mem_total_kb;
        zram::enable_soon(mem_kib, console_log);
        // Android's own mode for small devices, which it reads when its runtime starts.
        if mem_kib < LOW_RAM_KIB {
            let _ = Command::new("setprop").args(["ro.config.low_ram", "true"]).status();
        }
        std::thread::spawn(|| {
            for _ in 0..5 {
                std::thread::sleep(std::time::Duration::from_secs(1));
                ensure_virtio_input_nodes();
            }
        });
    }

    // Log readiness banner directly to `/dev/console` (COM1 ttyS0).
    let metrics = read_live_metrics();
    if let Ok(mut con) = OpenOptions::new().write(true).open("/dev/console") {
        let _ = writeln!(
            con,
            "[ordovm-guestd] READY pid={} mem_total_kb={} mem_avail_kb={}",
            std::process::id(),
            metrics.mem_total_kb,
            metrics.mem_available_kb
        );
        let _ = con.flush();
    }

    // Prefer VirtIO-Console (`/dev/hvc0`) for high-speed binary RPC; fallback to stdio.
    if let Ok(hvc_r) = OpenOptions::new().read(true).write(true).open("/dev/hvc0") {
        configure_raw_tty(hvc_r.as_raw_fd());
        let mut hvc_w = hvc_r.try_clone().expect("clone hvc0");
        let mut hvc_r = hvc_r;
        if let Ok(mut con) = OpenOptions::new().write(true).open("/dev/console") {
            let _ = writeln!(con, "[ordovm-guestd] RPC_LISTENING dev=/dev/hvc0");
        }
        serve_stream(&mut hvc_r, &mut hvc_w, boot_instant);
    } else {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut r = stdin.lock();
        let mut w = stdout.lock();
        serve_stream(&mut r, &mut w, boot_instant);
    }

    if std::process::id() == 1 {
        power_off();
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    let boot_instant = Instant::now();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut r = stdin.lock();
    let mut w = stdout.lock();
    serve_stream(&mut r, &mut w, boot_instant);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_agent_is_looked_for_in_the_shared_folder() {
        assert_eq!(SHARE_GUESTD.strip_prefix(ordovm_proto::ANDROID_SHARE), Some("/bin/droidbox-guestd"));
    }

    fn long_running_command() -> (&'static str, Vec<String>) {
        if cfg!(windows) {
            ("ping", vec!["-n".into(), "30".into(), "127.0.0.1".into()])
        } else {
            ("sleep", vec!["30".into()])
        }
    }

    #[test]
    fn exec_kills_command_after_timeout() {
        let (prog, args) = long_running_command();
        let t0 = Instant::now();
        let resp = exec_command_timeout(prog, &args, 300);
        assert!(t0.elapsed().as_secs() < 5, "timeout was not enforced");
        match resp {
            GuestResponse::ExecResult { exit_code, stderr, .. } => {
                assert_eq!(exit_code, EXIT_CODE_TIMEOUT);
                assert!(stderr.contains("timed out"));
            }
            other => panic!("unexpected response {other:?}"),
        }
        assert!(OWN_CHILDREN.lock().unwrap().is_empty());
    }

    #[test]
    fn exec_reports_missing_program_as_127() {
        match exec_command_timeout("ordovm-no-such-binary", &[], 1000) {
            GuestResponse::ExecResult { exit_code, .. } => assert_eq!(exit_code, 127),
            other => panic!("unexpected response {other:?}"),
        }
    }

    #[test]
    fn parses_proc_metrics_cleanly() {
        let meminfo = "MemTotal:         262144 kB\nMemFree:          180000 kB\nMemAvailable:     210000 kB\n";
        let m = parse_proc_metrics(meminfo, "1.25 1.10", "0.12 0.05 0.01 1/32 42");
        assert_eq!(m.mem_total_kb, 262144);
        assert_eq!(m.mem_available_kb, 210000);
        assert_eq!(m.mem_used_kb, 52144);
        assert_eq!(m.uptime_ms, 1250);
        assert!((m.load_avg_1m - 0.12).abs() < 0.001);
    }

    #[test]
    fn parses_android_instrumentation_and_logcat() {
        let raw = "\
INSTRUMENTATION_STATUS: class=com.demo.LoginTest\n\
INSTRUMENTATION_STATUS: test=testValidLogin\n\
INSTRUMENTATION_STATUS_CODE: 1\n\
INSTRUMENTATION_STATUS: class=com.demo.LoginTest\n\
INSTRUMENTATION_STATUS: test=testValidLogin\n\
INSTRUMENTATION_STATUS_CODE: 0\n\
INSTRUMENTATION_STATUS: class=com.demo.LoginTest\n\
INSTRUMENTATION_STATUS: test=testEmptyPassword\n\
INSTRUMENTATION_STATUS: stack=AssertionError: expected error banner\n\
INSTRUMENTATION_STATUS_CODE: -2\n";
        let (p, f, s, cases) = parse_instrumentation_output(raw);
        assert_eq!((p, f, s), (1, 1, 0));
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[1].status, TestStatus::Failed);
        assert!(cases[1].failure_message.as_deref().unwrap().contains("AssertionError"));

        let logs = vec![
            "I/ActivityManager: Start proc com.demo".into(),
            "E/AndroidRuntime: FATAL EXCEPTION: main".into(),
            "E/ActivityManager: ANR in com.demo (com.demo/.MainActivity)".into(),
        ];
        let (crashes, anrs) = scan_logcat_anomalies(&logs);
        assert_eq!(crashes.len(), 1);
        assert_eq!(anrs.len(), 1);
    }

    #[test]
    fn parses_proc_metrics_falls_back_to_memfree_when_memavailable_missing() {
        let meminfo = "MemTotal: 100000 kB\nMemFree: 40000 kB\n";
        let m = parse_proc_metrics(meminfo, "0.50 0.10", "1.25 0.50 0.25 2/50 99");
        assert_eq!(m.mem_total_kb, 100000);
        assert_eq!(m.mem_available_kb, 40000);
        assert_eq!(m.mem_used_kb, 60000);
        assert_eq!(m.uptime_ms, 500);
    }

    #[test]
    fn parses_proc_metrics_handles_empty_strings_gracefully() {
        let m = parse_proc_metrics("", "", "");
        assert_eq!(m.mem_total_kb, 0);
        assert_eq!(m.mem_used_kb, 0);
        assert_eq!(m.uptime_ms, 0);
        assert_eq!(m.load_avg_1m, 0.0);
    }

    #[test]
    fn parses_instrumentation_skipped_and_error_codes() {
        let raw = "\
INSTRUMENTATION_STATUS: class=com.demo.Suite\n\
INSTRUMENTATION_STATUS: test=testSkip\n\
INSTRUMENTATION_STATUS_CODE: -3\n\
INSTRUMENTATION_STATUS: class=com.demo.Suite\n\
INSTRUMENTATION_STATUS: test=testAssume\n\
INSTRUMENTATION_STATUS_CODE: -4\n\
INSTRUMENTATION_STATUS: class=com.demo.Suite\n\
INSTRUMENTATION_STATUS: test=testCrash\n\
INSTRUMENTATION_STATUS: stack=NullPointerException\n\
INSTRUMENTATION_STATUS_CODE: -1\n";
        let (p, f, s, cases) = parse_instrumentation_output(raw);
        assert_eq!((p, f, s), (0, 1, 2));
        assert_eq!(cases.len(), 3);
        assert_eq!(cases[0].status, TestStatus::Skipped);
        assert_eq!(cases[1].status, TestStatus::Skipped);
        assert_eq!(cases[2].status, TestStatus::Failed);
    }

    #[test]
    fn scan_logcat_detects_tombstone_and_native_sigsegv_crashes() {
        let logs = vec![
            "I/Init: starting".into(),
            "F/DEBUG: *** *** *** *** *** *** *** *** *** *** *** ***".into(),
            "F/libc: Fatal signal 11 (SIGSEGV), code 1".into(),
            "E/ActivityManager: ANR in com.app.freeze".into(),
        ];
        let (crashes, anrs) = scan_logcat_anomalies(&logs);
        assert!(crashes.len() >= 1);
        assert_eq!(anrs.len(), 1);
    }

    #[test]
    fn scan_logcat_clean_logs_yield_zero_anomalies() {
        let logs = vec![
            "I/SystemServer: Entered the Android system server!".into(),
            "D/ActivityManager: Boot completed in 420ms".into(),
        ];
        let (crashes, anrs) = scan_logcat_anomalies(&logs);
        assert!(crashes.is_empty());
        assert!(anrs.is_empty());
    }

    /// Answers of the agent to `requests`, one after the other.
    #[cfg(target_os = "linux")]
    fn answers_to(requests: &[serde_json::Value]) -> Vec<GuestResponse> {
        let mut input = Vec::new();
        for (id, body) in requests.iter().enumerate() {
            write_frame(&mut input, &RpcEnvelope { id: id as u64, body }).unwrap();
        }
        let mut output = Vec::new();
        serve_stream(&mut io::Cursor::new(input), &mut output, Instant::now());
        let mut decoder = FrameDecoder::new();
        decoder.push(&output);
        std::iter::from_fn(|| decoder.next_frame::<RpcEnvelope<GuestResponse>>()).map(|a| a.unwrap().body).collect()
    }

    #[cfg(target_os = "linux")]
    fn shell(command: &str) -> serde_json::Value {
        serde_json::json!({ "type": "exec", "program": "sh", "args": ["-c", command], "timeout_ms": 20_000 })
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn every_request_gets_an_answer() {
        let ping = serde_json::json!({ "type": "ping", "seq": 7 });
        let newer = serde_json::json!({ "type": "of_a_newer_host", "x": 1 });
        let all = answers_to(&[shell("head -c 3000000 /dev/zero"), newer, shell("kill -SEGV $$"), shell("echo said; sleep 3 &"), ping]);
        assert!(matches!(&all[0], GuestResponse::ExecResult { exit_code: 0, stdout, stderr, .. }
            if stdout.len() > 2_700_000 && stdout.len() < 3_000_000 && stderr.contains("cut off")));
        assert!(matches!(&all[1], GuestResponse::Error { code, .. } if code == "UNKNOWN_REQUEST"));
        assert!(matches!(&all[2], GuestResponse::ExecResult { exit_code: 139, .. }));
        assert!(matches!(&all[3], GuestResponse::ExecResult { stdout, .. } if stdout == "said\n"));
        assert!(matches!(&all[4], GuestResponse::Pong { seq: 7, .. }));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_program_in_the_background_does_not_fill_the_memory() {
        let peak = || -> u64 {
            let status = fs::read_to_string("/proc/self/status").unwrap();
            status.lines().find_map(|l| l.strip_prefix("VmHWM:")?.trim().strip_suffix(" kB")?.parse().ok()).unwrap()
        };
        answers_to(&[shell("timeout 3 yes &")]);
        let before = peak();
        std::thread::sleep(std::time::Duration::from_secs(2));
        assert!(peak() - before < 200 << 10, "{} KiB more", peak() - before);
    }
}
