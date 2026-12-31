//! Sharing one guest session between several users (a GUI and the AI agent API) and
//! recording what the agent does.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ordovm_dev::virtio::gpu::ScreenshotFormat;
use ordovm_proto::{AgentAction, SemanticUiTree};
use ordovm_snap::RestoreMetrics;
use ordovm_vmm::points::{DiskPoints, Point};
use serde_json::Value;

use crate::session::{AgentRuntime, AgentStats, AiError, LogcatResult, RgbaFrame, ScreenshotResult};

/// One runtime behind a mutex; clones share it and each call takes the lock for its
/// duration, so callers simply queue up.
#[derive(Clone)]
pub struct SharedRuntime {
    inner: Arc<Mutex<Box<dyn AgentRuntime>>>,
}

impl SharedRuntime {
    pub fn new(runtime: Box<dyn AgentRuntime>) -> Self {
        Self { inner: Arc::new(Mutex::new(runtime)) }
    }

    /// Lock the runtime for several calls in a row.
    pub fn lock(&self) -> MutexGuard<'_, Box<dyn AgentRuntime>> {
        // A panic in one caller must not take the device away from the others.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Like [`Self::lock`], but `None` if the others are not done after `patience`.
    pub fn lock_within(&self, patience: Duration) -> Option<MutexGuard<'_, Box<dyn AgentRuntime>>> {
        let deadline = Instant::now() + patience;
        loop {
            match self.inner.try_lock() {
                Ok(guard) => return Some(guard),
                Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
                Err(TryLockError::WouldBlock) if Instant::now() >= deadline => return None,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }
}

impl AgentRuntime for SharedRuntime {
    fn add_point(&mut self, points: &DiskPoints, name: &str, settings: Value) -> Result<Point, AiError> {
        self.lock().add_point(points, name, settings)
    }
    fn suspend(&mut self, to: &Path) -> Result<u64, AiError> {
        self.lock().suspend(to)
    }
    fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
        self.lock().ui_tree()
    }
    fn screenshot(&mut self, format: ScreenshotFormat, max_width: Option<u32>) -> Result<ScreenshotResult, AiError> {
        self.lock().screenshot(format, max_width)
    }
    fn act(&mut self, action: AgentAction) -> Result<String, AiError> {
        self.lock().act(action)
    }
    fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
        self.lock().reset()
    }
    fn stats(&mut self) -> Result<AgentStats, AiError> {
        self.lock().stats()
    }
    fn exec(&mut self, program: &str, args: &[String], timeout_ms: u64) -> Result<(i32, String, String), AiError> {
        self.lock().exec(program, args, timeout_ms)
    }
    fn install_apk(&mut self, host_path: &Path) -> Result<String, AiError> {
        self.lock().install_apk(host_path)
    }
    fn logcat(&mut self, max_lines: usize) -> Result<LogcatResult, AiError> {
        self.lock().logcat(max_lines)
    }
    fn frame_rgba(&mut self) -> Result<RgbaFrame, AiError> {
        self.lock().frame_rgba()
    }
}

/// One recorded call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ActivityEntry {
    /// Milliseconds since the Unix epoch when the call finished.
    pub at_unix_ms: u64,
    /// Short description, e.g. `tap "Settings"` or `ui_tree · 14 elements`.
    pub summary: String,
    pub ok: bool,
    pub elapsed_ms: u64,
}

/// Bounded, shareable list of recent activity (newest last).
#[derive(Clone, Default)]
pub struct ActivityLog {
    entries: Arc<Mutex<VecDeque<ActivityEntry>>>,
}

impl ActivityLog {
    /// Entries kept; older ones are dropped.
    pub const CAPACITY: usize = 200;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, entry: ActivityEntry) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() == Self::CAPACITY {
            entries.pop_front();
        }
        entries.push_back(entry);
    }

    /// Up to `n` most recent entries, oldest first.
    pub fn recent(&self, n: usize) -> Vec<ActivityEntry> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.iter().skip(entries.len().saturating_sub(n)).cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Wraps a runtime and records every call into an [`ActivityLog`].
pub struct RecordingRuntime<R: AgentRuntime> {
    inner: R,
    log: ActivityLog,
    /// Last UI tree seen, to name tapped elements (`tap #3 "Settings"`).
    last_tree: Option<SemanticUiTree>,
}

impl<R: AgentRuntime> RecordingRuntime<R> {
    pub fn new(inner: R, log: ActivityLog) -> Self {
        Self { inner, log, last_tree: None }
    }

    fn record<T>(
        &mut self,
        started: Instant,
        result: &Result<T, AiError>,
        summary: impl FnOnce(&T) -> String,
        failed: &str,
    ) {
        let (summary, ok) = match result {
            Ok(value) => (summary(value), true),
            Err(e) => (format!("{failed} failed: {e}"), false),
        };
        self.log.push(ActivityEntry {
            at_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            summary,
            ok,
            elapsed_ms: started.elapsed().as_millis() as u64,
        });
    }

    fn describe(&self, action: &AgentAction) -> String {
        match action {
            AgentAction::TapId { id } => {
                let label = self
                    .last_tree
                    .as_ref()
                    .and_then(|t| t.nodes.iter().find(|n| n.id == *id))
                    .and_then(|n| n.text.clone().or_else(|| n.desc.clone()).or_else(|| n.resource_id.clone()));
                match label {
                    Some(label) => format!("tap #{id} \"{}\"", shorten(&label, 40)),
                    None => format!("tap #{id}"),
                }
            }
            AgentAction::TapXy { x, y } => format!("tap ({x}, {y})"),
            AgentAction::TypeText { text } => format!("type \"{}\"", shorten(text, 40)),
            AgentAction::Swipe { x1, y1, x2, y2, .. } => format!("swipe ({x1}, {y1}) -> ({x2}, {y2})"),
            AgentAction::Key { key } => format!("key {key:?}").to_lowercase(),
            AgentAction::Launch { package, activity } => match activity {
                Some(a) => format!("launch {package}/{a}"),
                None => format!("launch {package}"),
            },
            AgentAction::WaitIdle { timeout_ms } => format!("wait idle ({timeout_ms} ms)"),
        }
    }
}

fn shorten(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out.replace('\n', " ")
}

impl<R: AgentRuntime> AgentRuntime for RecordingRuntime<R> {
    fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
        let t = Instant::now();
        let result = self.inner.ui_tree();
        if let Ok(tree) = &result {
            self.last_tree = Some(tree.clone());
        }
        self.record(t, &result, |tree| format!("ui_tree · {} elements", tree.nodes.len()), "ui_tree");
        result
    }
    fn screenshot(&mut self, format: ScreenshotFormat, max_width: Option<u32>) -> Result<ScreenshotResult, AiError> {
        let t = Instant::now();
        let result = self.inner.screenshot(format, max_width);
        self.record(
            t,
            &result,
            |s| format!("screenshot · {}x{} {} {} KB", s.width, s.height, s.format, s.bytes_len.div_ceil(1024)),
            "screenshot",
        );
        result
    }
    fn act(&mut self, action: AgentAction) -> Result<String, AiError> {
        let label = self.describe(&action);
        let t = Instant::now();
        let result = self.inner.act(action);
        self.record(t, &result, |_| label.clone(), &label);
        result
    }
    fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
        let t = Instant::now();
        let result = self.inner.reset();
        self.last_tree = None;
        self.record(t, &result, |m| format!("reset · {} pages", m.restored_pages), "reset");
        result
    }
    fn stats(&mut self) -> Result<AgentStats, AiError> {
        // Polled often by clients; not worth a log line.
        self.inner.stats()
    }
    fn exec(&mut self, program: &str, args: &[String], timeout_ms: u64) -> Result<(i32, String, String), AiError> {
        let command = if program == "sh" && args.first().is_some_and(|a| a == "-c") {
            args.get(1).cloned().unwrap_or_default()
        } else {
            std::iter::once(program.to_string()).chain(args.iter().cloned()).collect::<Vec<_>>().join(" ")
        };
        let label = format!("shell `{}`", shorten(&command, 48));
        let t = Instant::now();
        let result = self.inner.exec(program, args, timeout_ms);
        self.record(t, &result, |(code, _, _)| format!("{label} -> exit {code}"), &label);
        result
    }
    fn install_apk(&mut self, host_path: &Path) -> Result<String, AiError> {
        let name = host_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let label = format!("install {name}");
        let t = Instant::now();
        let result = self.inner.install_apk(host_path);
        self.record(t, &result, |_| label.clone(), &label);
        result
    }
    fn logcat(&mut self, max_lines: usize) -> Result<LogcatResult, AiError> {
        let t = Instant::now();
        let result = self.inner.logcat(max_lines);
        self.record(
            t,
            &result,
            |l| format!("logcat · {} lines ({} crashes)", l.lines.len(), l.crashes.len()),
            "logcat",
        );
        result
    }
    fn frame_rgba(&mut self) -> Result<RgbaFrame, AiError> {
        self.inner.frame_rgba()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_tree::parse_android_ui_xml;

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?><hierarchy rotation="0"><node index="0" text="Settings" resource-id="" class="android.widget.TextView" package="com.android.launcher3" content-desc="" clickable="true" enabled="true" focusable="true" scrollable="false" checkable="false" checked="false" bounds="[0,0][100,100]"/></hierarchy>"#;

    struct Fake {
        calls: usize,
    }

    impl AgentRuntime for Fake {
        fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
            self.calls += 1;
            Ok(parse_android_ui_xml(XML, 720, 1280))
        }
        fn screenshot(&mut self, _: ScreenshotFormat, _: Option<u32>) -> Result<ScreenshotResult, AiError> {
            Err(AiError::Screenshot("no screen".into()))
        }
        fn act(&mut self, _: AgentAction) -> Result<String, AiError> {
            self.calls += 1;
            Ok("ok".into())
        }
        fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
            Err(AiError::NoBaseSnapshot)
        }
        fn stats(&mut self) -> Result<AgentStats, AiError> {
            Err(AiError::Guest("n/a".into()))
        }
    }

    #[test]
    fn whoever_stops_a_machine_does_not_wait_for_a_long_command() {
        struct Nothing;
        impl AgentRuntime for Nothing {
            fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
                Err(AiError::Guest("none".into()))
            }
            fn screenshot(&mut self, _: ScreenshotFormat, _: Option<u32>) -> Result<ScreenshotResult, AiError> {
                Err(AiError::Guest("none".into()))
            }
            fn act(&mut self, _: AgentAction) -> Result<String, AiError> {
                Err(AiError::Guest("none".into()))
            }
            fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
                Err(AiError::NoBaseSnapshot)
            }
            fn stats(&mut self) -> Result<AgentStats, AiError> {
                Err(AiError::Guest("none".into()))
            }
        }
        let shared = SharedRuntime::new(Box::new(Nothing));
        let busy = shared.lock();
        std::thread::scope(|scope| {
            let begin = Instant::now();
            assert!(scope.spawn(|| shared.lock_within(Duration::from_millis(100)).is_none()).join().unwrap());
            assert!(begin.elapsed() >= Duration::from_millis(100));
            let other = scope.spawn(|| shared.lock_within(Duration::from_secs(20)).is_some());
            std::thread::sleep(Duration::from_millis(50));
            drop(busy);
            assert!(other.join().unwrap());
        });
        let time = crate::server::command_time;
        assert_eq!([time(None), time(Some(5)), time(Some(0)), time(Some(u64::MAX))], [30_000, 5, 165_000, 165_000]);
    }

    #[test]
    fn recording_names_tapped_elements_and_failures() {
        let log = ActivityLog::new();
        let mut rt = RecordingRuntime::new(Fake { calls: 0 }, log.clone());
        rt.ui_tree().unwrap();
        let id = rt.last_tree.as_ref().unwrap().nodes[0].id;
        rt.act(AgentAction::TapId { id }).unwrap();
        rt.act(AgentAction::TypeText { text: "hello".into() }).unwrap();
        assert!(rt.screenshot(ScreenshotFormat::Png, None).is_err());
        let entries = log.recent(10);
        let summaries: Vec<&str> = entries.iter().map(|e| e.summary.as_str()).collect();
        assert_eq!(summaries[0], "ui_tree · 1 elements");
        assert_eq!(summaries[1], format!("tap #{id} \"Settings\""));
        assert_eq!(summaries[2], "type \"hello\"");
        assert!(summaries[3].starts_with("screenshot failed"));
        assert!(!entries[3].ok);
    }

    #[test]
    fn log_is_bounded_and_returns_newest() {
        let log = ActivityLog::new();
        for i in 0..ActivityLog::CAPACITY + 5 {
            log.push(ActivityEntry { at_unix_ms: i as u64, summary: i.to_string(), ok: true, elapsed_ms: 0 });
        }
        assert_eq!(log.len(), ActivityLog::CAPACITY);
        let last = log.recent(2);
        assert_eq!(last[1].summary, (ActivityLog::CAPACITY + 4).to_string());
        assert_eq!(last[0].summary, (ActivityLog::CAPACITY + 3).to_string());
    }

    #[test]
    fn http_server_stops_when_asked() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let server = std::thread::spawn(move || {
            crate::server::serve_http_until(
                listener,
                Box::new(Fake { calls: 0 }),
                crate::server::HttpAuth::with_token("token-for-test-only-1234567890"),
                flag,
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        let t = Instant::now();
        stop.store(true, Ordering::Release);
        server.join().unwrap().unwrap();
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn shared_runtime_serialises_callers_across_threads() {
        let shared = SharedRuntime::new(Box::new(Fake { calls: 0 }));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let mut rt = shared.clone();
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        rt.act(AgentAction::Key { key: ordovm_proto::AndroidKey::Home }).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let mut rt = shared.clone();
        rt.ui_tree().unwrap();
        assert!(rt.stats().is_err());
    }
}
