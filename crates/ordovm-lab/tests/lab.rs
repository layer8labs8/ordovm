//! The whole service over real HTTP, with devices that are not virtual machines.

use ordovm_ai::{AgentRuntime, AgentStats, AiError, RgbaFrame, ScreenshotResult, SharedRuntime};
use ordovm_android::devices::{DeviceSpec, DeviceStore};
use ordovm_dev::virtio::blk::DiskMode;
use ordovm_dev::virtio::gpu::ScreenshotFormat;
use ordovm_lab::mcp::LabMcp;
use ordovm_lab::watch::{Change, Input};
use ordovm_lab::service::{Booted, Booter, Machine, Screen, ServeOptions, serve};
use ordovm_lab::linux::Console;
use ordovm_lab::{DeviceStatus, LabClient, Machines};
use ordovm_proto::{AgentAction, SemanticUiTree};
use ordovm_snap::RestoreMetrics;
use ordovm_vmm::manager::VmManager;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Answers with its own name, so that mixed-up devices are noticed.
struct Fake {
    name: String,
    alive: Arc<AtomicUsize>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.alive.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AgentRuntime for Fake {
    fn ui_tree(&mut self) -> Result<SemanticUiTree, AiError> {
        Ok(ordovm_ai::parse_android_ui_xml("<hierarchy rotation=\"0\"/>", 10, 20))
    }
    fn screenshot(&mut self, _: ScreenshotFormat, _: Option<u32>) -> Result<ScreenshotResult, AiError> {
        Err(AiError::Screenshot("none".into()))
    }
    fn act(&mut self, _: AgentAction) -> Result<String, AiError> {
        Ok(format!("done by {}", self.name))
    }
    fn reset(&mut self) -> Result<RestoreMetrics, AiError> {
        Err(AiError::NoBaseSnapshot)
    }
    fn stats(&mut self) -> Result<AgentStats, AiError> {
        Err(AiError::Guest("none".into()))
    }
    fn exec(&mut self, _: &str, args: &[String], _: u64) -> Result<(i32, String, String), AiError> {
        if args.iter().any(|a| a == "slow") {
            std::thread::sleep(Duration::from_millis(600));
        }
        // `true` without arguments is how the lab notices that a guest has powered off.
        if args.is_empty() { Err(AiError::Guest("off".into())) } else { Ok((0, self.name.clone(), String::new())) }
    }
    fn frame_rgba(&mut self) -> Result<RgbaFrame, AiError> {
        Ok(RgbaFrame { width: 4, height: 2, rgba: self.name.as_bytes().repeat(32)[..32].to_vec() })
    }
}

/// Prints what is typed.
#[derive(Default)]
struct Echo(std::sync::Mutex<Vec<u8>>);

impl Console for Echo {
    fn read_since(&self, position: &mut u64) -> Vec<u8> {
        let output = self.0.lock().unwrap();
        let new = output[*position as usize..].to_vec();
        *position = output.len() as u64;
        new
    }

    fn send(&self, bytes: &[u8]) {
        self.0.lock().unwrap().extend_from_slice(bytes);
    }
}

#[derive(Default)]
struct Counters {
    alive: Arc<AtomicUsize>,
    booting: AtomicUsize,
    order: std::sync::Mutex<Vec<String>>,
    most_booting: AtomicUsize,
    crashed: Arc<AtomicBool>,
    turned_off: Arc<AtomicBool>,
    restart: AtomicBool,
    cut: AtomicUsize,
    does_not_shut_down: AtomicBool,
    console: Arc<Echo>,
}

struct FakeMachine(Arc<Counters>, PathBuf);

impl Machine for FakeMachine {
    fn stop(&self) -> Result<(), String> {
        match self.0.does_not_shut_down.load(Ordering::SeqCst) {
            true => Err("its power was cut".into()),
            false => Ok(()),
        }
    }

    fn suspend(&self) -> Result<(), String> {
        std::fs::write(&self.1, "state").map_err(|e| e.to_string())
    }

    fn add_point(&self, machines: &Machines, key: &str, called: &str) -> Result<(), String> {
        // As if it were suspended for a moment.
        std::fs::write(&self.1, "memory").map_err(|e| e.to_string())?;
        let result = machines.add_point(key, called).map(drop);
        std::fs::remove_file(&self.1).map_err(|e| e.to_string())?;
        result
    }

    fn cut_power(&self) {
        self.0.cut.fetch_add(1, Ordering::SeqCst);
    }

    fn wants_restart(&self) -> bool {
        self.0.restart.swap(false, Ordering::SeqCst)
    }

    fn turned_off(&self) -> bool {
        self.0.turned_off.load(Ordering::SeqCst)
    }

    fn alive(&self) -> bool {
        !self.0.crashed.load(Ordering::SeqCst)
    }
}

struct FakeBooter(Arc<Counters>);

impl Booter for FakeBooter {
    fn boot(&self, machines: &Machines, name: &str) -> Result<Booted, String> {
        let now = self.0.booting.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.most_booting.fetch_max(now, Ordering::SeqCst);
        self.0.order.lock().unwrap().push(name.into());
        std::thread::sleep(Duration::from_millis(150));
        self.0.booting.fetch_sub(1, Ordering::SeqCst);
        if name == "broken" {
            return Err("no kernel".into());
        }
        self.0.alive.fetch_add(1, Ordering::SeqCst);
        let state = machines.dir(name).join(ordovm_vmm::SUSPENDED_FILE);
        let _ = std::fs::remove_file(&state);
        let fake = Fake { name: name.into(), alive: self.0.alive.clone() };
        Ok(Booted {
            runtime: SharedRuntime::new(Box::new(fake)),
            screen: match name.starts_with("vm:") {
                true => Screen::Console(self.0.console.clone()),
                false => Screen::Polled,
            },
            quickboot: false,
            snapshot_bytes: None,
            machine: Box::new(FakeMachine(self.0.clone(), state)),
        })
    }
}

struct TestLab {
    dir: PathBuf,
    counters: Arc<Counters>,
    client: LabClient,
    server: Option<JoinHandle<()>>,
}

impl TestLab {
    fn new(test: &str, devices: &[&str], idle_exit: Option<Duration>) -> Self {
        let dir = std::env::temp_dir().join(format!("ordovm-lab-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("base.img"), [1; 512]).unwrap();
        let store = || DeviceStore::new(dir.join("devices"), dir.join("base.img"));
        for name in devices {
            let mut spec = DeviceSpec::new(name);
            spec.ram_mib = 1024;
            (spec.adb_port, spec.api_port) = store().free_ports().unwrap();
            store().create(&spec, &mut |_, _| {}).unwrap();
        }
        let counters = Arc::new(Counters::default());
        let options = ServeOptions {
            dir: dir.clone(),
            machines: Machines { devices: store(), vms: Some(VmManager::new(dir.join("vms")).unwrap()) },
            booter: Box::new(FakeBooter(counters.clone())),
            port: 0,
            idle_exit,
            publish: true,
        };
        let (ready, is_ready) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || serve(options, |_| ready.send(()).unwrap()).unwrap());
        is_ready.recv_timeout(Duration::from_secs(10)).unwrap();
        let client = LabClient::connect(&dir).unwrap();
        Self { dir, counters, client, server: Some(server) }
    }

    fn run(&self, names: &[&str]) {
        names.iter().for_each(|n| self.client.start(n).unwrap());
        for name in names {
            self.client.wait_running(name, Duration::from_secs(10)).unwrap();
        }
    }

    fn api_json(&self, name: &str) -> PathBuf {
        self.dir.join("devices").join(name).join("api.json")
    }
}

impl Drop for TestLab {
    fn drop(&mut self) {
        let _ = self.client.shut_down();
        let _ = self.server.take().unwrap().join();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn shell(client: &LabClient, device: &str, command: &str) -> String {
    client.runtime(device).unwrap().exec("sh", &["-c".into(), command.into()], 1000).unwrap().1
}

#[test]
fn devices_boot_one_by_one_and_run_side_by_side() {
    let lab = TestLab::new("parallel", &["a", "b", "c"], None);
    lab.run(&["a", "b", "c"]);
    assert_eq!(lab.counters.most_booting.load(Ordering::SeqCst), 1);
    assert_eq!(*lab.counters.order.lock().unwrap(), ["a", "b", "c"]);
    assert_eq!(lab.counters.alive.load(Ordering::SeqCst), 3);
    lab.client.start("a").unwrap(); // already running: nothing happens
    assert_eq!(shell(&lab.client, "b", "id"), "b");

    // A slow command on one device does not hold up the others.
    let busy = lab.client.clone();
    let busy = std::thread::spawn(move || {
        busy.runtime("a").unwrap().exec("slow", &["slow".into()], 1000).ok();
    });
    std::thread::sleep(Duration::from_millis(100));
    let t = Instant::now();
    assert_eq!(shell(&lab.client, "c", "id"), "c");
    assert!(lab.client.view().is_ok());
    assert!(t.elapsed() < Duration::from_millis(400), "{:?}", t.elapsed());
    busy.join().unwrap();

    // Tools that know a device by its directory find it here as well.
    let found = ordovm_ai::client::find_live_api(&lab.dir.join("devices"), Some("b")).unwrap();
    let mut b = ordovm_ai::RemoteHttpRuntime::from_live_info(&found);
    assert_eq!(b.exec("sh", &["-c".into(), "id".into()], 1000).unwrap().1, "b");

    lab.client.stop("b").unwrap();
    assert_eq!(lab.client.device("b").unwrap().status, DeviceStatus::Stopped);
    assert_eq!(lab.counters.alive.load(Ordering::SeqCst), 2);
    assert!(!lab.api_json("b").exists() && lab.api_json("a").exists());
    let gone = lab.client.runtime("b").unwrap().ui_tree().unwrap_err().to_string();
    assert!(gone.contains("not running"), "{gone}");
    lab.run(&["b"]);
}

#[test]
fn failures_and_cancelled_starts_are_reported() {
    let lab = TestLab::new("failures", &["broken", "ok"], None);
    lab.client.start("broken").unwrap();
    lab.client.start("ok").unwrap();
    lab.client.stop("ok").unwrap(); // still queued
    assert_eq!(lab.client.device("ok").unwrap().status, DeviceStatus::Stopped);
    let e = lab.client.wait_running("broken", Duration::from_secs(10)).unwrap_err().to_string();
    assert!(e.contains("no kernel"), "{e}");
    assert!(lab.client.start("missing").is_err());
    assert_eq!(lab.counters.alive.load(Ordering::SeqCst), 0);
}

#[test]
fn a_machine_that_did_not_shut_down_is_reported() {
    let lab = TestLab::new("power", &["a"], None);
    lab.run(&["a"]);
    lab.counters.does_not_shut_down.store(true, Ordering::SeqCst);
    let e = lab.client.stop("a").unwrap_err().to_string();
    assert!(e.contains("is off, but") && e.contains("power was cut"), "{e}");
    assert_eq!(lab.client.device("a").unwrap().status, DeviceStatus::Stopped);
    // The next time it does.
    lab.counters.does_not_shut_down.store(false, Ordering::SeqCst);
    lab.run(&["a"]);
    lab.client.stop("a").unwrap();
}

#[test]
fn only_agent_calls_are_recorded() {
    let lab = TestLab::new("activity", &["a"], None);
    lab.run(&["a"]);
    lab.client.user_runtime("a").unwrap().act(AgentAction::TapXy { x: 9, y: 9 }).unwrap();
    lab.client.runtime("a").unwrap().act(AgentAction::TapXy { x: 1, y: 2 }).unwrap();
    let entries = lab.client.activity("a").unwrap();
    assert_eq!(entries.iter().map(|e| e.summary.as_str()).collect::<Vec<_>>(), ["tap (1, 2)"]);
}

#[test]
fn viewers_see_the_screen_until_the_device_stops() {
    let lab = TestLab::new("watch", &["a"], None);
    assert!(lab.client.watch("a").is_err());
    lab.run(&["a"]);
    let mut watch = lab.client.watch("a").unwrap();
    let Change::Screen(screen) = watch.next().unwrap() else { panic!("no picture") };
    let screen = screen.clone();
    assert_eq!((screen.width, screen.height, screen.rgba[0]), (4, 2, b'a'));
    assert!(matches!(watch.next().unwrap(), Change::Nothing));
    lab.client.stop("a").unwrap();
    assert!((0..5).any(|_| watch.next().is_err()));
}

#[test]
fn a_lab_is_private_single_and_ends_when_idle() {
    let mut lab = TestLab::new("idle", &["a"], Some(Duration::from_millis(1500)));
    let stranger = ordovm_ai::RemoteHttpRuntime::new(&lab.client.host_port(), Some("wrong".into())).unwrap();
    assert!(stranger.request("GET", "/lab", None).unwrap_err().to_string().contains("bearer token"));

    let second = ServeOptions {
        dir: lab.dir.clone(),
        machines: Machines { devices: DeviceStore::new(lab.dir.join("devices"), lab.dir.join("base.img")), vms: None },
        ..ServeOptions::new(FakeBooter(lab.counters.clone()))
    };
    assert_eq!(serve(second, |_| {}).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);

    lab.run(&["a"]);
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(lab.client.device("a").unwrap().status, DeviceStatus::Running);
    lab.client.stop("a").unwrap();
    lab.server.take().unwrap().join().unwrap();
    assert!(LabClient::connect(&lab.dir).is_err());
    lab.server = Some(std::thread::spawn(|| {}));
}

fn call(mcp: &mut LabMcp<impl FnMut() -> Result<LabClient, ordovm_lab::LabError>>, tool: &str, args: Value) -> (bool, String) {
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": tool, "arguments": args } });
    let answer = mcp.handle(&request).unwrap();
    let failed = answer["result"]["isError"].as_bool().unwrap_or(false) || answer.get("error").is_some();
    (!failed, answer.to_string())
}

#[test]
fn one_mcp_server_drives_every_device() {
    let lab = TestLab::new("mcp", &["a", "b"], None);
    let dir = lab.dir.clone();
    let mut mcp = LabMcp::new(move || LabClient::connect(Path::new(&dir)));

    let list = mcp.handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "lab_start"));
    let tap = tools.iter().find(|t| t["name"] == "android_tap").unwrap();
    assert!(tap["inputSchema"]["properties"]["device"].is_object());

    let (ok, text) = call(&mut mcp, "android_tap", json!({ "x": 1, "y": 1 }));
    assert!(!ok && text.contains("lab_start") && text.contains("a, b"), "{text}");
    assert!(call(&mut mcp, "lab_start", json!({ "device": "a" })).0);
    let (ok, text) = call(&mut mcp, "android_tap", json!({ "x": 1, "y": 1 }));
    assert!(ok && text.contains("done by a"), "{text}");
    assert!(call(&mut mcp, "lab_start", json!({ "device": "b" })).0);
    assert!(!call(&mut mcp, "android_tap", json!({ "x": 1, "y": 1 })).0); // which one?
    let (ok, text) = call(&mut mcp, "android_tap", json!({ "x": 1, "y": 1, "device": "b" }));
    assert!(ok && text.contains("done by b"), "{text}");
    assert!(call(&mut mcp, "lab_devices", json!({})).1.contains("running"));
    assert!(call(&mut mcp, "lab_stop", json!({ "device": "a" })).0);
}

#[test]
fn programs_reach_devices_only_by_their_names() {
    let lab = TestLab::new("names", &["one"], None);
    let vms = VmManager::new(lab.dir.join("vms")).unwrap();
    vms.create("box", 1, 256, "kernel".into(), None, String::new(), 0, DiskMode::Persistent, Vec::new(), Default::default()).unwrap();
    lab.client.add_point("one", "kept").unwrap();
    let dir = lab.dir.clone();
    let mut mcp = LabMcp::new(move || LabClient::connect(Path::new(&dir)));
    let points = || lab.client.points("one").unwrap().points.len();
    assert_eq!(points(), 1);
    for name in ["one/points/1/delete?", "one/points/1", "one/user", "one?", "one#", "../lab", "", " one", "vm:", "vm:vm:box", "nobody"] {
        for tool in ["lab_start", "lab_stop", "android_shell"] {
            let (ok, text) = call(&mut mcp, tool, json!({ "device": name, "command": "x" }));
            assert!(!ok, "{tool} {name}: {text}");
        }
        assert!(lab.client.start(name).is_err() && lab.client.stop(name).is_err(), "{name}");
    }
    assert_eq!(points(), 1);

    // Linux is started and stopped, but the tools of Android do not work inside.
    assert!(call(&mut mcp, "lab_start", json!({ "device": "vm:box" })).0);
    let (ok, text) = call(&mut mcp, "android_shell", json!({ "device": "vm:box", "command": "x" }));
    assert!(!ok && text.contains("Linux machine"), "{text}");
    assert!(call(&mut mcp, "lab_stop", json!({ "device": "vm:box" })).0);
}

#[test]
fn a_crashed_device_is_reported_and_can_be_started_again() {
    let lab = TestLab::new("crash", &["a"], None);
    lab.run(&["a"]);
    lab.counters.crashed.store(true, Ordering::SeqCst);
    let device = lab.client.device("a").unwrap();
    assert_eq!(device.status, DeviceStatus::Failed);
    assert!(device.error.unwrap().contains("unexpectedly"));
    assert_eq!(lab.counters.alive.load(Ordering::SeqCst), 0);
    lab.counters.crashed.store(false, Ordering::SeqCst);
    lab.run(&["a"]);
}

#[test]
fn a_suspended_device_goes_on_later() {
    let lab = TestLab::new("suspend", &["one", "two"], None);
    let client = &lab.client;
    let state = |name: &str| {
        let d = client.device(name).unwrap();
        (d.status, d.suspended, d.resumed)
    };
    assert!(client.suspend("one").unwrap_err().to_string().contains("not running"));
    assert!(client.discard("one").unwrap_err().to_string().contains("not suspended"));
    for name in ["one", "two"] {
        client.start(name).unwrap();
        client.wait_running(name, Duration::from_secs(10)).unwrap();
    }
    client.suspend("one").unwrap();
    assert_eq!(state("one"), (DeviceStatus::Stopped, true, false));
    client.start("one").unwrap();
    client.wait_running("one", Duration::from_secs(10)).unwrap();
    assert_eq!(state("one"), (DeviceStatus::Running, false, true));
    assert_eq!(shell(client, "one", "id"), "one");

    client.suspend("one").unwrap();
    client.discard("one").unwrap();
    assert_eq!(state("one"), (DeviceStatus::Stopped, false, false));
    client.start("one").unwrap();
    client.wait_running("one", Duration::from_secs(10)).unwrap();
    assert_eq!(state("one"), (DeviceStatus::Running, false, false));

    // One that cannot be suspended runs on.
    std::fs::create_dir(lab.dir.join("devices/two").join(ordovm_vmm::SUSPENDED_FILE)).unwrap();
    assert!(client.suspend("two").unwrap_err().to_string().contains("cannot be suspended"));
    assert_eq!(state("two"), (DeviceStatus::Running, false, false));
    assert_eq!(shell(client, "two", "id"), "two");
}

#[test]
fn devices_go_back_to_restore_points() {
    let lab = TestLab::new("points", &["one"], None);
    let client = &lab.client;
    let names = || client.points("one").unwrap().points.into_iter().map(|p| (p.name, p.running)).collect::<Vec<_>>();
    let status = || client.device("one").unwrap().status;
    assert!(client.points("nobody").is_err());
    client.add_point("one", "fresh").unwrap();
    assert!(client.add_point("one", "fresh").unwrap_err().to_string().contains("already"));
    client.start("one").unwrap();
    assert!(client.add_point("one", "early").unwrap_err().to_string().contains("starting"));
    client.wait_running("one", Duration::from_secs(10)).unwrap();
    client.add_point("one", "at work").unwrap();
    assert_eq!(status(), DeviceStatus::Running);
    assert_eq!(names(), [("fresh".into(), false), ("at work".into(), true)]);

    let list = client.points("one").unwrap();
    let (fresh, work) = (list.points[0].id, list.points[1].id);
    assert_eq!(list.current, Some(work));
    client.go_back("one", fresh).unwrap();
    assert_eq!((status(), lab.counters.cut.load(Ordering::SeqCst)), (DeviceStatus::Stopped, 1));
    // One that was running does so again, with what it had in memory.
    client.go_back("one", work).unwrap();
    assert!(client.wait_running("one", Duration::from_secs(10)).unwrap().resumed);

    client.remove_point("one", fresh).unwrap();
    assert!(client.remove_point("one", fresh).unwrap_err().to_string().contains("no restore point"));
    assert!(client.go_back("one", fresh).is_err());
    assert_eq!(status(), DeviceStatus::Running);
    assert_eq!(names(), [("at work".into(), true)]);
    client.stop("one").unwrap();
    client.remove_point("one", work).unwrap();
    let points = lab.dir.join("devices/one/disk.img.points");
    let deadline = Instant::now() + Duration::from_secs(10);
    while points.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!points.exists());
}

#[test]
fn linux_vms_run_next_to_devices_and_have_a_console() {
    let lab = TestLab::new("linux", &["a"], None);
    let vms = VmManager::new(lab.dir.join("vms")).unwrap();
    vms.create("box", 2, 256, "kernel".into(), None, "console=ttyS0".into(), 0, DiskMode::Persistent, Vec::new(), Default::default()).unwrap();
    let vm = lab.client.device("vm:box").unwrap();
    assert_eq!((vm.status, vm.ram_mib, vm.vcpus), (DeviceStatus::Stopped, 256, 2));
    assert!(lab.client.start("vm:nothing").is_err());
    assert!(lab.client.console("vm:box").is_err());

    lab.run(&["a", "vm:box"]);
    assert_eq!(shell(&lab.client, "vm:box", "x"), "vm:box");
    // `default` is about Android devices.
    assert_eq!(shell(&lab.client, "default", "x"), "a");
    assert!(lab.client.console("a").is_err());

    lab.counters.console.send(b"login: ");
    let expect = |reader: &mut ordovm_lab::linux::ConsoleReader, text: &[u8]| {
        let mut seen = Vec::new();
        while seen.len() < text.len() {
            seen.extend(reader.read(Duration::from_secs(5)).unwrap().expect("output"));
        }
        assert_eq!(seen, text);
    };
    let (mut reader, writer) = lab.client.console("vm:box").unwrap();
    expect(&mut reader, b"login: ");
    writer.send(b"root\r").unwrap();
    expect(&mut reader, b"root\r");
    assert_eq!(reader.read(Duration::from_millis(30)).unwrap(), None);
    let (mut second, _writer) = lab.client.console("vm:box").unwrap();
    expect(&mut second, b"login: root\r");
    writer.close();
    assert!(reader.read(Duration::from_secs(5)).is_err());

    // Linux restarts itself: it starts again without being told.
    lab.client.stop("a").unwrap();
    let boots = || lab.counters.order.lock().unwrap().iter().filter(|name| *name == "vm:box").count();
    lab.counters.restart.store(true, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while boots() < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(boots(), 2);
    lab.client.wait_running("vm:box", Duration::from_secs(5)).unwrap();
    assert!(second.read(Duration::from_secs(5)).is_err());
    let (mut second, _writer) = lab.client.console("vm:box").unwrap();
    expect(&mut second, b"login: root\r");

    // Linux switches itself off: that is not a failure.
    lab.counters.turned_off.store(true, Ordering::SeqCst);
    assert!(second.read(Duration::from_secs(5)).is_err());
    let vm = lab.client.device("vm:box").unwrap();
    assert_eq!((vm.status, vm.error), (DeviceStatus::Stopped, None));
}

/// How long a desktop takes to show what somebody does. `ORDOVM_DESKTOP` names a machine that runs:
/// `cargo test -p ordovm-lab -- --ignored --nocapture smooth`
#[test]
#[ignore = "needs a running lab and a Linux VM with a desktop"]
fn a_desktop_is_smooth() {
    const LEFT_BUTTON: u16 = 0x110;
    const KEY_X: u16 = 45;
    let key = ordovm_lab::linux::key(&std::env::var("ORDOVM_DESKTOP").expect("ORDOVM_DESKTOP"));
    let client = LabClient::connect(&ordovm_lab::default_dir()).expect("the lab runs");
    let mut runtime = client.runtime(&key).unwrap();
    let mut desktop = |command: &str| {
        let (code, out, error) = runtime.exec("ordovm-desktop", &["sh", "-c", command].map(String::from), 20_000).unwrap();
        assert_eq!(code, 0, "{error}");
        out
    };
    // A cursor that blinks would be taken for an answer.
    desktop("xfconf-query -c xfce4-terminal -p /misc-cursor-blinks -n -t bool -s false; \
             setsid xfce4-terminal --disable-server --title=smooth >/dev/null 2>&1 & \
             xdotool search --sync --onlyvisible --name '^smooth$' >/dev/null");
    let mut place = |x: i32, y: i32| {
        let command = format!("w=$(xdotool search --name '^smooth$' | tail -1); xdotool windowactivate --sync $w windowmove --sync $w {x} {y}; \
                               sleep 1; xdotool getwindowgeometry --shell $w");
        let answer = desktop(&command);
        let number = |name: &str| answer.lines().find_map(|l| l.strip_prefix(name)).unwrap().parse::<i32>().unwrap();
        (number("X="), number("Y="), number("WIDTH="))
    };
    let (x, y, width) = place(100, 120);

    let mut watch = client.watch(&key).unwrap();
    let input = watch.input();
    let (sender, frames) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(change) = watch.next() {
            if matches!(change, Change::Screen(_)) && sender.send(Instant::now()).is_err() {
                break;
            }
        }
    });
    std::thread::sleep(Duration::from_secs(2));

    let mut answers: Vec<Duration> = (0..40)
        .map(|_| {
            std::thread::sleep(Duration::from_millis(150));
            while frames.try_recv().is_ok() {}
            let begin = Instant::now();
            input.send(Input::Press { code: KEY_X, down: true }).unwrap();
            input.send(Input::Press { code: KEY_X, down: false }).unwrap();
            frames.recv_timeout(Duration::from_secs(2)).expect("a letter appears") - begin
        })
        .collect();
    answers.sort();
    println!("a letter: {:?} in the middle, {:?} at most", answers[20], answers[39]);

    // The window by its title, in circles.
    let (from_x, from_y) = (x + width / 2, y - 12);
    input.send(Input::Pointer { x: from_x, y: from_y }).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    input.send(Input::Press { code: LEFT_BUTTON, down: true }).unwrap();
    while frames.try_recv().is_ok() {}
    let begin = Instant::now();
    while begin.elapsed() < Duration::from_secs(5) {
        let angle = begin.elapsed().as_secs_f32() * 3.0;
        let at = |middle: i32, part: f32| middle + (120.0 * part) as i32;
        input.send(Input::Pointer { x: at(from_x, angle.sin()), y: at(from_y + 120, -angle.cos()) }).unwrap();
        std::thread::sleep(Duration::from_millis(8));
    }
    input.send(Input::Press { code: LEFT_BUTTON, down: false }).unwrap();
    let shown: Vec<Instant> = frames.try_iter().collect();
    let gaps = || shown.windows(2).map(|w| w[1] - w[0]);
    println!("a window that moves: {} pictures a second, {:?} between two at most", shown.len() / 5, gaps().max().unwrap());
    input.close();
    desktop("pkill -u user -f [t]itle=smooth || true");
    assert!(answers[20] < Duration::from_millis(100) && shown.len() / 5 >= 20, "not smooth");
}
