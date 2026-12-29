//! `ordovm agent`: drive a running device from the command line through its HTTP API, and
//! measure how fast it answers.

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use ordovm_ai::AgentRuntime;
use ordovm_ai::client::{RemoteHttpRuntime, find_live_api};
use ordovm_android::devices::DeviceStore;
use ordovm_dev::virtio::gpu::ScreenshotFormat;
use ordovm_lab::{LabClient, default_dir, linux};
use ordovm_proto::{AgentAction, SemanticUiTree};
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Subcommand)]
pub enum AgentCmd {
    /// Print the elements on the screen with their ids and tap positions.
    Tree,
    /// Tap at a screen position.
    Tap { x: i32, y: i32 },
    /// Swipe between two screen positions.
    Swipe {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        #[arg(long, default_value_t = 250)]
        ms: u32,
    },
    /// Type text into the focused field.
    Type { text: String },
    /// Press a key (back, home, enter, app_switch, ...).
    Key { key: String },
    /// Run a shell command inside the device.
    Shell {
        command: String,
        #[arg(long, default_value_t = 60_000)]
        timeout_ms: u64,
    },
    /// Install an APK.
    Install { apk: PathBuf },
    /// Save a PNG screenshot.
    Shot { file: PathBuf },
    /// Go back to the device's clean snapshot (AI testing devices).
    Reset,
    /// Show what the device costs this computer while nobody touches it.
    Load {
        #[arg(long, default_value_t = 10)]
        secs: u64,
    },
    /// Measure the latency of every operation. Opens Settings and scrolls in it.
    Bench {
        /// Repetitions of each measurement.
        #[arg(long, default_value_t = 5)]
        iters: u32,
        /// Also write the results as JSON.
        #[arg(long)]
        json: Option<PathBuf>,
    },
}

/// Connect to a running device: `auto` (the first one found), a device name, `vm:<name>` for a
/// Linux VM of the lab, or a URL.
pub fn attach(spec: &str, token: Option<String>) -> Result<RemoteHttpRuntime> {
    if linux::vm_name(spec).is_some() {
        return Ok(LabClient::connect(&default_dir())?.runtime(spec)?);
    }
    if spec.contains(':') {
        return Ok(RemoteHttpRuntime::new(spec, token)?);
    }
    let root = DeviceStore::default_location().root().to_path_buf();
    let name = (!spec.eq_ignore_ascii_case("auto")).then_some(spec);
    let info = find_live_api(&root, name).with_context(|| match name {
        Some(name) => format!(
            "device `{name}` has no running AI API (turn it on in OrdoVM Manager or run \
             `ordovm ai-serve --android --device {name}`)"
        ),
        None => format!("no running device with an AI API under {}", root.display()),
    })?;
    eprintln!("[ordovm] attached to `{}` at {}", info.device, info.url());
    Ok(RemoteHttpRuntime::from_live_info(&info))
}

fn print_tree(tree: &SemanticUiTree) {
    let package = tree.package.as_deref().unwrap_or("?");
    println!("{}x{} {package}", tree.screen_width, tree.screen_height);
    for n in &tree.nodes {
        let label = n.text.as_deref().or(n.desc.as_deref()).unwrap_or("");
        let id = n.resource_id.as_deref().unwrap_or("");
        println!("[{}] {} {label:?} {id} @({},{})", n.id, n.role, n.center[0], n.center[1]);
    }
}

pub fn run(cmd: AgentCmd, rt: &mut dyn AgentRuntime) -> Result<()> {
    match cmd {
        AgentCmd::Tree => print_tree(&rt.ui_tree()?),
        AgentCmd::Tap { x, y } => println!("{}", rt.act(AgentAction::TapXy { x, y })?),
        AgentCmd::Swipe { x1, y1, x2, y2, ms } => {
            println!("{}", rt.act(AgentAction::Swipe { x1, y1, x2, y2, duration_ms: ms })?)
        }
        AgentCmd::Type { text } => println!("{}", rt.act(AgentAction::TypeText { text })?),
        AgentCmd::Key { key } => {
            let key = serde_json::from_value(json!(key)).with_context(|| format!("unknown key `{key}`"))?;
            println!("{}", rt.act(AgentAction::Key { key })?);
        }
        AgentCmd::Shell { command, timeout_ms } => {
            let (code, out, err) = rt.exec("sh", &["-c".into(), command], timeout_ms)?;
            print!("{out}");
            eprint!("{err}");
            if code != 0 {
                bail!("exit code {code}");
            }
        }
        AgentCmd::Install { apk } => {
            let apk = std::path::absolute(&apk)?;
            println!("{}", rt.install_apk(&apk)?);
        }
        AgentCmd::Shot { file } => {
            let frame = rt.frame_rgba()?;
            let png = ordovm_dev::virtio::gpu::encode_rgba(
                frame.width,
                frame.height,
                frame.rgba,
                ScreenshotFormat::Png,
                None,
            )
            .map_err(anyhow::Error::msg)?;
            std::fs::write(&file, png).with_context(|| format!("write {}", file.display()))?;
            println!("{} ({}x{})", file.display(), frame.width, frame.height);
        }
        AgentCmd::Reset => {
            let m = rt.reset()?;
            println!("{} pages in {:.1} ms", m.restored_pages, m.elapsed_us as f64 / 1000.0);
        }
        AgentCmd::Bench { iters, json } => bench(rt, iters.max(1), json)?,
        AgentCmd::Load { secs } => load(rt, secs.max(1))?,
    }
    Ok(())
}

/// `(min, median, max)` of `samples` in milliseconds.
fn summary(samples: &[Duration]) -> (f64, f64, f64) {
    let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    ms.sort_by(f64::total_cmp);
    (ms[0], ms[ms.len() / 2], ms[ms.len() - 1])
}

struct Bench {
    results: serde_json::Map<String, serde_json::Value>,
}

impl Bench {
    fn measure(&mut self, name: &str, iters: u32, mut f: impl FnMut() -> Result<()>) -> Result<()> {
        let mut samples = Vec::new();
        for _ in 0..iters {
            let t = Instant::now();
            f().with_context(|| format!("bench `{name}`"))?;
            samples.push(t.elapsed());
        }
        let (min, median, max) = summary(&samples);
        println!("{name:<28} {min:>8.1} {median:>8.1} {max:>8.1}");
        self.results.insert(
            name.into(),
            json!({ "min_ms": min, "median_ms": median, "max_ms": max, "iterations": iters }),
        );
        Ok(())
    }
}

fn bench(rt: &mut dyn AgentRuntime, iters: u32, json_file: Option<PathBuf>) -> Result<()> {
    let mut b = Bench { results: Default::default() };
    println!("{:<28} {:>8} {:>8} {:>8}", "operation (ms)", "min", "median", "max");
    b.measure("round trip (stats)", iters, || Ok(rt.stats().map(|_| ())?))?;

    let sh = |rt: &mut dyn AgentRuntime, cmd: &str| -> Result<()> {
        let (code, _, err) = rt.exec("sh", &["-c".into(), cmd.into()], 30_000)?;
        if code == 0 { Ok(()) } else { bail!("`{cmd}`: {err}") }
    };
    sh(rt, "am start -W -a android.settings.SETTINGS >/dev/null")?;
    rt.act(AgentAction::WaitIdle { timeout_ms: 5000 })?;
    let tree = rt.ui_tree()?;
    if tree.nodes.is_empty() {
        bail!("Settings is open but its UI tree is empty");
    }
    let (w, h) = (tree.screen_width as i32, tree.screen_height as i32);
    let (cx, top, bottom) = (w / 2, h * 3 / 10, h * 7 / 10);

    b.measure("ui_tree, screen unchanged", iters, || Ok(rt.ui_tree().map(|_| ())?))?;
    b.measure("ui_tree, fresh read", iters, || {
        sh(rt, "true")?; // a command may have changed the screen
        rt.ui_tree()?;
        Ok(())
    })?;
    let mut down = true;
    b.measure("swipe (100 ms gesture)", iters, || {
        let (y1, y2) = if down { (bottom, top) } else { (top, bottom) };
        down = !down;
        rt.act(AgentAction::Swipe { x1: cx, y1, x2: cx, y2, duration_ms: 100 })?;
        Ok(())
    })?;
    b.measure("swipe + ui_tree", iters, || {
        let (y1, y2) = if down { (bottom, top) } else { (top, bottom) };
        down = !down;
        rt.act(AgentAction::Swipe { x1: cx, y1, x2: cx, y2, duration_ms: 100 })?;
        rt.ui_tree()?;
        Ok(())
    })?;
    b.measure("screenshot webp 480px", iters, || {
        rt.screenshot(ScreenshotFormat::Webp, Some(480))?;
        Ok(())
    })?;
    b.measure("tap", iters, || {
        rt.act(AgentAction::TapXy { x: cx, y: bottom })?;
        Ok(())
    })?;
    b.measure("key back", iters, || {
        rt.act(AgentAction::Key { key: ordovm_proto::AndroidKey::Back })?;
        Ok(())
    })?;
    rt.act(AgentAction::Key { key: ordovm_proto::AndroidKey::Home })?;
    match rt.reset() {
        Ok(_) => b.measure("reset", iters, || Ok(rt.reset().map(|_| ())?))?,
        Err(e) => println!("reset: not available ({e})"),
    }
    if let Some(path) = json_file {
        std::fs::write(&path, serde_json::to_vec_pretty(&b.results)?)
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_reports_min_median_max() {
        let ms = |v: u64| Duration::from_millis(v);
        assert_eq!(summary(&[ms(9), ms(1), ms(5)]), (1.0, 5.0, 9.0));
        assert_eq!(summary(&[ms(2)]), (2.0, 2.0, 2.0));
    }
}

/// `(busy, total)` time of all CPUs from `/proc/stat`, in ticks.
fn guest_cpu(rt: &mut dyn AgentRuntime) -> Result<(u64, u64)> {
    let (_, out, _) = rt.exec("sh", &["-c".into(), "head -1 /proc/stat".into()], 10_000)?;
    let ticks: Vec<u64> = out.split_whitespace().skip(1).filter_map(|v| v.parse().ok()).collect();
    let total = ticks.iter().take(8).sum::<u64>();
    // The fourth and fifth columns are idle time.
    Ok((total - ticks.iter().skip(3).take(2).sum::<u64>(), total))
}

/// Show what the VM costs the host while nobody touches it. Percentages are of one CPU.
fn load(rt: &mut dyn AgentRuntime, secs: u64) -> Result<()> {
    let guest_before = guest_cpu(rt)?;
    let before = rt.stats()?.host;
    let started = Instant::now();
    std::thread::sleep(Duration::from_secs(secs));
    let after = rt.stats()?.host;
    let elapsed = started.elapsed().as_secs_f64();
    let guest_after = guest_cpu(rt)?;

    let percent = |us: u64| us as f64 / 10_000.0 / elapsed;
    let mut threads: Vec<(String, u64)> = Vec::new();
    for t in &after.threads {
        let old = before.threads.iter().find(|b| b.id == t.id).map_or(0, |b| b.cpu_us);
        let name = if t.name.is_empty() { "(unnamed)" } else { &t.name };
        let used = t.cpu_us.saturating_sub(old);
        match threads.iter_mut().find(|(n, _)| n == name) {
            Some((_, sum)) => *sum += used,
            None => threads.push((name.into(), used)),
        }
    }
    threads.sort_by_key(|t| std::cmp::Reverse(t.1));
    println!("host CPU  {:>6.1} %", percent(threads.iter().map(|t| t.1).sum()));
    for (name, us) in threads.iter().filter(|t| t.1 > 0) {
        println!("  {name:<20} {:>6.1} %", percent(*us));
    }
    let ticks = (guest_after.1 - guest_before.1).max(1);
    println!("busy inside the guest {:.1} % of all its CPUs", (guest_after.0 - guest_before.0) as f64 * 100.0 / ticks as f64);
    println!("VM exits  {:>6.0} /s", (after.vm_exits - before.vm_exits) as f64 / elapsed);
    if let Some(mib) = after.private_mib {
        let used = after.resident_mib.map_or(String::new(), |used| format!(", {used} MiB of it in use"));
        println!("host memory {mib} MiB{used}");
    }
    Ok(())
}
