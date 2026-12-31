//! Pure-Rust virtual hardware devices (UART 16550A, IOAPIC, CMOS/RTC, VirtIO-MMIO v2).

pub mod bus;
pub mod cmos;
pub mod ioapic;
pub mod speaker;
pub mod uart16550;
pub mod virtio;

#[cfg(test)]
mod tests {
    use crate::ioapic::{IoApic, IrqRouter};
    use crate::uart16550::Uart16550;
    use crate::virtio::blk::VirtioBlk;
    use crate::virtio::console::{ConsoleChannel, VirtioConsole};
    use crate::virtio::gpu::{DisplayHandle, ScreenshotFormat, VirtioGpu};
    use crate::virtio::input::{InputInjector, VirtioInput};
    use crate::virtio::mmio::{VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION, VirtioMmioTransport};
    use crate::virtio::queue::VIRTQ_DESC_F_WRITE;
    use ordovm_hv::regs::{InterruptRequest, VmCounters};
    use ordovm_hv::{HvError, VmControl};
    use ordovm_mem::GuestMemory;
    use std::sync::{Arc, Mutex};

    struct RecordingVmControl {
        irqs: Mutex<Vec<InterruptRequest>>,
    }

    impl VmControl for RecordingVmControl {
        fn request_interrupt(&self, irq: InterruptRequest) -> Result<(), HvError> {
            self.irqs.lock().unwrap().push(irq);
            Ok(())
        }
        fn cancel_vcpu(&self, _vp: u32) -> Result<(), HvError> {
            Ok(())
        }
        fn query_counters(&self, _vp: u32) -> Result<VmCounters, HvError> {
            Ok(VmCounters::default())
        }
    }

    fn setup_virtqueue<D: crate::virtio::mmio::VirtioDevice>(
        t: &mut VirtioMmioTransport<D>,
        mem: &GuestMemory,
        q_idx: u32,
        desc: u64,
        avail: u64,
        used: u64,
    ) {
        t.mmio_write(0x030, &q_idx.to_le_bytes(), mem);
        t.mmio_write(0x038, &16u32.to_le_bytes(), mem);
        t.mmio_write(0x080, &(desc as u32).to_le_bytes(), mem);
        t.mmio_write(0x084, &((desc >> 32) as u32).to_le_bytes(), mem);
        t.mmio_write(0x090, &(avail as u32).to_le_bytes(), mem);
        t.mmio_write(0x094, &((avail >> 32) as u32).to_le_bytes(), mem);
        t.mmio_write(0x0A0, &(used as u32).to_le_bytes(), mem);
        t.mmio_write(0x0A4, &((used >> 32) as u32).to_le_bytes(), mem);
        t.mmio_write(0x044, &1u32.to_le_bytes(), mem);
    }

    fn write_desc(mem: &GuestMemory, table: u64, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let base = table + (idx as u64) * 16;
        mem.write_u64(base, addr).unwrap();
        mem.write_u32(base + 8, len).unwrap();
        mem.write_u16(base + 12, flags).unwrap();
        mem.write_u16(base + 14, next).unwrap();
    }

    #[test]
    fn uart_and_ioapic_irq_delivery() {
        let ctrl = Arc::new(RecordingVmControl {
            irqs: Mutex::new(Vec::new()),
        });
        let ioapic = Arc::new(Mutex::new(IoApic::new(ctrl.clone())));
        // Program IOAPIC pin 4 -> vector 0x34, unmasked (bit 16 = 0), dest APIC 0
        ioapic.lock().unwrap().mmio_write(0x00, &(0x10u32 + 4 * 2).to_le_bytes());
        ioapic.lock().unwrap().mmio_write(0x10, &0x0000_0034u32.to_le_bytes());

        let router = IrqRouter::new(ioapic);
        let mut uart = Uart16550::new(Some(router), false);
        uart.pio_write(1, 0x01); // Enable RX interrupt
        uart.push_rx_bytes(b"Hi");

        assert_eq!(uart.pio_read(0), b'H');
        assert_eq!(uart.pio_read(0), b'i');
        let irqs = ctrl.irqs.lock().unwrap();
        assert_eq!(irqs.len(), 1);
        assert_eq!(irqs[0].vector, 0x34);
    }

    #[test]
    fn virtio_blk_cow_write_and_instant_discard() {
        let mem = GuestMemory::with_mib(2).unwrap();
        let mut disk_bytes = vec![0u8; 4096];
        disk_bytes[0..5].copy_from_slice(b"HELLO");

        let blk = VirtioBlk::from_bytes(disk_bytes, false, "ordovm-root");
        let mut t = VirtioMmioTransport::new(blk, 0, 5, None);

        let mut magic = [0u8; 4];
        t.mmio_read(0x000, &mut magic);
        assert_eq!(u32::from_le_bytes(magic), VIRTIO_MMIO_MAGIC);
        let mut ver = [0u8; 4];
        t.mmio_read(0x004, &mut ver);
        assert_eq!(u32::from_le_bytes(ver), VIRTIO_MMIO_VERSION);

        let (desc, avail, used) = (0x10000, 0x11000, 0x12000);
        setup_virtqueue(&mut t, &mem, 0, desc, avail, used);

        // Request 1: Write sector 0 with "WORLD"
        let (hdr_gpa, data_gpa, status_gpa) = (0x20000, 0x21000, 0x22000);
        mem.write_u32(hdr_gpa, 1).unwrap(); // VIRTIO_BLK_T_OUT
        mem.write_u64(hdr_gpa + 8, 0).unwrap(); // sector 0
        mem.write_slice(data_gpa, b"WORLD").unwrap();

        write_desc(&mem, desc, 0, hdr_gpa, 16, 1, 1);
        write_desc(&mem, desc, 1, data_gpa, 512, 1, 2);
        write_desc(&mem, desc, 2, status_gpa, 1, VIRTQ_DESC_F_WRITE, 0);
        mem.write_u16(avail + 4, 0).unwrap();
        mem.write_u16(avail + 2, 1).unwrap();
        t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);

        assert_eq!(mem.read_u8(status_gpa).unwrap(), 0);
        assert_eq!(t.device.dirty_sector_count(), 1);

        // Discard CoW writes -> sector 0 must immediately revert to "HELLO"!
        t.device.discard_writes();
        assert_eq!(t.device.dirty_sector_count(), 0);

        mem.write_u32(hdr_gpa, 0).unwrap(); // VIRTIO_BLK_T_IN
        write_desc(&mem, desc, 1, data_gpa, 512, 1 | VIRTQ_DESC_F_WRITE, 2);
        mem.write_u16(avail + 6, 0).unwrap();
        mem.write_u16(avail + 2, 2).unwrap();
        t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);

        let mut read_back = [0u8; 5];
        mem.read_slice(data_gpa, &mut read_back).unwrap();
        assert_eq!(&read_back, b"HELLO");
    }

    #[test]
    fn virtio_console_and_input_pipelines() {
        let mem = GuestMemory::with_mib(2).unwrap();
        let chan = ConsoleChannel::new();
        let mut t = VirtioMmioTransport::new(VirtioConsole::new(chan.clone()), 1, 6, None);
        setup_virtqueue(&mut t, &mem, 0, 0x10000, 0x11000, 0x12000);
        setup_virtqueue(&mut t, &mem, 1, 0x13000, 0x14000, 0x15000);

        // Host -> Guest RX
        chan.send_to_guest(b"PING");
        write_desc(&mem, 0x10000, 0, 0x20000, 64, VIRTQ_DESC_F_WRITE, 0);
        mem.write_u16(0x11000 + 4, 0).unwrap();
        mem.write_u16(0x11000 + 2, 1).unwrap();
        t.poll_host(&mem);
        let mut got = [0u8; 4];
        mem.read_slice(0x20000, &mut got).unwrap();
        assert_eq!(&got, b"PING");

        // Guest -> Host TX
        mem.write_slice(0x21000, b"PONG").unwrap();
        write_desc(&mem, 0x13000, 0, 0x21000, 4, 0, 0);
        mem.write_u16(0x14000 + 4, 0).unwrap();
        mem.write_u16(0x14000 + 2, 1).unwrap();
        t.mmio_write(0x050, &1u32.to_le_bytes(), &mem);
        assert_eq!(chan.drain_from_guest(), b"PONG");

        // VirtIO-Input tap injection
        let inj = InputInjector::new(720, 1280);
        inj.inject_tap(360, 640);
        assert!(inj.pending_count() >= 10);
        let mut tin = VirtioMmioTransport::new(VirtioInput::new(inj), 3, 8, None);
        setup_virtqueue(&mut tin, &mem, 0, 0x30000, 0x31000, 0x32000);
        write_desc(&mem, 0x30000, 0, 0x33000, 8, VIRTQ_DESC_F_WRITE, 0);
        mem.write_u16(0x31000 + 4, 0).unwrap();
        mem.write_u16(0x31000 + 2, 1).unwrap();
        tin.poll_host(&mem);
        assert_eq!(mem.read_u16(0x32000 + 2).unwrap(), 1);
    }

    /// Linux treats any SHM length other than all-ones as an existing shared memory region;
    /// virtio-gpu then fails to probe with "Could not reserve host visible region".
    #[test]
    fn virtio_mmio_reports_no_shared_memory_regions() {
        let disp = DisplayHandle::new(16, 16);
        let t = VirtioMmioTransport::new(VirtioGpu::new(disp), 4, 9, None);
        for reg in [0x0B0u64, 0x0B4, 0x0B8, 0x0BC] {
            let mut v = [0u8; 4];
            t.mmio_read(reg, &mut v);
            assert_eq!(u32::from_le_bytes(v), u32::MAX, "SHM register 0x{reg:03x}");
        }
    }

    #[test]
    fn virtio_gpu_2d_zero_fps_scanout_and_screenshot_encode() {
        let mem = GuestMemory::with_mib(2).unwrap();
        let disp = DisplayHandle::new(16, 16);
        let mut t = VirtioMmioTransport::new(VirtioGpu::new(disp.clone()), 4, 9, None);
        setup_virtqueue(&mut t, &mem, 0, 0x10000, 0x11000, 0x12000);

        // Prepare a 16x16 BGRA red pixel buffer at guest GPA 0x40000
        let fb_gpa = 0x40000u64;
        let mut bgra = vec![0u8; 16 * 16 * 4];
        for px in bgra.chunks_exact_mut(4) {
            px[0] = 0;   // B
            px[1] = 0;   // G
            px[2] = 255; // R
            px[3] = 255; // A
        }
        mem.write_slice(fb_gpa, &bgra).unwrap();

        let mut avail_idx = 0u16;
        let mut send_cmd = |cmd: &[u8]| {
            let req_gpa = 0x20000;
            let resp_gpa = 0x21000;
            mem.write_slice(req_gpa, cmd).unwrap();
            write_desc(&mem, 0x10000, 0, req_gpa, cmd.len() as u32, 1, 1);
            write_desc(&mem, 0x10000, 1, resp_gpa, 512, VIRTQ_DESC_F_WRITE, 0);
            let slot = (avail_idx % 16) as u64;
            mem.write_u16(0x11000 + 4 + slot * 2, 0).unwrap();
            avail_idx += 1;
            mem.write_u16(0x11000 + 2, avail_idx).unwrap();
            t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
            mem.read_u32(resp_gpa).unwrap()
        };

        // 1. RESOURCE_CREATE_2D (id=1, fmt=BGRA(1), 16x16)
        let mut c1 = vec![0u8; 40];
        c1[0..4].copy_from_slice(&0x0101u32.to_le_bytes());
        c1[24..28].copy_from_slice(&1u32.to_le_bytes());
        c1[28..32].copy_from_slice(&1u32.to_le_bytes());
        c1[32..36].copy_from_slice(&16u32.to_le_bytes());
        c1[36..40].copy_from_slice(&16u32.to_le_bytes());
        assert_eq!(send_cmd(&c1), 0x1100);

        // 2. RESOURCE_ATTACH_BACKING (id=1, nr=1, gpa=0x40000, len=1024)
        let mut c2 = vec![0u8; 48];
        c2[0..4].copy_from_slice(&0x0106u32.to_le_bytes());
        c2[24..28].copy_from_slice(&1u32.to_le_bytes());
        c2[28..32].copy_from_slice(&1u32.to_le_bytes());
        c2[32..40].copy_from_slice(&fb_gpa.to_le_bytes());
        c2[40..44].copy_from_slice(&(bgra.len() as u32).to_le_bytes());
        assert_eq!(send_cmd(&c2), 0x1100);

        // 3. SET_SCANOUT (res_id=1)
        let mut c3 = vec![0u8; 48];
        c3[0..4].copy_from_slice(&0x0103u32.to_le_bytes());
        c3[44..48].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(send_cmd(&c3), 0x1100);

        // 4. TRANSFER_TO_HOST_2D (0,0,16,16, res_id=1)
        let mut c4 = vec![0u8; 56];
        c4[0..4].copy_from_slice(&0x0105u32.to_le_bytes());
        c4[32..36].copy_from_slice(&16u32.to_le_bytes());
        c4[36..40].copy_from_slice(&16u32.to_le_bytes());
        c4[48..52].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(send_cmd(&c4), 0x1100);

        // 5. RESOURCE_FLUSH (res_id=1) -> flush_count increments only on draw (0 FPS idle!)
        assert_eq!(disp.flush_count(), 0);
        let mut c5 = vec![0u8; 44];
        c5[0..4].copy_from_slice(&0x0104u32.to_le_bytes());
        c5[40..44].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(send_cmd(&c5), 0x1100);
        assert_eq!(disp.flush_count(), 1);

        let png = disp.capture_encoded(ScreenshotFormat::Png, None).unwrap();
        assert_eq!(&png[0..4], b"\x89PNG");
        let jpg = disp.capture_encoded(ScreenshotFormat::Jpeg, None).unwrap();
        assert_eq!(&jpg[0..2], &[0xFF, 0xD8]);
        let webp = disp.capture_encoded(ScreenshotFormat::Webp, None).unwrap();
        assert_eq!(&webp[0..4], b"RIFF");
    }

    #[test]
    fn uart_loopback_dlab_fcr_clear_and_snapshot_restore() {
        let mut uart = Uart16550::new(None, false);
        // DLAB divisor latch roundtrip
        uart.pio_write(3, 0x83); // DLAB=1, 8N1
        uart.pio_write(0, 0x01); // DLL = 1 (115200 baud)
        uart.pio_write(1, 0x00); // DLM = 0
        assert_eq!(uart.pio_read(0), 0x01);
        assert_eq!(uart.pio_read(1), 0x00);
        uart.pio_write(3, 0x03); // DLAB=0

        // Loopback mode
        uart.pio_write(4, 0x10); // MCR_LOOPBACK
        uart.pio_write(0, b'Z');
        assert_ne!(uart.pio_read(5) & 0x01, 0); // LSR_DATA_READY
        assert_eq!(uart.pio_read(0), b'Z');
        uart.pio_write(4, 0x00);

        // Snapshot & restore preserves RX FIFO & registers
        uart.push_rx_bytes(b"ABC");
        let snap = uart.snapshot();
        uart.pio_write(2, 0x02); // FCR clear RX FIFO
        assert_eq!(uart.pio_read(5) & 0x01, 0);
        uart.restore(&snap);
        assert_eq!(uart.pio_read(0), b'A');
        assert_eq!(uart.pio_read(0), b'B');
        assert_eq!(uart.pio_read(0), b'C');
    }

    #[test]
    fn ioapic_masking_ignores_masked_pin_and_unmasked_routes_vector() {
        let ctrl = Arc::new(RecordingVmControl {
            irqs: Mutex::new(Vec::new()),
        });
        let mut ioapic = IoApic::new(ctrl.clone());
        // Pin 5 masked (bit 16 = 1), vector 0x45
        ioapic.mmio_write(0x00, &(0x10u32 + 5 * 2).to_le_bytes());
        ioapic.mmio_write(0x10, &((1u32 << 16) | 0x45).to_le_bytes());
        ioapic.raise_gsi(5);
        assert_eq!(ctrl.irqs.lock().unwrap().len(), 0);

        // Unmask pin 5 -> should deliver vector 0x45
        ioapic.mmio_write(0x10, &0x0000_0045u32.to_le_bytes());
        ioapic.raise_gsi(5);
        let irqs = ctrl.irqs.lock().unwrap();
        assert_eq!(irqs.len(), 1);
        assert_eq!(irqs[0].vector, 0x45);
    }

    #[test]
    fn ioapic_lapic_eoi_broadcast_clears_remote_irr_for_level_pins() {
        let ctrl = Arc::new(RecordingVmControl {
            irqs: Mutex::new(Vec::new()),
        });
        let ioapic = Arc::new(Mutex::new(IoApic::new(ctrl.clone())));
        // Pin 7: level-triggered (bit 15), unmasked, vector 0x57.
        {
            let mut io = ioapic.lock().unwrap();
            io.mmio_write(0x00, &(0x10u32 + 7 * 2).to_le_bytes());
            io.mmio_write(0x10, &((1u32 << 15) | 0x57).to_le_bytes());
            io.raise_gsi(7);
            assert!(io.remote_irr(7), "level interrupt must set Remote IRR");
        }

        // A Local APIC EOI (hypervisor ApicEoi exit) arrives through the device bus.
        let mut bus = crate::bus::DeviceBus::new(
            Arc::new(GuestMemory::new(0x10000).unwrap()),
            Arc::new(Mutex::new(Uart16550::new(None, false))),
            Arc::clone(&ioapic),
            crate::cmos::ResetSignal::default(),
        );
        ordovm_hv::IoHandler::apic_eoi(&mut bus, 0x57);
        assert!(!ioapic.lock().unwrap().remote_irr(7));
        assert_eq!(ctrl.irqs.lock().unwrap().len(), 1);
    }

    #[test]
    fn cmos_rtc_returns_valid_bcd_time_and_persists_nvram() {
        let mut rtc = crate::cmos::CmosRtc::default();
        rtc.write_index(0x0D);
        assert_eq!(rtc.read_data(), 0x80); // valid RAM & time
        rtc.write_index(0x32);
        assert_eq!(rtc.read_data(), 0x20); // century 20xx BCD
        rtc.write_index(0x08);
        let month_bcd = rtc.read_data();
        assert!((0x01..=0x12).contains(&month_bcd));
        // NVRAM write/read roundtrip
        rtc.write_index(0x40);
        rtc.write_data(0x5A);
        assert_eq!(rtc.read_data(), 0x5A);
    }

    #[test]
    fn virtio_blk_persistent_mode_writes_to_file_and_survives_reopen() {
        use crate::virtio::blk::{DiskMode, create_raw_disk_file};
        let path = std::env::temp_dir().join("ordovm_test_persist_blk.img");
        create_raw_disk_file(&path, 1).unwrap();

        let mem = GuestMemory::with_mib(2).unwrap();
        {
            let blk = VirtioBlk::from_file_with_mode(&path, DiskMode::Persistent, "persist0").unwrap();
            let mut t = VirtioMmioTransport::new(blk, 0, 5, None);
            setup_virtqueue(&mut t, &mem, 0, 0x10000, 0x11000, 0x12000);

            let (hdr_gpa, data_gpa, status_gpa) = (0x20000, 0x21000, 0x22000);
            mem.write_u32(hdr_gpa, 1).unwrap(); // OUT
            mem.write_u64(hdr_gpa + 8, 2).unwrap(); // sector 2
            mem.write_slice(data_gpa, b"SURVIVED_DISK_PERSIST!").unwrap();
            write_desc(&mem, 0x10000, 0, hdr_gpa, 16, 1, 1);
            write_desc(&mem, 0x10000, 1, data_gpa, 512, 1, 2);
            write_desc(&mem, 0x10000, 2, status_gpa, 1, VIRTQ_DESC_F_WRITE, 0);
            mem.write_u16(0x11000 + 4, 0).unwrap();
            mem.write_u16(0x11000 + 2, 1).unwrap();
            t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
            assert_eq!(mem.read_u8(status_gpa).unwrap(), 0);

            // Flush command
            mem.write_u32(hdr_gpa, 4).unwrap(); // FLUSH
            write_desc(&mem, 0x10000, 0, hdr_gpa, 16, 1, 2);
            mem.write_u16(0x11000 + 6, 0).unwrap();
            mem.write_u16(0x11000 + 2, 2).unwrap();
            t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
            assert_eq!(mem.read_u8(status_gpa).unwrap(), 0);
        }

        // Reopen file fresh and verify sector 2 persisted!
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(&raw[1024..1024 + 22], b"SURVIVED_DISK_PERSIST!");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn virtio_blk_readonly_rejects_writes_and_get_id_works() {
        let mem = GuestMemory::with_mib(2).unwrap();
        let blk = VirtioBlk::from_bytes(vec![0u8; 4096], true, "RO-DISK-99");
        let mut t = VirtioMmioTransport::new(blk, 0, 5, None);
        setup_virtqueue(&mut t, &mem, 0, 0x10000, 0x11000, 0x12000);

        let (hdr_gpa, data_gpa, status_gpa) = (0x20000, 0x21000, 0x22000);
        mem.write_u32(hdr_gpa, 1).unwrap(); // OUT (write)
        mem.write_u64(hdr_gpa + 8, 0).unwrap();
        write_desc(&mem, 0x10000, 0, hdr_gpa, 16, 1, 1);
        write_desc(&mem, 0x10000, 1, data_gpa, 512, 1, 2);
        write_desc(&mem, 0x10000, 2, status_gpa, 1, VIRTQ_DESC_F_WRITE, 0);
        mem.write_u16(0x11000 + 4, 0).unwrap();
        mem.write_u16(0x11000 + 2, 1).unwrap();
        t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
        assert_eq!(mem.read_u8(status_gpa).unwrap(), 1); // VIRTIO_BLK_S_IOERR

        // GET_ID (type 8)
        mem.write_u32(hdr_gpa, 8).unwrap();
        write_desc(&mem, 0x10000, 1, data_gpa, 20, 1 | VIRTQ_DESC_F_WRITE, 2);
        mem.write_u16(0x11000 + 6, 0).unwrap();
        mem.write_u16(0x11000 + 2, 2).unwrap();
        t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
        assert_eq!(mem.read_u8(status_gpa).unwrap(), 0);
        let mut id_buf = [0u8; 10];
        mem.read_slice(data_gpa, &mut id_buf).unwrap();
        assert_eq!(&id_buf, b"RO-DISK-99");
    }

    #[test]
    fn virtio_blk_cow_commit_flushes_overlay_to_backing() {
        let blk = VirtioBlk::from_bytes(vec![0u8; 4096], false, "cow-commit");
        let mem = GuestMemory::with_mib(2).unwrap();
        let mut t = VirtioMmioTransport::new(blk, 0, 5, None);
        setup_virtqueue(&mut t, &mem, 0, 0x10000, 0x11000, 0x12000);
        let (hdr_gpa, data_gpa, status_gpa) = (0x20000, 0x21000, 0x22000);
        mem.write_u32(hdr_gpa, 1).unwrap();
        mem.write_u64(hdr_gpa + 8, 1).unwrap();
        mem.write_slice(data_gpa, b"COMMITTED!").unwrap();
        write_desc(&mem, 0x10000, 0, hdr_gpa, 16, 1, 1);
        write_desc(&mem, 0x10000, 1, data_gpa, 512, 1, 2);
        write_desc(&mem, 0x10000, 2, status_gpa, 1, VIRTQ_DESC_F_WRITE, 0);
        mem.write_u16(0x11000 + 4, 0).unwrap();
        mem.write_u16(0x11000 + 2, 1).unwrap();
        t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
        assert_eq!(t.device.dirty_sector_count(), 1);
        let committed = t.device.commit_overlay().unwrap();
        assert_eq!(committed, 1);
        assert_eq!(t.device.dirty_sector_count(), 0);
        // After discarding empty overlay, committed bytes still read back!
        t.device.discard_writes();
        mem.write_u32(hdr_gpa, 0).unwrap();
        write_desc(&mem, 0x10000, 1, data_gpa, 512, 1 | VIRTQ_DESC_F_WRITE, 2);
        mem.write_u16(0x11000 + 6, 0).unwrap();
        mem.write_u16(0x11000 + 2, 2).unwrap();
        t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
        let mut got = [0u8; 10];
        mem.read_slice(data_gpa, &mut got).unwrap();
        assert_eq!(&got, b"COMMITTED!");
    }

    #[test]
    fn nat_engine_handles_arp_icmp_dhcp_and_netsim_loss() {
        use crate::virtio::nat::{DNS_IP, GATEWAY_IP, GATEWAY_MAC, NatEngine, NetSimConfig, ipv4_checksum};
        let guest_mac = [0x52, 0x54, 0x00, 0xAA, 0xBB, 0xCC];
        let nat = NatEngine::new(guest_mac, NetSimConfig::internet_default(), None);

        // 1. ARP request for 10.0.2.2
        let mut arp = vec![0u8; 42];
        arp[0..6].copy_from_slice(&[0xFF; 6]);
        arp[6..12].copy_from_slice(&guest_mac);
        arp[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
        arp[14..16].copy_from_slice(&1u16.to_be_bytes());
        arp[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
        arp[18] = 6;
        arp[19] = 4;
        arp[20..22].copy_from_slice(&1u16.to_be_bytes());
        arp[22..28].copy_from_slice(&guest_mac);
        arp[28..32].copy_from_slice(&[10, 0, 2, 15]);
        arp[38..42].copy_from_slice(&GATEWAY_IP);
        nat.handle_guest_tx(&arp);
        let arp_reply = nat.pop_rx_ready().expect("ARP reply");
        assert_eq!(&arp_reply[6..12], &GATEWAY_MAC);
        assert_eq!(u16::from_be_bytes([arp_reply[20], arp_reply[21]]), 2);

        // 2. ARP request for virtual DNS 10.0.2.3
        arp[38..42].copy_from_slice(&DNS_IP);
        nat.handle_guest_tx(&arp);
        let dns_arp = nat.pop_rx_ready().expect("DNS ARP reply");
        assert_eq!(&dns_arp[28..32], &DNS_IP);

        // 3. ICMP Echo Request to 10.0.2.2
        let mut icmp = vec![0u8; 42];
        icmp[0..6].copy_from_slice(&GATEWAY_MAC);
        icmp[6..12].copy_from_slice(&guest_mac);
        icmp[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        icmp[14] = 0x45;
        icmp[16..18].copy_from_slice(&28u16.to_be_bytes());
        icmp[22] = 64;
        icmp[23] = 1; // ICMP
        icmp[26..30].copy_from_slice(&[10, 0, 2, 15]);
        icmp[30..34].copy_from_slice(&GATEWAY_IP);
        let csum = ipv4_checksum(&icmp[14..34]);
        icmp[24..26].copy_from_slice(&csum.to_be_bytes());
        icmp[34] = 8; // Echo Request
        nat.handle_guest_tx(&icmp);
        let icmp_reply = nat.pop_rx_ready().expect("ICMP Echo reply");
        assert_eq!(icmp_reply[34], 0); // Echo Reply

        // 4. DHCP DISCOVER -> OFFER & REQUEST -> ACK
        let build_dhcp = |msg_type: u8| -> Vec<u8> {
            let mut bootp = vec![0u8; 250];
            bootp[0] = 1;
            bootp[1] = 1;
            bootp[2] = 6;
            bootp[4..8].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
            bootp[28..34].copy_from_slice(&guest_mac);
            bootp[236..240].copy_from_slice(&[99, 130, 83, 99]);
            bootp[240..244].copy_from_slice(&[53, 1, msg_type, 255]);
            let udp_len = (8 + bootp.len()) as u16;
            let ip_len = (20 + udp_len as usize) as u16;
            let mut pkt = vec![0u8; 14 + ip_len as usize];
            pkt[0..6].copy_from_slice(&[0xFF; 6]);
            pkt[6..12].copy_from_slice(&guest_mac);
            pkt[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
            pkt[14] = 0x45;
            pkt[16..18].copy_from_slice(&ip_len.to_be_bytes());
            pkt[23] = 17; // UDP
            pkt[30..34].copy_from_slice(&[255, 255, 255, 255]);
            pkt[34..36].copy_from_slice(&68u16.to_be_bytes());
            pkt[36..38].copy_from_slice(&67u16.to_be_bytes());
            pkt[38..40].copy_from_slice(&udp_len.to_be_bytes());
            pkt[42..].copy_from_slice(&bootp);
            pkt
        };
        nat.handle_guest_tx(&build_dhcp(1)); // DISCOVER
        let offer = nat.pop_rx_ready().expect("DHCP OFFER");
        assert_eq!(&offer[42 + 16..42 + 20], &[10, 0, 2, 15]);
        nat.handle_guest_tx(&build_dhcp(3)); // REQUEST
        let _ack = nat.pop_rx_ready().expect("DHCP ACK");
        assert_eq!(nat.stats().dhcp_leases, 1);

        // 5. NetSim 100% packet loss drops all packets cleanly
        nat.set_sim_config(NetSimConfig {
            latency_ms: 0,
            packet_loss_pct: 100.0,
            bandwidth_kbps: 0,
            enable_nat: true,
            port_forwards: Vec::new(),
            allow_host_loopback: false,
        });
        nat.handle_guest_tx(&arp);
        assert!(nat.pop_rx_ready().is_none());
        assert!(nat.stats().dropped_packets >= 1);
    }

    const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x11, 0x22, 0x33];

    /// A TCP packet that a guest sends to a port of this computer.
    fn tcp_from_guest(port: u16, seq: u32, ack: u32, flags: u8, window: u16, payload: &[u8]) -> Vec<u8> {
        use crate::virtio::nat::{GATEWAY_IP, GATEWAY_MAC, ipv4_checksum, transport_checksum};
        let (from, to) = ([10, 0, 2, 15], GATEWAY_IP);
        let total = (40 + payload.len()) as u16;
        let mut f = vec![0u8; 14 + total as usize];
        f[0..6].copy_from_slice(&GATEWAY_MAC);
        f[6..12].copy_from_slice(&GUEST_MAC);
        f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        f[14] = 0x45;
        f[16..18].copy_from_slice(&total.to_be_bytes());
        f[22] = 64;
        f[23] = 6;
        f[26..30].copy_from_slice(&from);
        f[30..34].copy_from_slice(&to);
        let ics = ipv4_checksum(&f[14..34]);
        f[24..26].copy_from_slice(&ics.to_be_bytes());
        f[34..36].copy_from_slice(&40000u16.to_be_bytes());
        f[36..38].copy_from_slice(&port.to_be_bytes());
        f[38..42].copy_from_slice(&seq.to_be_bytes());
        f[42..46].copy_from_slice(&ack.to_be_bytes());
        f[46] = 0x50;
        f[47] = flags;
        f[48..50].copy_from_slice(&window.to_be_bytes());
        f[54..].copy_from_slice(payload);
        let tcs = transport_checksum(from, to, 6, &f[34..]);
        f[50..52].copy_from_slice(&tcs.to_be_bytes());
        f
    }

    /// Poll until something comes, for a while: the first packet and what it carries.
    fn next_tcp(nat: &crate::virtio::nat::NatEngine, wait: std::time::Duration) -> Option<(Vec<u8>, Vec<u8>)> {
        let begin = std::time::Instant::now();
        while begin.elapsed() < wait {
            nat.poll_once();
            if let Some(f) = nat.pop_rx_ready() {
                let data = f[34 + usize::from(f[46] >> 4) * 4..].to_vec();
                return Some((f, data));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn a_guest_that_is_busy_gets_the_rest_of_a_download_later() {
        use crate::virtio::nat::{NatEngine, NetSimConfig};
        use std::io::Write;
        use std::time::Duration;
        const SIZE: usize = 300_000;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.write_all(&(0..SIZE).map(|i| (i % 251) as u8).collect::<Vec<_>>()).unwrap();
        });
        let nat = NatEngine::new(GUEST_MAC, NetSimConfig { allow_host_loopback: true, ..NetSimConfig::internet_default() }, None);
        nat.handle_guest_tx(&tcp_from_guest(port, 1000, 0, 0x02, 65535, &[]));
        let (answer, _) = next_tcp(&nat, Duration::from_secs(5)).expect("SYN-ACK");
        let first = u32::from_be_bytes(answer[38..42].try_into().unwrap()).wrapping_add(1);
        let say = |got: usize, window: u16| {
            nat.handle_guest_tx(&tcp_from_guest(port, 1001, first.wrapping_add(got as u32), 0x10, window, &[]));
        };

        let mut got: Vec<u8> = Vec::new();
        say(0, 8000);
        while got.len() < SIZE {
            // What comes is all there is room for; then the program in the guest does something else.
            let mut room = 8000;
            while room > 0 && got.len() < SIZE {
                let (_, data) = next_tcp(&nat, Duration::from_secs(5)).expect("the next piece");
                assert!(data.len() <= room, "{} bytes for a guest with room for {room}", data.len());
                room -= data.len();
                got.extend(data);
            }
            say(got.len(), 0);
            if got.len() < 30_000 {
                let early = next_tcp(&nat, Duration::from_millis(100)).map(|(_, data)| data.len());
                assert!(got.len() == SIZE || early.is_none(), "{early:?} bytes for a guest without room");
            }
            say(got.len(), 8000);
        }
        assert!(got.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8));
        server.join().unwrap();
    }

    #[test]
    fn all_that_a_guest_has_sent_arrives_and_so_does_the_answer() {
        use crate::virtio::nat::{NatEngine, NetSimConfig};
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};
        const SIZE: usize = 6_000_000;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            // Busy with something else at first, so everything on the way is full.
            std::thread::sleep(Duration::from_millis(500));
            let mut all = Vec::new();
            s.read_to_end(&mut all).unwrap();
            s.write_all(b"got it").unwrap();
            all
        });
        let nat = NatEngine::new(GUEST_MAC, NetSimConfig { allow_host_loopback: true, ..NetSimConfig::internet_default() }, None);
        nat.handle_guest_tx(&tcp_from_guest(port, 1000, 0, 0x02, 65535, &[]));
        let (answer, _) = next_tcp(&nat, Duration::from_secs(5)).expect("SYN-ACK");
        let number = |f: &[u8], at: usize| u32::from_be_bytes(f[at..at + 4].try_into().unwrap());
        let ack = number(&answer, 38).wrapping_add(1);
        nat.handle_guest_tx(&tcp_from_guest(port, 1001, ack, 0x10, 65535, &[]));

        let data: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
        let (mut sent, mut taken, mut room) = (0, 0, 65535);
        let (mut said, mut ended) = (Vec::new(), false);
        let begin = Instant::now();
        while !ended {
            assert!(begin.elapsed() < Duration::from_secs(30), "{taken} of {SIZE} taken, then {said:?}");
            while sent < SIZE && sent - taken < room {
                let piece = 1440.min(SIZE - sent).min(room - (sent - taken));
                // The last piece says that there is no more.
                let flags = if sent + piece == SIZE { 0x19 } else { 0x18 };
                nat.handle_guest_tx(&tcp_from_guest(port, 1001 + sent as u32, ack, flags, 65535, &data[sent..sent + piece]));
                sent += piece;
            }
            nat.poll_once();
            while let Some(f) = nat.pop_rx_ready() {
                assert_eq!(f[47] & 0x04, 0, "reset");
                taken = taken.max(number(&f, 42).wrapping_sub(1001) as usize);
                room = usize::from(u16::from_be_bytes([f[48], f[49]]));
                said.extend_from_slice(&f[34 + usize::from(f[46] >> 4) * 4..]);
                ended |= f[47] & 0x01 != 0;
            }
        }
        // The end counts as one more.
        assert_eq!((taken, said.as_slice()), (SIZE + 1, &b"got it"[..]));
        assert!(server.join().unwrap() == data);
        assert_eq!(nat.stats().active_tcp_flows, 1);
        nat.handle_guest_tx(&tcp_from_guest(port, 1002 + SIZE as u32, ack + 7, 0x10, 65535, &[]));
        nat.poll_once();
        assert_eq!(nat.stats().active_tcp_flows, 0);
    }

    #[test]
    fn a_question_to_the_name_server_can_be_too_long() {
        use crate::virtio::nat::{DNS_IP, GATEWAY_MAC, NatEngine, NetSimConfig, ipv4_checksum};
        // `localhost`, and then parts that are no text.
        let mut question = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 9];
        question.extend_from_slice(b"localhost");
        while question.len() < 65_000 {
            question.extend_from_slice(&[0xFF; 256]);
        }
        question.extend_from_slice(&[0, 0, 1, 0, 1]);
        let len = question.len() as u16 + 8;
        let mut f = vec![0u8; 42];
        f[0..6].copy_from_slice(&GATEWAY_MAC);
        f[6..12].copy_from_slice(&GUEST_MAC);
        (f[12], f[14], f[22], f[23]) = (0x08, 0x45, 64, 17);
        f[16..18].copy_from_slice(&(len + 20).to_be_bytes());
        f[26..30].copy_from_slice(&[10, 0, 2, 15]);
        f[30..34].copy_from_slice(&DNS_IP);
        let sum = ipv4_checksum(&f[14..34]);
        f[24..26].copy_from_slice(&sum.to_be_bytes());
        f[34..40].copy_from_slice(&[0x13, 0x88, 0, 53, (len >> 8) as u8, len as u8]);
        f.extend_from_slice(&question);
        let nat = NatEngine::new(GUEST_MAC, NetSimConfig::internet_default(), None);
        nat.handle_guest_tx(&f);
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(nat.pop_rx_ready().is_none());
        assert_eq!(nat.stats().dropped_packets, 1);
    }

    #[test]
    fn nat_tcp_proxy_connects_to_local_tcp_echo_server_and_transfers_data() {
        use crate::virtio::nat::{NatEngine, NetSimConfig};
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 64];
                if let Ok(n) = s.read(&mut buf) {
                    let _ = s.write_all(b"ECHO:");
                    let _ = s.write_all(&buf[..n]);
                }
            }
        });

        // Host loopback via the opt-in SLIRP alias.
        let nat = NatEngine::new(GUEST_MAC, NetSimConfig { allow_host_loopback: true, ..NetSimConfig::internet_default() }, None);

        let build_tcp = |seq: u32, ack: u32, flags: u8, payload: &[u8]| tcp_from_guest(port, seq, ack, flags, 65535, payload);

        // 1. SYN
        nat.handle_guest_tx(&build_tcp(1000, 0, 0x02, &[]));
        let mut synack = None;
        for _ in 0..50 {
            nat.poll_once();
            if let Some(f) = nat.pop_rx_ready() {
                synack = Some(f);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let sa = synack.expect("TCP SYN-ACK from local NAT server");
        assert_eq!(sa[47] & 0x12, 0x12); // SYN|ACK
        let srv_isn = u32::from_be_bytes(sa[38..42].try_into().unwrap());

        // 2. ACK + PSH payload "PING-NAT"
        nat.handle_guest_tx(&build_tcp(1001, srv_isn + 1, 0x10, &[]));
        nat.handle_guest_tx(&build_tcp(1001, srv_isn + 1, 0x18, b"PING-NAT"));

        let mut received = Vec::new();
        for _ in 0..50 {
            nat.poll_once();
            while let Some(f) = nat.pop_rx_ready() {
                let tcp_off = 34 + (((f[46] >> 4) as usize) * 4);
                if tcp_off < f.len() {
                    received.extend_from_slice(&f[tcp_off..]);
                }
            }
            if received.windows(13).any(|w| w == b"ECHO:PING-NAT") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            received.windows(13).any(|w| w == b"ECHO:PING-NAT"),
            "expected ECHO:PING-NAT, got {:?}",
            String::from_utf8_lossy(&received)
        );
        let _ = srv.join();
    }

    #[test]
    fn virtio_9p_refuses_symlinks_that_escape_the_share() {
        use crate::virtio::p9::Virtio9p;
        let base = std::env::temp_dir().join(format!("ordovm_9p_symlink_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let share = base.join("share");
        let outside = base.join("outside");
        std::fs::create_dir_all(&share).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"HOST_SECRET").unwrap();

        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, share.join("escape")).or_else(|_| {
            // NTFS junctions need no special privilege, unlike symlinks.
            let status = std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(share.join("escape"))
                .arg(&outside)
                .stdout(std::process::Stdio::null())
                .status()?;
            if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other("mklink /J failed"))
            }
        });
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, share.join("escape"));
        if linked.is_err() {
            // Creating symlinks needs Developer Mode / admin on Windows; nothing to test.
            let _ = std::fs::remove_dir_all(&base);
            return;
        }

        let mut p9 = Virtio9p::new("share", share.clone(), false).unwrap();
        let msg = |ty: u8, tag: u16, body: &[u8]| -> Vec<u8> {
            let mut m = ((7 + body.len()) as u32).to_le_bytes().to_vec();
            m.push(ty);
            m.extend_from_slice(&tag.to_le_bytes());
            m.extend_from_slice(body);
            m
        };
        let s = |v: &str| -> Vec<u8> {
            let mut out = (v.len() as u16).to_le_bytes().to_vec();
            out.extend_from_slice(v.as_bytes());
            out
        };
        let mut ab = 1u32.to_le_bytes().to_vec();
        ab.extend_from_slice(&u32::MAX.to_le_bytes());
        ab.extend_from_slice(&s("root"));
        ab.extend_from_slice(&s(""));
        ab.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(p9.handle_message(&msg(104, 1, &ab))[4], 105);

        let mut wb = 1u32.to_le_bytes().to_vec();
        wb.extend_from_slice(&2u32.to_le_bytes());
        wb.extend_from_slice(&2u16.to_le_bytes());
        wb.extend_from_slice(&s("escape"));
        wb.extend_from_slice(&s("secret.txt"));
        let r = p9.handle_message(&msg(110, 2, &wb));
        assert_eq!(r[4], 7, "walk through an escaping symlink must fail with Rlerror");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn virtio_9p_full_filesystem_lifecycle_and_jail_protection() {
        use crate::virtio::p9::Virtio9p;
        let dir = std::env::temp_dir().join("ordovm_test_9p_jail");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("seed.txt"), b"HOST_9P_DATA").unwrap();

        let mut p9 = Virtio9p::new("hostshare", dir.clone(), false).unwrap();

        let build_msg = |ty: u8, tag: u16, body: &[u8]| -> Vec<u8> {
            let mut m = Vec::with_capacity(7 + body.len());
            m.extend_from_slice(&((7 + body.len()) as u32).to_le_bytes());
            m.push(ty);
            m.extend_from_slice(&tag.to_le_bytes());
            m.extend_from_slice(body);
            m
        };
        let enc_str = |s: &str| -> Vec<u8> {
            let mut v = (s.len() as u16).to_le_bytes().to_vec();
            v.extend_from_slice(s.as_bytes());
            v
        };

        // 1. Tversion (100)
        let mut vb = 65536u32.to_le_bytes().to_vec();
        vb.extend_from_slice(&enc_str("9P2000.L"));
        let r_ver = p9.handle_message(&build_msg(100, 1, &vb));
        assert_eq!(r_ver[4], 101); // Rversion

        // 2. Tattach (104) fid=1
        let mut ab = Vec::new();
        ab.extend_from_slice(&1u32.to_le_bytes()); // fid
        ab.extend_from_slice(&u32::MAX.to_le_bytes()); // afid
        ab.extend_from_slice(&enc_str("root"));
        ab.extend_from_slice(&enc_str(""));
        ab.extend_from_slice(&0u32.to_le_bytes());
        let r_att = p9.handle_message(&build_msg(104, 2, &ab));
        assert_eq!(r_att[4], 105); // Rattach

        // 3. Path traversal jail test: walking `..` from root stays inside root (cannot escape!)
        let mut wb = Vec::new();
        wb.extend_from_slice(&1u32.to_le_bytes());
        wb.extend_from_slice(&2u32.to_le_bytes());
        wb.extend_from_slice(&2u16.to_le_bytes());
        wb.extend_from_slice(&enc_str(".."));
        wb.extend_from_slice(&enc_str("seed.txt"));
        let r_walk = p9.handle_message(&build_msg(110, 3, &wb));
        assert_eq!(r_walk[4], 111); // Rwalk succeeded inside jail!

        // 4. Reject slash injection in component name
        let mut bad_w = Vec::new();
        bad_w.extend_from_slice(&1u32.to_le_bytes());
        bad_w.extend_from_slice(&3u32.to_le_bytes());
        bad_w.extend_from_slice(&1u16.to_le_bytes());
        bad_w.extend_from_slice(&enc_str("../Windows"));
        let r_bad = p9.handle_message(&build_msg(110, 4, &bad_w));
        assert_eq!(r_bad[4], 7); // Rlerror (EINVAL)

        // 5. Tlopen + Tread of fid=2 ("seed.txt")
        let mut ob = Vec::new();
        ob.extend_from_slice(&2u32.to_le_bytes());
        ob.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(p9.handle_message(&build_msg(12, 5, &ob))[4], 13);

        let mut rb = Vec::new();
        rb.extend_from_slice(&2u32.to_le_bytes());
        rb.extend_from_slice(&0u64.to_le_bytes());
        rb.extend_from_slice(&64u32.to_le_bytes());
        let r_rd = p9.handle_message(&build_msg(116, 6, &rb));
        assert_eq!(r_rd[4], 117);
        assert_eq!(&r_rd[11..23], b"HOST_9P_DATA");

        // 6. Tmkdir + Tlcreate + Twrite + Treaddir + Tunlinkat
        let mut mk = Vec::new();
        mk.extend_from_slice(&1u32.to_le_bytes());
        mk.extend_from_slice(&enc_str("subdir"));
        mk.extend_from_slice(&0o755u32.to_le_bytes());
        mk.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(p9.handle_message(&build_msg(72, 7, &mk))[4], 73);
        assert!(dir.join("subdir").is_dir());

        // Clone root fid 1 -> fid 10, create "new.txt" and write
        let mut clone_w = Vec::new();
        clone_w.extend_from_slice(&1u32.to_le_bytes());
        clone_w.extend_from_slice(&10u32.to_le_bytes());
        clone_w.extend_from_slice(&0u16.to_le_bytes());
        assert_eq!(p9.handle_message(&build_msg(110, 8, &clone_w))[4], 111);

        let mut cr = Vec::new();
        cr.extend_from_slice(&10u32.to_le_bytes());
        cr.extend_from_slice(&enc_str("new.txt"));
        cr.extend_from_slice(&2u32.to_le_bytes());
        cr.extend_from_slice(&0o644u32.to_le_bytes());
        cr.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(p9.handle_message(&build_msg(14, 9, &cr))[4], 15);

        let mut wr = Vec::new();
        wr.extend_from_slice(&10u32.to_le_bytes());
        wr.extend_from_slice(&0u64.to_le_bytes());
        wr.extend_from_slice(&9u32.to_le_bytes());
        wr.extend_from_slice(b"9P_WRITER");
        assert_eq!(p9.handle_message(&build_msg(118, 10, &wr))[4], 119);
        // Clunk before reading/removing on Windows
        assert_eq!(p9.handle_message(&build_msg(120, 11, &10u32.to_le_bytes()))[4], 121);
        assert_eq!(std::fs::read(dir.join("new.txt")).unwrap(), b"9P_WRITER");

        // Treaddir root (fid 1)
        let mut rd_dir = Vec::new();
        rd_dir.extend_from_slice(&1u32.to_le_bytes());
        rd_dir.extend_from_slice(&0u64.to_le_bytes());
        rd_dir.extend_from_slice(&4096u32.to_le_bytes());
        let r_ls = p9.handle_message(&build_msg(40, 12, &rd_dir));
        assert_eq!(r_ls[4], 41);
        assert!(r_ls.windows(8).any(|w| w == b"seed.txt"));
        assert!(r_ls.windows(6).any(|w| w == b"subdir"));

        // Tstatfs (8)
        assert_eq!(p9.handle_message(&build_msg(8, 13, &1u32.to_le_bytes()))[4], 9);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bus_acpi_s5_and_reset_ports_trigger_reset_signal() {
        use crate::bus::DeviceBus;
        use crate::cmos::ResetSignal;
        use ordovm_hv::IoHandler;
        let mem = Arc::new(GuestMemory::with_mib(2).unwrap());
        let ctrl = Arc::new(RecordingVmControl {
            irqs: Mutex::new(Vec::new()),
        });
        let ioapic = Arc::new(Mutex::new(IoApic::new(ctrl)));
        let uart = Arc::new(Mutex::new(Uart16550::new(None, false)));
        let reset = ResetSignal::default();
        let mut bus = DeviceBus::new(mem, uart, ioapic, reset.clone());

        // ACPI S5 sleep without SLP_EN bit 5 should NOT trigger reset
        bus.pio_write(0x604, &[0x14]);
        assert!(!reset.is_triggered());
        // With SLP_EN bit 5 (0x20) -> MUST trigger poweroff!
        bus.pio_write(0x604, &[0x34]);
        assert!(reset.is_triggered() && !reset.wants_restart());

        reset.clear();
        bus.pio_write(0x606, &[0xFE]); // ACPI RESET_REG
        assert!(reset.is_triggered() && reset.wants_restart());

        reset.clear();
        bus.pio_write(0xCF9, &[0x06]); // PCI reset
        assert!(reset.is_triggered() && reset.wants_restart());
    }

    #[test]
    fn virtio_mmio_feature_negotiation_and_device_reset() {
        let mem = GuestMemory::with_mib(2).unwrap();
        let blk = VirtioBlk::from_bytes(vec![0u8; 4096], true, "feat-test");
        let mut t = VirtioMmioTransport::new(blk, 0, 5, None);

        // Read DeviceID (2 = block) and VendorID
        let mut dev_id = [0u8; 4];
        t.mmio_read(0x008, &mut dev_id);
        assert_eq!(u32::from_le_bytes(dev_id), 2);

        // Feature selector 0 (low 32 bits): VIRTIO_BLK_F_RO (1<<5) | VIRTIO_BLK_F_FLUSH (1<<9)
        t.mmio_write(0x014, &0u32.to_le_bytes(), &mem);
        let mut f_lo = [0u8; 4];
        t.mmio_read(0x010, &mut f_lo);
        let lo = u32::from_le_bytes(f_lo);
        assert_ne!(lo & (1 << 5), 0);
        assert_ne!(lo & (1 << 9), 0);

        // Feature selector 1 (high 32 bits): VIRTIO_F_VERSION_1 (bit 0 of high word = bit 32)
        t.mmio_write(0x014, &1u32.to_le_bytes(), &mem);
        let mut f_hi = [0u8; 4];
        t.mmio_read(0x010, &mut f_hi);
        assert_ne!(u32::from_le_bytes(f_hi) & 1, 0);

        // Status write -> 0 resets status and transport cleanly
        t.mmio_write(0x070, &0x0Fu32.to_le_bytes(), &mem);
        let mut st = [0u8; 4];
        t.mmio_read(0x070, &mut st);
        assert_eq!(u32::from_le_bytes(st), 0x0F);
        t.mmio_write(0x070, &0u32.to_le_bytes(), &mem);
        t.mmio_read(0x070, &mut st);
        assert_eq!(u32::from_le_bytes(st), 0);
    }

    #[test]
    fn virtio_input_swipe_key_and_bounds_clamping() {
        let inj = InputInjector::new(720, 1280);
        inj.inject_swipe(0, 0, 9999, 9999, 4);
        assert!(inj.pending_count() >= 15);
        let prev = inj.pending_count();
        inj.inject_key(28); // KEY_ENTER
        assert_eq!(inj.pending_count(), prev + 4);
    }

    #[test]
    fn virtio_gpu_resize_downscale_and_bgrx_opaque_alpha() {
        let disp = DisplayHandle::new(64, 64);
        disp.set_rgba_frame(64, 64, vec![0x88; 64 * 64 * 4]);
        let png_full = disp.capture_encoded(ScreenshotFormat::Png, None).unwrap();
        let png_small = disp.capture_encoded(ScreenshotFormat::Png, Some(16)).unwrap();
        assert_eq!(&png_full[0..4], b"\x89PNG");
        assert_eq!(&png_small[0..4], b"\x89PNG");
        assert!(png_small.len() <= png_full.len() + 64);
    }

    #[test]
    fn a_guest_hears_of_another_size_for_its_screen() {
        let mem = GuestMemory::with_mib(2).unwrap();
        let disp = DisplayHandle::new(1024, 768);
        let mut t = VirtioMmioTransport::new(VirtioGpu::new(disp.clone()), 4, 9, None);
        setup_virtqueue(&mut t, &mem, 0, 0x10000, 0x11000, 0x12000);
        let mut asked = 0;
        let mut size = |t: &mut VirtioMmioTransport<VirtioGpu>| {
            let mut ask = vec![0u8; 24];
            ask[..4].copy_from_slice(&0x0100u32.to_le_bytes());
            mem.write_slice(0x20000, &ask).unwrap();
            write_desc(&mem, 0x10000, 0, 0x20000, 24, 1, 1);
            write_desc(&mem, 0x10000, 1, 0x21000, 408, VIRTQ_DESC_F_WRITE, 0);
            mem.write_u16(0x11000 + 4 + asked * 2, 0).unwrap();
            asked += 1;
            mem.write_u16(0x11000 + 2, asked as u16).unwrap();
            t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
            t.mmio_write(0x064, &1u32.to_le_bytes(), &mem);
            (mem.read_u32(0x21000 + 32).unwrap(), mem.read_u32(0x21000 + 36).unwrap())
        };
        let read = |t: &VirtioMmioTransport<VirtioGpu>, at: u64| {
            let mut word = [0; 4];
            t.mmio_read(at, &mut word);
            u32::from_le_bytes(word)
        };
        assert_eq!(size(&mut t), (1024, 768));
        // It is told only when its driver listens, and only once.
        disp.ask_for_size(1024, 768);
        disp.ask_for_size(1366, 700);
        t.poll_host(&mem);
        assert_eq!(read(&t, 0x060), 0);
        t.mmio_write(0x070, &15u32.to_le_bytes(), &mem);
        t.poll_host(&mem);
        assert_eq!((read(&t, 0x060), read(&t, 0x100), read(&t, 0x0FC)), (2, 1, 1));
        t.mmio_write(0x064, &2u32.to_le_bytes(), &mem);
        assert_eq!(size(&mut t), (1366, 700));
        t.mmio_write(0x104, &1u32.to_le_bytes(), &mem);
        disp.ask_for_size(1366, 700);
        t.poll_host(&mem);
        assert_eq!((read(&t, 0x060), read(&t, 0x100)), (0, 0));
    }

    #[test]
    fn virtio_gpu_returns_error_for_unknown_resource_id() {
        let mem = GuestMemory::with_mib(2).unwrap();
        let disp = DisplayHandle::new(16, 16);
        let mut t = VirtioMmioTransport::new(VirtioGpu::new(disp), 4, 9, None);
        setup_virtqueue(&mut t, &mem, 0, 0x10000, 0x11000, 0x12000);
        // TRANSFER_TO_HOST_2D for non-existent resource_id=999
        let mut cmd = vec![0u8; 56];
        cmd[0..4].copy_from_slice(&0x0105u32.to_le_bytes());
        cmd[48..52].copy_from_slice(&999u32.to_le_bytes());
        mem.write_slice(0x20000, &cmd).unwrap();
        write_desc(&mem, 0x10000, 0, 0x20000, 56, 1, 1);
        write_desc(&mem, 0x10000, 1, 0x21000, 64, VIRTQ_DESC_F_WRITE, 0);
        mem.write_u16(0x11000 + 4, 0).unwrap();
        mem.write_u16(0x11000 + 2, 1).unwrap();
        t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
        assert_eq!(mem.read_u32(0x21000).unwrap(), 0x1202); // RESP_ERR_INVALID_RESOURCE_ID
    }

    #[test]
    fn virtio_9p_lets_everybody_write_only_when_told_to() {
        use crate::virtio::p9::Virtio9p;
        let dir = std::env::temp_dir().join("ordovm_test_9p_everyone");
        std::fs::create_dir_all(&dir).unwrap();
        for (everyone, read_only, expected) in [(false, false, 0o755), (true, false, 0o777), (true, true, 0o755)] {
            let mut p9 = Virtio9p::new("share", dir.clone(), read_only).unwrap().for_everyone(everyone);
            // Tattach fid=1 as `root`, then Tgetattr of it.
            let mut attach = vec![25, 0, 0, 0, 104, 1, 0, 1, 0, 0, 0, 255, 255, 255, 255, 4, 0];
            attach.extend_from_slice(b"root\0\0\0\0\0\0");
            attach[0] = attach.len() as u8;
            assert_eq!(p9.handle_message(&attach)[4], 105);
            let attributes = p9.handle_message(&[19, 0, 0, 0, 24, 2, 0, 1, 0, 0, 0, 255, 7, 0, 0, 0, 0, 0, 0]);
            assert_eq!(attributes[4], 25);
            let mode = u32::from_le_bytes(attributes[28..32].try_into().unwrap());
            assert_eq!(mode, 0o040000 | expected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn virtio_9p_readonly_rejects_create_mkdir_write_unlink() {
        use crate::virtio::p9::Virtio9p;
        let dir = std::env::temp_dir().join("ordovm_test_9p_ro");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut p9 = Virtio9p::new("roshare", dir.clone(), true).unwrap();

        let build = |ty: u8, tag: u16, body: &[u8]| -> Vec<u8> {
            let mut m = Vec::with_capacity(7 + body.len());
            m.extend_from_slice(&((7 + body.len()) as u32).to_le_bytes());
            m.push(ty);
            m.extend_from_slice(&tag.to_le_bytes());
            m.extend_from_slice(body);
            m
        };
        let enc_s = |s: &str| -> Vec<u8> {
            let mut v = (s.len() as u16).to_le_bytes().to_vec();
            v.extend_from_slice(s.as_bytes());
            v
        };
        // Attach fid=1
        let mut ab = 1u32.to_le_bytes().to_vec();
        ab.extend_from_slice(&u32::MAX.to_le_bytes());
        ab.extend_from_slice(&enc_s("root"));
        ab.extend_from_slice(&enc_s(""));
        ab.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(p9.handle_message(&build(104, 1, &ab))[4], 105);

        // Tmkdir must fail with Rlerror(EACCES=13)
        let mut mk = 1u32.to_le_bytes().to_vec();
        mk.extend_from_slice(&enc_s("nope"));
        mk.extend_from_slice(&0o755u32.to_le_bytes());
        mk.extend_from_slice(&0u32.to_le_bytes());
        let r = p9.handle_message(&build(72, 2, &mk));
        assert_eq!(r[4], 7);
        assert_eq!(u32::from_le_bytes(r[7..11].try_into().unwrap()), 13);

        // Tlcreate must fail with Rlerror(EACCES=13)
        let mut cr = 1u32.to_le_bytes().to_vec();
        cr.extend_from_slice(&enc_s("nope.txt"));
        cr.extend_from_slice(&2u32.to_le_bytes());
        cr.extend_from_slice(&0o644u32.to_le_bytes());
        cr.extend_from_slice(&0u32.to_le_bytes());
        let r2 = p9.handle_message(&build(14, 3, &cr));
        assert_eq!(r2[4], 7);
        assert_eq!(u32::from_le_bytes(r2[7..11].try_into().unwrap()), 13);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn virtio_9p_config_space_advertises_mount_tag() {
        use crate::virtio::mmio::VirtioDevice;
        use crate::virtio::p9::Virtio9p;
        let dir = std::env::temp_dir().join("ordovm_test_9p_tag");
        let p9 = Virtio9p::new("mytag", dir.clone(), false).unwrap();
        let mut cfg = [0u8; 7];
        p9.read_config(0, &mut cfg);
        assert_eq!(u16::from_le_bytes([cfg[0], cfg[1]]), 5);
        assert_eq!(&cfg[2..7], b"mytag");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nat_refuses_host_loopback_unless_explicitly_allowed() {
        use crate::virtio::nat::{GATEWAY_IP, NetSimConfig};
        use std::net::Ipv4Addr;
        let strict = NetSimConfig::internet_default();
        assert_eq!(strict.host_target(GATEWAY_IP), None);
        assert_eq!(strict.host_target([127, 0, 0, 1]), None);
        assert_eq!(strict.host_target([127, 9, 9, 9]), None);
        assert_eq!(strict.host_target([0, 0, 0, 0]), None);
        assert_eq!(strict.host_target([224, 0, 0, 251]), None);
        assert_eq!(strict.host_target([255, 255, 255, 255]), None);
        assert_eq!(strict.host_target([1, 1, 1, 1]), Some(Ipv4Addr::new(1, 1, 1, 1)));

        let open = NetSimConfig {
            allow_host_loopback: true,
            ..NetSimConfig::internet_default()
        };
        assert_eq!(open.host_target(GATEWAY_IP), Some(Ipv4Addr::LOCALHOST));
        // Even when allowed, only the gateway alias reaches loopback.
        assert_eq!(open.host_target([127, 0, 0, 1]), None);
    }

    #[test]
    fn nat_netsim_latency_delays_delivery_until_deadline() {
        use crate::virtio::nat::{NatEngine, NetSimConfig};
        let nat = NatEngine::new(
            [0x52, 0x54, 0x00, 1, 2, 3],
            NetSimConfig {
                latency_ms: 40,
                packet_loss_pct: 0.0,
                bandwidth_kbps: 0,
                enable_nat: true,
                port_forwards: Vec::new(),
                allow_host_loopback: false,
            },
            None,
        );
        nat.push_rx_raw(vec![0u8; 64]);
        // Must NOT be immediately ready before 40ms
        assert!(nat.pop_rx_ready().is_none());
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(nat.pop_rx_ready().is_some());
    }

    #[test]
    fn nat_disabled_returns_tcp_rst_immediately() {
        use crate::virtio::nat::{GATEWAY_MAC, NatEngine, NetSimConfig};
        let gmac = [0x52, 0x54, 0x00, 1, 2, 3];
        let nat = NatEngine::new(
            gmac,
            NetSimConfig {
                enable_nat: false,
                ..Default::default()
            },
            None,
        );
        let mut f = vec![0u8; 54];
        f[0..6].copy_from_slice(&GATEWAY_MAC);
        f[6..12].copy_from_slice(&gmac);
        f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        f[14] = 0x45;
        f[16..18].copy_from_slice(&40u16.to_be_bytes());
        f[23] = 6; // TCP
        f[26..30].copy_from_slice(&[10, 0, 2, 15]);
        f[30..34].copy_from_slice(&[93, 184, 216, 34]);
        f[34..36].copy_from_slice(&12345u16.to_be_bytes());
        f[36..38].copy_from_slice(&80u16.to_be_bytes());
        f[46] = 0x50;
        f[47] = 0x02; // SYN
        nat.handle_guest_tx(&f);
        let rst = nat.pop_rx_ready().expect("RST reply when NAT disabled");
        assert_ne!(rst[47] & 0x04, 0, "RST flag set");
    }

    #[test]
    fn nat_dns_resolver_handles_aaaa_nodata_and_localhost_a_record() {
        use crate::virtio::nat::resolve_dns_query;
        // Build DNS query for "localhost" A (qtype=1)
        let mut q = vec![0xAB, 0xCD, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
        q.push(9);
        q.extend_from_slice(b"localhost");
        q.push(0);
        q.extend_from_slice(&1u16.to_be_bytes()); // QTYPE A
        q.extend_from_slice(&1u16.to_be_bytes()); // QCLASS IN
        let resp = resolve_dns_query(&q).expect("DNS A localhost");
        assert_eq!(&resp[0..2], &[0xAB, 0xCD]);
        assert!(u16::from_be_bytes([resp[6], resp[7]]) >= 1);

        // QTYPE AAAA (28) -> fast NODATA (ANCOUNT = 0)
        let mut q6 = q.clone();
        let len = q6.len();
        q6[len - 4..len - 2].copy_from_slice(&28u16.to_be_bytes());
        let resp6 = resolve_dns_query(&q6).expect("DNS AAAA nodata");
        assert_eq!(u16::from_be_bytes([resp6[6], resp6[7]]), 0);
    }

    #[test]
    fn nat_checksum_matches_rfc1071_known_vector() {
        use crate::virtio::nat::ipv4_checksum;
        let hdr: [u8; 20] = [
            0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0x00, 0x00, 0xc0, 0xa8,
            0x00, 0x01, 0xc0, 0xa8, 0x00, 0xc7,
        ];
        assert_eq!(ipv4_checksum(&hdr), 0xB861);
    }

    #[test]
    fn virtio_blk_out_of_bounds_sector_returns_ioerr() {
        let mem = GuestMemory::with_mib(2).unwrap();
        let blk = VirtioBlk::from_bytes(vec![0u8; 1024], false, "small"); // 2 sectors (0, 1)
        let mut t = VirtioMmioTransport::new(blk, 0, 5, None);
        setup_virtqueue(&mut t, &mem, 0, 0x10000, 0x11000, 0x12000);

        let (hdr_gpa, data_gpa, status_gpa) = (0x20000, 0x21000, 0x22000);
        mem.write_u32(hdr_gpa, 0).unwrap(); // READ
        mem.write_u64(hdr_gpa + 8, 99).unwrap(); // sector 99 out of bounds!
        write_desc(&mem, 0x10000, 0, hdr_gpa, 16, 1, 1);
        write_desc(&mem, 0x10000, 1, data_gpa, 512, 1 | VIRTQ_DESC_F_WRITE, 2);
        write_desc(&mem, 0x10000, 2, status_gpa, 1, VIRTQ_DESC_F_WRITE, 0);
        mem.write_u16(0x11000 + 4, 0).unwrap();
        mem.write_u16(0x11000 + 2, 1).unwrap();
        t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
        assert_eq!(mem.read_u8(status_gpa).unwrap(), 1); // IOERR
    }

    #[test]
    fn virtio_blk_unsupported_opcode_returns_unsupp() {
        let mem = GuestMemory::with_mib(2).unwrap();
        let blk = VirtioBlk::from_bytes(vec![0u8; 1024], false, "op");
        let mut t = VirtioMmioTransport::new(blk, 0, 5, None);
        setup_virtqueue(&mut t, &mem, 0, 0x10000, 0x11000, 0x12000);
        mem.write_u32(0x20000, 9999).unwrap(); // unknown request type
        write_desc(&mem, 0x10000, 0, 0x20000, 16, 1, 1);
        write_desc(&mem, 0x10000, 1, 0x22000, 1, VIRTQ_DESC_F_WRITE, 0);
        mem.write_u16(0x11000 + 4, 0).unwrap();
        mem.write_u16(0x11000 + 2, 1).unwrap();
        t.mmio_write(0x050, &0u32.to_le_bytes(), &mem);
        assert_eq!(mem.read_u8(0x22000).unwrap(), 2); // VIRTIO_BLK_S_UNSUPP
    }

    #[test]
    fn shared_device_bus_supports_concurrent_lock_access() {
        use crate::bus::{DeviceBus, SharedDeviceBus};
        use crate::cmos::ResetSignal;
        use ordovm_hv::IoHandler;
        let mem = Arc::new(GuestMemory::with_mib(2).unwrap());
        let ctrl = Arc::new(RecordingVmControl { irqs: Mutex::new(Vec::new()) });
        let bus = SharedDeviceBus::new(DeviceBus::new(
            mem,
            Arc::new(Mutex::new(Uart16550::new(None, false))),
            Arc::new(Mutex::new(IoApic::new(ctrl))),
            ResetSignal::default(),
        ));
        let mut b1 = bus.clone();
        let mut b2 = bus.clone();
        let h1 = std::thread::spawn(move || {
            for _ in 0..50 {
                b1.pio_write(0x3F8, b"A");
            }
        });
        let h2 = std::thread::spawn(move || {
            for _ in 0..50 {
                b2.pio_write(0x3F8, b"B");
            }
        });
        h1.join().unwrap();
        h2.join().unwrap();
        assert_eq!(bus.inner.lock().unwrap().uart.lock().unwrap().tx_bytes().len(), 100);
    }

    #[test]
    fn virtqueue_handles_indirect_descriptor_table_and_ring_wraparound() {
        use crate::virtio::queue::{VIRTQ_DESC_F_INDIRECT, VIRTQ_DESC_F_NEXT, VirtQueue};
        let mem = GuestMemory::with_mib(2).unwrap();
        let mut q = VirtQueue::new(4);
        q.size = 4;
        q.desc_addr = 0x10000;
        q.driver_addr = 0x11000;
        q.device_addr = 0x12000;
        q.ready = true;

        // Build indirect descriptor table at 0x15000 with 2 chained entries
        let ind_table = 0x15000u64;
        mem.write_slice(0x20000, b"PART1").unwrap();
        mem.write_slice(0x21000, b"PART2").unwrap();
        write_desc(&mem, ind_table, 0, 0x20000, 5, VIRTQ_DESC_F_NEXT, 1);
        write_desc(&mem, ind_table, 1, 0x21000, 5, 0, 0);

        // Push 6 chains through size-4 ring to exercise wraparound cleanly
        for i in 0..6u16 {
            let slot = i % 4;
            write_desc(&mem, q.desc_addr, slot, ind_table, 32, VIRTQ_DESC_F_INDIRECT, 0);
            mem.write_u16(q.driver_addr + 4 + (slot as u64) * 2, slot).unwrap();
            mem.write_u16(q.driver_addr + 2, i + 1).unwrap();
            let chain = q.pop(&mem).expect("pop indirect chain");
            assert_eq!(chain.read_all(&mem).unwrap(), b"PART1PART2");
            q.add_used(&mem, chain.head_index, 10);
        }
        assert_eq!(q.next_avail, 6);
        assert_eq!(q.next_used, 6);
    }

    #[test]
    fn virtio_9p_rename_truncate_getattr_fsync_lock_and_unlink() {
        use crate::virtio::p9::Virtio9p;
        let dir = std::env::temp_dir().join(format!("ordovm_9p_ops_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"0123456789").unwrap();
        let mut p9 = Virtio9p::new("ops", dir.clone(), false).unwrap();

        let build = |ty: u8, tag: u16, body: &[u8]| -> Vec<u8> {
            let mut m = Vec::with_capacity(7 + body.len());
            m.extend_from_slice(&((7 + body.len()) as u32).to_le_bytes());
            m.push(ty);
            m.extend_from_slice(&tag.to_le_bytes());
            m.extend_from_slice(body);
            m
        };
        let enc_s = |s: &str| -> Vec<u8> {
            let mut v = (s.len() as u16).to_le_bytes().to_vec();
            v.extend_from_slice(s.as_bytes());
            v
        };

        // Attach root fid=1
        let mut ab = 1u32.to_le_bytes().to_vec();
        ab.extend_from_slice(&u32::MAX.to_le_bytes());
        ab.extend_from_slice(&enc_s("root"));
        ab.extend_from_slice(&enc_s(""));
        ab.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(p9.handle_message(&build(104, 1, &ab))[4], 105);

        // Walk fid=2 -> a.txt
        let mut wb = 1u32.to_le_bytes().to_vec();
        wb.extend_from_slice(&2u32.to_le_bytes());
        wb.extend_from_slice(&1u16.to_le_bytes());
        wb.extend_from_slice(&enc_s("a.txt"));
        assert_eq!(p9.handle_message(&build(110, 2, &wb))[4], 111);

        // Tgetattr (24) on fid=2
        let mut ga = 2u32.to_le_bytes().to_vec();
        ga.extend_from_slice(&0x7FFu64.to_le_bytes());
        assert_eq!(p9.handle_message(&build(24, 3, &ga))[4], 25);

        // Tsetattr (26) truncate size -> 4 bytes
        let mut sa = 2u32.to_le_bytes().to_vec();
        sa.extend_from_slice(&0x08u32.to_le_bytes()); // P9_SETATTR_SIZE
        sa.extend_from_slice(&0u32.to_le_bytes()); // mode
        sa.extend_from_slice(&0u32.to_le_bytes()); // uid
        sa.extend_from_slice(&0u32.to_le_bytes()); // gid
        sa.extend_from_slice(&4u64.to_le_bytes()); // size = 4
        sa.extend_from_slice(&[0u8; 32]); // atime/mtime
        assert_eq!(p9.handle_message(&build(26, 4, &sa))[4], 27);
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"0123");

        // Tfsync (50), Tlock (52), Tgetlock (54), Tflush (108)
        let mut fs_b = 2u32.to_le_bytes().to_vec();
        fs_b.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(p9.handle_message(&build(50, 5, &fs_b))[4], 51);
        assert_eq!(p9.handle_message(&build(52, 6, &[]))[4], 53);
        assert_eq!(p9.handle_message(&build(54, 7, &[]))[4], 55);
        assert_eq!(p9.handle_message(&build(108, 8, &1u16.to_le_bytes()))[4], 109);
        assert_eq!(p9.handle_message(&build(120, 9, &2u32.to_le_bytes()))[4], 121);

        // Trenameat (74) a.txt -> b.txt
        let mut rn = 1u32.to_le_bytes().to_vec();
        rn.extend_from_slice(&enc_s("a.txt"));
        rn.extend_from_slice(&1u32.to_le_bytes());
        rn.extend_from_slice(&enc_s("b.txt"));
        assert_eq!(p9.handle_message(&build(74, 10, &rn))[4], 75);
        assert!(!dir.join("a.txt").exists());
        assert!(dir.join("b.txt").exists());

        // Tunlinkat (76) remove b.txt
        let mut ul = 1u32.to_le_bytes().to_vec();
        ul.extend_from_slice(&enc_s("b.txt"));
        ul.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(p9.handle_message(&build(76, 11, &ul))[4], 77);
        assert!(!dir.join("b.txt").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nat_gateway_ip_10_0_2_2_forwards_tcp_to_host_localhost() {
        use crate::virtio::nat::{GATEWAY_IP, GATEWAY_MAC, NatEngine, NetSimConfig, ipv4_checksum, transport_checksum};
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.write_all(b"HOST_LOCALHOST_REACHED");
            }
        });

        let gmac = [0x52, 0x54, 0x00, 9, 8, 7];
        let gip = [10, 0, 2, 15];
        let nat = NatEngine::new(gmac, NetSimConfig { allow_host_loopback: true, ..NetSimConfig::internet_default() }, None);

        let build_tcp = |seq: u32, ack: u32, flags: u8| -> Vec<u8> {
            let mut f = vec![0u8; 54];
            f[0..6].copy_from_slice(&GATEWAY_MAC);
            f[6..12].copy_from_slice(&gmac);
            f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
            f[14] = 0x45;
            f[16..18].copy_from_slice(&40u16.to_be_bytes());
            f[22] = 64;
            f[23] = 6;
            f[26..30].copy_from_slice(&gip);
            f[30..34].copy_from_slice(&GATEWAY_IP);
            let ics = ipv4_checksum(&f[14..34]);
            f[24..26].copy_from_slice(&ics.to_be_bytes());
            f[34..36].copy_from_slice(&41000u16.to_be_bytes());
            f[36..38].copy_from_slice(&port.to_be_bytes());
            f[38..42].copy_from_slice(&seq.to_be_bytes());
            f[42..46].copy_from_slice(&ack.to_be_bytes());
            f[46] = 0x50;
            f[47] = flags;
            f[48..50].copy_from_slice(&65535u16.to_be_bytes());
            let tcs = transport_checksum(gip, GATEWAY_IP, 6, &f[34..]);
            f[50..52].copy_from_slice(&tcs.to_be_bytes());
            f
        };

        nat.handle_guest_tx(&build_tcp(500, 0, 0x02)); // SYN to 10.0.2.2:port
        let mut synack = None;
        for _ in 0..50 {
            nat.poll_once();
            if let Some(f) = nat.pop_rx_ready() {
                synack = Some(f);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let sa = synack.expect("SYN-ACK via 10.0.2.2->127.0.0.1");
        let srv_isn = u32::from_be_bytes(sa[38..42].try_into().unwrap());
        nat.handle_guest_tx(&build_tcp(501, srv_isn + 1, 0x10)); // ACK

        let mut got = Vec::new();
        for _ in 0..50 {
            nat.poll_once();
            while let Some(f) = nat.pop_rx_ready() {
                let off = 34 + (((f[46] >> 4) as usize) * 4);
                if off < f.len() {
                    got.extend_from_slice(&f[off..]);
                }
            }
            if got.windows(22).any(|w| w == b"HOST_LOCALHOST_REACHED") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(got.windows(22).any(|w| w == b"HOST_LOCALHOST_REACHED"));
        let _ = srv.join();
    }

    #[test]
    fn nat_tcp_port_forward_host_to_guest_bidirectional_exchange() {
        use crate::virtio::nat::{
            GATEWAY_IP, GATEWAY_MAC, GUEST_DEFAULT_IP, NatEngine, NetSimConfig, PortForwardSpec,
            ipv4_checksum, transport_checksum,
        };
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        // Pick a free host port cleanly so the test never flakes.
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let host_port = probe.local_addr().unwrap().port();
        drop(probe);

        let gmac = [0x52, 0x54, 0x00, 0x11, 0x22, 0x33];
        let mut sim = NetSimConfig::internet_default();
        sim.port_forwards.push(PortForwardSpec {
            host_port,
            guest_port: 3389,
        });
        let nat = NatEngine::new(gmac, sim, None);
        assert_eq!(
            nat.active_port_forwards(),
            vec![PortForwardSpec {
                host_port,
                guest_port: 3389
            }]
        );

        let build_guest_tcp = |src_port: u16,
                               dst_port: u16,
                               seq: u32,
                               ack: u32,
                               flags: u8,
                               payload: &[u8]|
         -> Vec<u8> {
            let total_len = (40 + payload.len()) as u16;
            let mut f = vec![0u8; 14 + total_len as usize];
            f[0..6].copy_from_slice(&GATEWAY_MAC);
            f[6..12].copy_from_slice(&gmac);
            f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
            f[14] = 0x45;
            f[16..18].copy_from_slice(&total_len.to_be_bytes());
            f[22] = 64;
            f[23] = 6;
            f[26..30].copy_from_slice(&GUEST_DEFAULT_IP);
            f[30..34].copy_from_slice(&GATEWAY_IP);
            let ics = ipv4_checksum(&f[14..34]);
            f[24..26].copy_from_slice(&ics.to_be_bytes());
            f[34..36].copy_from_slice(&src_port.to_be_bytes());
            f[36..38].copy_from_slice(&dst_port.to_be_bytes());
            f[38..42].copy_from_slice(&seq.to_be_bytes());
            f[42..46].copy_from_slice(&ack.to_be_bytes());
            f[46] = 0x50;
            f[47] = flags;
            f[48..50].copy_from_slice(&65535u16.to_be_bytes());
            f[54..].copy_from_slice(payload);
            let tcs = transport_checksum(GUEST_DEFAULT_IP, GATEWAY_IP, 6, &f[34..]);
            f[50..52].copy_from_slice(&tcs.to_be_bytes());
            f
        };

        // 1. Host client connects to 127.0.0.1:<host_port> and sends a request
        let client_handle = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", host_port)).unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                .unwrap();
            stream.write_all(b"PING-FROM-HOST").unwrap();
            let mut reply = [0u8; 64];
            let n = stream.read(&mut reply).unwrap();
            reply[..n].to_vec()
        });

        // 2. Guest receives inbound SYN on port 3389 from GATEWAY_IP:<ephem_port>
        let mut syn_frame = None;
        for _ in 0..80 {
            nat.poll_once();
            if let Some(f) = nat.pop_rx_ready() {
                syn_frame = Some(f);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let syn = syn_frame.expect("NatEngine must emit inbound SYN to guest");
        let host_ephem_port = u16::from_be_bytes([syn[34], syn[35]]);
        let dst_guest_port = u16::from_be_bytes([syn[36], syn[37]]);
        let host_isn = u32::from_be_bytes(syn[38..42].try_into().unwrap());
        let syn_flags = syn[47];
        assert_eq!(dst_guest_port, 3389);
        assert_eq!(syn_flags, 0x02); // SYN

        // 3. Guest replies SYN+ACK
        let guest_isn = 0x1000_0000u32;
        nat.handle_guest_tx(&build_guest_tcp(
            3389,
            host_ephem_port,
            guest_isn,
            host_isn.wrapping_add(1),
            0x12, // SYN | ACK
            &[],
        ));

        // 4. Guest receives ACK + "PING-FROM-HOST" PSH|ACK payload
        let mut guest_received = Vec::new();
        let mut saw_ack = false;
        let mut last_host_seq_end = host_isn.wrapping_add(1);
        for _ in 0..80 {
            nat.poll_once();
            while let Some(f) = nat.pop_rx_ready() {
                let flags = f[47];
                if (flags & 0x10) != 0 {
                    saw_ack = true;
                }
                let seq = u32::from_be_bytes(f[38..42].try_into().unwrap());
                let off = 34 + (((f[46] >> 4) as usize) * 4);
                if off < f.len() {
                    let data = &f[off..];
                    guest_received.extend_from_slice(data);
                    last_host_seq_end = seq.wrapping_add(data.len() as u32);
                }
            }
            if guest_received == b"PING-FROM-HOST" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(saw_ack, "NatEngine must reply ACK after guest SYN+ACK");
        assert_eq!(guest_received, b"PING-FROM-HOST");

        // 5. Guest sends "PONG-FROM-GUEST" + FIN back to the Windows client!
        nat.handle_guest_tx(&build_guest_tcp(
            3389,
            host_ephem_port,
            guest_isn.wrapping_add(1),
            last_host_seq_end,
            0x19, // FIN | PSH | ACK
            b"PONG-FROM-GUEST",
        ));

        let client_got = client_handle.join().unwrap();
        assert_eq!(client_got, b"PONG-FROM-GUEST");
    }

    #[test]
    fn lazy_display_handle_allocates_zero_bytes_when_headless() {
        let disp = DisplayHandle::new(720, 1280);
        assert_eq!(
            disp.allocated_bytes(),
            0,
            "headless DisplayHandle must allocate 0 bytes before first frame"
        );
        // Capturing an on-demand screenshot still works cleanly on lazy black canvas
        let webp = disp.capture_encoded(ScreenshotFormat::Webp, Some(64)).unwrap();
        assert_eq!(&webp[0..4], b"RIFF");
        assert_eq!(disp.allocated_bytes(), 0);
        // Once a frame is explicitly set, capacity matches frame size
        disp.set_rgba_frame(16, 16, vec![0u8; 16 * 16 * 4]);
        assert!(disp.allocated_bytes() >= 16 * 16 * 4);
    }
}
