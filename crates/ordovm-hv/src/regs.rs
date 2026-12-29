//! Architecture-neutral x86_64 register state, interrupt descriptors, and telemetry counters.

use serde::{Deserialize, Serialize};

/// x86_64 segment register descriptor (base, limit, selector, and 16-bit attributes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentReg {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    /// Packed x86 descriptor attributes matching `WHV_X64_SEGMENT_REGISTER.Attributes`:
    /// - bits 0..3: SegmentType
    /// - bit 4: NonSystemSegment (S)
    /// - bits 5..6: DPL
    /// - bit 7: Present (P)
    /// - bits 8..11: Reserved (0)
    /// - bit 12: Available (AVL)
    /// - bit 13: Long (L)
    /// - bit 14: Default/Big (D/B)
    /// - bit 15: Granularity (G)
    pub attributes: u16,
}

impl SegmentReg {
    /// Flat 64-bit Long Mode code segment (CS): Base=0, Limit=4 GiB, L=1, D=0, G=1, P=1, S=1, Type=0xB.
    pub const fn code64(selector: u16) -> Self {
        Self {
            base: 0,
            limit: 0xFFFF_FFFF,
            selector,
            attributes: 0xA09B,
        }
    }

    /// Flat 64-bit data/stack segment (DS/ES/FS/GS/SS): Base=0, Limit=4 GiB, G=1, D=1, P=1, S=1, Type=0x3.
    pub const fn data64(selector: u16) -> Self {
        Self {
            base: 0,
            limit: 0xFFFF_FFFF,
            selector,
            attributes: 0xC093,
        }
    }

    /// 64-bit Busy Task State Segment (TR): Type=0xB, S=0, P=1.
    pub const fn tss64(selector: u16, base: u64) -> Self {
        Self {
            base,
            limit: 0x0067,
            selector,
            attributes: 0x008B,
        }
    }

    /// Unusable / null LDT segment descriptor.
    pub const fn unusable() -> Self {
        Self {
            base: 0,
            limit: 0,
            selector: 0,
            attributes: 0x0000,
        }
    }

    /// 16-bit real mode code segment.
    pub const fn real_code(selector: u16) -> Self {
        Self {
            base: (selector as u64) << 4,
            limit: 0xFFFF,
            selector,
            attributes: 0x009B,
        }
    }

    /// 16-bit real mode data segment.
    pub const fn real_data(selector: u16) -> Self {
        Self {
            base: (selector as u64) << 4,
            limit: 0xFFFF,
            selector,
            attributes: 0x0093,
        }
    }
}

/// GDTR / IDTR table descriptor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableReg {
    pub base: u64,
    pub limit: u16,
}

/// x86_64 general-purpose registers + RIP + RFLAGS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandardRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

/// x86_64 control, segment, descriptor-table, and APIC-base registers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecialRegs {
    pub cs: SegmentReg,
    pub ds: SegmentReg,
    pub es: SegmentReg,
    pub fs: SegmentReg,
    pub gs: SegmentReg,
    pub ss: SegmentReg,
    pub tr: SegmentReg,
    pub ldtr: SegmentReg,
    pub gdtr: TableReg,
    pub idtr: TableReg,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub apic_base: u64,
}

/// Key x86_64 system MSRs captured for full VM snapshotting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemMsrs {
    pub star: u64,
    pub lstar: u64,
    pub cstar: u64,
    pub sfmask: u64,
    pub kernel_gs_base: u64,
    pub pat: u64,
    pub sysenter_cs: u64,
    pub sysenter_eip: u64,
    pub sysenter_esp: u64,
    pub tsc: u64,
}

/// External interrupt injection descriptor routed from IOAPIC/devices to LAPIC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptRequest {
    pub vector: u8,
    pub dest_apic_id: u32,
    pub trigger_level: bool,
    pub logical_dest: bool,
    pub lowest_priority: bool,
}

impl InterruptRequest {
    pub const fn fixed_edge(vector: u8, dest_apic_id: u32) -> Self {
        Self {
            vector,
            dest_apic_id,
            trigger_level: false,
            logical_dest: false,
            lowest_priority: false,
        }
    }
}

/// Host hypervisor capabilities reported by `ordovm check`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HvCapabilities {
    pub backend: String,
    pub hypervisor_present: bool,
    pub local_apic_emulation: bool,
    pub dirty_page_tracking: bool,
    pub xsave: bool,
    pub processor_clock_hz: u64,
}

/// Live hardware counters queried from the hypervisor for `ordovm stats` & CI benchmarks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VmCounters {
    pub mapped_4k_pages: u64,
    pub mapped_2m_pages: u64,
    pub cpu_runtime_100ns: u64,
    pub io_intercepts: u64,
    pub halt_intercepts: u64,
    pub cpuid_intercepts: u64,
    pub msr_intercepts: u64,
}

impl VmCounters {
    /// Approximate mapped resident RAM reported by the hypervisor in bytes.
    pub fn mapped_ram_bytes(&self) -> u64 {
        self.mapped_4k_pages * 4096 + self.mapped_2m_pages * (2 * 1024 * 1024)
    }

    /// Approximate virtual CPU execution time in milliseconds.
    pub fn cpu_runtime_ms(&self) -> f64 {
        (self.cpu_runtime_100ns as f64) / 10_000.0
    }
}
