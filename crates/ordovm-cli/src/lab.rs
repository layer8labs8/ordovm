//! `ordovm lab`: the background service that owns running devices.

use anyhow::{Context, Result};
use clap::Subcommand;
use ordovm_lab::mcp::LabMcp;
use ordovm_lab::service::serve_device;
use ordovm_lab::{DeviceStatus, LabClient, default_dir, linux};
use ordovm_vmm::points::{Point, PointList};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

#[derive(Subcommand)]
pub enum LabCmd {
    /// Run the service in this terminal.
    Serve {
        /// Port to try first.
        #[arg(long, default_value_t = ordovm_lab::DEFAULT_PORT)]
        port: u16,
        /// End after this many minutes without devices and clients (0: never).
        #[arg(long, default_value_t = 0)]
        idle_minutes: u64,
    },
    /// Start the service in the background, or show the one that runs.
    Start,
    /// Stop all devices and the service.
    Stop,
    /// List devices and Linux VMs and their state.
    Status,
    /// Start devices or Linux VMs and wait until they are ready.
    Up { devices: Vec<String> },
    /// Shut devices or Linux VMs down.
    Down { devices: Vec<String> },
    /// Keep the state of devices or Linux VMs in a file and end them; `up` goes on from there.
    Suspend { devices: Vec<String> },
    /// Forget the state of suspended devices or Linux VMs, as if their power had been cut.
    Discard { devices: Vec<String> },
    /// Restore points of a device or Linux VM: what it was, to go back to.
    Point {
        #[command(subcommand)]
        action: PointCmd,
    },
    /// Use the text console of a running Linux VM; Ctrl+] leaves it running.
    Console { name: String },
    /// Run one device for the lab that started this process.
    #[command(hide = true)]
    Device { name: String },
    /// MCP server over stdio for all devices of the lab.
    Mcp,
}

#[derive(Subcommand)]
pub enum PointCmd {
    /// List the restore points of a machine.
    List { machine: String },
    /// Make one; a running machine runs on, and its open programs are kept as well.
    Add { machine: String, name: String },
    /// Go back to one, given by its name or number. What the machine is now is lost.
    Restore { machine: String, point: String },
    /// Remove one, given by its name or number. The machine stays as it is.
    Delete { machine: String, point: String },
}

fn find_point(client: &LabClient, machine: &str, point: &str) -> Result<Point> {
    let points = client.points(machine)?.points;
    let found = points.iter().find(|p| p.name == point).or(points.iter().find(|p| p.id.to_string() == point));
    found.cloned().with_context(|| format!("`{machine}` has no restore point `{point}`"))
}

fn print_points(list: &PointList) {
    for p in &list.points {
        let state = if p.running { "running" } else { "off" };
        let current = if list.current == Some(p.id) { "  <- the machine went on from here" } else { "" };
        println!("{:<4} {:<30} {state:<8} {}{current}", p.id, p.name, p.age());
    }
    match list.points.len() {
        0 => println!("no restore points"),
        _ => println!("{} MiB on the disk", list.used_mib),
    }
}

fn point(action: PointCmd) -> Result<()> {
    let client = LabClient::connect_or_start_own()?;
    let started = Instant::now();
    match action {
        PointCmd::List { machine } => print_points(&client.points(&key(&client, &machine)?)?),
        PointCmd::Add { machine, name } => {
            client.add_point(&key(&client, &machine)?, &name)?;
            println!("restore point `{name}` made in {:.1} s", started.elapsed().as_secs_f64());
        }
        PointCmd::Restore { machine, point } => {
            let machine = key(&client, &machine)?;
            let point = find_point(&client, &machine, &point)?;
            client.go_back(&machine, point.id)?;
            if point.running {
                client.wait_running(&machine, Duration::from_secs(600))?;
            }
            println!("{machine} is back at `{}` after {:.1} s", point.name, started.elapsed().as_secs_f64());
        }
        PointCmd::Delete { machine, point } => {
            let machine = key(&client, &machine)?;
            let point = find_point(&client, &machine, &point)?;
            client.remove_point(&machine, point.id)?;
            println!("restore point `{}` removed", point.name);
        }
    }
    Ok(())
}

fn print_status(client: &LabClient) -> Result<()> {
    let view = client.view()?;
    println!(
        "http://{}  pid {}  memory {} of {} MiB free",
        client.host_port(),
        view.pid,
        view.host_available_mib,
        view.host_total_mib
    );
    for d in view.devices.into_iter().chain(view.vms) {
        let status = match d.status {
            DeviceStatus::Stopped if d.suspended => "suspended".into(),
            status => format!("{status:?}").to_lowercase(),
        };
        let mut notes = Vec::new();
        if let Some(ms) = d.boot_ms.filter(|_| d.status == DeviceStatus::Running) {
            let how = match (d.resumed, d.quickboot) {
                (true, _) => "went on",
                (_, true) => "quick boot",
                _ => "cold boot",
            };
            notes.push(format!("{how} in {:.1} s", ms as f64 / 1000.0));
        }
        notes.extend(d.error);
        let kind = match linux::vm_name(&d.name) {
            Some(_) => "Linux".into(),
            None => format!("adb {}", d.adb_port),
        };
        println!(
            "{:<20} {status:<9} {:>5} MiB {} vCPU  {kind:<9} {}",
            d.name,
            d.ram_mib,
            d.vcpus,
            notes.join(", ")
        );
    }
    Ok(())
}

/// What the lab calls `name`: Linux VMs may be given without `vm:` unless a device has that name.
fn key(client: &LabClient, name: &str) -> Result<String> {
    let view = client.view()?;
    let vm = linux::key(name);
    let is_vm = !view.devices.iter().any(|d| d.name == name) && view.vms.iter().any(|v| v.name == vm);
    Ok(if is_vm { vm } else { name.into() })
}

fn keys(client: &LabClient, names: &[String]) -> Result<Vec<String>> {
    names.iter().map(|name| key(client, name)).collect()
}

/// Connect this terminal to the console of a VM.
fn console(client: &LabClient, key: &str) -> Result<()> {
    const LEAVE: u8 = 0x1d;
    let (mut reader, writer) = client.console(key)?;
    let _raw = ordovm_vmm::raw_console::RawConsoleGuard::enter();
    std::thread::spawn(move || {
        let mut buf = [0; 256];
        while let Ok(n @ 1..) = std::io::stdin().read(&mut buf) {
            let typed = buf[..n].split(|&b| b == LEAVE).next().unwrap_or_default();
            if writer.send(typed).is_err() || typed.len() < n {
                break;
            }
        }
        // Let the answer to the last input arrive.
        std::thread::sleep(Duration::from_millis(500));
        writer.close();
    });
    let mut out = std::io::stdout();
    while let Ok(output) = reader.read(Duration::from_secs(60)) {
        out.write_all(&output.unwrap_or_default())?;
        out.flush()?;
    }
    Ok(())
}

pub fn run(cmd: LabCmd) -> Result<()> {
    match cmd {
        LabCmd::Serve { port, idle_minutes } => {
            let idle = (idle_minutes > 0).then(|| Duration::from_secs(idle_minutes * 60));
            ordovm_lab::run_service(port, idle).context("OrdoVM lab")?;
        }
        LabCmd::Start => print_status(&LabClient::connect_or_start_own()?)?,
        LabCmd::Stop => {
            let client = LabClient::connect(&default_dir())?;
            client.shut_down()?;
            // Devices are being shut down; the lock is free once the process has ended.
            while ordovm_lab::read_info(&default_dir()).as_ref() == Some(client.info()) {
                std::thread::sleep(Duration::from_millis(100));
            }
            println!("stopped");
        }
        LabCmd::Status => print_status(&LabClient::connect(&default_dir())?)?,
        LabCmd::Up { devices } => {
            let client = LabClient::connect_or_start_own()?;
            for name in &keys(&client, &devices)? {
                client.start(name)?;
            }
            for name in &keys(&client, &devices)? {
                let d = client.wait_running(name, Duration::from_secs(600))?;
                println!("{name} ready in {:.1} s", d.boot_ms.unwrap_or(0) as f64 / 1000.0);
            }
        }
        LabCmd::Down { devices } => {
            let client = LabClient::connect(&default_dir())?;
            for name in &keys(&client, &devices)? {
                client.stop(name)?;
                println!("{name} stopped");
            }
        }
        LabCmd::Suspend { devices } => {
            let client = LabClient::connect(&default_dir())?;
            for name in &keys(&client, &devices)? {
                let started = std::time::Instant::now();
                client.suspend(name)?;
                println!("{name} suspended in {:.1} s", started.elapsed().as_secs_f64());
            }
        }
        LabCmd::Discard { devices } => {
            let client = LabClient::connect_or_start_own()?;
            for name in &keys(&client, &devices)? {
                client.discard(name)?;
                println!("{name} starts anew next time");
            }
        }
        LabCmd::Point { action } => point(action)?,
        LabCmd::Console { name } => {
            let client = LabClient::connect(&default_dir())?;
            console(&client, &key(&client, &name)?)?;
        }
        LabCmd::Device { name } => serve_device(&name)?,
        LabCmd::Mcp => {
            LabMcp::new(LabClient::connect_or_start_own).serve(&mut std::io::stdin().lock(), &mut std::io::stdout().lock())?;
        }
    }
    Ok(())
}
