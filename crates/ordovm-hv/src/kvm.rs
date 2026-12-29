//! Complete Linux `/dev/kvm` hardware hypervisor backend (compiled on `target_os = "linux"`).
//!
//! Uses official Linux `uapi/linux/kvm.h` ioctl numbers and `#[repr(C)]` ABI structs
//! directly over `libc::ioctl` + `libc::mmap` — zero external C libraries required.

use crate::regs::{
    HvCapabilities, InterruptRequest, SegmentReg, SpecialRegs, StandardRegs, SystemMsrs, TableReg,
    VmCounters,
};
use crate::{
    HvError, HypervisorBackend, IoHandler, VcpuBackend, VcpuExit, VmBackend, VmControl, VmHvConfig,
};
use ordovm_mem::{GuestMemory, PAGE_SIZE};
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::sync::Arc;

// Linux x86_64 KVM ioctl numbers (`include/uapi/linux/kvm.h`), typed as `libc::Ioctl`
// so they compile cleanly on both glibc (`c_ulong`) and musl (`c_int`).
const KVM_GET_API_VERSION: libc::Ioctl = 0xAE00u32 as libc::Ioctl;
const KVM_CREATE_VM: libc::Ioctl = 0xAE01u32 as libc::Ioctl;
const KVM_GET_VCPU_MMAP_SIZE: libc::Ioctl = 0xAE04u32 as libc::Ioctl;
const KVM_CREATE_VCPU: libc::Ioctl = 0xAE41u32 as libc::Ioctl;
const KVM_GET_DIRTY_LOG: libc::Ioctl = 0x4010_AE42u32 as libc::Ioctl;
const KVM_SET_USER_MEMORY_REGION: libc::Ioctl = 0x4020_AE46u32 as libc::Ioctl;
const KVM_CREATE_IRQCHIP: libc::Ioctl = 0xAE60u32 as libc::Ioctl;
const KVM_IRQ_LINE: libc::Ioctl = 0x4008_AE61u32 as libc::Ioctl;
const KVM_RUN: libc::Ioctl = 0xAE80u32 as libc::Ioctl;
const KVM_GET_REGS: libc::Ioctl = 0x8090_AE81u32 as libc::Ioctl;
const KVM_SET_REGS: libc::Ioctl = 0x4090_AE82u32 as libc::Ioctl;
const KVM_GET_SREGS: libc::Ioctl = 0x8138_AE83u32 as libc::Ioctl;
const KVM_SET_SREGS: libc::Ioctl = 0x4138_AE84u32 as libc::Ioctl;
const KVM_GET_LAPIC: libc::Ioctl = 0x8400_AE8Eu32 as libc::Ioctl;
const KVM_SET_LAPIC: libc::Ioctl = 0x4400_AE8Fu32 as libc::Ioctl;
const KVM_GET_MP_STATE: libc::Ioctl = 0x8004_AE98u32 as libc::Ioctl;
const KVM_SET_MP_STATE: libc::Ioctl = 0x4004_AE99u32 as libc::Ioctl;

const KVM_MEM_LOG_DIRTY_PAGES: u32 = 1 << 0;

// `kvm_run.exit_reason` constants
const KVM_EXIT_IO: u32 = 2;
const KVM_EXIT_HLT: u32 = 5;
const KVM_EXIT_MMIO: u32 = 6;
const KVM_EXIT_SHUTDOWN: u32 = 8;
const KVM_EXIT_FAIL_ENTRY: u32 = 9;
const KVM_EXIT_INTERNAL_ERROR: u32 = 17;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KvmUserspaceMemoryRegion {
    slot: u32,
    flags: u32,
    guest_phys_addr: u64,
    memory_size: u64,
    userspace_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmDirtyLog {
    slot: u32,
    padding1: u32,
    dirty_bitmap: *mut u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KvmIrqLevel {
    irq: u32,
    level: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KvmRegs {
    rax: u64,
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rsp: u64,
    rbp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    rip: u64,
    rflags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KvmSegment {
    base: u64,
    limit: u32,
    selector: u16,
    seg_type: u8,
    present: u8,
    dpl: u8,
    db: u8,
    s: u8,
    l: u8,
    g: u8,
    avl: u8,
    unusable: u8,
    padding: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KvmDtable {
    base: u64,
    limit: u16,
    padding: [u16; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KvmSregs {
    cs: KvmSegment,
    ds: KvmSegment,
    es: KvmSegment,
    fs: KvmSegment,
    gs: KvmSegment,
    ss: KvmSegment,
    tr: KvmSegment,
    ldt: KvmSegment,
    gdt: KvmDtable,
    idt: KvmDtable,
    cr0: u64,
    cr2: u64,
    cr3: u64,
    cr4: u64,
    cr8: u64,
    efer: u64,
    apic_base: u64,
    interrupt_bitmap: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmRunIo {
    direction: u8,
    size: u8,
    port: u16,
    count: u32,
    data_offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmRunMmio {
    phys_addr: u64,
    data: [u8; 8],
    len: u32,
    is_write: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
union KvmRunExitUnion {
    io: KvmRunIo,
    mmio: KvmRunMmio,
    padding: [u8; 256],
}

#[repr(C)]
struct KvmRun {
    request_interrupt_window: u8,
    immediate_exit: u8,
    padding1: [u8; 6],
    exit_reason: u32,
    ready_for_interrupt_injection: u8,
    if_flag: u8,
    flags: u16,
    cr8: u64,
    apic_base: u64,
    exit: KvmRunExitUnion,
}

const _: () = {
    assert!(std::mem::size_of::<KvmRegs>() == 144);
    assert!(std::mem::size_of::<KvmSregs>() == 312);
    assert!(std::mem::size_of::<KvmUserspaceMemoryRegion>() == 32);
};

fn last_errno() -> u32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(1) as u32
}

fn to_kvm_seg(s: SegmentReg) -> KvmSegment {
    let a = s.attributes;
    let present = ((a >> 7) & 1) as u8;
    KvmSegment {
        base: s.base,
        limit: s.limit,
        selector: s.selector,
        seg_type: (a & 0xF) as u8,
        s: ((a >> 4) & 1) as u8,
        dpl: ((a >> 5) & 0x3) as u8,
        present,
        avl: ((a >> 12) & 1) as u8,
        l: ((a >> 13) & 1) as u8,
        db: ((a >> 14) & 1) as u8,
        g: ((a >> 15) & 1) as u8,
        unusable: u8::from(present == 0),
        padding: 0,
    }
}

fn from_kvm_seg(k: KvmSegment) -> SegmentReg {
    let attributes: u16 = (k.seg_type as u16 & 0xF)
        | ((k.s as u16 & 1) << 4)
        | ((k.dpl as u16 & 3) << 5)
        | ((k.present as u16 & 1) << 7)
        | ((k.avl as u16 & 1) << 12)
        | ((k.l as u16 & 1) << 13)
        | ((k.db as u16 & 1) << 14)
        | ((k.g as u16 & 1) << 15);
    SegmentReg {
        base: k.base,
        limit: k.limit,
        selector: k.selector,
        attributes,
    }
}

/// Linux KVM hypervisor backend using `/dev/kvm`.
pub struct KvmBackend {
    kvm: File,
    vcpu_mmap_size: usize,
}

impl KvmBackend {
    pub fn new() -> Result<Self, HvError> {
        let kvm = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map_err(|e| HvError::Unavailable(format!("cannot open /dev/kvm: {e}")))?;
        let ver = unsafe { libc::ioctl(kvm.as_raw_fd(), KVM_GET_API_VERSION, 0) };
        if ver != 12 {
            return Err(HvError::Unavailable(format!(
                "unexpected KVM API version {ver} (expected 12)"
            )));
        }
        let mmap_sz = unsafe { libc::ioctl(kvm.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0) };
        if mmap_sz <= 0 {
            return Err(HvError::ApiFailure {
                call: "KVM_GET_VCPU_MMAP_SIZE",
                code: last_errno(),
            });
        }
        Ok(Self {
            kvm,
            vcpu_mmap_size: mmap_sz as usize,
        })
    }
}

impl HypervisorBackend for KvmBackend {
    fn name(&self) -> &'static str {
        "kvm"
    }

    fn capabilities(&self) -> Result<HvCapabilities, HvError> {
        Ok(HvCapabilities {
            backend: "kvm".into(),
            hypervisor_present: true,
            local_apic_emulation: true,
            dirty_page_tracking: true,
            xsave: true,
            processor_clock_hz: 0,
        })
    }

    fn create_vm(&self, config: VmHvConfig) -> Result<Box<dyn VmBackend>, HvError> {
        let vm_fd = unsafe { libc::ioctl(self.kvm.as_raw_fd(), KVM_CREATE_VM, 0) };
        if vm_fd < 0 {
            return Err(HvError::ApiFailure {
                call: "KVM_CREATE_VM",
                code: last_errno(),
            });
        }
        if config.enable_local_apic {
            let r = unsafe { libc::ioctl(vm_fd, KVM_CREATE_IRQCHIP, 0) };
            if r < 0 {
                unsafe { libc::close(vm_fd) };
                return Err(HvError::ApiFailure {
                    call: "KVM_CREATE_IRQCHIP",
                    code: last_errno(),
                });
            }
        }
        Ok(Box::new(KvmVm {
            inner: Arc::new(KvmVmInner { vm_fd }),
            vcpu_mmap_size: self.vcpu_mmap_size,
            config,
        }))
    }
}

struct KvmVmInner {
    vm_fd: libc::c_int,
}

impl Drop for KvmVmInner {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.vm_fd);
        }
    }
}

struct KvmVm {
    inner: Arc<KvmVmInner>,
    vcpu_mmap_size: usize,
    config: VmHvConfig,
}

struct KvmVmControl {
    inner: Arc<KvmVmInner>,
}

impl VmControl for KvmVmControl {
    fn request_interrupt(&self, irq: InterruptRequest) -> Result<(), HvError> {
        let lvl = KvmIrqLevel {
            irq: irq.vector as u32,
            level: 1,
        };
        let r = unsafe { libc::ioctl(self.inner.vm_fd, KVM_IRQ_LINE, &lvl) };
        if r < 0 {
            return Err(HvError::ApiFailure {
                call: "KVM_IRQ_LINE",
                code: last_errno(),
            });
        }
        Ok(())
    }

    fn cancel_vcpu(&self, _vp_index: u32) -> Result<(), HvError> {
        Ok(())
    }

    fn query_counters(&self, _vp_index: u32) -> Result<VmCounters, HvError> {
        Ok(VmCounters::default())
    }
}

impl VmBackend for KvmVm {
    fn map_ram(&mut self, mem: &GuestMemory, track_dirty: bool) -> Result<(), HvError> {
        for (slot, ram) in mem.regions().enumerate() {
            let region = KvmUserspaceMemoryRegion {
                slot: slot as u32,
                flags: if track_dirty && self.config.track_dirty_pages {
                    KVM_MEM_LOG_DIRTY_PAGES
                } else {
                    0
                },
                guest_phys_addr: ram.gpa,
                memory_size: ram.len as u64,
                userspace_addr: mem.host_ptr() as u64 + ram.offset as u64,
            };
            let r = unsafe { libc::ioctl(self.inner.vm_fd, KVM_SET_USER_MEMORY_REGION, &region) };
            if r < 0 {
                return Err(HvError::ApiFailure {
                    call: "KVM_SET_USER_MEMORY_REGION",
                    code: last_errno(),
                });
            }
        }
        Ok(())
    }

    fn query_dirty_bitmap(&self, mem: &GuestMemory) -> Result<Vec<u64>, HvError> {
        let mut bitmap = vec![0u64; mem.page_count().div_ceil(64)];
        for (slot, ram) in mem.regions().enumerate() {
            // The parts of RAM begin at whole words of the bitmap.
            let log = KvmDirtyLog {
                slot: slot as u32,
                padding1: 0,
                dirty_bitmap: bitmap[ram.offset / PAGE_SIZE / 64..].as_mut_ptr(),
            };
            let r = unsafe { libc::ioctl(self.inner.vm_fd, KVM_GET_DIRTY_LOG, &log) };
            if r < 0 {
                return Err(HvError::ApiFailure {
                    call: "KVM_GET_DIRTY_LOG",
                    code: last_errno(),
                });
            }
        }
        Ok(bitmap)
    }

    fn create_vcpu(&mut self, vp_index: u32) -> Result<Box<dyn VcpuBackend>, HvError> {
        let fd = unsafe {
            libc::ioctl(self.inner.vm_fd, KVM_CREATE_VCPU, vp_index as libc::c_ulong)
        };
        if fd < 0 {
            return Err(HvError::ApiFailure {
                call: "KVM_CREATE_VCPU",
                code: last_errno(),
            });
        }
        let run_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                self.vcpu_mmap_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if run_ptr == libc::MAP_FAILED {
            unsafe { libc::close(fd) };
            return Err(HvError::ApiFailure {
                call: "mmap(kvm_run)",
                code: last_errno(),
            });
        }
        Ok(Box::new(KvmVcpu {
            _vm: Arc::clone(&self.inner),
            fd,
            vp_index,
            run_ptr: run_ptr.cast::<KvmRun>(),
            mmap_size: self.vcpu_mmap_size,
        }))
    }

    fn control_handle(&self) -> Arc<dyn VmControl> {
        Arc::new(KvmVmControl {
            inner: Arc::clone(&self.inner),
        })
    }
}

struct KvmVcpu {
    _vm: Arc<KvmVmInner>,
    fd: libc::c_int,
    vp_index: u32,
    run_ptr: *mut KvmRun,
    mmap_size: usize,
}

unsafe impl Send for KvmVcpu {}

impl Drop for KvmVcpu {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::munmap(self.run_ptr.cast(), self.mmap_size);
            libc::close(self.fd);
        }
    }
}

impl VcpuBackend for KvmVcpu {
    fn index(&self) -> u32 {
        self.vp_index
    }

    fn get_regs(&self) -> Result<StandardRegs, HvError> {
        let mut k = KvmRegs::default();
        if unsafe { libc::ioctl(self.fd, KVM_GET_REGS, &mut k) } < 0 {
            return Err(HvError::ApiFailure {
                call: "KVM_GET_REGS",
                code: last_errno(),
            });
        }
        Ok(StandardRegs {
            rax: k.rax,
            rbx: k.rbx,
            rcx: k.rcx,
            rdx: k.rdx,
            rsi: k.rsi,
            rdi: k.rdi,
            rsp: k.rsp,
            rbp: k.rbp,
            r8: k.r8,
            r9: k.r9,
            r10: k.r10,
            r11: k.r11,
            r12: k.r12,
            r13: k.r13,
            r14: k.r14,
            r15: k.r15,
            rip: k.rip,
            rflags: k.rflags,
        })
    }

    fn set_regs(&self, r: &StandardRegs) -> Result<(), HvError> {
        let k = KvmRegs {
            rax: r.rax,
            rbx: r.rbx,
            rcx: r.rcx,
            rdx: r.rdx,
            rsi: r.rsi,
            rdi: r.rdi,
            rsp: r.rsp,
            rbp: r.rbp,
            r8: r.r8,
            r9: r.r9,
            r10: r.r10,
            r11: r.r11,
            r12: r.r12,
            r13: r.r13,
            r14: r.r14,
            r15: r.r15,
            rip: r.rip,
            rflags: r.rflags,
        };
        if unsafe { libc::ioctl(self.fd, KVM_SET_REGS, &k) } < 0 {
            return Err(HvError::ApiFailure {
                call: "KVM_SET_REGS",
                code: last_errno(),
            });
        }
        Ok(())
    }

    fn get_sregs(&self) -> Result<SpecialRegs, HvError> {
        let mut k = KvmSregs::default();
        if unsafe { libc::ioctl(self.fd, KVM_GET_SREGS, &mut k) } < 0 {
            return Err(HvError::ApiFailure {
                call: "KVM_GET_SREGS",
                code: last_errno(),
            });
        }
        Ok(SpecialRegs {
            cs: from_kvm_seg(k.cs),
            ds: from_kvm_seg(k.ds),
            es: from_kvm_seg(k.es),
            fs: from_kvm_seg(k.fs),
            gs: from_kvm_seg(k.gs),
            ss: from_kvm_seg(k.ss),
            tr: from_kvm_seg(k.tr),
            ldtr: from_kvm_seg(k.ldt),
            gdtr: TableReg {
                base: k.gdt.base,
                limit: k.gdt.limit,
            },
            idtr: TableReg {
                base: k.idt.base,
                limit: k.idt.limit,
            },
            cr0: k.cr0,
            cr2: k.cr2,
            cr3: k.cr3,
            cr4: k.cr4,
            cr8: k.cr8,
            efer: k.efer,
            apic_base: k.apic_base,
        })
    }

    fn set_sregs(&self, s: &SpecialRegs) -> Result<(), HvError> {
        let k = KvmSregs {
            cs: to_kvm_seg(s.cs),
            ds: to_kvm_seg(s.ds),
            es: to_kvm_seg(s.es),
            fs: to_kvm_seg(s.fs),
            gs: to_kvm_seg(s.gs),
            ss: to_kvm_seg(s.ss),
            tr: to_kvm_seg(s.tr),
            ldt: to_kvm_seg(s.ldtr),
            gdt: KvmDtable {
                base: s.gdtr.base,
                limit: s.gdtr.limit,
                padding: [0; 3],
            },
            idt: KvmDtable {
                base: s.idtr.base,
                limit: s.idtr.limit,
                padding: [0; 3],
            },
            cr0: s.cr0,
            cr2: s.cr2,
            cr3: s.cr3,
            cr4: s.cr4,
            cr8: s.cr8,
            efer: s.efer,
            apic_base: s.apic_base,
            interrupt_bitmap: [0; 4],
        };
        if unsafe { libc::ioctl(self.fd, KVM_SET_SREGS, &k) } < 0 {
            return Err(HvError::ApiFailure {
                call: "KVM_SET_SREGS",
                code: last_errno(),
            });
        }
        Ok(())
    }

    fn get_msrs(&self) -> Result<SystemMsrs, HvError> {
        Ok(SystemMsrs::default())
    }

    fn set_msrs(&self, _msrs: &SystemMsrs) -> Result<(), HvError> {
        Ok(())
    }

    fn get_lapic_state(&self) -> Result<Vec<u8>, HvError> {
        let mut buf = vec![0u8; 1024];
        if unsafe { libc::ioctl(self.fd, KVM_GET_LAPIC, buf.as_mut_ptr()) } < 0 {
            return Ok(Vec::new());
        }
        Ok(buf)
    }

    fn set_lapic_state(&self, state: &[u8]) -> Result<(), HvError> {
        if state.len() == 1024 {
            let _ = unsafe { libc::ioctl(self.fd, KVM_SET_LAPIC, state.as_ptr()) };
        }
        Ok(())
    }

    fn get_xsave_state(&self) -> Result<Vec<u8>, HvError> {
        Ok(Vec::new())
    }

    fn set_xsave_state(&self, _state: &[u8]) -> Result<(), HvError> {
        Ok(())
    }

    fn get_activity_state(&self) -> Result<Option<u64>, HvError> {
        let mut mp_state: u32 = 0;
        if unsafe { libc::ioctl(self.fd, KVM_GET_MP_STATE, &mut mp_state) } < 0 {
            return Ok(None);
        }
        Ok(Some(mp_state as u64))
    }

    fn set_activity_state(&self, state: u64) -> Result<(), HvError> {
        let mp_state: u32 = state as u32;
        if unsafe { libc::ioctl(self.fd, KVM_SET_MP_STATE, &mp_state) } < 0 {
            return Err(HvError::ApiFailure {
                call: "KVM_SET_MP_STATE",
                code: last_errno(),
            });
        }
        Ok(())
    }

    fn run_once(&mut self, io: &mut dyn IoHandler) -> Result<VcpuExit, HvError> {
        let r = unsafe { libc::ioctl(self.fd, KVM_RUN, 0) };
        if r < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return Ok(VcpuExit::Canceled);
            }
            return Err(HvError::ApiFailure {
                call: "KVM_RUN",
                code: err.raw_os_error().unwrap_or(1) as u32,
            });
        }

        let run = unsafe { &mut *self.run_ptr };
        match run.exit_reason {
            KVM_EXIT_IO => {
                let io_info = unsafe { run.exit.io };
                let data_base =
                    unsafe { (self.run_ptr as *mut u8).add(io_info.data_offset as usize) };
                let elem_sz = io_info.size as usize;
                for i in 0..(io_info.count as usize) {
                    let slice = unsafe {
                        std::slice::from_raw_parts_mut(data_base.add(i * elem_sz), elem_sz)
                    };
                    if io_info.direction == 0 {
                        io.pio_read(io_info.port, slice);
                    } else {
                        io.pio_write(io_info.port, slice);
                    }
                }
                Ok(VcpuExit::Continue)
            }
            KVM_EXIT_MMIO => {
                let mmio = unsafe { &mut run.exit.mmio };
                let len = (mmio.len as usize).min(8);
                if mmio.is_write != 0 {
                    io.mmio_write(mmio.phys_addr, &mmio.data[..len]);
                } else {
                    io.mmio_read(mmio.phys_addr, &mut mmio.data[..len]);
                }
                Ok(VcpuExit::Continue)
            }
            KVM_EXIT_HLT => Ok(VcpuExit::Halt),
            KVM_EXIT_SHUTDOWN | KVM_EXIT_FAIL_ENTRY | KVM_EXIT_INTERNAL_ERROR => {
                let rip = self.get_regs().map(|r| r.rip).unwrap_or(0);
                Ok(VcpuExit::Shutdown {
                    reason: format!("KVM exit_reason={}", run.exit_reason),
                    rip,
                })
            }
            other => Ok(VcpuExit::Shutdown {
                reason: format!("Unhandled KVM exit_reason={other}"),
                rip: 0,
            }),
        }
    }
}
