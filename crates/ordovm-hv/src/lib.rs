//! Cross-platform hardware hypervisor abstraction (Windows WHPX + Linux KVM).

pub mod regs;

#[cfg(windows)]
mod whpx_sys;
#[cfg(windows)]
pub mod whpx;

#[cfg(target_os = "linux")]
pub mod kvm;

use ordovm_mem::GuestMemory;
use regs::{HvCapabilities, InterruptRequest, SpecialRegs, StandardRegs, SystemMsrs, VmCounters};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HvError {
    #[error("hypervisor unavailable: {0}")]
    Unavailable(String),
    #[error("hypervisor API call `{call}` failed with code 0x{code:08x}")]
    ApiFailure { call: &'static str, code: u32 },
    #[error("instruction emulation failed (status=0x{status:08x}, rip=0x{rip:x}, addr=0x{addr:x})")]
    EmulationFailed { status: u32, rip: u64, addr: u64 },
    #[error("invalid hypervisor configuration: {0}")]
    InvalidConfig(String),
    #[error("unsupported operation on current backend: {0}")]
    Unsupported(String),
}

/// Configuration used when creating a new hardware VM partition.
#[derive(Debug, Clone)]
pub struct VmHvConfig {
    pub vcpu_count: u32,
    pub enable_local_apic: bool,
    pub track_dirty_pages: bool,
    pub intercept_cpuid: bool,
}

impl Default for VmHvConfig {
    fn default() -> Self {
        Self {
            vcpu_count: 1,
            enable_local_apic: true,
            track_dirty_pages: true,
            intercept_cpuid: false,
        }
    }
}

/// Callback interface invoked whenever a guest executes a PIO (`IN`/`OUT`) or MMIO access.
pub trait IoHandler {
    fn pio_read(&mut self, port: u16, data: &mut [u8]);
    fn pio_write(&mut self, port: u16, data: &[u8]);
    fn mmio_read(&mut self, gpa: u64, data: &mut [u8]);
    fn mmio_write(&mut self, gpa: u64, data: &[u8]);
    /// Guest signaled EOI for a level-triggered `vector` on its Local APIC.
    /// Userspace IOAPIC models use this to clear Remote IRR.
    fn apic_eoi(&mut self, _vector: u8) {}
}

/// High-level exit reason returned from a single `VcpuBackend::run_once` iteration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VcpuExit {
    /// Exit was transparently handled (PIO/MMIO/CPUID/MSR emulation); resume vCPU loop.
    Continue,
    /// Guest executed `HLT` with interrupts disabled or Local APIC emulation off.
    Halt,
    /// Host explicitly canceled vCPU execution via `VmControl::cancel_vcpu`.
    Canceled,
    /// Guest sent EOI to Local APIC for a level-triggered interrupt vector.
    ApicEoi { vector: u8 },
    /// Guest triggered an unhandled exception or triple fault.
    Shutdown { reason: String, rip: u64 },
}

/// Thread-safe handle for injecting interrupts and canceling vCPUs from non-vCPU threads.
pub trait VmControl: Send + Sync {
    fn request_interrupt(&self, irq: InterruptRequest) -> Result<(), HvError>;
    fn cancel_vcpu(&self, vp_index: u32) -> Result<(), HvError>;
    fn query_counters(&self, vp_index: u32) -> Result<VmCounters, HvError>;
}

/// Virtual processor interface owned by a dedicated vCPU execution thread.
pub trait VcpuBackend: Send {
    fn index(&self) -> u32;
    fn get_regs(&self) -> Result<StandardRegs, HvError>;
    fn set_regs(&self, regs: &StandardRegs) -> Result<(), HvError>;
    fn get_sregs(&self) -> Result<SpecialRegs, HvError>;
    fn set_sregs(&self, sregs: &SpecialRegs) -> Result<(), HvError>;
    fn get_msrs(&self) -> Result<SystemMsrs, HvError>;
    fn set_msrs(&self, msrs: &SystemMsrs) -> Result<(), HvError>;
    fn get_lapic_state(&self) -> Result<Vec<u8>, HvError>;
    fn set_lapic_state(&self, state: &[u8]) -> Result<(), HvError>;
    fn get_xsave_state(&self) -> Result<Vec<u8>, HvError>;
    fn set_xsave_state(&self, state: &[u8]) -> Result<(), HvError>;
    /// Hypervisor-internal vCPU activity state (WHPX `WHvRegisterInternalActivityState` or
    /// KVM `KVM_MP_STATE`) required for cold multi-vCPU snapshot restore out of Wait-For-SIPI.
    fn get_activity_state(&self) -> Result<Option<u64>, HvError> {
        Ok(None)
    }
    fn set_activity_state(&self, _state: u64) -> Result<(), HvError> {
        Ok(())
    }
    /// Extended Control Register `XCR0` (must be restored after `CR4.OSXSAVE` and before `XSAVE`).
    fn get_xcr0(&self) -> Result<Option<u64>, HvError> {
        Ok(None)
    }
    fn set_xcr0(&self, _xcr0: u64) -> Result<(), HvError> {
        Ok(())
    }
    fn run_once(&mut self, io: &mut dyn IoHandler) -> Result<VcpuExit, HvError>;
}

/// Hardware VM partition managing guest physical RAM mapping, dirty-page tracking, and vCPUs.
pub trait VmBackend: Send {
    fn map_ram(&mut self, mem: &GuestMemory, track_dirty: bool) -> Result<(), HvError>;
    fn query_dirty_bitmap(&self, mem: &GuestMemory) -> Result<Vec<u64>, HvError>;
    fn create_vcpu(&mut self, vp_index: u32) -> Result<Box<dyn VcpuBackend>, HvError>;
    fn control_handle(&self) -> Arc<dyn VmControl>;
}

/// Top-level hypervisor backend factory.
pub trait HypervisorBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> Result<HvCapabilities, HvError>;
    fn create_vm(&self, config: VmHvConfig) -> Result<Box<dyn VmBackend>, HvError>;
}

/// Instantiate the native hardware hypervisor backend for the current OS.
pub fn default_backend() -> Result<Box<dyn HypervisorBackend>, HvError> {
    #[cfg(windows)]
    {
        Ok(Box::new(whpx::WhpxBackend::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(kvm::KvmBackend::new()?))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err(HvError::Unavailable(
            "no native hypervisor backend on this OS".into(),
        ))
    }
}

/// Whether this computer can run machines, and what is missing if not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// Intel VT-x or AMD-V is off in the firmware (BIOS), or the processor has none.
    NoVirtualization,
    /// The part of the system that runs machines is not turned on.
    Off,
    /// It is turned on, but does not run: the computer has to be restarted.
    NotRunning,
}

pub fn readiness() -> Readiness {
    #[cfg(windows)]
    {
        use std::arch::x86_64::__cpuid;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn IsProcessorFeaturePresent(feature: u32) -> i32;
        }
        const VIRTUALIZATION_ON: u32 = 21;
        const HYPERVISOR_BIT: u32 = 1 << 31;
        let present = default_backend().map(|b| b.capabilities().is_ok_and(|c| c.hypervisor_present)).ok();
        // Windows does not tell about the firmware while a hypervisor runs: then it is on.
        // SAFETY: takes a number and has no other conditions.
        let firmware = unsafe { IsProcessorFeaturePresent(VIRTUALIZATION_ON) } != 0;
        readiness_from(present, firmware || __cpuid(1).ecx & HYPERVISOR_BIT != 0)
    }
    #[cfg(not(windows))]
    {
        readiness_from(default_backend().ok().map(|_| true), true)
    }
}

/// `present`: whether the hypervisor runs, `None` if the system has no such part.
fn readiness_from(present: Option<bool>, virtualization: bool) -> Readiness {
    match present {
        Some(true) => Readiness::Ready,
        _ if !virtualization => Readiness::NoVirtualization,
        Some(false) => Readiness::NotRunning,
        None => Readiness::Off,
    }
}

/// Whether tests may open a real hypervisor. CI machines without one set
/// `ORDOVM_SKIP_HYPERVISOR_TESTS=1`; anywhere else a missing hypervisor fails the test
/// instead of being skipped silently.
#[doc(hidden)]
pub fn hypervisor_tests_enabled() -> bool {
    let skip = std::env::var_os("ORDOVM_SKIP_HYPERVISOR_TESTS").is_some_and(|v| v == "1");
    if skip {
        eprintln!("skipped: ORDOVM_SKIP_HYPERVISOR_TESTS=1");
    }
    !skip
}

#[cfg(test)]
mod readiness_tests {
    use super::{Readiness::*, readiness_from};

    #[test]
    fn tells_what_is_missing() {
        assert_eq!(readiness_from(Some(true), false), Ready);
        assert_eq!(readiness_from(Some(false), true), NotRunning);
        assert_eq!(readiness_from(None, true), Off);
        assert_eq!(readiness_from(None, false), NoVirtualization);
        assert_eq!(readiness_from(Some(false), false), NoVirtualization);
    }
}
