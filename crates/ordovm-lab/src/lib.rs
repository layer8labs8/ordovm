//! The OrdoVM lab: one background process that owns every running Android device.
//!
//! Devices keep running when the program that started them ends. The GUI, the command line
//! and MCP clients are all clients of the same local HTTP API:
//!
//! - `GET  /lab`: the service, host memory and every device with its state
//! - `POST /lab/stop`: stop all devices, then the service
//! - `POST /devices/<name>/start` / `stop`; Linux VMs are called `vm:<name>` everywhere
//! - `POST /devices/<name>/suspend`: end it, but let the next start go on from there; `discard`
//!   forgets that state
//! - `GET  /devices/<name>/points`: its restore points; `POST` with `{"name": ...}` makes one
//! - `POST /devices/<name>/points/<id>/restore`: go back there, losing what it is now; `delete`
//! - `/instances/<name>/...`: the agent API of a running device (see `ordovm_ai::server`);
//!   `<name>` may be `default` while exactly one device runs
//! - `GET  /instances/<name>/watch`: live screen and touch input (see [`watch`])
//! - `GET  /instances/vm:<name>/console`: text console of a Linux VM (see [`linux`])
//! - `POST /instances/<name>/activity`: what agents did recently
//!
//! Every request but `GET /health` needs the bearer token that the service writes to
//! `<data>/android/lab.json`.

pub mod client;
mod clock;
pub mod linux;
mod machines;
pub mod mcp;
pub mod service;
pub mod watch;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub use client::{LabClient, LabError};
pub use machines::Machines;

/// Preferred port; another free one is used when it is taken.
pub const DEFAULT_PORT: u16 = 8079;

/// How to reach the running service (`lab.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabInfo {
    pub port: u16,
    pub token: String,
    pub pid: u32,
    pub version: String,
}

/// Life of a device inside the lab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceStatus {
    Stopped,
    /// Waiting for another device to finish booting.
    Queued,
    Booting,
    Running,
    Stopping,
    Failed,
}

/// One device or VM in `GET /lab`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceView {
    pub name: String,
    pub status: DeviceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub ram_mib: usize,
    pub vcpus: u32,
    pub adb_port: u16,
    pub ai_testing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_ms: Option<u64>,
    #[serde(default)]
    pub quickboot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_bytes: Option<usize>,
    /// Its state is in a file, or on its way there while it is stopping; a start goes on from it.
    #[serde(default)]
    pub suspended: bool,
    /// The last start went on from such a file.
    #[serde(default)]
    pub resumed: bool,
}

/// Answer of `GET /lab`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabView {
    pub version: String,
    pub pid: u32,
    pub host_total_mib: usize,
    pub host_available_mib: usize,
    pub devices: Vec<DeviceView>,
    /// Linux VMs; their names start with `vm:`.
    #[serde(default)]
    pub vms: Vec<DeviceView>,
}

/// Directory of `lab.json`, `lab.lock` and `lab.log`.
pub fn default_dir() -> PathBuf {
    ordovm_vmm::paths::data_dir().join("android")
}

pub fn info_path(dir: &Path) -> PathBuf {
    dir.join("lab.json")
}

pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("lab.log")
}

/// Read `lab.json`; it may belong to a service that no longer runs.
pub fn read_info(dir: &Path) -> Option<LabInfo> {
    serde_json::from_slice(&std::fs::read(info_path(dir)).ok()?).ok()
}

/// Run the lab of this installation in this process. Devices get processes of the same program,
/// started with the arguments `lab device <name>`; those call [`service::serve_device`].
pub fn run_service(port: u16, idle_exit: Option<std::time::Duration>) -> std::io::Result<()> {
    let booter = service::ProcessBooter { command: client::own_device_command };
    let options = service::ServeOptions { port, idle_exit, ..service::ServeOptions::new(booter) };
    service::serve(options, |info| println!("OrdoVM lab on http://127.0.0.1:{}", info.port))
}
