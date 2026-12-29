//! Everything the lab can run: Android devices and Linux VMs.

use crate::{DeviceStatus, DeviceView, linux};
use ordovm_android::devices::{DeviceSpec, DeviceStore};
use ordovm_vmm::manager::{ManagedVmSpec, VmManager};
use ordovm_vmm::points::{DiskPoints, Point, PointList};
use serde_json::Value;
use std::net::TcpListener;
use std::path::PathBuf;

/// Where the machines are stored. A *key* names one: the name of an Android device, or
/// `vm:<name>` for a Linux VM.
pub struct Machines {
    pub devices: DeviceStore,
    pub vms: Option<VmManager>,
}

impl Machines {
    /// The ones of this installation.
    pub fn default_location() -> Self {
        let vms = VmManager::default_location().map_err(|e| tracing::warn!("no Linux VMs: {e}")).ok();
        Self { devices: DeviceStore::default_location(), vms }
    }

    fn vm<'a>(&self, key: &'a str) -> Option<Result<(&VmManager, &'a str), String>> {
        let name = linux::vm_name(key)?;
        Some(self.vms.as_ref().map(|vms| (vms, name)).ok_or_else(|| format!("no VM named `{name}`")))
    }

    /// Fails if the machine `key`, which is off, cannot have these ports of this computer.
    pub fn check_ports(&self, key: &str, ports: &[u16]) -> Result<(), String> {
        let devices = self.devices.list().unwrap_or_default().into_iter().map(|d| (d.name, vec![d.adb_port, d.api_port]));
        let vms = self.vms.as_ref().and_then(|vms| vms.specs().ok()).unwrap_or_default().into_iter().map(|vm| {
            let ports = vm.net_sim.port_forwards.iter().map(|p| p.host_port).collect();
            (linux::key(&vm.name), ports)
        });
        let others: Vec<(String, Vec<u16>)> = devices.chain(vms).filter(|(other, _)| other != key).collect();
        for (i, port) in ports.iter().enumerate() {
            if ports[..i].contains(port) {
                return Err(format!("port {port} is there twice"));
            }
            if let Some((other, _)) = others.iter().find(|(_, theirs)| theirs.contains(port)) {
                return Err(format!("port {port} belongs to `{}`", linux::vm_name(other).unwrap_or(other)));
            }
            if TcpListener::bind(("127.0.0.1", *port)).is_err() {
                return Err(format!("another program on this computer uses port {port}"));
            }
        }
        Ok(())
    }

    /// Fails with the reason if there is no machine `key`.
    pub fn check(&self, key: &str) -> Result<(), String> {
        match self.vm(key) {
            Some(vm) => vm.and_then(|(vms, name)| vms.get(name)).map(drop),
            None => self.devices.get(key).map(drop).map_err(|e| e.to_string()),
        }
    }

    /// Whether the next start of `key` goes on where it was suspended.
    pub fn is_suspended(&self, key: &str) -> bool {
        match self.vm(key) {
            Some(vm) => vm.is_ok_and(|(vms, name)| vms.is_suspended(name)),
            None => self.devices.is_suspended(key),
        }
    }

    /// Forget the state of the suspended machine `key`.
    pub fn discard_suspended(&self, key: &str) -> Result<(), String> {
        match self.vm(key) {
            Some(vm) => vm.and_then(|(vms, name)| vms.discard_suspended(name)),
            None => self.devices.discard_suspended(key).map_err(|e| e.to_string()),
        }
    }

    /// The restore points of `key`, and the settings that a new one keeps.
    pub(crate) fn points_to_add(&self, key: &str) -> Result<(DiskPoints, Value), String> {
        match self.vm(key) {
            Some(vm) => vm.and_then(|(vms, name)| vms.points_to_add(name)),
            None => self.devices.points_to_add(key).map_err(|e| e.to_string()),
        }
    }

    pub fn list_points(&self, key: &str) -> Result<PointList, String> {
        match self.vm(key) {
            Some(vm) => vm.and_then(|(vms, name)| vms.list_points(name)),
            None => self.devices.list_points(key).map_err(|e| e.to_string()),
        }
    }

    /// Make a restore point `called` of a machine that does not run.
    pub fn add_point(&self, key: &str, called: &str) -> Result<Point, String> {
        match self.vm(key) {
            Some(vm) => vm.and_then(|(vms, name)| vms.add_point(name, called)),
            None => self.devices.add_point(key, called).map_err(|e| e.to_string()),
        }
    }

    /// Make a machine that does not run what it was at a restore point.
    pub fn go_back(&self, key: &str, point: u32) -> Result<Point, String> {
        match self.vm(key) {
            Some(vm) => vm.and_then(|(vms, name)| vms.go_back(name, point)),
            None => self.devices.go_back(key, point).map_err(|e| e.to_string()),
        }
    }

    pub fn remove_point(&self, key: &str, point: u32) -> Result<(), String> {
        match self.vm(key) {
            Some(vm) => vm.and_then(|(vms, name)| vms.remove_point(name, point)),
            None => self.devices.remove_point(key, point).map_err(|e| e.to_string()),
        }
    }

    /// Free the disk space of removed restore points, unless `key` runs.
    pub fn tidy_points(&self, key: &str) -> Result<(), String> {
        match self.vm(key) {
            Some(vm) => vm.and_then(|(vms, name)| vms.tidy_points(name)),
            None => self.devices.tidy_points(key).map_err(|e| e.to_string()),
        }
    }

    /// Directory with the files of `key`.
    pub fn dir(&self, key: &str) -> PathBuf {
        match self.vm(key) {
            Some(Ok((vms, name))) => vms.vm_dir(name),
            _ => self.devices.device_dir(key),
        }
    }

    pub(crate) fn device_views(&self) -> Vec<DeviceView> {
        self.devices.list().unwrap_or_default().into_iter().map(|spec| self.device_view(spec)).collect()
    }

    fn device_view(&self, spec: DeviceSpec) -> DeviceView {
        DeviceView {
            adb_port: spec.adb_port,
            ai_testing: spec.ai_testing,
            suspended: self.devices.is_suspended(&spec.name),
            ..stopped(spec.name, spec.ram_mib, spec.vcpus)
        }
    }

    pub(crate) fn vm_views(&self) -> Vec<DeviceView> {
        let Some(manager) = &self.vms else { return Vec::new() };
        manager.specs().unwrap_or_default().iter().map(|vm| vm_view(manager, vm)).collect()
    }

    /// One of them, without a look at the others.
    pub(crate) fn view(&self, key: &str) -> Result<DeviceView, String> {
        match self.vm(key) {
            Some(vm) => vm.and_then(|(vms, name)| Ok(vm_view(vms, &vms.get(name)?))),
            None => self.devices.get(key).map(|spec| self.device_view(spec)).map_err(|e| e.to_string()),
        }
    }
}

fn vm_view(manager: &VmManager, vm: &ManagedVmSpec) -> DeviceView {
    let suspended = manager.is_suspended(&vm.name);
    DeviceView { suspended, ..stopped(linux::key(&vm.name), vm.ram_mib, vm.vcpus) }
}

fn stopped(name: String, ram_mib: usize, vcpus: u32) -> DeviceView {
    DeviceView {
        name,
        status: DeviceStatus::Stopped,
        error: None,
        ram_mib,
        vcpus,
        adb_port: 0,
        ai_testing: false,
        boot_ms: None,
        quickboot: false,
        snapshot_bytes: None,
        suspended: false,
        resumed: false,
    }
}
