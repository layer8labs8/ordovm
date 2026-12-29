//! Windows Hypervisor Platform (`WHPX` + `WinHvEmulation`) backend implementation.

#![allow(non_upper_case_globals)]

use crate::regs::{
    HvCapabilities, InterruptRequest, SegmentReg, SpecialRegs, StandardRegs, SystemMsrs, TableReg,
    VmCounters,
};
use crate::whpx_sys::*;
use crate::{HvError, HypervisorBackend, IoHandler, VcpuBackend, VcpuExit, VmBackend, VmControl, VmHvConfig};
use ordovm_mem::{GuestMemory, PAGE_SIZE};
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use tracing::{debug, warn};

/// Serializes partition creation & initial GPA range mapping inside a single process
/// to avoid Windows 10 WHPX concurrent-setup `ERROR_INTERNAL_ERROR` (0x8007054F).
/// Never held during `WHvRunVirtualProcessor` so vCPUs run 100% in parallel.
static PARTITION_SETUP_LOCK: Mutex<()> = Mutex::new(());

fn check_hr(call: &'static str, hr: HRESULT) -> Result<(), HvError> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(HvError::ApiFailure {
            call,
            code: hr as u32,
        })
    }
}

/// Shared RAII owner of a `WHV_PARTITION_HANDLE`.
struct PartitionInner {
    api: &'static WhpxApi,
    handle: WHV_PARTITION_HANDLE,
    local_apic_enabled: bool,
}

// SAFETY: WHPX partition handles are explicitly thread-safe for concurrent
// `WHvRunVirtualProcessor`, `WHvRequestInterrupt`, `WHvCancelRunVirtualProcessor`,
// and counter queries across threads.
unsafe impl Send for PartitionInner {}
unsafe impl Sync for PartitionInner {}

impl Drop for PartitionInner {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                let _ = (self.api.WHvDeletePartition)(self.handle);
            }
        }
    }
}

/// Top-level Windows WHPX hypervisor backend.
pub struct WhpxBackend {
    api: &'static WhpxApi,
}

impl WhpxBackend {
    pub fn new() -> Result<Self, HvError> {
        let api = api().map_err(HvError::Unavailable)?;
        Ok(Self { api })
    }
}

impl HypervisorBackend for WhpxBackend {
    fn name(&self) -> &'static str {
        "whpx"
    }

    fn capabilities(&self) -> Result<HvCapabilities, HvError> {
        let mut present: u32 = 0;
        let mut written: u32 = 0;
        unsafe {
            check_hr(
                "WHvGetCapability(HypervisorPresent)",
                (self.api.WHvGetCapability)(
                    WHvCapabilityCodeHypervisorPresent,
                    (&mut present as *mut u32).cast(),
                    4,
                    &mut written,
                ),
            )?;
        }

        let mut features: u64 = 0;
        unsafe {
            let _ = (self.api.WHvGetCapability)(
                WHvCapabilityCodeFeatures,
                (&mut features as *mut u64).cast(),
                8,
                &mut written,
            );
        }

        let mut clock_hz: u64 = 0;
        unsafe {
            let _ = (self.api.WHvGetCapability)(
                WHvCapabilityCodeProcessorClockFrequency,
                (&mut clock_hz as *mut u64).cast(),
                8,
                &mut written,
            );
        }

        Ok(HvCapabilities {
            backend: "whpx".into(),
            hypervisor_present: present != 0,
            local_apic_emulation: (features & (1 << 1)) != 0,
            xsave: (features & (1 << 2)) != 0,
            dirty_page_tracking: (features & (1 << 3)) != 0,
            processor_clock_hz: clock_hz,
        })
    }

    fn create_vm(&self, config: VmHvConfig) -> Result<Box<dyn VmBackend>, HvError> {
        let _setup_guard = PARTITION_SETUP_LOCK.lock().unwrap();
        if config.vcpu_count == 0 || config.vcpu_count > 64 {
            return Err(HvError::InvalidConfig(format!(
                "vcpu_count must be 1..=64, got {}",
                config.vcpu_count
            )));
        }

        let mut handle: WHV_PARTITION_HANDLE = 0;
        unsafe {
            check_hr("WHvCreatePartition", (self.api.WHvCreatePartition)(&mut handle))?;
        }
        let inner = Arc::new(PartitionInner {
            api: self.api,
            handle,
            local_apic_enabled: config.enable_local_apic,
        });

        // 1. Set processor count.
        unsafe {
            check_hr(
                "WHvSetPartitionProperty(ProcessorCount)",
                (self.api.WHvSetPartitionProperty)(
                    inner.handle,
                    WHvPartitionPropertyCodeProcessorCount,
                    (&config.vcpu_count as *const u32).cast(),
                    4,
                ),
            )?;
        }

        // 2. Enable in-kernel Local APIC emulation (XApic mode) if requested.
        if config.enable_local_apic {
            let apic_mode: i32 = WHvX64LocalApicEmulationModeXApic;
            unsafe {
                check_hr(
                    "WHvSetPartitionProperty(LocalApicEmulationMode)",
                    (self.api.WHvSetPartitionProperty)(
                        inner.handle,
                        WHvPartitionPropertyCodeLocalApicEmulationMode,
                        (&apic_mode as *const i32).cast(),
                        4,
                    ),
                )?;
            }
        }

        // 3. Configure extended VM exits masked against host capabilities.
        let mut supported_exits: u64 = 0;
        let mut written: u32 = 0;
        unsafe {
            let _ = (self.api.WHvGetCapability)(
                WHvCapabilityCodeExtendedVmExits,
                (&mut supported_exits as *mut u64).cast(),
                8,
                &mut written,
            );
        }
        let mut desired_exits: u64 = 0;
        let smp_cpuid_intercept = config.vcpu_count > 1;
        if config.intercept_cpuid || smp_cpuid_intercept {
            desired_exits |= 1 << 0; // X64CpuidExit
        }
        let applied_exits = desired_exits & supported_exits;
        if applied_exits != 0 {
            unsafe {
                check_hr(
                    "WHvSetPartitionProperty(ExtendedVmExits)",
                    (self.api.WHvSetPartitionProperty)(
                        inner.handle,
                        WHvPartitionPropertyCodeExtendedVmExits,
                        (&applied_exits as *const u64).cast(),
                        8,
                    ),
                )?;
            }
            if smp_cpuid_intercept && !config.intercept_cpuid {
                // Only trap per-vCPU APIC ID / topology leaves (1, 0xB, 0x1F) so SMP has zero exit overhead on other leaves.
                let exit_leaves: [u32; 3] = [1, 0xB, 0x1F];
                unsafe {
                    let _ = (self.api.WHvSetPartitionProperty)(
                        inner.handle,
                        WHvPartitionPropertyCodeCpuidExitList,
                        exit_leaves.as_ptr().cast(),
                        std::mem::size_of_val(&exit_leaves) as u32,
                    );
                }
            }
        }

        // 4. Ignore unimplemented bare-metal MSR reads/writes so Linux 6.x does not #GP.
        let msr_action: i32 = WHvMsrActionIgnoreWriteReadZero;
        let hr_msr = unsafe {
            (self.api.WHvSetPartitionProperty)(
                inner.handle,
                WHvPartitionPropertyCodeUnimplementedMsrAction,
                (&msr_action as *const i32).cast(),
                4,
            )
        };
        if hr_msr < 0 {
            debug!(
                "WHvSetPartitionProperty(UnimplementedMsrAction) returned 0x{:08x}; continuing with default MSR policy",
                hr_msr as u32
            );
        }

        // 5. Sanitize CPUID leaves: fix APIC ID=0, hide x2APIC/VMX/TM, and supply exact TSC/LAPIC freq.
        let mut proc_hz: u64 = 0;
        let mut apic_hz: u64 = 0;
        unsafe {
            let mut w: u32 = 0;
            let _ = (self.api.WHvGetCapability)(
                WHvCapabilityCodeProcessorClockFrequency,
                (&mut proc_hz as *mut u64).cast(),
                8,
                &mut w,
            );
            let _ = (self.api.WHvGetCapability)(
                WHvCapabilityCodeInterruptClockFrequency,
                (&mut apic_hz as *mut u64).cast(),
                8,
                &mut w,
            );
        }
        let cpuid_results = build_cpuid_overrides(
            config.enable_local_apic,
            config.vcpu_count,
            proc_hz,
            apic_hz,
        );
        let hr_cpuid = unsafe {
            (self.api.WHvSetPartitionProperty)(
                inner.handle,
                WHvPartitionPropertyCodeCpuidResultList,
                cpuid_results.as_ptr().cast(),
                std::mem::size_of_val(cpuid_results.as_slice()) as u32,
            )
        };
        if hr_cpuid < 0 {
            warn!(
                "WHvSetPartitionProperty(CpuidResultList) returned 0x{:08x}; continuing with host CPUID",
                hr_cpuid as u32
            );
        }

        // 6. Finalize partition setup.
        unsafe {
            check_hr("WHvSetupPartition", (self.api.WHvSetupPartition)(inner.handle))?;
        }
        debug!(
            "WHPX partition created: vcpus={}, lapic={}, dirty_tracking={}",
            config.vcpu_count, config.enable_local_apic, config.track_dirty_pages
        );

        Ok(Box::new(WhpxVm {
            inner,
            config,
            ram_mapped: false,
        }))
    }
}

/// Sanitized CPUID leaf 1 values tailored to a specific `vp_index` and `vcpu_count`.
fn sanitized_cpuid_leaf1(enable_xapic: bool, vcpu_count: u32, vp_index: u32) -> (u32, u32, u32, u32) {
    #[cfg(target_arch = "x86_64")]
    {
        let leaf1 = core::arch::x86_64::__cpuid(1);
        let logical = vcpu_count.clamp(1, 255);
        let apic_id = vp_index & 0xFF;
        let ebx = (leaf1.ebx & 0x0000_FFFF) | (logical << 16) | (apic_id << 24);
        let mut ecx = leaf1.ecx;
        let mut edx = leaf1.edx;

        // Clear bare-metal-only features: VMX (5), SMX (6), TM2 (8), PDCM (15), DCA (18).
        ecx &= !((1 << 5) | (1 << 6) | (1 << 8) | (1 << 15) | (1 << 18));
        // Clear bare-metal thermal/ACPI MSR probes: ACPI (22), TM1 (29), PBE (31), MCE (7), MCA (14).
        edx &= !((1 << 7) | (1 << 14) | (1 << 22) | (1 << 29) | (1 << 31));
        if logical > 1 {
            edx |= 1 << 28; // Advertise multi-logical-processor package (HTT bit) for SMP
        }

        // Clear x2APIC (bit 21) when using XApic emulation so Linux uses MMIO LAPIC cleanly.
        if enable_xapic {
            ecx &= !(1 << 21);
            ecx &= !(1 << 24); // Clear TSC-Deadline to use standard LAPIC periodic/oneshot timer
            edx |= 1 << 9; // Ensure APIC bit is advertised.
        }
        // Advertise Hypervisor Present (bit 31).
        ecx |= 1 << 31;
        (leaf1.eax, ebx, ecx, edx)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (enable_xapic, vcpu_count, vp_index);
        (0, 0, 0, 0)
    }
}

/// Build sanitized CPUID override entries compatible with WHPX XApic mode and Linux 6.x.
fn build_cpuid_overrides(
    enable_xapic: bool,
    vcpu_count: u32,
    proc_hz: u64,
    apic_hz: u64,
) -> Vec<WHV_X64_CPUID_RESULT> {
    let mut results = Vec::new();

    #[cfg(target_arch = "x86_64")]
    {
        let leaf0 = core::arch::x86_64::__cpuid(0);
        // Leaves 0x15/0x16 (TSC/crystal and frequency info) are Intel-defined; Linux only
        // reads them on Intel CPUs. On AMD and others keep the host's native max leaf so the
        // guest never sees fabricated Intel-only leaves.
        let is_intel = leaf0.ebx == u32::from_le_bytes(*b"Genu")
            && leaf0.edx == u32::from_le_bytes(*b"ineI")
            && leaf0.ecx == u32::from_le_bytes(*b"ntel");
        results.push(WHV_X64_CPUID_RESULT {
            Function: 0,
            Reserved: [0; 3],
            Eax: if is_intel { leaf0.eax.max(0x16) } else { leaf0.eax },
            Ebx: leaf0.ebx,
            Ecx: leaf0.ecx,
            Edx: leaf0.edx,
        });

        // For 1-vCPU partitions, inject leaf 1 statically (0 VM exits).
        // For SMP partitions (>1 vCPU), leaf 1 is served per-vCPU in `WHvRunVpExitReasonX64Cpuid`.
        if vcpu_count <= 1 {
            let (eax, ebx, ecx, edx) = sanitized_cpuid_leaf1(enable_xapic, 1, 0);
            results.push(WHV_X64_CPUID_RESULT {
                Function: 1,
                Reserved: [0; 3],
                Eax: eax,
                Ebx: ebx,
                Ecx: ecx,
                Edx: edx,
            });
        }

        // Leaf 6: ARAT, the local APIC timer keeps running while the CPU sleeps, which holds for
        // the emulated one. Without it Linux finds no usable one-shot timer and takes a periodic
        // tick on every CPU, even when idle.
        results.push(WHV_X64_CPUID_RESULT {
            Function: 6,
            Reserved: [0; 3],
            Eax: 1 << 2,
            Ebx: 0,
            Ecx: 0,
            Edx: 0,
        });

        // Leaf 0x8000_0007: the TSC has the same speed always, if it has here.
        if core::arch::x86_64::__cpuid(0x8000_0000).eax >= 0x8000_0007 {
            results.push(WHV_X64_CPUID_RESULT {
                Function: 0x8000_0007,
                Reserved: [0; 3],
                Eax: 0,
                Ebx: 0,
                Ecx: 0,
                Edx: core::arch::x86_64::__cpuid(0x8000_0007).edx & (1 << 8),
            });
        }

        if is_intel {
            // Leaf 0x15: exact TSC / crystal clock (avoids PIT/HPET calibration hangs in Linux 6.x).
            let tsc_hz = if proc_hz > 0 { proc_hz } else { 2_000_000_000 };
            let crystal_hz = if apic_hz > 0 { apic_hz } else { 200_000_000 };
            let denom: u32 = 1000;
            let numer: u32 = ((tsc_hz as u128 * denom as u128) / (crystal_hz as u128))
                .clamp(1, u32::MAX as u128) as u32;
            results.push(WHV_X64_CPUID_RESULT {
                Function: 0x15,
                Reserved: [0; 3],
                Eax: denom,
                Ebx: numer,
                Ecx: crystal_hz as u32,
                Edx: 0,
            });

            // Leaf 0x16: processor base / max / bus frequency in MHz.
            let proc_mhz = (tsc_hz / 1_000_000).max(100) as u32;
            let bus_mhz = (crystal_hz / 1_000_000).max(24) as u32;
            results.push(WHV_X64_CPUID_RESULT {
                Function: 0x16,
                Reserved: [0; 3],
                Eax: proc_mhz,
                Ebx: proc_mhz,
                Ecx: bus_mhz,
                Edx: 0,
            });
        }

        // Generic Hypervisor vendor leaf 0x4000_0000 ("OrdoVM")
        results.push(WHV_X64_CPUID_RESULT {
            Function: 0x4000_0000,
            Reserved: [0; 3],
            Eax: 0x4000_0000,
            Ebx: u32::from_le_bytes(*b"Ordo"),
            Ecx: u32::from_le_bytes(*b"VM\0\0"),
            Edx: u32::from_le_bytes(*b"\0\0\0\0"),
        });
    }

    results
}

/// Thread-safe control handle for interrupt injection, vCPU cancellation, and counter reads.
struct WhpxVmControl {
    inner: Arc<PartitionInner>,
}

impl VmControl for WhpxVmControl {
    fn request_interrupt(&self, irq: InterruptRequest) -> Result<(), HvError> {
        let int_type = if irq.lowest_priority {
            WHvX64InterruptTypeLowestPriority
        } else {
            WHvX64InterruptTypeFixed
        };
        let dest_mode = if irq.logical_dest {
            WHvX64InterruptDestinationModeLogical
        } else {
            WHvX64InterruptDestinationModePhysical
        };
        let trigger_mode = if irq.trigger_level {
            WHvX64InterruptTriggerModeLevel
        } else {
            WHvX64InterruptTriggerModeEdge
        };

        let ctrl = WHV_INTERRUPT_CONTROL {
            Control: int_type | (dest_mode << 8) | (trigger_mode << 12),
            Destination: irq.dest_apic_id,
            Vector: irq.vector as u32,
        };
        unsafe {
            check_hr(
                "WHvRequestInterrupt",
                (self.inner.api.WHvRequestInterrupt)(
                    self.inner.handle,
                    &ctrl,
                    std::mem::size_of::<WHV_INTERRUPT_CONTROL>() as u32,
                ),
            )
        }
    }

    fn cancel_vcpu(&self, vp_index: u32) -> Result<(), HvError> {
        unsafe {
            check_hr(
                "WHvCancelRunVirtualProcessor",
                (self.inner.api.WHvCancelRunVirtualProcessor)(self.inner.handle, vp_index, 0),
            )
        }
    }

    fn query_counters(&self, vp_index: u32) -> Result<VmCounters, HvError> {
        let mut out = VmCounters::default();
        let mut written: u32 = 0;

        let mut mem_c = WHV_PARTITION_MEMORY_COUNTERS::default();
        unsafe {
            let hr = (self.inner.api.WHvGetPartitionCounters)(
                self.inner.handle,
                WHvPartitionCounterSetMemory,
                (&mut mem_c as *mut WHV_PARTITION_MEMORY_COUNTERS).cast(),
                std::mem::size_of::<WHV_PARTITION_MEMORY_COUNTERS>() as u32,
                &mut written,
            );
            if hr >= 0 {
                out.mapped_4k_pages = mem_c.Mapped4KPageCount;
                out.mapped_2m_pages = mem_c.Mapped2MPageCount;
            }
        }

        let mut rt_c = WHV_PROCESSOR_RUNTIME_COUNTERS::default();
        unsafe {
            let hr = (self.inner.api.WHvGetVirtualProcessorCounters)(
                self.inner.handle,
                vp_index,
                WHvProcessorCounterSetRuntime,
                (&mut rt_c as *mut WHV_PROCESSOR_RUNTIME_COUNTERS).cast(),
                std::mem::size_of::<WHV_PROCESSOR_RUNTIME_COUNTERS>() as u32,
                &mut written,
            );
            if hr >= 0 {
                out.cpu_runtime_100ns = rt_c.TotalRuntime100ns;
            }
        }

        let mut ic_c = WHV_PROCESSOR_INTERCEPT_COUNTERS::default();
        unsafe {
            let hr = (self.inner.api.WHvGetVirtualProcessorCounters)(
                self.inner.handle,
                vp_index,
                WHvProcessorCounterSetIntercepts,
                (&mut ic_c as *mut WHV_PROCESSOR_INTERCEPT_COUNTERS).cast(),
                std::mem::size_of::<WHV_PROCESSOR_INTERCEPT_COUNTERS>() as u32,
                &mut written,
            );
            if hr >= 0 {
                out.io_intercepts = ic_c.IoInstructions.Count;
                out.halt_intercepts = ic_c.HaltInstructions.Count;
                out.cpuid_intercepts = ic_c.CpuidInstructions.Count;
                out.msr_intercepts = ic_c.MsrAccesses.Count;
            }
        }

        Ok(out)
    }
}

/// Active WHPX VM partition.
pub struct WhpxVm {
    inner: Arc<PartitionInner>,
    config: VmHvConfig,
    ram_mapped: bool,
}

impl VmBackend for WhpxVm {
    fn map_ram(&mut self, mem: &GuestMemory, track_dirty: bool) -> Result<(), HvError> {
        let _setup_guard = PARTITION_SETUP_LOCK.lock().unwrap();
        let mut flags =
            WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute;
        if track_dirty && self.config.track_dirty_pages {
            flags |= WHvMapGpaRangeFlagTrackDirtyPages;
        }
        for ram in mem.regions() {
            // SAFETY: the region lies within the memory of `mem`.
            unsafe {
                check_hr(
                    "WHvMapGpaRange",
                    (self.inner.api.WHvMapGpaRange)(
                        self.inner.handle,
                        mem.host_ptr().add(ram.offset).cast(),
                        ram.gpa,
                        ram.len as u64,
                        flags,
                    ),
                )?;
            }
        }
        self.ram_mapped = true;
        Ok(())
    }

    fn query_dirty_bitmap(&self, mem: &GuestMemory) -> Result<Vec<u64>, HvError> {
        let mut bitmap = vec![0u64; mem.page_count().div_ceil(64)];
        for ram in mem.regions() {
            // The parts of RAM begin at whole words of the bitmap.
            let words = &mut bitmap[ram.offset / PAGE_SIZE / 64..][..(ram.len / PAGE_SIZE).div_ceil(64)];
            // SAFETY: `words` has a bit for every page that is asked about.
            unsafe {
                check_hr(
                    "WHvQueryGpaRangeDirtyBitmap",
                    (self.inner.api.WHvQueryGpaRangeDirtyBitmap)(
                        self.inner.handle,
                        ram.gpa,
                        ram.len as u64,
                        words.as_mut_ptr(),
                        size_of_val(words) as u32,
                    ),
                )?;
            }
        }
        Ok(bitmap)
    }

    fn create_vcpu(&mut self, vp_index: u32) -> Result<Box<dyn VcpuBackend>, HvError> {
        if vp_index >= self.config.vcpu_count {
            return Err(HvError::InvalidConfig(format!(
                "vp_index {} out of range (vcpu_count={})",
                vp_index, self.config.vcpu_count
            )));
        }
        unsafe {
            check_hr(
                "WHvCreateVirtualProcessor",
                (self.inner.api.WHvCreateVirtualProcessor)(self.inner.handle, vp_index, 0),
            )?;
        }

        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: std::mem::size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(emu_io_port_cb),
            WHvEmulatorMemoryCallback: Some(emu_memory_cb),
            WHvEmulatorGetVirtualProcessorRegisters: Some(emu_get_regs_cb),
            WHvEmulatorSetVirtualProcessorRegisters: Some(emu_set_regs_cb),
            WHvEmulatorTranslateGvaPage: Some(emu_translate_gva_cb),
        };
        let mut emulator: WHV_EMULATOR_HANDLE = std::ptr::null_mut();
        let hr = unsafe { (self.inner.api.WHvEmulatorCreateEmulator)(&callbacks, &mut emulator) };
        if hr < 0 {
            unsafe {
                let _ = (self.inner.api.WHvDeleteVirtualProcessor)(self.inner.handle, vp_index);
            }
            return Err(HvError::ApiFailure {
                call: "WHvEmulatorCreateEmulator",
                code: hr as u32,
            });
        }

        // Stamp InitialApicId = vp_index so SMP LAPIC delivery matches ACPI MADT IDs.
        let apic_id_name = [WHvX64RegisterInitialApicId];
        let apic_id_val = [reg64(vp_index as u64)];
        unsafe {
            let _ = (self.inner.api.WHvSetVirtualProcessorRegisters)(
                self.inner.handle,
                vp_index,
                apic_id_name.as_ptr(),
                1,
                apic_id_val.as_ptr(),
            );
        }

        Ok(Box::new(WhpxVcpu {
            inner: Arc::clone(&self.inner),
            vp_index,
            vcpu_count: self.config.vcpu_count,
            enable_local_apic: self.config.enable_local_apic,
            emulator,
        }))
    }

    fn control_handle(&self) -> Arc<dyn VmControl> {
        Arc::new(WhpxVmControl {
            inner: Arc::clone(&self.inner),
        })
    }
}

/// Active WHPX vCPU paired with a `WinHvEmulation.dll` x86_64 instruction emulator instance.
pub struct WhpxVcpu {
    inner: Arc<PartitionInner>,
    vp_index: u32,
    vcpu_count: u32,
    enable_local_apic: bool,
    emulator: WHV_EMULATOR_HANDLE,
}

// SAFETY: A `WhpxVcpu` is exclusively owned by a single vCPU execution thread at a time.
unsafe impl Send for WhpxVcpu {}

impl Drop for WhpxVcpu {
    fn drop(&mut self) {
        unsafe {
            if !self.emulator.is_null() {
                let _ = (self.inner.api.WHvEmulatorDestroyEmulator)(self.emulator);
            }
            let _ = (self.inner.api.WHvDeleteVirtualProcessor)(self.inner.handle, self.vp_index);
        }
    }
}

/// Stack-allocated context passed into `WinHvEmulation` callbacks during a single VM exit.
struct EmuCallContext<'a> {
    api: &'static WhpxApi,
    partition: WHV_PARTITION_HANDLE,
    vp_index: u32,
    io: &'a mut dyn IoHandler,
}

unsafe extern "system" fn emu_io_port_cb(
    context: *mut c_void,
    io_access: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> HRESULT {
    let ctx = unsafe { &mut *(context as *mut EmuCallContext<'_>) };
    let access = unsafe { &mut *io_access };
    let size = (access.AccessSize as usize).min(4);
    if access.Direction == 0 {
        let mut buf = [0u8; 4];
        ctx.io.pio_read(access.Port, &mut buf[..size]);
        access.Data = u32::from_le_bytes(buf);
    } else {
        let buf = access.Data.to_le_bytes();
        ctx.io.pio_write(access.Port, &buf[..size]);
    }
    S_OK
}

unsafe extern "system" fn emu_memory_cb(
    context: *mut c_void,
    memory_access: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> HRESULT {
    let ctx = unsafe { &mut *(context as *mut EmuCallContext<'_>) };
    let access = unsafe { &mut *memory_access };
    let size = (access.AccessSize as usize).min(8);
    if access.Direction == 0 {
        access.Data = [0u8; 8];
        ctx.io.mmio_read(access.GpaAddress, &mut access.Data[..size]);
    } else {
        ctx.io.mmio_write(access.GpaAddress, &access.Data[..size]);
    }
    S_OK
}

unsafe extern "system" fn emu_get_regs_cb(
    context: *mut c_void,
    register_names: *const i32,
    register_count: u32,
    register_values: *mut WHV_REGISTER_VALUE,
) -> HRESULT {
    let ctx = unsafe { &*(context as *const EmuCallContext<'_>) };
    unsafe {
        (ctx.api.WHvGetVirtualProcessorRegisters)(
            ctx.partition,
            ctx.vp_index,
            register_names,
            register_count,
            register_values,
        )
    }
}

unsafe extern "system" fn emu_set_regs_cb(
    context: *mut c_void,
    register_names: *const i32,
    register_count: u32,
    register_values: *const WHV_REGISTER_VALUE,
) -> HRESULT {
    let ctx = unsafe { &*(context as *const EmuCallContext<'_>) };
    unsafe {
        (ctx.api.WHvSetVirtualProcessorRegisters)(
            ctx.partition,
            ctx.vp_index,
            register_names,
            register_count,
            register_values,
        )
    }
}

unsafe extern "system" fn emu_translate_gva_cb(
    context: *mut c_void,
    gva: u64,
    translate_flags: i32,
    translation_result: *mut i32,
    gpa: *mut u64,
) -> HRESULT {
    let ctx = unsafe { &*(context as *const EmuCallContext<'_>) };
    let mut res = WHV_TRANSLATE_GVA_RESULT::default();
    let hr = unsafe {
        (ctx.api.WHvTranslateGva)(
            ctx.partition,
            ctx.vp_index,
            gva,
            translate_flags,
            &mut res,
            gpa,
        )
    };
    if hr >= 0 {
        unsafe {
            *translation_result = res.ResultCode;
        }
    }
    hr
}

const GPR_NAMES: [i32; 18] = [
    WHvX64RegisterRax,
    WHvX64RegisterRbx,
    WHvX64RegisterRcx,
    WHvX64RegisterRdx,
    WHvX64RegisterRsi,
    WHvX64RegisterRdi,
    WHvX64RegisterRsp,
    WHvX64RegisterRbp,
    WHvX64RegisterR8,
    WHvX64RegisterR9,
    WHvX64RegisterR10,
    WHvX64RegisterR11,
    WHvX64RegisterR12,
    WHvX64RegisterR13,
    WHvX64RegisterR14,
    WHvX64RegisterR15,
    WHvX64RegisterRip,
    WHvX64RegisterRflags,
];

const SREG_NAMES: [i32; 17] = [
    WHvX64RegisterCs,
    WHvX64RegisterDs,
    WHvX64RegisterEs,
    WHvX64RegisterFs,
    WHvX64RegisterGs,
    WHvX64RegisterSs,
    WHvX64RegisterTr,
    WHvX64RegisterLdtr,
    WHvX64RegisterGdtr,
    WHvX64RegisterIdtr,
    WHvX64RegisterCr0,
    WHvX64RegisterCr2,
    WHvX64RegisterCr3,
    WHvX64RegisterCr4,
    WHvX64RegisterCr8,
    WHvX64RegisterEfer,
    WHvX64RegisterApicBase,
];

const MSR_NAMES: [i32; 10] = [
    WHvX64RegisterStar,
    WHvX64RegisterLstar,
    WHvX64RegisterCstar,
    WHvX64RegisterSfmask,
    WHvX64RegisterKernelGsBase,
    WHvX64RegisterPat,
    WHvX64RegisterSysenterCs,
    WHvX64RegisterSysenterEip,
    WHvX64RegisterSysenterEsp,
    WHvX64RegisterTsc,
];

fn to_whv_seg(s: SegmentReg) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE {
        Segment: WHV_X64_SEGMENT_REGISTER {
            Base: s.base,
            Limit: s.limit,
            Selector: s.selector,
            Attributes: s.attributes,
        },
    }
}

fn from_whv_seg(v: WHV_REGISTER_VALUE) -> SegmentReg {
    let s = unsafe { v.Segment };
    SegmentReg {
        base: s.Base,
        limit: s.Limit,
        selector: s.Selector,
        attributes: s.Attributes,
    }
}

fn to_whv_table(t: TableReg) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE {
        Table: WHV_X64_TABLE_REGISTER {
            Pad: [0; 3],
            Limit: t.limit,
            Base: t.base,
        },
    }
}

fn from_whv_table(v: WHV_REGISTER_VALUE) -> TableReg {
    let t = unsafe { v.Table };
    TableReg {
        base: t.Base,
        limit: t.Limit,
    }
}

fn reg64(v: u64) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE { Reg64: v }
}

impl VcpuBackend for WhpxVcpu {
    fn index(&self) -> u32 {
        self.vp_index
    }

    fn get_regs(&self) -> Result<StandardRegs, HvError> {
        let mut vals = [WHV_REGISTER_VALUE::default(); 18];
        unsafe {
            check_hr(
                "WHvGetVirtualProcessorRegisters(GPR)",
                (self.inner.api.WHvGetVirtualProcessorRegisters)(
                    self.inner.handle,
                    self.vp_index,
                    GPR_NAMES.as_ptr(),
                    GPR_NAMES.len() as u32,
                    vals.as_mut_ptr(),
                ),
            )?;
            Ok(StandardRegs {
                rax: vals[0].Reg64,
                rbx: vals[1].Reg64,
                rcx: vals[2].Reg64,
                rdx: vals[3].Reg64,
                rsi: vals[4].Reg64,
                rdi: vals[5].Reg64,
                rsp: vals[6].Reg64,
                rbp: vals[7].Reg64,
                r8: vals[8].Reg64,
                r9: vals[9].Reg64,
                r10: vals[10].Reg64,
                r11: vals[11].Reg64,
                r12: vals[12].Reg64,
                r13: vals[13].Reg64,
                r14: vals[14].Reg64,
                r15: vals[15].Reg64,
                rip: vals[16].Reg64,
                rflags: vals[17].Reg64,
            })
        }
    }

    fn set_regs(&self, r: &StandardRegs) -> Result<(), HvError> {
        let vals = [
            reg64(r.rax),
            reg64(r.rbx),
            reg64(r.rcx),
            reg64(r.rdx),
            reg64(r.rsi),
            reg64(r.rdi),
            reg64(r.rsp),
            reg64(r.rbp),
            reg64(r.r8),
            reg64(r.r9),
            reg64(r.r10),
            reg64(r.r11),
            reg64(r.r12),
            reg64(r.r13),
            reg64(r.r14),
            reg64(r.r15),
            reg64(r.rip),
            reg64(r.rflags),
        ];
        unsafe {
            check_hr(
                "WHvSetVirtualProcessorRegisters(GPR)",
                (self.inner.api.WHvSetVirtualProcessorRegisters)(
                    self.inner.handle,
                    self.vp_index,
                    GPR_NAMES.as_ptr(),
                    GPR_NAMES.len() as u32,
                    vals.as_ptr(),
                ),
            )
        }
    }

    fn get_sregs(&self) -> Result<SpecialRegs, HvError> {
        let mut vals = [WHV_REGISTER_VALUE::default(); 17];
        unsafe {
            check_hr(
                "WHvGetVirtualProcessorRegisters(SREG)",
                (self.inner.api.WHvGetVirtualProcessorRegisters)(
                    self.inner.handle,
                    self.vp_index,
                    SREG_NAMES.as_ptr(),
                    SREG_NAMES.len() as u32,
                    vals.as_mut_ptr(),
                ),
            )?;
            Ok(SpecialRegs {
                cs: from_whv_seg(vals[0]),
                ds: from_whv_seg(vals[1]),
                es: from_whv_seg(vals[2]),
                fs: from_whv_seg(vals[3]),
                gs: from_whv_seg(vals[4]),
                ss: from_whv_seg(vals[5]),
                tr: from_whv_seg(vals[6]),
                ldtr: from_whv_seg(vals[7]),
                gdtr: from_whv_table(vals[8]),
                idtr: from_whv_table(vals[9]),
                cr0: vals[10].Reg64,
                cr2: vals[11].Reg64,
                cr3: vals[12].Reg64,
                cr4: vals[13].Reg64,
                cr8: vals[14].Reg64,
                efer: vals[15].Reg64,
                apic_base: vals[16].Reg64,
            })
        }
    }

    fn set_sregs(&self, s: &SpecialRegs) -> Result<(), HvError> {
        let vals = [
            to_whv_seg(s.cs),
            to_whv_seg(s.ds),
            to_whv_seg(s.es),
            to_whv_seg(s.fs),
            to_whv_seg(s.gs),
            to_whv_seg(s.ss),
            to_whv_seg(s.tr),
            to_whv_seg(s.ldtr),
            to_whv_table(s.gdtr),
            to_whv_table(s.idtr),
            reg64(s.cr0),
            reg64(s.cr2),
            reg64(s.cr3),
            reg64(s.cr4),
            reg64(s.cr8),
            reg64(s.efer),
            reg64(s.apic_base),
        ];
        unsafe {
            check_hr(
                "WHvSetVirtualProcessorRegisters(SREG)",
                (self.inner.api.WHvSetVirtualProcessorRegisters)(
                    self.inner.handle,
                    self.vp_index,
                    SREG_NAMES.as_ptr(),
                    SREG_NAMES.len() as u32,
                    vals.as_ptr(),
                ),
            )
        }
    }

    fn get_msrs(&self) -> Result<SystemMsrs, HvError> {
        let mut vals = [WHV_REGISTER_VALUE::default(); 10];
        unsafe {
            check_hr(
                "WHvGetVirtualProcessorRegisters(MSR)",
                (self.inner.api.WHvGetVirtualProcessorRegisters)(
                    self.inner.handle,
                    self.vp_index,
                    MSR_NAMES.as_ptr(),
                    MSR_NAMES.len() as u32,
                    vals.as_mut_ptr(),
                ),
            )?;
            Ok(SystemMsrs {
                star: vals[0].Reg64,
                lstar: vals[1].Reg64,
                cstar: vals[2].Reg64,
                sfmask: vals[3].Reg64,
                kernel_gs_base: vals[4].Reg64,
                pat: vals[5].Reg64,
                sysenter_cs: vals[6].Reg64,
                sysenter_eip: vals[7].Reg64,
                sysenter_esp: vals[8].Reg64,
                tsc: vals[9].Reg64,
            })
        }
    }

    fn set_msrs(&self, m: &SystemMsrs) -> Result<(), HvError> {
        let vals = [
            reg64(m.star),
            reg64(m.lstar),
            reg64(m.cstar),
            reg64(m.sfmask),
            reg64(m.kernel_gs_base),
            reg64(m.pat),
            reg64(m.sysenter_cs),
            reg64(m.sysenter_eip),
            reg64(m.sysenter_esp),
            reg64(m.tsc),
        ];
        unsafe {
            check_hr(
                "WHvSetVirtualProcessorRegisters(MSR)",
                (self.inner.api.WHvSetVirtualProcessorRegisters)(
                    self.inner.handle,
                    self.vp_index,
                    MSR_NAMES.as_ptr(),
                    MSR_NAMES.len() as u32,
                    vals.as_ptr(),
                ),
            )
        }
    }

    fn get_lapic_state(&self) -> Result<Vec<u8>, HvError> {
        let Some(f) = self.inner.api.WHvGetVirtualProcessorInterruptControllerState2 else {
            return Ok(Vec::new());
        };
        let mut buf = vec![0u8; 4096];
        let mut written: u32 = 0;
        let hr = unsafe {
            f(
                self.inner.handle,
                self.vp_index,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut written,
            )
        };
        if hr < 0 {
            if written as usize > buf.len() {
                buf.resize(written as usize, 0);
                unsafe {
                    check_hr(
                        "WHvGetVirtualProcessorInterruptControllerState2",
                        f(
                            self.inner.handle,
                            self.vp_index,
                            buf.as_mut_ptr().cast(),
                            buf.len() as u32,
                            &mut written,
                        ),
                    )?;
                }
            } else {
                // LAPIC emulation may be disabled on bare-metal tests.
                return Ok(Vec::new());
            }
        }
        buf.truncate(written as usize);
        Ok(buf)
    }

    fn set_lapic_state(&self, state: &[u8]) -> Result<(), HvError> {
        if state.is_empty() {
            return Ok(());
        }
        let Some(f) = self.inner.api.WHvSetVirtualProcessorInterruptControllerState2 else {
            return Ok(());
        };
        unsafe {
            check_hr(
                "WHvSetVirtualProcessorInterruptControllerState2",
                f(
                    self.inner.handle,
                    self.vp_index,
                    state.as_ptr().cast(),
                    state.len() as u32,
                ),
            )
        }
    }

    fn get_xsave_state(&self) -> Result<Vec<u8>, HvError> {
        let Some(f) = self.inner.api.WHvGetVirtualProcessorXsaveState else {
            return Ok(Vec::new());
        };
        let mut buf = vec![0u8; 8192];
        let mut written: u32 = 0;
        let hr = unsafe {
            f(
                self.inner.handle,
                self.vp_index,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut written,
            )
        };
        if hr < 0 {
            if written as usize > buf.len() {
                buf.resize(written as usize, 0);
                unsafe {
                    check_hr(
                        "WHvGetVirtualProcessorXsaveState",
                        f(
                            self.inner.handle,
                            self.vp_index,
                            buf.as_mut_ptr().cast(),
                            buf.len() as u32,
                            &mut written,
                        ),
                    )?;
                }
            } else {
                return Ok(Vec::new());
            }
        }
        buf.truncate(written as usize);
        Ok(buf)
    }

    fn set_xsave_state(&self, state: &[u8]) -> Result<(), HvError> {
        if state.is_empty() {
            return Ok(());
        }
        let Some(f) = self.inner.api.WHvSetVirtualProcessorXsaveState else {
            return Ok(());
        };
        unsafe {
            check_hr(
                "WHvSetVirtualProcessorXsaveState",
                f(
                    self.inner.handle,
                    self.vp_index,
                    state.as_ptr().cast(),
                    state.len() as u32,
                ),
            )
        }
    }

    fn get_activity_state(&self) -> Result<Option<u64>, HvError> {
        if !self.inner.local_apic_enabled {
            return Ok(None);
        }
        let names = [WHvRegisterInternalActivityState];
        let mut vals = [WHV_REGISTER_VALUE::default()];
        let hr = unsafe {
            (self.inner.api.WHvGetVirtualProcessorRegisters)(
                self.inner.handle,
                self.vp_index,
                names.as_ptr(),
                1,
                vals.as_mut_ptr(),
            )
        };
        if hr < 0 {
            return Ok(None);
        }
        Ok(Some(unsafe { vals[0].Reg64 }))
    }

    fn set_activity_state(&self, state: u64) -> Result<(), HvError> {
        if !self.inner.local_apic_enabled {
            return Ok(());
        }
        let names = [WHvRegisterInternalActivityState];
        let vals = [reg64(state)];
        unsafe {
            check_hr(
                "WHvSetVirtualProcessorRegisters(InternalActivityState)",
                (self.inner.api.WHvSetVirtualProcessorRegisters)(
                    self.inner.handle,
                    self.vp_index,
                    names.as_ptr(),
                    1,
                    vals.as_ptr(),
                ),
            )
        }
    }

    fn get_xcr0(&self) -> Result<Option<u64>, HvError> {
        let names = [WHvX64RegisterXCr0];
        let mut vals = [WHV_REGISTER_VALUE::default()];
        let hr = unsafe {
            (self.inner.api.WHvGetVirtualProcessorRegisters)(
                self.inner.handle,
                self.vp_index,
                names.as_ptr(),
                1,
                vals.as_mut_ptr(),
            )
        };
        if hr < 0 {
            return Ok(None);
        }
        Ok(Some(unsafe { vals[0].Reg64 }))
    }

    fn set_xcr0(&self, xcr0: u64) -> Result<(), HvError> {
        if xcr0 == 0 {
            return Ok(());
        }
        let names = [WHvX64RegisterXCr0];
        let vals = [reg64(xcr0)];
        unsafe {
            check_hr(
                "WHvSetVirtualProcessorRegisters(XCr0)",
                (self.inner.api.WHvSetVirtualProcessorRegisters)(
                    self.inner.handle,
                    self.vp_index,
                    names.as_ptr(),
                    1,
                    vals.as_ptr(),
                ),
            )
        }
    }

    fn run_once(&mut self, io: &mut dyn IoHandler) -> Result<VcpuExit, HvError> {
        let mut exit = WHV_RUN_VP_EXIT_CONTEXT::default();
        unsafe {
            check_hr(
                "WHvRunVirtualProcessor",
                (self.inner.api.WHvRunVirtualProcessor)(
                    self.inner.handle,
                    self.vp_index,
                    (&mut exit as *mut WHV_RUN_VP_EXIT_CONTEXT).cast(),
                    std::mem::size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
                ),
            )?;
        }

        match exit.ExitReason {
            WHvRunVpExitReasonX64IoPortAccess => {
                let io_ctx = unsafe { &exit.u.IoPortAccess };
                let mut call_ctx = EmuCallContext {
                    api: self.inner.api,
                    partition: self.inner.handle,
                    vp_index: self.vp_index,
                    io,
                };
                let mut status: u32 = 0;
                unsafe {
                    check_hr(
                        "WHvEmulatorTryIoEmulation",
                        (self.inner.api.WHvEmulatorTryIoEmulation)(
                            self.emulator,
                            (&mut call_ctx as *mut EmuCallContext<'_>).cast(),
                            &exit.VpContext,
                            io_ctx,
                            &mut status,
                        ),
                    )?;
                }
                if (status & 1) == 0 {
                    return Err(HvError::EmulationFailed {
                        status,
                        rip: exit.VpContext.Rip,
                        addr: io_ctx.PortNumber as u64,
                    });
                }
                Ok(VcpuExit::Continue)
            }
            WHvRunVpExitReasonMemoryAccess => {
                let mem_ctx = unsafe { &exit.u.MemoryAccess };
                let mut call_ctx = EmuCallContext {
                    api: self.inner.api,
                    partition: self.inner.handle,
                    vp_index: self.vp_index,
                    io,
                };
                let mut status: u32 = 0;
                unsafe {
                    check_hr(
                        "WHvEmulatorTryMmioEmulation",
                        (self.inner.api.WHvEmulatorTryMmioEmulation)(
                            self.emulator,
                            (&mut call_ctx as *mut EmuCallContext<'_>).cast(),
                            &exit.VpContext,
                            mem_ctx,
                            &mut status,
                        ),
                    )?;
                }
                if (status & 1) == 0 {
                    return Err(HvError::EmulationFailed {
                        status,
                        rip: exit.VpContext.Rip,
                        addr: mem_ctx.Gpa,
                    });
                }
                Ok(VcpuExit::Continue)
            }
            WHvRunVpExitReasonX64Halt => Ok(VcpuExit::Halt),
            WHvRunVpExitReasonCanceled => Ok(VcpuExit::Canceled),
            WHvRunVpExitReasonX64ApicEoi => {
                let vec = unsafe { exit.u.ApicEoi.InterruptVector as u8 };
                io.apic_eoi(vec);
                Ok(VcpuExit::ApicEoi { vector: vec })
            }
            WHvRunVpExitReasonX64Cpuid => {
                let cpuid = unsafe { exit.u.CpuidAccess };
                let next_rip = exit.VpContext.Rip + exit.VpContext.instruction_length();
                let (rax, rbx, rcx, rdx) = match cpuid.Rax as u32 {
                    1 => {
                        let (a, b, c, d) = sanitized_cpuid_leaf1(
                            self.enable_local_apic,
                            self.vcpu_count,
                            self.vp_index,
                        );
                        (a as u64, b as u64, c as u64, d as u64)
                    }
                    0xB | 0x1F => {
                        // Clear extended x2APIC topology leaf so Linux cleanly uses MADT + leaf 1 APIC IDs.
                        (0u64, 0u64, 0u64, self.vp_index as u64)
                    }
                    _ => (
                        cpuid.DefaultResultRax,
                        cpuid.DefaultResultRbx,
                        cpuid.DefaultResultRcx,
                        cpuid.DefaultResultRdx,
                    ),
                };
                let names = [
                    WHvX64RegisterRax,
                    WHvX64RegisterRbx,
                    WHvX64RegisterRcx,
                    WHvX64RegisterRdx,
                    WHvX64RegisterRip,
                ];
                let vals = [
                    reg64(rax),
                    reg64(rbx),
                    reg64(rcx),
                    reg64(rdx),
                    reg64(next_rip),
                ];
                unsafe {
                    check_hr(
                        "WHvSetVirtualProcessorRegisters(CPUID)",
                        (self.inner.api.WHvSetVirtualProcessorRegisters)(
                            self.inner.handle,
                            self.vp_index,
                            names.as_ptr(),
                            names.len() as u32,
                            vals.as_ptr(),
                        ),
                    )?;
                }
                Ok(VcpuExit::Continue)
            }
            WHvRunVpExitReasonX64MsrAccess => {
                let msr = unsafe { exit.u.MsrAccess };
                let is_write = (msr.AccessInfo & 1) != 0;
                let next_rip = exit.VpContext.Rip + exit.VpContext.instruction_length();
                if is_write {
                    let names = [WHvX64RegisterRip];
                    let vals = [reg64(next_rip)];
                    unsafe {
                        check_hr(
                            "WHvSetVirtualProcessorRegisters(WRMSR)",
                            (self.inner.api.WHvSetVirtualProcessorRegisters)(
                                self.inner.handle,
                                self.vp_index,
                                names.as_ptr(),
                                1,
                                vals.as_ptr(),
                            ),
                        )?;
                    }
                } else {
                    let names = [WHvX64RegisterRax, WHvX64RegisterRdx, WHvX64RegisterRip];
                    let vals = [reg64(0), reg64(0), reg64(next_rip)];
                    unsafe {
                        check_hr(
                            "WHvSetVirtualProcessorRegisters(RDMSR)",
                            (self.inner.api.WHvSetVirtualProcessorRegisters)(
                                self.inner.handle,
                                self.vp_index,
                                names.as_ptr(),
                                3,
                                vals.as_ptr(),
                            ),
                        )?;
                    }
                }
                Ok(VcpuExit::Continue)
            }
            WHvRunVpExitReasonUnrecoverableException => Ok(VcpuExit::Shutdown {
                reason: "UnrecoverableException (triple fault)".into(),
                rip: exit.VpContext.Rip,
            }),
            WHvRunVpExitReasonInvalidVpRegisterValue => Ok(VcpuExit::Shutdown {
                reason: "InvalidVpRegisterValue".into(),
                rip: exit.VpContext.Rip,
            }),
            WHvRunVpExitReasonException => {
                let ex = unsafe { exit.u.VpException };
                Ok(VcpuExit::Shutdown {
                    reason: format!(
                        "GuestException type={} err=0x{:x} param=0x{:x}",
                        ex.ExceptionType, ex.ErrorCode, ex.ExceptionParameter
                    ),
                    rip: exit.VpContext.Rip,
                })
            }
            other => Ok(VcpuExit::Shutdown {
                reason: format!("UnhandledExitReason({})", other),
                rip: exit.VpContext.Rip,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordovm_mem::layout;

    /// Windows 10 WHPX permits one active mapped partition per OS process;
    /// multi-VM execution uses one OS process per MicroVM (Firecracker model).
    static SINGLE_PROCESS_WHPX_LOCK: Mutex<()> = Mutex::new(());

    struct TestIo {
        serial: Vec<u8>,
        mmio_written: u32,
        mmio_read_val: u32,
    }

    impl IoHandler for TestIo {
        fn pio_read(&mut self, _port: u16, data: &mut [u8]) {
            data.fill(0xFF);
        }

        fn pio_write(&mut self, port: u16, data: &[u8]) {
            if port == layout::COM1_PORT_BASE {
                self.serial.extend_from_slice(data);
            }
        }

        fn mmio_read(&mut self, gpa: u64, data: &mut [u8]) {
            if gpa == layout::VIRTIO_MMIO_BASE + 4 && data.len() == 4 {
                data.copy_from_slice(&self.mmio_read_val.to_le_bytes());
            } else {
                data.fill(0);
            }
        }

        fn mmio_write(&mut self, gpa: u64, data: &[u8]) {
            if gpa == layout::VIRTIO_MMIO_BASE && data.len() == 4 {
                self.mmio_written = u32::from_le_bytes(data.try_into().unwrap());
            }
        }
    }

    #[test]
    fn whpx_64bit_long_mode_pio_mmio_and_dirty_pages() {
        let _lock = SINGLE_PROCESS_WHPX_LOCK.lock().unwrap();
        if !crate::hypervisor_tests_enabled() {
            return;
        }
        let backend = WhpxBackend::new().expect("WHPX backend");
        let caps = backend.capabilities().expect("WHPX caps");
        assert!(caps.hypervisor_present, "WHPX must be present");
        assert!(caps.local_apic_emulation, "LAPIC emulation expected");
        assert!(caps.dirty_page_tracking, "Dirty page tracking expected");

        let mem = GuestMemory::with_mib(4).expect("4 MiB guest RAM");
        let mut vm = backend
            .create_vm(VmHvConfig {
                vcpu_count: 1,
                enable_local_apic: false, // HLT exits immediately to host in non-LAPIC mode
                track_dirty_pages: true,
                intercept_cpuid: false,
            })
            .expect("create VM");
        vm.map_ram(&mem, true).expect("map RAM with dirty tracking");
        let mut vcpu = vm.create_vcpu(0).expect("create vCPU 0");

        // Build minimal 64-bit GDT at GDT_ADDR (Null, Code64=0x08, Data64=0x10).
        mem.write_u64(layout::GDT_ADDR, 0).unwrap();
        mem.write_u64(layout::GDT_ADDR + 8, 0x00AF_9B00_0000_FFFF).unwrap();
        mem.write_u64(layout::GDT_ADDR + 16, 0x00CF_9300_0000_FFFF).unwrap();

        // Build 4-level identity page tables mapping 0..4 GiB with 2 MiB huge pages.
        mem.write_u64(layout::PML4_ADDR, layout::PDPT_ADDR | 0x03).unwrap();
        for i in 0..4u64 {
            let pd = layout::PD_BASE_ADDR + i * 0x1000;
            mem.write_u64(layout::PDPT_ADDR + i * 8, pd | 0x03).unwrap();
            for j in 0..512u64 {
                let phys = (i << 30) | (j << 21);
                mem.write_u64(pd + j * 8, phys | 0x83).unwrap();
            }
        }

        #[rustfmt::skip]
        let code64: &[u8] = &[
            0x66, 0xBA, 0xF8, 0x03,                         // mov dx, 0x03F8
            0xB0, b'O', 0xEE,                               // mov al, 'O'; out dx, al
            0xB0, b'K', 0xEE,                               // mov al, 'K'; out dx, al
            0x41, 0xB8, 0x00, 0x00, 0x00, 0xD0,             // mov r8d, 0xD0000000
            0xB8, 0x78, 0x56, 0x34, 0x12,                   // mov eax, 0x12345678
            0x41, 0x89, 0x00,                               // mov dword ptr [r8], eax
            0x41, 0x8B, 0x58, 0x04,                         // mov ebx, dword ptr [r8 + 4]
            0x41, 0xB9, 0x00, 0x00, 0x01, 0x00,             // mov r9d, 0x00010000 (RAM page 16)
            0x41, 0xC7, 0x01, 0xBE, 0xBA, 0xFE, 0xCA,       // mov dword ptr [r9], 0xCAFEBABE
            0xF4,                                           // hlt
        ];
        mem.write_slice(layout::HIGH_MEM_START, code64).unwrap();

        let base_snap = mem.capture_sparse_snapshot();
        let _ = vm.query_dirty_bitmap(&mem).unwrap();

        let sregs = SpecialRegs {
            cs: SegmentReg::code64(0x08),
            ds: SegmentReg::data64(0x10),
            es: SegmentReg::data64(0x10),
            fs: SegmentReg::data64(0x10),
            gs: SegmentReg::data64(0x10),
            ss: SegmentReg::data64(0x10),
            tr: SegmentReg::tss64(0x18, 0),
            ldtr: SegmentReg::unusable(),
            gdtr: TableReg {
                base: layout::GDT_ADDR,
                limit: 23,
            },
            idtr: TableReg { base: 0, limit: 0 },
            cr0: 0x8005_0033,
            cr2: 0,
            cr3: layout::PML4_ADDR,
            cr4: 0x0000_0020,
            cr8: 0,
            efer: 0x0000_0500,
            apic_base: layout::LAPIC_ADDR | 0x900,
        };
        vcpu.set_sregs(&sregs).expect("set_sregs");

        let regs = StandardRegs {
            rip: layout::HIGH_MEM_START,
            rsp: layout::BOOT_STACK_TOP,
            rflags: 0x2,
            ..Default::default()
        };
        vcpu.set_regs(&regs).expect("set_regs");

        let mut io = TestIo {
            serial: Vec::new(),
            mmio_written: 0,
            mmio_read_val: 0xA5A5_5A5A,
        };

        let mut steps = 0;
        loop {
            steps += 1;
            assert!(steps < 64, "too many exits");
            match vcpu.run_once(&mut io).expect("run_once") {
                VcpuExit::Continue => continue,
                VcpuExit::Halt => break,
                other => panic!("unexpected VM exit: {:?}", other),
            }
        }

        let final_regs = vcpu.get_regs().expect("get_regs");
        assert_eq!(io.serial, b"OK", "COM1 PIO output mismatch");
        assert_eq!(io.mmio_written, 0x1234_5678, "MMIO write mismatch");
        assert_eq!(final_regs.rbx, 0xA5A5_5A5A, "MMIO read -> RBX mismatch");
        assert_eq!(mem.read_u32(0x10000).unwrap(), 0xCAFE_BABE);

        let dirty = vm.query_dirty_bitmap(&mem).expect("query_dirty_bitmap");
        assert_ne!(
            dirty[0] & (1u64 << 16),
            0,
            "hardware dirty bit for page 16 must be set"
        );

        let restored = mem.restore_dirty_pages(&base_snap, &dirty).unwrap();
        assert!(restored >= 1);
        assert_eq!(mem.read_u32(0x10000).unwrap(), 0);

        let counters = vm.control_handle().query_counters(0).expect("counters");
        assert!(counters.io_intercepts >= 2);
    }

    #[test]
    fn ram_after_the_devices_is_written_and_tracked() {
        let _lock = SINGLE_PROCESS_WHPX_LOCK.lock().unwrap();
        if !crate::hypervisor_tests_enabled() {
            return;
        }
        let low = layout::MMIO_HOLE_START as usize;
        let mem = GuestMemory::new(low + (4 << 20)).expect("a little more than 3 GiB of RAM");
        let config = VmHvConfig { vcpu_count: 1, enable_local_apic: false, track_dirty_pages: true, intercept_cpuid: false };
        let mut vm = WhpxBackend::new().unwrap().create_vm(config).expect("create VM");
        vm.map_ram(&mem, true).expect("map RAM");
        let mut vcpu = vm.create_vcpu(0).expect("create vCPU 0");

        mem.write_u64(layout::GDT_ADDR + 8, 0x00AF_9B00_0000_FFFF).unwrap();
        mem.write_u64(layout::GDT_ADDR + 16, 0x00CF_9300_0000_FFFF).unwrap();
        // The first 2 MiB, and the first 2 MiB after the devices.
        mem.write_u64(layout::PML4_ADDR, layout::PDPT_ADDR | 0x03).unwrap();
        for (i, (gib, begin)) in [(0, 0), (4, layout::HIGH_RAM_START)].into_iter().enumerate() {
            let pd = layout::PD_BASE_ADDR + i as u64 * 0x1000;
            mem.write_u64(layout::PDPT_ADDR + gib * 8, pd | 0x03).unwrap();
            mem.write_u64(pd, begin | 0x83).unwrap();
        }
        #[rustfmt::skip]
        let code: &[u8] = &[
            0x49, 0xB9, 0x00, 0x30, 0x00, 0x00, 0x01, 0, 0, 0, // mov r9, 0x1_0000_3000
            0x41, 0xC7, 0x01, 0xBE, 0xBA, 0xFE, 0xCA,          // mov dword ptr [r9], 0xCAFEBABE
            0xF4,                                              // hlt
        ];
        mem.write_slice(layout::HIGH_MEM_START, code).unwrap();
        let _ = vm.query_dirty_bitmap(&mem).unwrap();

        let sregs = SpecialRegs {
            cs: SegmentReg::code64(0x08),
            ds: SegmentReg::data64(0x10),
            es: SegmentReg::data64(0x10),
            fs: SegmentReg::data64(0x10),
            gs: SegmentReg::data64(0x10),
            ss: SegmentReg::data64(0x10),
            tr: SegmentReg::tss64(0x18, 0),
            ldtr: SegmentReg::unusable(),
            gdtr: TableReg {
                base: layout::GDT_ADDR,
                limit: 23,
            },
            idtr: TableReg { base: 0, limit: 0 },
            cr0: 0x8005_0033,
            cr2: 0,
            cr3: layout::PML4_ADDR,
            cr4: 0x0000_0020,
            cr8: 0,
            efer: 0x0000_0500,
            apic_base: layout::LAPIC_ADDR | 0x900,
        };
        vcpu.set_sregs(&sregs).expect("set_sregs");

        let regs = StandardRegs {
            rip: layout::HIGH_MEM_START,
            rsp: layout::BOOT_STACK_TOP,
            rflags: 0x2,
            ..Default::default()
        };
        vcpu.set_regs(&regs).expect("set_regs");

        let mut io = TestIo { serial: Vec::new(), mmio_written: 0, mmio_read_val: 0 };
        while !matches!(vcpu.run_once(&mut io).expect("run_once"), VcpuExit::Halt) {}

        assert_eq!(mem.read_u32(layout::HIGH_RAM_START + 0x3000).unwrap(), 0xCAFE_BABE);
        let dirty = vm.query_dirty_bitmap(&mem).expect("query_dirty_bitmap");
        assert_eq!(dirty[low / PAGE_SIZE / 64], 1 << 3);
    }

    /// Memory of this process that is in RAM.
    fn working_set() -> usize {
        #[repr(C)]
        #[derive(Default)]
        struct Counters {
            size: u32,
            faults: u32,
            peak: usize,
            now: usize,
            rest: [usize; 6],
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, size: u32) -> i32;
        }
        let mut counters = Counters::default();
        // SAFETY: -1 is this process, and the size is the one of `counters`.
        assert_ne!(unsafe { K32GetProcessMemoryInfo(-1, &mut counters, size_of::<Counters>() as u32) }, 0);
        counters.now
    }

    #[test]
    fn ram_given_back_is_there_again_when_the_guest_uses_it() {
        let _lock = SINGLE_PROCESS_WHPX_LOCK.lock().unwrap();
        if !crate::hypervisor_tests_enabled() {
            return;
        }
        const MIB: usize = 1 << 20;
        let mem = GuestMemory::new(256 * MIB).unwrap();
        let config = VmHvConfig { vcpu_count: 1, enable_local_apic: false, track_dirty_pages: true, intercept_cpuid: false };
        let mut vm = WhpxBackend::new().unwrap().create_vm(config).expect("create VM");
        vm.map_ram(&mem, true).expect("map RAM");
        let mut vcpu = vm.create_vcpu(0).expect("create vCPU 0");
        mem.write_u64(layout::GDT_ADDR + 8, 0x00AF_9B00_0000_FFFF).unwrap();
        mem.write_u64(layout::GDT_ADDR + 16, 0x00CF_9300_0000_FFFF).unwrap();
        mem.write_u64(layout::PML4_ADDR, layout::PDPT_ADDR | 0x03).unwrap();
        mem.write_u64(layout::PDPT_ADDR, layout::PD_BASE_ADDR | 0x03).unwrap();
        for i in 0..128 {
            mem.write_u64(layout::PD_BASE_ADDR + i * 8, (i << 21) | 0x83).unwrap();
        }
        // rep stosq; hlt
        mem.write_slice(layout::HIGH_MEM_START, &[0xF3, 0x48, 0xAB, 0xF4]).unwrap();
        let sregs = SpecialRegs {
            cs: SegmentReg::code64(0x08),
            ds: SegmentReg::data64(0x10),
            es: SegmentReg::data64(0x10),
            fs: SegmentReg::data64(0x10),
            gs: SegmentReg::data64(0x10),
            ss: SegmentReg::data64(0x10),
            tr: SegmentReg::tss64(0x18, 0),
            ldtr: SegmentReg::unusable(),
            gdtr: TableReg {
                base: layout::GDT_ADDR,
                limit: 23,
            },
            idtr: TableReg { base: 0, limit: 0 },
            cr0: 0x8005_0033,
            cr2: 0,
            cr3: layout::PML4_ADDR,
            cr4: 0x0000_0020,
            cr8: 0,
            efer: 0x0000_0500,
            apic_base: layout::LAPIC_ADDR | 0x900,
        };
        vcpu.set_sregs(&sregs).expect("set_sregs");


        let (begin, len) = (64 * MIB as u64, 128 * MIB);
        let mut io = TestIo { serial: Vec::new(), mmio_written: 0, mmio_read_val: 0 };
        let mut sizes = Vec::new();
        for round in 1..=5u64 {
            let (rip, rsp) = (layout::HIGH_MEM_START, layout::BOOT_STACK_TOP);
            let regs = StandardRegs { rip, rsp, rflags: 2, rax: round, rcx: len as u64 / 8, rdi: begin, ..Default::default() };
            vcpu.set_regs(&regs).unwrap();
            while !matches!(vcpu.run_once(&mut io).expect("run_once"), VcpuExit::Halt) {}
            assert!((0..len as u64).step_by(4096).all(|at| mem.read_u64(begin + at).unwrap() == round), "round {round}");
            let full = working_set();
            mem.give_back(begin, len).unwrap();
            sizes.push((full / MIB, working_set() / MIB));
        }
        println!("{sizes:?}");
        assert!(sizes.iter().all(|(full, after)| after + 120 < *full), "{sizes:?}");
    }

    #[test]
    fn whpx_xapic_state_snapshot_and_cancel_from_hlt() {
        let _lock = SINGLE_PROCESS_WHPX_LOCK.lock().unwrap();
        if !crate::hypervisor_tests_enabled() {
            return;
        }
        let backend = WhpxBackend::new().expect("WHPX backend");
        let mem = GuestMemory::with_mib(4).expect("4 MiB guest RAM");
        let mut vm = backend.create_vm(VmHvConfig::default()).expect("create xAPIC VM");
        vm.map_ram(&mem, true).expect("map RAM");
        let mut vcpu = vm.create_vcpu(0).expect("create vCPU 0");

        let lapic_blob = vcpu.get_lapic_state().expect("get_lapic_state");
        assert!(!lapic_blob.is_empty(), "xAPIC state blob must be non-empty");
        vcpu.set_lapic_state(&lapic_blob).expect("set_lapic_state");

        // Setup 64-bit Long Mode + simple `hlt` loop so xAPIC parks vCPU at 0% host CPU.
        mem.write_u64(layout::GDT_ADDR, 0).unwrap();
        mem.write_u64(layout::GDT_ADDR + 8, 0x00AF_9B00_0000_FFFF).unwrap();
        mem.write_u64(layout::GDT_ADDR + 16, 0x00CF_9300_0000_FFFF).unwrap();
        mem.write_u64(layout::PML4_ADDR, layout::PDPT_ADDR | 0x03).unwrap();
        mem.write_u64(layout::PDPT_ADDR, layout::PD_BASE_ADDR | 0x03).unwrap();
        for j in 0..512u64 {
            mem.write_u64(layout::PD_BASE_ADDR + j * 8, (j << 21) | 0x83).unwrap();
        }
        mem.write_slice(layout::HIGH_MEM_START, &[0xF4, 0xEB, 0xFD]).unwrap(); // hlt; jmp -3

        vcpu.set_sregs(&SpecialRegs {
            cs: SegmentReg::code64(0x08),
            ds: SegmentReg::data64(0x10),
            es: SegmentReg::data64(0x10),
            fs: SegmentReg::data64(0x10),
            gs: SegmentReg::data64(0x10),
            ss: SegmentReg::data64(0x10),
            tr: SegmentReg::tss64(0x18, 0),
            ldtr: SegmentReg::unusable(),
            gdtr: TableReg {
                base: layout::GDT_ADDR,
                limit: 23,
            },
            idtr: TableReg { base: 0, limit: 0 },
            cr0: 0x8005_0033,
            cr2: 0,
            cr3: layout::PML4_ADDR,
            cr4: 0x0000_0020,
            cr8: 0,
            efer: 0x0000_0500,
            apic_base: layout::LAPIC_ADDR | 0x900,
        })
        .unwrap();
        vcpu.set_regs(&StandardRegs {
            rip: layout::HIGH_MEM_START,
            rsp: layout::BOOT_STACK_TOP,
            rflags: 0x2,
            ..Default::default()
        })
        .unwrap();

        let ctrl = vm.control_handle();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            ctrl.cancel_vcpu(0).expect("cancel_vcpu");
        });

        let mut io = TestIo {
            serial: Vec::new(),
            mmio_written: 0,
            mmio_read_val: 0,
        };
        let exit = vcpu.run_once(&mut io).expect("run_once");
        cancel_thread.join().unwrap();
        assert_eq!(exit, VcpuExit::Canceled);
    }

    #[test]
    fn whpx_capabilities_report_hypervisor_and_dirty_tracking() {
        if !crate::hypervisor_tests_enabled() {
            return;
        }
        let backend = WhpxBackend::new().expect("WHPX backend");
        let caps = backend.capabilities().expect("capabilities");
        assert!(caps.hypervisor_present);
        assert!(caps.local_apic_emulation);
        assert!(caps.dirty_page_tracking);
        assert!(caps.processor_clock_hz > 0);
    }

    #[test]
    fn whpx_smp_multi_vcpu_per_core_cpuid_apic_ids_are_distinct() {
        let _lock = SINGLE_PROCESS_WHPX_LOCK.lock().unwrap();
        if !crate::hypervisor_tests_enabled() {
            return;
        }
        let backend = WhpxBackend::new().expect("WHPX backend");
        let mem = GuestMemory::with_mib(4).expect("4 MiB guest RAM");
        // Use enable_local_apic: false so AP vCPU 1 executes immediately without Wait-For-SIPI.
        let mut vm = backend
            .create_vm(VmHvConfig {
                vcpu_count: 2,
                enable_local_apic: false,
                track_dirty_pages: true,
                intercept_cpuid: false,
            })
            .expect("create 2-vCPU SMP VM");
        vm.map_ram(&mem, true).expect("map RAM");
        let mut vp0 = vm.create_vcpu(0).expect("vCPU 0");
        let mut vp1 = vm.create_vcpu(1).expect("vCPU 1");
        assert_eq!(vp0.index(), 0);
        assert_eq!(vp1.index(), 1);
        // Out-of-bounds vCPU index must be rejected cleanly
        assert!(vm.create_vcpu(2).is_err());

        // Setup 64-bit Long Mode + `mov eax, 1; cpuid; hlt`
        mem.write_u64(layout::GDT_ADDR, 0).unwrap();
        mem.write_u64(layout::GDT_ADDR + 8, 0x00AF_9B00_0000_FFFF).unwrap();
        mem.write_u64(layout::GDT_ADDR + 16, 0x00CF_9300_0000_FFFF).unwrap();
        mem.write_u64(layout::PML4_ADDR, layout::PDPT_ADDR | 0x03).unwrap();
        mem.write_u64(layout::PDPT_ADDR, layout::PD_BASE_ADDR | 0x03).unwrap();
        for j in 0..512u64 {
            mem.write_u64(layout::PD_BASE_ADDR + j * 8, (j << 21) | 0x83).unwrap();
        }
        // mov eax, 1; cpuid; out 0x3F8, al; hlt (stop cleanly after CPUID!)
        let code: &[u8] = &[0xB8, 0x01, 0x00, 0x00, 0x00, 0x0F, 0xA2, 0xF4];
        mem.write_slice(layout::HIGH_MEM_START, code).unwrap();

        let sregs = SpecialRegs {
            cs: SegmentReg::code64(0x08),
            ds: SegmentReg::data64(0x10),
            es: SegmentReg::data64(0x10),
            fs: SegmentReg::data64(0x10),
            gs: SegmentReg::data64(0x10),
            ss: SegmentReg::data64(0x10),
            tr: SegmentReg::tss64(0x18, 0),
            ldtr: SegmentReg::unusable(),
            gdtr: TableReg { base: layout::GDT_ADDR, limit: 23 },
            idtr: TableReg { base: 0, limit: 0 },
            cr0: 0x8005_0033,
            cr2: 0,
            cr3: layout::PML4_ADDR,
            cr4: 0x0000_0020,
            cr8: 0,
            efer: 0x0000_0500,
            apic_base: layout::LAPIC_ADDR | 0x900,
        };
        let regs = StandardRegs {
            rip: layout::HIGH_MEM_START,
            rsp: layout::BOOT_STACK_TOP,
            rflags: 0x2,
            ..Default::default()
        };

        // Run CPUID(1) on vp0 and verify APIC ID = 0 and logical CPUs = 2
        vp0.set_sregs(&sregs).unwrap();
        vp0.set_regs(&regs).unwrap();
        let mut io = TestIo { serial: Vec::new(), mmio_written: 0, mmio_read_val: 0 };
        let exit0 = vp0.run_once(&mut io).unwrap();
        assert_eq!(exit0, VcpuExit::Continue); // CPUID exit handled
        let r0 = vp0.get_regs().unwrap();
        assert_eq!((r0.rbx >> 24) & 0xFF, 0, "vCPU 0 APIC ID must be 0");
        assert_eq!((r0.rbx >> 16) & 0xFF, 2, "vCPU 0 logical count must be 2");

        // Run CPUID(1) on vp1 and verify APIC ID = 1 and logical CPUs = 2
        vp1.set_sregs(&sregs).unwrap();
        vp1.set_regs(&regs).unwrap();
        let exit1 = vp1.run_once(&mut io).unwrap();
        assert_eq!(exit1, VcpuExit::Continue);
        let r1 = vp1.get_regs().unwrap();
        assert_eq!((r1.rbx >> 24) & 0xFF, 1, "vCPU 1 APIC ID must be 1");
        assert_eq!((r1.rbx >> 16) & 0xFF, 2, "vCPU 1 logical count must be 2");
    }

    #[test]
    fn whpx_xsave_state_roundtrip_succeeds() {
        let _lock = SINGLE_PROCESS_WHPX_LOCK.lock().unwrap();
        if !crate::hypervisor_tests_enabled() {
            return;
        }
        let backend = WhpxBackend::new().expect("WHPX backend");
        let mem = GuestMemory::with_mib(2).unwrap();
        let mut vm = backend.create_vm(VmHvConfig::default()).unwrap();
        vm.map_ram(&mem, false).unwrap();
        let vcpu = vm.create_vcpu(0).unwrap();
        let xsave = vcpu.get_xsave_state().expect("get_xsave_state");
        vcpu.set_xsave_state(&xsave).expect("set_xsave_state");
    }

    #[test]
    fn sanitized_cpuid_leaf1_masks_vmx_and_x2apic_and_sets_hypervisor_bit() {
        let (_, ebx, ecx, edx) = sanitized_cpuid_leaf1(true, 4, 3);
        assert_eq!((ebx >> 24) & 0xFF, 3);
        assert_eq!((ebx >> 16) & 0xFF, 4);
        assert_eq!(ecx & (1 << 5), 0, "VMX cleared");
        assert_eq!(ecx & (1 << 21), 0, "x2APIC cleared in XApic mode");
        assert_ne!(ecx & (1 << 31), 0, "Hypervisor bit set");
        assert_ne!(edx & (1 << 9), 0, "APIC bit set");
        assert_ne!(edx & (1 << 28), 0, "HTT bit set for SMP");
    }
}
