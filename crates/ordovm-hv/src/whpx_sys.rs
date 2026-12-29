//! Pure-Rust, zero-dependency FFI definitions and dynamic loader for
//! `WinHvPlatform.dll` and `WinHvEmulation.dll`.
//!
//! All struct layouts, enum discriminants, and bitfield offsets match Microsoft's
//! official `WinHvPlatformDefs.h` / `WinHvEmulation.h` ABI (verified with compile-time
//! `size_of` assertions).

#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals, dead_code)]

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

pub type HRESULT = i32;
pub type BOOL = i32;
pub type WHV_PARTITION_HANDLE = isize;
pub type WHV_EMULATOR_HANDLE = *mut c_void;

pub const S_OK: HRESULT = 0;

// --- Capability Codes ---
pub const WHvCapabilityCodeHypervisorPresent: i32 = 0;
pub const WHvCapabilityCodeFeatures: i32 = 1;
pub const WHvCapabilityCodeExtendedVmExits: i32 = 2;
pub const WHvCapabilityCodeProcessorClockFrequency: i32 = 4100;
pub const WHvCapabilityCodeInterruptClockFrequency: i32 = 4101;

// --- Partition Property Codes ---
pub const WHvPartitionPropertyCodeExtendedVmExits: i32 = 1;
pub const WHvPartitionPropertyCodeExceptionExitBitmap: i32 = 2;
pub const WHvPartitionPropertyCodeCpuidExitList: i32 = 4099;
pub const WHvPartitionPropertyCodeCpuidResultList: i32 = 4100;
pub const WHvPartitionPropertyCodeLocalApicEmulationMode: i32 = 4101;
pub const WHvPartitionPropertyCodeUnimplementedMsrAction: i32 = 4112;
pub const WHvPartitionPropertyCodeProcessorCount: i32 = 8191;

// --- Local APIC Emulation Modes ---
pub const WHvX64LocalApicEmulationModeNone: i32 = 0;
pub const WHvX64LocalApicEmulationModeXApic: i32 = 1;
pub const WHvX64LocalApicEmulationModeX2Apic: i32 = 2;

// --- MSR Actions ---
pub const WHvMsrActionArchitectureDefault: i32 = 0;
pub const WHvMsrActionIgnoreWriteReadZero: i32 = 1;
pub const WHvMsrActionExit: i32 = 2;

// --- Map GPA Range Flags ---
pub const WHvMapGpaRangeFlagNone: i32 = 0;
pub const WHvMapGpaRangeFlagRead: i32 = 1;
pub const WHvMapGpaRangeFlagWrite: i32 = 2;
pub const WHvMapGpaRangeFlagExecute: i32 = 4;
pub const WHvMapGpaRangeFlagTrackDirtyPages: i32 = 8;

// --- Counter Sets ---
pub const WHvPartitionCounterSetMemory: i32 = 0;
pub const WHvProcessorCounterSetRuntime: i32 = 0;
pub const WHvProcessorCounterSetIntercepts: i32 = 1;

// --- Interrupt Constants ---
pub const WHvX64InterruptTypeFixed: u64 = 0;
pub const WHvX64InterruptTypeLowestPriority: u64 = 1;
pub const WHvX64InterruptDestinationModePhysical: u64 = 0;
pub const WHvX64InterruptDestinationModeLogical: u64 = 1;
pub const WHvX64InterruptTriggerModeEdge: u64 = 0;
pub const WHvX64InterruptTriggerModeLevel: u64 = 1;

// --- VP Exit Reasons ---
pub const WHvRunVpExitReasonNone: i32 = 0;
pub const WHvRunVpExitReasonMemoryAccess: i32 = 1;
pub const WHvRunVpExitReasonX64IoPortAccess: i32 = 2;
pub const WHvRunVpExitReasonUnrecoverableException: i32 = 4;
pub const WHvRunVpExitReasonInvalidVpRegisterValue: i32 = 5;
pub const WHvRunVpExitReasonUnsupportedFeature: i32 = 6;
pub const WHvRunVpExitReasonX64InterruptWindow: i32 = 7;
pub const WHvRunVpExitReasonX64Halt: i32 = 8;
pub const WHvRunVpExitReasonX64ApicEoi: i32 = 9;
pub const WHvRunVpExitReasonX64MsrAccess: i32 = 4096;
pub const WHvRunVpExitReasonX64Cpuid: i32 = 4097;
pub const WHvRunVpExitReasonException: i32 = 4098;
pub const WHvRunVpExitReasonX64Rdtsc: i32 = 4099;
pub const WHvRunVpExitReasonHypercall: i32 = 4101;
pub const WHvRunVpExitReasonCanceled: i32 = 8193;

// --- Register Names ---
pub const WHvX64RegisterRax: i32 = 0;
pub const WHvX64RegisterRcx: i32 = 1;
pub const WHvX64RegisterRdx: i32 = 2;
pub const WHvX64RegisterRbx: i32 = 3;
pub const WHvX64RegisterRsp: i32 = 4;
pub const WHvX64RegisterRbp: i32 = 5;
pub const WHvX64RegisterRsi: i32 = 6;
pub const WHvX64RegisterRdi: i32 = 7;
pub const WHvX64RegisterR8: i32 = 8;
pub const WHvX64RegisterR9: i32 = 9;
pub const WHvX64RegisterR10: i32 = 10;
pub const WHvX64RegisterR11: i32 = 11;
pub const WHvX64RegisterR12: i32 = 12;
pub const WHvX64RegisterR13: i32 = 13;
pub const WHvX64RegisterR14: i32 = 14;
pub const WHvX64RegisterR15: i32 = 15;
pub const WHvX64RegisterRip: i32 = 16;
pub const WHvX64RegisterRflags: i32 = 17;

pub const WHvX64RegisterEs: i32 = 18;
pub const WHvX64RegisterCs: i32 = 19;
pub const WHvX64RegisterSs: i32 = 20;
pub const WHvX64RegisterDs: i32 = 21;
pub const WHvX64RegisterFs: i32 = 22;
pub const WHvX64RegisterGs: i32 = 23;
pub const WHvX64RegisterLdtr: i32 = 24;
pub const WHvX64RegisterTr: i32 = 25;
pub const WHvX64RegisterIdtr: i32 = 26;
pub const WHvX64RegisterGdtr: i32 = 27;

pub const WHvX64RegisterCr0: i32 = 28;
pub const WHvX64RegisterCr2: i32 = 29;
pub const WHvX64RegisterCr3: i32 = 30;
pub const WHvX64RegisterCr4: i32 = 31;
pub const WHvX64RegisterCr8: i32 = 32;
pub const WHvX64RegisterXCr0: i32 = 0x0000_0027;

pub const WHvX64RegisterTsc: i32 = 8192;
pub const WHvX64RegisterEfer: i32 = 8193;
pub const WHvX64RegisterKernelGsBase: i32 = 8194;
pub const WHvX64RegisterApicBase: i32 = 8195;
pub const WHvX64RegisterPat: i32 = 8196;
pub const WHvX64RegisterSysenterCs: i32 = 8197;
pub const WHvX64RegisterSysenterEip: i32 = 8198;
pub const WHvX64RegisterSysenterEsp: i32 = 8199;
pub const WHvX64RegisterStar: i32 = 8200;
pub const WHvX64RegisterLstar: i32 = 8201;
pub const WHvX64RegisterCstar: i32 = 8202;
pub const WHvX64RegisterSfmask: i32 = 8203;
pub const WHvX64RegisterInitialApicId: i32 = 8204;

// --- Internal / Interrupt Pseudo-Registers ---
pub const WHvRegisterPendingInterruption: i32 = 0x8000_0000u32 as i32;
pub const WHvRegisterInterruptState: i32 = 0x8000_0001u32 as i32;
pub const WHvRegisterInternalActivityState: i32 = 0x8000_0005u32 as i32;

// --- ABI Structs ---

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_UINT128 {
    pub Low64: u64,
    pub High64: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_X64_SEGMENT_REGISTER {
    pub Base: u64,
    pub Limit: u32,
    pub Selector: u16,
    pub Attributes: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_X64_TABLE_REGISTER {
    pub Pad: [u16; 3],
    pub Limit: u16,
    pub Base: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union WHV_REGISTER_VALUE {
    pub Reg128: WHV_UINT128,
    pub Reg64: u64,
    pub Reg32: u32,
    pub Reg16: u16,
    pub Reg8: u8,
    pub Segment: WHV_X64_SEGMENT_REGISTER,
    pub Table: WHV_X64_TABLE_REGISTER,
}

impl Default for WHV_REGISTER_VALUE {
    fn default() -> Self {
        Self { Reg128: WHV_UINT128::default() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_VP_EXIT_CONTEXT {
    pub ExecutionState: u16,
    /// Bits 0..3: InstructionLength, Bits 4..7: Cr8
    pub InstructionLengthAndCr8: u8,
    pub Reserved: u8,
    pub Reserved2: u32,
    pub Cs: WHV_X64_SEGMENT_REGISTER,
    pub Rip: u64,
    pub Rflags: u64,
}

impl WHV_VP_EXIT_CONTEXT {
    #[inline]
    pub const fn instruction_length(&self) -> u64 {
        (self.InstructionLengthAndCr8 & 0x0F) as u64
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_MEMORY_ACCESS_CONTEXT {
    pub InstructionByteCount: u8,
    pub Reserved: [u8; 3],
    pub InstructionBytes: [u8; 16],
    /// Bits 0..1: AccessType (0=Read, 1=Write, 2=Exec), Bit 2: GpaUnmapped, Bit 3: GvaValid
    pub AccessInfo: u32,
    pub Gpa: u64,
    pub Gva: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_X64_IO_PORT_ACCESS_CONTEXT {
    pub InstructionByteCount: u8,
    pub Reserved: [u8; 3],
    pub InstructionBytes: [u8; 16],
    /// Bit 0: IsWrite, Bits 1..3: AccessSize, Bit 4: StringOp, Bit 5: RepPrefix
    pub AccessInfo: u32,
    pub PortNumber: u16,
    pub Reserved2: [u16; 3],
    pub Rax: u64,
    pub Rcx: u64,
    pub Rsi: u64,
    pub Rdi: u64,
    pub Ds: WHV_X64_SEGMENT_REGISTER,
    pub Es: WHV_X64_SEGMENT_REGISTER,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_X64_MSR_ACCESS_CONTEXT {
    /// Bit 0: IsWrite
    pub AccessInfo: u32,
    pub MsrNumber: u32,
    pub Rax: u64,
    pub Rdx: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_X64_CPUID_ACCESS_CONTEXT {
    pub Rax: u64,
    pub Rcx: u64,
    pub Rdx: u64,
    pub Rbx: u64,
    pub DefaultResultRax: u64,
    pub DefaultResultRcx: u64,
    pub DefaultResultRdx: u64,
    pub DefaultResultRbx: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_VP_EXCEPTION_CONTEXT {
    pub InstructionByteCount: u8,
    pub Reserved: [u8; 3],
    pub InstructionBytes: [u8; 16],
    pub ExceptionInfo: u32,
    pub ExceptionType: u8,
    pub Reserved2: [u8; 3],
    pub ErrorCode: u32,
    pub ExceptionParameter: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_X64_APIC_EOI_CONTEXT {
    pub InterruptVector: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_HYPERCALL_CONTEXT {
    pub Rax: u64,
    pub Rbx: u64,
    pub Rcx: u64,
    pub Rdx: u64,
    pub R8: u64,
    pub Rsi: u64,
    pub Rdi: u64,
    pub Reserved0: u64,
    pub XmmRegisters: [WHV_UINT128; 6],
    pub Reserved1: [u64; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union WHV_RUN_VP_EXIT_CONTEXT_UNION {
    pub MemoryAccess: WHV_MEMORY_ACCESS_CONTEXT,
    pub IoPortAccess: WHV_X64_IO_PORT_ACCESS_CONTEXT,
    pub MsrAccess: WHV_X64_MSR_ACCESS_CONTEXT,
    pub CpuidAccess: WHV_X64_CPUID_ACCESS_CONTEXT,
    pub VpException: WHV_VP_EXCEPTION_CONTEXT,
    pub ApicEoi: WHV_X64_APIC_EOI_CONTEXT,
    pub Hypercall: WHV_HYPERCALL_CONTEXT,
    pub Raw: [u8; 176],
}

impl Default for WHV_RUN_VP_EXIT_CONTEXT_UNION {
    fn default() -> Self {
        Self { Raw: [0u8; 176] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_RUN_VP_EXIT_CONTEXT {
    pub ExitReason: i32,
    pub Reserved: u32,
    pub VpContext: WHV_VP_EXIT_CONTEXT,
    pub u: WHV_RUN_VP_EXIT_CONTEXT_UNION,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_X64_CPUID_RESULT {
    pub Function: u32,
    pub Reserved: [u32; 3],
    pub Eax: u32,
    pub Ebx: u32,
    pub Ecx: u32,
    pub Edx: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_INTERRUPT_CONTROL {
    /// Bits 0..7: Type, Bits 8..11: DestinationMode, Bits 12..15: TriggerMode
    pub Control: u64,
    pub Destination: u32,
    pub Vector: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_TRANSLATE_GVA_RESULT {
    pub ResultCode: i32,
    pub Reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_PARTITION_MEMORY_COUNTERS {
    pub Mapped4KPageCount: u64,
    pub Mapped2MPageCount: u64,
    pub Mapped1GPageCount: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_PROCESSOR_RUNTIME_COUNTERS {
    pub TotalRuntime100ns: u64,
    pub HypervisorRuntime100ns: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_PROCESSOR_INTERCEPT_COUNTER {
    pub Count: u64,
    pub Time100ns: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_PROCESSOR_INTERCEPT_COUNTERS {
    pub PageInvalidations: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub ControlRegisterAccesses: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub IoInstructions: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub HaltInstructions: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub CpuidInstructions: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub MsrAccesses: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub OtherIntercepts: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub PendingInterrupts: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub EmulatedInstructions: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub DebugRegisterAccesses: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub PageFaultIntercepts: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub NestedPageFaultIntercepts: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub Hypercalls: WHV_PROCESSOR_INTERCEPT_COUNTER,
    pub RdpmcInstructions: WHV_PROCESSOR_INTERCEPT_COUNTER,
}

// --- WinHvEmulation.dll Structs ---

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_EMULATOR_IO_ACCESS_INFO {
    pub Direction: u8,
    pub Port: u16,
    pub AccessSize: u16,
    pub Data: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WHV_EMULATOR_MEMORY_ACCESS_INFO {
    pub GpaAddress: u64,
    pub Direction: u8,
    pub AccessSize: u8,
    pub Data: [u8; 8],
}

pub type WHV_EMULATOR_IO_PORT_CALLBACK = Option<
    unsafe extern "system" fn(
        context: *mut c_void,
        io_access: *mut WHV_EMULATOR_IO_ACCESS_INFO,
    ) -> HRESULT,
>;

pub type WHV_EMULATOR_MEMORY_CALLBACK = Option<
    unsafe extern "system" fn(
        context: *mut c_void,
        memory_access: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
    ) -> HRESULT,
>;

pub type WHV_EMULATOR_GET_REGISTERS_CALLBACK = Option<
    unsafe extern "system" fn(
        context: *mut c_void,
        register_names: *const i32,
        register_count: u32,
        register_values: *mut WHV_REGISTER_VALUE,
    ) -> HRESULT,
>;

pub type WHV_EMULATOR_SET_REGISTERS_CALLBACK = Option<
    unsafe extern "system" fn(
        context: *mut c_void,
        register_names: *const i32,
        register_count: u32,
        register_values: *const WHV_REGISTER_VALUE,
    ) -> HRESULT,
>;

pub type WHV_EMULATOR_TRANSLATE_GVA_PAGE_CALLBACK = Option<
    unsafe extern "system" fn(
        context: *mut c_void,
        gva: u64,
        translate_flags: i32,
        translation_result: *mut i32,
        gpa: *mut u64,
    ) -> HRESULT,
>;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WHV_EMULATOR_CALLBACKS {
    pub Size: u32,
    pub Reserved: u32,
    pub WHvEmulatorIoPortCallback: WHV_EMULATOR_IO_PORT_CALLBACK,
    pub WHvEmulatorMemoryCallback: WHV_EMULATOR_MEMORY_CALLBACK,
    pub WHvEmulatorGetVirtualProcessorRegisters: WHV_EMULATOR_GET_REGISTERS_CALLBACK,
    pub WHvEmulatorSetVirtualProcessorRegisters: WHV_EMULATOR_SET_REGISTERS_CALLBACK,
    pub WHvEmulatorTranslateGvaPage: WHV_EMULATOR_TRANSLATE_GVA_PAGE_CALLBACK,
}

// Compile-time ABI layout verification against WinHvPlatformDefs.h / WinHvEmulation.h.
const _: () = {
    assert!(std::mem::size_of::<WHV_X64_SEGMENT_REGISTER>() == 16);
    assert!(std::mem::size_of::<WHV_X64_TABLE_REGISTER>() == 16);
    assert!(std::mem::size_of::<WHV_REGISTER_VALUE>() == 16);
    assert!(std::mem::size_of::<WHV_VP_EXIT_CONTEXT>() == 40);
    assert!(std::mem::size_of::<WHV_MEMORY_ACCESS_CONTEXT>() == 40);
    assert!(std::mem::size_of::<WHV_X64_IO_PORT_ACCESS_CONTEXT>() == 96);
    assert!(std::mem::size_of::<WHV_RUN_VP_EXIT_CONTEXT>() == 224);
    assert!(std::mem::size_of::<WHV_INTERRUPT_CONTROL>() == 16);
    assert!(std::mem::size_of::<WHV_EMULATOR_CALLBACKS>() == 48);
    assert!(std::mem::size_of::<WHV_EMULATOR_IO_ACCESS_INFO>() == 12);
    assert!(std::mem::size_of::<WHV_EMULATOR_MEMORY_ACCESS_INFO>() == 24);
};

// --- Dynamic DLL Function Table ---

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryA(lp_lib_file_name: *const u8) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
}

pub struct WhpxApi {
    pub WHvGetCapability: unsafe extern "system" fn(i32, *mut c_void, u32, *mut u32) -> HRESULT,
    pub WHvCreatePartition: unsafe extern "system" fn(*mut WHV_PARTITION_HANDLE) -> HRESULT,
    pub WHvSetupPartition: unsafe extern "system" fn(WHV_PARTITION_HANDLE) -> HRESULT,
    pub WHvDeletePartition: unsafe extern "system" fn(WHV_PARTITION_HANDLE) -> HRESULT,
    pub WHvSetPartitionProperty:
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, i32, *const c_void, u32) -> HRESULT,
    pub WHvMapGpaRange:
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, *const c_void, u64, u64, i32) -> HRESULT,
    pub WHvUnmapGpaRange: unsafe extern "system" fn(WHV_PARTITION_HANDLE, u64, u64) -> HRESULT,
    pub WHvQueryGpaRangeDirtyBitmap:
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, u64, u64, *mut u64, u32) -> HRESULT,
    pub WHvCreateVirtualProcessor:
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, u32) -> HRESULT,
    pub WHvDeleteVirtualProcessor: unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32) -> HRESULT,
    pub WHvRunVirtualProcessor:
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, *mut c_void, u32) -> HRESULT,
    pub WHvCancelRunVirtualProcessor:
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, u32) -> HRESULT,
    pub WHvGetVirtualProcessorRegisters: unsafe extern "system" fn(
        WHV_PARTITION_HANDLE,
        u32,
        *const i32,
        u32,
        *mut WHV_REGISTER_VALUE,
    ) -> HRESULT,
    pub WHvSetVirtualProcessorRegisters: unsafe extern "system" fn(
        WHV_PARTITION_HANDLE,
        u32,
        *const i32,
        u32,
        *const WHV_REGISTER_VALUE,
    ) -> HRESULT,
    pub WHvTranslateGva: unsafe extern "system" fn(
        WHV_PARTITION_HANDLE,
        u32,
        u64,
        i32,
        *mut WHV_TRANSLATE_GVA_RESULT,
        *mut u64,
    ) -> HRESULT,
    pub WHvRequestInterrupt:
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, *const WHV_INTERRUPT_CONTROL, u32) -> HRESULT,
    pub WHvGetVirtualProcessorInterruptControllerState2: Option<
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, *mut c_void, u32, *mut u32) -> HRESULT,
    >,
    pub WHvSetVirtualProcessorInterruptControllerState2: Option<
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, *const c_void, u32) -> HRESULT,
    >,
    pub WHvGetVirtualProcessorXsaveState: Option<
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, *mut c_void, u32, *mut u32) -> HRESULT,
    >,
    pub WHvSetVirtualProcessorXsaveState: Option<
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, *const c_void, u32) -> HRESULT,
    >,
    pub WHvGetPartitionCounters:
        unsafe extern "system" fn(WHV_PARTITION_HANDLE, i32, *mut c_void, u32, *mut u32) -> HRESULT,
    pub WHvGetVirtualProcessorCounters: unsafe extern "system" fn(
        WHV_PARTITION_HANDLE,
        u32,
        i32,
        *mut c_void,
        u32,
        *mut u32,
    ) -> HRESULT,

    // WinHvEmulation.dll
    pub WHvEmulatorCreateEmulator:
        unsafe extern "system" fn(*const WHV_EMULATOR_CALLBACKS, *mut WHV_EMULATOR_HANDLE) -> HRESULT,
    pub WHvEmulatorDestroyEmulator: unsafe extern "system" fn(WHV_EMULATOR_HANDLE) -> HRESULT,
    pub WHvEmulatorTryIoEmulation: unsafe extern "system" fn(
        WHV_EMULATOR_HANDLE,
        *mut c_void,
        *const WHV_VP_EXIT_CONTEXT,
        *const WHV_X64_IO_PORT_ACCESS_CONTEXT,
        *mut u32,
    ) -> HRESULT,
    pub WHvEmulatorTryMmioEmulation: unsafe extern "system" fn(
        WHV_EMULATOR_HANDLE,
        *mut c_void,
        *const WHV_VP_EXIT_CONTEXT,
        *const WHV_MEMORY_ACCESS_CONTEXT,
        *mut u32,
    ) -> HRESULT,
}

// SAFETY: Function pointers loaded from system DLLs are immutable for the process lifetime.
unsafe impl Send for WhpxApi {}
unsafe impl Sync for WhpxApi {}

static WHPX_API: OnceLock<Result<WhpxApi, String>> = OnceLock::new();

unsafe fn load_sym<T>(module: *mut c_void, name: &CStr) -> Result<T, String> {
    let ptr = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
    if ptr.is_null() {
        return Err(format!("missing symbol {}", name.to_string_lossy()));
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

unsafe fn load_opt_sym<T>(module: *mut c_void, name: &CStr) -> Option<T> {
    let ptr = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
}

pub fn api() -> Result<&'static WhpxApi, String> {
    WHPX_API
        .get_or_init(|| unsafe {
            let plat = LoadLibraryA(c"WinHvPlatform.dll".as_ptr().cast());
            if plat.is_null() {
                return Err(
                    "WinHvPlatform.dll could not be loaded (enable Windows Hypervisor Platform)"
                        .into(),
                );
            }
            let emu = LoadLibraryA(c"WinHvEmulation.dll".as_ptr().cast());
            if emu.is_null() {
                return Err("WinHvEmulation.dll could not be loaded".into());
            }

            Ok(WhpxApi {
                WHvGetCapability: load_sym(plat, c"WHvGetCapability")?,
                WHvCreatePartition: load_sym(plat, c"WHvCreatePartition")?,
                WHvSetupPartition: load_sym(plat, c"WHvSetupPartition")?,
                WHvDeletePartition: load_sym(plat, c"WHvDeletePartition")?,
                WHvSetPartitionProperty: load_sym(plat, c"WHvSetPartitionProperty")?,
                WHvMapGpaRange: load_sym(plat, c"WHvMapGpaRange")?,
                WHvUnmapGpaRange: load_sym(plat, c"WHvUnmapGpaRange")?,
                WHvQueryGpaRangeDirtyBitmap: load_sym(plat, c"WHvQueryGpaRangeDirtyBitmap")?,
                WHvCreateVirtualProcessor: load_sym(plat, c"WHvCreateVirtualProcessor")?,
                WHvDeleteVirtualProcessor: load_sym(plat, c"WHvDeleteVirtualProcessor")?,
                WHvRunVirtualProcessor: load_sym(plat, c"WHvRunVirtualProcessor")?,
                WHvCancelRunVirtualProcessor: load_sym(plat, c"WHvCancelRunVirtualProcessor")?,
                WHvGetVirtualProcessorRegisters: load_sym(
                    plat,
                    c"WHvGetVirtualProcessorRegisters",
                )?,
                WHvSetVirtualProcessorRegisters: load_sym(
                    plat,
                    c"WHvSetVirtualProcessorRegisters",
                )?,
                WHvTranslateGva: load_sym(plat, c"WHvTranslateGva")?,
                WHvRequestInterrupt: load_sym(plat, c"WHvRequestInterrupt")?,
                WHvGetVirtualProcessorInterruptControllerState2: load_opt_sym(
                    plat,
                    c"WHvGetVirtualProcessorInterruptControllerState2",
                ),
                WHvSetVirtualProcessorInterruptControllerState2: load_opt_sym(
                    plat,
                    c"WHvSetVirtualProcessorInterruptControllerState2",
                ),
                WHvGetVirtualProcessorXsaveState: load_opt_sym(
                    plat,
                    c"WHvGetVirtualProcessorXsaveState",
                ),
                WHvSetVirtualProcessorXsaveState: load_opt_sym(
                    plat,
                    c"WHvSetVirtualProcessorXsaveState",
                ),
                WHvGetPartitionCounters: load_sym(plat, c"WHvGetPartitionCounters")?,
                WHvGetVirtualProcessorCounters: load_sym(plat, c"WHvGetVirtualProcessorCounters")?,
                WHvEmulatorCreateEmulator: load_sym(emu, c"WHvEmulatorCreateEmulator")?,
                WHvEmulatorDestroyEmulator: load_sym(emu, c"WHvEmulatorDestroyEmulator")?,
                WHvEmulatorTryIoEmulation: load_sym(emu, c"WHvEmulatorTryIoEmulation")?,
                WHvEmulatorTryMmioEmulation: load_sym(emu, c"WHvEmulatorTryMmioEmulation")?,
            })
        })
        .as_ref()
        .map_err(|e| e.clone())
}
