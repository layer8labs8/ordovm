//! Complete MicroVM Snapshot & Hardware Dirty-Page Restore engine (`.dbsnap`).

use ordovm_dev::bus::{DeviceBus, DevicesSnapshot};
use ordovm_hv::regs::{SpecialRegs, StandardRegs, SystemMsrs};
use ordovm_hv::{HvError, VcpuBackend, VmBackend};
use ordovm_mem::{GuestMemory, MemError, PAGE_SIZE, RamSnapshot};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::time::Instant;
use thiserror::Error;

const SNAPSHOT_MAGIC_V1: [u8; 8] = *b"DBXSNAP1";
const SNAPSHOT_MAGIC_V2: [u8; 8] = *b"DBXSNAP2";

#[derive(Debug, Error)]
pub enum SnapError {
    #[error("hypervisor error: {0}")]
    Hv(#[from] HvError),
    #[error("memory error: {0}")]
    Mem(#[from] MemError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("metadata JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid snapshot magic")]
    InvalidMagic,
    #[error("snapshot is incompatible with this VM: {0}")]
    Incompatible(String),
}

/// Captured state of a single virtual CPU.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VcpuSnapshot {
    pub index: u32,
    pub regs: StandardRegs,
    pub sregs: SpecialRegs,
    pub msrs: SystemMsrs,
    pub lapic_state: Vec<u8>,
    pub xsave_state: Vec<u8>,
    /// Hypervisor-internal activity state (e.g. WHPX `WHvRegisterInternalActivityState`) so
    /// cold restore wakes AP vCPUs out of Wait-For-SIPI.
    #[serde(default)]
    pub activity_state: Option<u64>,
    /// Extended Control Register `XCR0` (x87/SSE/AVX enable mask) required for cold `XSAVE` restore.
    #[serde(default)]
    pub xcr0: Option<u64>,
}

/// Non-RAM metadata of a MicroVM snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmSnapshotMeta {
    pub ram_size: usize,
    pub non_zero_pages: usize,
    pub vcpus: Vec<VcpuSnapshot>,
    pub devices: DevicesSnapshot,
    /// The end of what the serial console has printed, for a machine that was suspended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console: Option<String>,
}

/// Complete in-memory MicroVM snapshot ready for sub-50ms Dirty-Page Reset.
#[derive(Clone)]
pub struct VmSnapshot {
    pub meta: VmSnapshotMeta,
    pub ram: RamSnapshot,
}

/// Benchmark telemetry returned by every snapshot restore.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreMetrics {
    pub restored_pages: usize,
    pub restored_bytes: usize,
    pub elapsed_us: u64,
    pub dirty_bitmap_used: bool,
}

impl VmSnapshot {
    /// Capture a full live snapshot while vCPU execution is paused.
    /// Also resets the hardware dirty bitmap so subsequent mutations are tracked cleanly.
    pub fn capture(
        vm: &dyn VmBackend,
        vcpu: &dyn VcpuBackend,
        mem: &GuestMemory,
        bus: &DeviceBus,
    ) -> Result<Self, SnapError> {
        Self::capture_with_vcpus(vm, vec![Self::capture_vcpu(vcpu)?], mem, bus)
    }

    /// Read one vCPU's architectural state.
    pub fn capture_vcpu(vcpu: &dyn VcpuBackend) -> Result<VcpuSnapshot, SnapError> {
        Ok(VcpuSnapshot {
            index: vcpu.index(),
            regs: vcpu.get_regs()?,
            sregs: vcpu.get_sregs()?,
            msrs: vcpu.get_msrs()?,
            lapic_state: vcpu.get_lapic_state()?,
            xsave_state: vcpu.get_xsave_state()?,
            activity_state: vcpu.get_activity_state()?,
            xcr0: vcpu.get_xcr0()?,
        })
    }

    /// Capture RAM and devices around vCPU states that were read beforehand.
    ///
    /// Read *all* vCPUs back to back before calling this: the TSC keeps running while the
    /// guest is paused, so vCPUs read after the (slow) RAM copy would come back with clocks
    /// that are ahead of the others by the copy time — enough to make guest time jump
    /// backwards between CPUs after a restore.
    pub fn capture_with_vcpus(
        vm: &dyn VmBackend,
        vcpus: Vec<VcpuSnapshot>,
        mem: &GuestMemory,
        bus: &DeviceBus,
    ) -> Result<Self, SnapError> {
        let ram = mem.capture_sparse_snapshot();
        // Flush hardware EPT & software host-DMA dirty bitmaps so next restore tracks deltas cleanly.
        let _ = vm.query_dirty_bitmap(mem)?;
        mem.clear_host_dirty();

        let meta = VmSnapshotMeta {
            ram_size: mem.size(),
            non_zero_pages: ram.non_zero_page_count(),
            vcpus,
            devices: bus.snapshot(),
            console: None,
        };
        Ok(Self { meta, ram })
    }

    /// Ultra-fast Dirty-Page Restore: queries WHPX/KVM hardware EPT dirty bitmap UNIONED with
    /// host VirtIO DMA dirty pages and restores ONLY modified 4 KiB pages, plus vCPU/LAPIC/devices.
    pub fn restore_dirty(
        &self,
        vm: &dyn VmBackend,
        vcpu: &dyn VcpuBackend,
        mem: &GuestMemory,
        bus: &mut DeviceBus,
    ) -> Result<RestoreMetrics, SnapError> {
        let t0 = Instant::now();
        self.check_compatible(mem, bus)?;
        let mut dirty = vm.query_dirty_bitmap(mem)?;
        mem.merge_and_clear_host_dirty(&mut dirty);
        let restored_pages = mem.restore_dirty_pages(&self.ram, &dirty)?;
        mem.clear_host_dirty();

        // Devices first, vCPUs last: callers restore the remaining vCPUs right after this
        // returns, so all TSCs are written back to back.
        bus.restore(&self.meta.devices);
        if let Some(vc) = self.meta.vcpus.first() {
            Self::restore_vcpu(vcpu, vc)?;
        }

        let elapsed_us = t0.elapsed().as_micros() as u64;
        Ok(RestoreMetrics {
            restored_pages,
            restored_bytes: restored_pages * PAGE_SIZE,
            elapsed_us,
            dirty_bitmap_used: true,
        })
    }

    /// Full RAM + state restore (used when hydrating a cold snapshot loaded from disk).
    pub fn restore_full(
        &self,
        vm: &dyn VmBackend,
        vcpu: &dyn VcpuBackend,
        mem: &GuestMemory,
        bus: &mut DeviceBus,
        never_ran: bool,
    ) -> Result<RestoreMetrics, SnapError> {
        let t0 = Instant::now();
        self.check_compatible(mem, bus)?;
        mem.restore_full_snapshot(&self.ram, never_ran)?;
        let _ = vm.query_dirty_bitmap(mem)?;

        // Devices first, vCPUs last: callers restore the remaining vCPUs right after this
        // returns, so all TSCs are written back to back.
        bus.restore(&self.meta.devices);
        if let Some(vc) = self.meta.vcpus.first() {
            Self::restore_vcpu(vcpu, vc)?;
        }

        let elapsed_us = t0.elapsed().as_micros() as u64;
        let pages = self.ram.non_zero_page_count();
        Ok(RestoreMetrics {
            restored_pages: pages,
            restored_bytes: pages * PAGE_SIZE,
            elapsed_us,
            dirty_bitmap_used: false,
        })
    }

    /// Write one vCPU's architectural state back.
    pub fn restore_vcpu(vcpu: &dyn VcpuBackend, vc: &VcpuSnapshot) -> Result<(), SnapError> {
        vcpu.set_sregs(&vc.sregs)?;
        vcpu.set_regs(&vc.regs)?;
        vcpu.set_msrs(&vc.msrs)?;
        if let Some(xcr0) = vc.xcr0 {
            vcpu.set_xcr0(xcr0)?;
        }
        vcpu.set_lapic_state(&vc.lapic_state)?;
        vcpu.set_xsave_state(&vc.xsave_state)?;
        if let Some(activity) = vc.activity_state {
            vcpu.set_activity_state(activity)?;
        }
        Ok(())
    }

    /// Refuse to restore onto a VM whose RAM size or device/disk layout differs from the
    /// one captured, before any guest state is touched.
    pub fn check_compatible(&self, mem: &GuestMemory, bus: &DeviceBus) -> Result<(), SnapError> {
        if self.meta.ram_size != mem.size() {
            return Err(SnapError::Incompatible(format!(
                "snapshot RAM is {} MiB but this VM has {} MiB",
                self.meta.ram_size >> 20,
                mem.size() >> 20
            )));
        }
        bus.check_restore_compatible(&self.meta.devices)
            .map_err(SnapError::Incompatible)
    }

    /// Save this snapshot to a fast LZ4-native `.dbsnap` (`DBXSNAP2`) file on disk atomically.
    pub fn save_to_file(&self, path: &Path) -> Result<u64, SnapError> {
        // The RAM pages are compressed already.
        write_file(path, &self.meta, |writer| self.ram.write_lz4_stream(writer))
    }

    /// Write a paused machine straight to a file like that of [`Self::save_to_file`], without
    /// keeping its RAM twice. As for [`Self::capture_with_vcpus`], read all vCPUs first.
    pub fn save_machine(
        path: &Path,
        vcpus: Vec<VcpuSnapshot>,
        mem: &GuestMemory,
        bus: &DeviceBus,
        console: Option<String>,
    ) -> Result<u64, SnapError> {
        let pages = mem.non_zero_pages();
        let meta =
            VmSnapshotMeta { ram_size: mem.size(), non_zero_pages: pages.len(), vcpus, devices: bus.snapshot(), console };
        write_file(path, &meta, |writer| mem.write_lz4_stream(&pages, writer))
    }

    /// Load a `.dbsnap` file (`DBXSNAP2` LZ4-native or legacy `DBXSNAP1` gzip) from disk.
    /// The RAM pages of a `DBXSNAP2` file stay on disk until they are needed.
    pub fn load_from_file(path: &Path) -> Result<Self, SnapError> {
        let file = File::open(path)?;
        let mut reader = BufReader::with_capacity(256 * 1024, file);
        let mut magic = [0u8; 8];
        reader.read_exact(&mut magic)?;
        if magic != SNAPSHOT_MAGIC_V2 && magic != SNAPSHOT_MAGIC_V1 {
            return Err(SnapError::InvalidMagic);
        }

        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf)?;
        let meta_len = u32::from_le_bytes(len_buf) as usize;
        let mut meta_json = vec![0u8; meta_len];
        reader.read_exact(&mut meta_json)?;
        let meta: VmSnapshotMeta = serde_json::from_slice(&meta_json)?;

        let ram = if magic == SNAPSHOT_MAGIC_V2 {
            let ram = RamSnapshot::open_lz4_stream(reader)?;
            if ram.total_size() != meta.ram_size {
                return Err(SnapError::Incompatible(format!(
                    "snapshot header RAM ({}) does not match LZ4 stream ({})",
                    meta.ram_size,
                    ram.total_size()
                )));
            }
            ram
        } else {
            let mut gz = GzDecoder::new(reader);
            let mut count_buf = [0u8; 4];
            gz.read_exact(&mut count_buf)?;
            let page_count = u32::from_le_bytes(count_buf) as usize;

            let mut ram = RamSnapshot::empty(meta.ram_size);
            let total_pages = meta.ram_size / PAGE_SIZE;
            let mut page = vec![0u8; PAGE_SIZE];
            for _ in 0..page_count {
                let mut idx_buf = [0u8; 4];
                gz.read_exact(&mut idx_buf)?;
                let idx = u32::from_le_bytes(idx_buf) as usize;
                gz.read_exact(&mut page)?;
                if idx >= total_pages {
                    return Err(SnapError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("snapshot page {idx} is outside the {total_pages}-page RAM"),
                    )));
                }
                ram.insert_page(idx, &page);
            }
            ram
        };
        Ok(Self { meta, ram })
    }
}

/// The file is complete or not there at all.
fn write_file(
    path: &Path,
    meta: &VmSnapshotMeta,
    ram: impl FnOnce(&mut BufWriter<File>) -> std::io::Result<()>,
) -> Result<u64, SnapError> {
    let temporary = std::path::PathBuf::from(format!("{}.tmp", path.display()));
    let write = || -> Result<u64, SnapError> {
        let mut writer = BufWriter::with_capacity(256 * 1024, File::create(&temporary)?);
        writer.write_all(&SNAPSHOT_MAGIC_V2)?;
        let meta = serde_json::to_vec(meta)?;
        writer.write_all(&(meta.len() as u32).to_le_bytes())?;
        writer.write_all(&meta)?;
        ram(&mut writer)?;
        let file = writer.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        let len = file.metadata()?.len();
        drop(file);
        std::fs::rename(&temporary, path)?;
        Ok(len)
    };
    write().inspect_err(|_| drop(std::fs::remove_file(&temporary)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordovm_dev::bus::DevicesSnapshot;
    use ordovm_dev::ioapic::IoApicState;
    use ordovm_dev::uart16550::UartState;
    use ordovm_hv::regs::{SpecialRegs, StandardRegs};
    use std::collections::VecDeque;

    fn dummy_snapshot() -> VmSnapshot {
        let mut ram = RamSnapshot::empty(16 * PAGE_SIZE);
        let mut p1 = [0u8; PAGE_SIZE];
        p1[0..8].copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes());
        let mut p7 = [0x5Au8; PAGE_SIZE];
        p7[PAGE_SIZE - 1] = 0xFF;
        ram.insert_page(1, &p1);
        ram.insert_page(7, &p7);

        VmSnapshot {
            meta: VmSnapshotMeta {
                ram_size: 16 * PAGE_SIZE,
                non_zero_pages: 2,
                vcpus: vec![VcpuSnapshot {
                    index: 0,
                    regs: StandardRegs {
                        rip: 0x100_0200,
                        rax: 42,
                        ..Default::default()
                    },
                    sregs: SpecialRegs::default(),
                    msrs: SystemMsrs::default(),
                    lapic_state: vec![1, 2, 3, 4],
                    xsave_state: vec![5, 6, 7, 8],
                    activity_state: Some(0),
                    xcr0: Some(0x7),
                }],
                devices: DevicesSnapshot {
                    uart: UartState {
                        dll: 1,
                        dlm: 0,
                        ier: 1,
                        lcr: 3,
                        mcr: 0,
                        scr: 0,
                        thre_pending: false,
                        rx_fifo: VecDeque::from(vec![b'x']),
                    },
                    ioapic: IoApicState {
                        id: 0,
                        reg_sel: 0,
                        redtbl: vec![0x10000; 24],
                    },
                    virtio_transports: Vec::new(),
                    blk_overlays: vec![(0, vec![(3, vec![0xAA; 512])])],
                    device_states: Vec::new(),
                    slots: Vec::new(),
                },
                console: None,
            },
            ram,
        }
    }

    #[test]
    fn snapshot_save_and_load_roundtrips_all_metadata_and_sparse_pages() {
        let path = std::env::temp_dir().join(format!("ordovm_snap_rt_{}.dbsnap", std::process::id()));
        let orig = dummy_snapshot();
        let bytes = orig.save_to_file(&path).unwrap();
        assert!(bytes > 32);
        let raw_head = &std::fs::read(&path).unwrap()[..8];
        assert_eq!(raw_head, b"DBXSNAP2");

        let loaded = VmSnapshot::load_from_file(&path).unwrap();
        assert_eq!(loaded.meta.vcpus[0].regs.rip, 0x100_0200);
        assert_eq!(loaded.meta.vcpus[0].regs.rax, 42);
        assert_eq!(loaded.meta.vcpus[0].lapic_state, vec![1, 2, 3, 4]);
        assert_eq!(loaded.meta.vcpus[0].xsave_state, vec![5, 6, 7, 8]);
        assert_eq!(loaded.meta.vcpus[0].activity_state, Some(0));
        assert_eq!(loaded.meta.vcpus[0].xcr0, Some(0x7));
        assert_eq!(loaded.meta.devices.uart.rx_fifo, VecDeque::from(vec![b'x']));
        assert_eq!(loaded.meta.devices.blk_overlays.len(), 1);
        assert_eq!(loaded.ram.non_zero_page_count(), 2);
        let mut page = [0u8; PAGE_SIZE];
        loaded.ram.read_page(1, &mut page).unwrap();
        assert_eq!(u64::from_le_bytes(page[0..8].try_into().unwrap()), 0xDEAD_BEEF_CAFE_BABE);
        loaded.ram.read_page(7, &mut page).unwrap();
        assert_eq!(page[PAGE_SIZE - 1], 0xFF);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn snapshot_load_rejects_corrupt_magic() {
        let path = std::env::temp_dir().join(format!("ordovm_snap_bad_{}.dbsnap", std::process::id()));
        std::fs::write(&path, b"NOT_DBSN_1234567890").unwrap();
        assert!(matches!(
            VmSnapshot::load_from_file(&path),
            Err(SnapError::InvalidMagic)
        ));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn snapshot_load_rejects_missing_file() {
        let path = std::env::temp_dir().join("ordovm_does_not_exist_99999.dbsnap");
        assert!(matches!(
            VmSnapshot::load_from_file(&path),
            Err(SnapError::Io(_))
        ));
    }
}
