//! Client side: find or start the service and talk to it.

use crate::linux::{ConsoleReader, ConsoleWriter};
use crate::watch::Watch;
use crate::{DeviceStatus, DeviceView, LabInfo, LabView};
use ordovm_ai::client::{RemoteHttpRuntime, check_health};
use ordovm_ai::{ActivityEntry, AiError};
use ordovm_vmm::points::PointList;
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum LabError {
    #[error("the OrdoVM lab is not running")]
    NotRunning,
    #[error("the OrdoVM lab did not start: {0}")]
    Start(String),
    #[error("{0}")]
    Device(String),
    #[error(transparent)]
    Api(#[from] AiError),
}

/// Connection to a running lab.
#[derive(Clone)]
pub struct LabClient {
    info: LabInfo,
}

impl LabClient {
    /// The running service of the data directory `dir`.
    pub fn connect(dir: &Path) -> Result<Self, LabError> {
        let info = crate::read_info(dir).ok_or(LabError::NotRunning)?;
        let client = Self { info };
        // Another program may have the port of a lab that was killed.
        match check_health(&client.host_port()).then(|| client.view()) {
            Some(Ok(_)) => Ok(client),
            _ => Err(LabError::NotRunning),
        }
    }

    /// Connect, starting `command` as a background service first if none runs.
    pub fn connect_or_start(dir: &Path, command: Command) -> Result<Self, LabError> {
        if let Ok(client) = Self::connect(dir) {
            return Ok(client);
        }
        spawn_background(command, &crate::log_path(dir)).map_err(|e| LabError::Start(e.to_string()))?;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            if let Ok(client) = Self::connect(dir) {
                return Ok(client);
            }
        }
        Err(LabError::Start(format!("no answer; see {}", crate::log_path(dir).display())))
    }

    /// Connect to the lab of this installation, starting this program as the service if none
    /// runs. The program has to understand `lab serve` and `lab device` (see [`crate::run_service`]).
    pub fn connect_or_start_own() -> Result<Self, LabError> {
        let mut command = own_command().map_err(|e| LabError::Start(e.to_string()))?;
        command.args(["lab", "serve", "--idle-minutes", "10"]);
        Self::connect_or_start(&crate::default_dir(), command)
    }

    pub(crate) fn from_info(info: LabInfo) -> Self {
        Self { info }
    }

    pub fn info(&self) -> &LabInfo {
        &self.info
    }

    pub fn host_port(&self) -> String {
        format!("127.0.0.1:{}", self.info.port)
    }

    fn request(&self, method: &str, path: &str) -> Result<Value, AiError> {
        RemoteHttpRuntime::new(&self.host_port(), Some(self.info.token.clone()))?.request(method, path, None)
    }

    pub fn view(&self) -> Result<LabView, LabError> {
        let value = self.request("GET", "/lab")?;
        serde_json::from_value(value).map_err(|e| LabError::Device(format!("unexpected answer: {e}")))
    }

    pub fn device(&self, name: &str) -> Result<DeviceView, LabError> {
        // A service of an older version does not know this question.
        if let Ok(view) = self.request("GET", &format!("/devices/{name}")) {
            return serde_json::from_value(view).map_err(|e| LabError::Device(format!("unexpected answer: {e}")));
        }
        let view = self.view()?;
        let found = view.devices.into_iter().chain(view.vms).find(|d| d.name == name);
        found.ok_or_else(|| LabError::Device(format!("no device named `{name}`")))
    }

    /// Ask for a device to be started; returns before it has booted.
    pub fn start(&self, name: &str) -> Result<(), LabError> {
        self.request("POST", &format!("/devices/{name}/start"))?;
        Ok(())
    }

    /// Wait until a started device runs.
    pub fn wait_running(&self, name: &str, timeout: Duration) -> Result<DeviceView, LabError> {
        let deadline = Instant::now() + timeout;
        loop {
            let device = self.device(name)?;
            match device.status {
                DeviceStatus::Running => return Ok(device),
                DeviceStatus::Queued | DeviceStatus::Booting if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                DeviceStatus::Queued | DeviceStatus::Booting => {
                    return Err(LabError::Device(format!("`{name}` is still starting")));
                }
                _ => {
                    let reason = device.error.unwrap_or_else(|| "it was stopped".into());
                    return Err(LabError::Device(format!("`{name}` did not start: {reason}")));
                }
            }
        }
    }

    /// Stop a device; returns when it is gone.
    pub fn stop(&self, name: &str) -> Result<(), LabError> {
        self.request("POST", &format!("/devices/{name}/stop"))?;
        Ok(())
    }

    /// End a device so that its next start goes on where it is now; returns when it is gone.
    pub fn suspend(&self, name: &str) -> Result<(), LabError> {
        self.request("POST", &format!("/devices/{name}/suspend"))?;
        Ok(())
    }

    /// Forget where a suspended device was; it starts anew.
    pub fn discard(&self, name: &str) -> Result<(), LabError> {
        self.request("POST", &format!("/devices/{name}/discard"))?;
        Ok(())
    }

    /// The restore points of a device.
    pub fn points(&self, name: &str) -> Result<PointList, LabError> {
        let value = self.request("GET", &format!("/devices/{name}/points"))?;
        serde_json::from_value(value).map_err(|e| LabError::Device(format!("unexpected answer: {e}")))
    }

    /// Make a restore point of a device, running or not.
    pub fn add_point(&self, name: &str, called: &str) -> Result<(), LabError> {
        let runtime = RemoteHttpRuntime::new(&self.host_port(), Some(self.info.token.clone()))?;
        runtime.request("POST", &format!("/devices/{name}/points"), Some(&json!({ "name": called })))?;
        Ok(())
    }

    /// Make a device what it was at a restore point. If it was running then, it is started.
    pub fn go_back(&self, name: &str, point: u32) -> Result<(), LabError> {
        self.request("POST", &format!("/devices/{name}/points/{point}/restore"))?;
        Ok(())
    }

    pub fn remove_point(&self, name: &str, point: u32) -> Result<(), LabError> {
        self.request("POST", &format!("/devices/{name}/points/{point}/delete"))?;
        Ok(())
    }

    /// Stop every device and the service itself.
    pub fn shut_down(&self) -> Result<(), LabError> {
        self.request("POST", "/lab/stop")?;
        Ok(())
    }

    /// The agent API of a running device.
    pub fn runtime(&self, name: &str) -> Result<RemoteHttpRuntime, LabError> {
        Ok(RemoteHttpRuntime::new(&self.host_port(), Some(self.info.token.clone()))?.with_instance(name))
    }

    /// Like [`Self::runtime`] for a person at the screen: not recorded as agent activity.
    pub fn user_runtime(&self, name: &str) -> Result<RemoteHttpRuntime, LabError> {
        self.runtime(&format!("{name}/user"))
    }

    /// Recent agent calls on a device, oldest first.
    pub fn activity(&self, name: &str) -> Result<Vec<ActivityEntry>, LabError> {
        let mut value = self.request("POST", &format!("/instances/{name}/activity"))?;
        serde_json::from_value(value.get_mut("entries").map(Value::take).unwrap_or(json!([])))
            .map_err(|e| LabError::Device(format!("unexpected answer: {e}")))
    }

    pub fn watch(&self, name: &str) -> io::Result<Watch> {
        Watch::connect(&self.host_port(), &self.info.token, name)
    }

    /// The text console of a Linux VM, beginning with everything it has printed so far.
    pub fn console(&self, key: &str) -> io::Result<(ConsoleReader, ConsoleWriter)> {
        crate::linux::connect(&self.host_port(), &self.info.token, key)
    }
}

/// Start `command` so that it outlives this process, its console and its job.
fn spawn_background(mut command: Command, log: &Path) -> io::Result<()> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let log = OpenOptions::new().create(true).append(true).open(log)?;
    command.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        keep_own_handles();
        let flags = CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
        // Not every job lets its processes leave.
        if command.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB).spawn().is_err() {
            command.creation_flags(flags).spawn()?;
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0).spawn()?;
    }
    Ok(())
}

/// Child processes inherit all inheritable handles. A background service holding on to our
/// output pipe would keep whoever reads it waiting forever.
#[cfg(windows)]
fn keep_own_handles() {
    use std::os::windows::io::AsRawHandle;
    const HANDLE_FLAG_INHERIT: u32 = 1;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    let handles = [io::stdin().as_raw_handle(), io::stdout().as_raw_handle(), io::stderr().as_raw_handle()];
    for handle in handles {
        // SAFETY: changes a flag of our own standard handles; invalid ones only fail.
        unsafe {
            SetHandleInformation(handle.cast(), HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// Keep a console program from opening a window when its parent has no console.
pub(crate) fn hide_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    let _ = command;
}

fn own_command() -> io::Result<Command> {
    Ok(Command::new(std::env::current_exe()?))
}

/// Runs [`crate::service::serve_device`] in this program.
pub(crate) fn own_device_command(name: &str) -> io::Result<Command> {
    let mut command = own_command()?;
    command.args(["lab", "device", name]);
    Ok(command)
}
