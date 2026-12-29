//! Zero-copy screen frames for the host:
//!
//! 1. **High-FPS HWC Stream (Primary, 30–60 FPS):** Connects to Redroid's
//!    `/ipc/hwcomposer.sock` (`androidboot.use_redroid_stream=1`), receives each composited
//!    SurfaceFlinger `memfd` framebuffer via `SCM_RIGHTS`, and copies it into a locked,
//!    page-aligned `DBXF` seqlock buffer in guest RAM. The host polls the 8-byte sequence
//!    header directly from guest RAM with zero per-frame RPC and zero CPU when idle.
//! 2. **Fallback (`screencap`):** If the HWC stream has not produced a frame yet (e.g.
//!    `use_redroid_stream` disabled), runs `screencap` into a locked buffer and returns its
//!    guest physical page frames.

use ordovm_proto::GuestResponse;

/// Magic header for a locked seqlock shared framebuffer in guest RAM (`"DBXF"`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const STREAM_MAGIC: [u8; 4] = *b"DBXF";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const STREAM_HEADER_LEN: usize = 64;

fn error(code: &str, message: String) -> GuestResponse {
    GuestResponse::Error {
        code: code.into(),
        message,
    }
}

/// Start the background `/ipc/hwcomposer.sock` reader thread (no-op on non-Linux).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn start_hwc_stream() {
    #[cfg(target_os = "linux")]
    linux::start_hwc_stream();
}

/// Wait until the screen has not changed for `quiet`, at most `max`. Returns `false` when
/// there is no screen stream to tell.
pub fn wait_settled(quiet: std::time::Duration, max: std::time::Duration) -> bool {
    #[cfg(target_os = "linux")]
    {
        let deadline = std::time::Instant::now() + max;
        while let Some(still) = linux::since_last_change() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if still >= quiet || left.is_zero() {
                return true;
            }
            std::thread::sleep((quiet - still).min(left));
        }
    }
    let _ = (quiet, max);
    false
}

#[cfg(not(target_os = "linux"))]
pub fn capture() -> GuestResponse {
    error("SCREEN_FRAME_UNSUPPORTED", "screen frames need a Linux guest".into())
}

#[cfg(target_os = "linux")]
pub fn capture() -> GuestResponse {
    if let Some(resp) = linux::try_stream_frame() {
        return resp;
    }
    let started = std::time::Instant::now();
    let mut guard = linux::BUFFER.lock().unwrap_or_else(|e| e.into_inner());
    let len = match linux::read_screencap(&mut guard) {
        Ok(len) => len,
        Err(e) => return error("SCREENCAP_FAILED", e.to_string()),
    };
    let Some(buffer) = guard.as_ref() else {
        return error("SCREENCAP_FAILED", "no frame buffer".into());
    };
    match linux::page_frames(buffer.ptr as usize, len) {
        Ok(page_frames) => GuestResponse::ScreenFrame {
            len: len as u64,
            page_frames,
            capture_ms: started.elapsed().as_millis() as u64,
        },
        Err(e) => error("PAGEMAP_FAILED", e.to_string()),
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{STREAM_HEADER_LEN, STREAM_MAGIC};
    use ordovm_proto::GuestResponse;
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::unix::fs::FileExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const PAGE: usize = 4096;
    /// A screencap that takes longer than this is killed.
    const TIMEOUT: Duration = Duration::from_secs(15);
    /// Pre-allocated capacity for the locked `DBXF` HWC stream buffer (8 MiB covers up to 1080p+).
    const STREAM_DEFAULT_CAP: usize = 8 << 20;
    const HWC_SOCK_PATH: &str = "/ipc/hwcomposer.sock";

    /// Locked, page-aligned memory that keeps frames at stable guest physical addresses.
    pub struct FrameBuffer {
        pub ptr: *mut u8,
        pub cap: usize,
    }

    // SAFETY: the mapping is owned by the buffer and synchronized via Mutex / seqlock atomics.
    unsafe impl Send for FrameBuffer {}

    impl FrameBuffer {
        fn new(cap: usize) -> io::Result<Self> {
            let cap = cap.div_ceil(PAGE) * PAGE;
            // SAFETY: anonymous private mapping; checked for MAP_FAILED below.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    cap,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_POPULATE,
                    -1,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            // Keep pages resident so their physical frames stay valid across zero-copy host reads.
            unsafe {
                libc::mlock(ptr, cap);
            }
            Ok(Self { ptr: ptr.cast(), cap })
        }

        fn as_mut_slice(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.cap) }
        }
    }

    impl Drop for FrameBuffer {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.ptr.cast(), self.cap);
            }
        }
    }

    struct StreamState {
        buf: FrameBuffer,
        pfns: Vec<u64>,
        last_len: usize,
        seq: u32,
        last_change: Instant,
        size: (u32, u32),
    }

    pub static BUFFER: Mutex<Option<FrameBuffer>> = Mutex::new(None);
    static STREAM: Mutex<Option<StreamState>> = Mutex::new(None);
    static STREAM_STARTED: AtomicBool = AtomicBool::new(false);

    /// Time since the screen last changed; `None` while no stream frame has arrived.
    pub fn since_last_change() -> Option<Duration> {
        let guard = STREAM.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().filter(|s| s.seq != 0).map(|s| s.last_change.elapsed())
    }

    /// Return the locked `DBXF` seqlock buffer descriptors if HWC streaming is active.
    pub fn try_stream_frame() -> Option<GuestResponse> {
        let guard = STREAM.lock().unwrap_or_else(|e| e.into_inner());
        let st = guard.as_ref()?;
        if st.seq == 0 || st.last_len <= STREAM_HEADER_LEN {
            return None;
        }
        Some(GuestResponse::ScreenFrame {
            len: st.buf.cap as u64,
            page_frames: st.pfns.clone(),
            capture_ms: 0,
        })
    }

    pub fn start_hwc_stream() {
        if STREAM_STARTED.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("hwc-stream".into())
            .spawn(hwc_stream_loop);
    }

    fn hwc_stream_loop() {
        loop {
            match connect_unix_stream(HWC_SOCK_PATH) {
                Ok(sock) => {
                    run_hwc_session(sock);
                    unsafe {
                        libc::close(sock);
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }

    fn connect_unix_stream(path: &str) -> io::Result<i32> {
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_bytes();
        if bytes.len() >= addr.sun_path.len() {
            unsafe { libc::close(fd) };
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "unix path too long"));
        }
        for (i, &b) in bytes.iter().enumerate() {
            addr.sun_path[i] = b as libc::c_char;
        }
        let len = std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1;
        let rc = unsafe {
            libc::connect(
                fd,
                (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                len as libc::socklen_t,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        Ok(fd)
    }

    fn recv_exact(fd: i32, buf: &mut [u8]) -> io::Result<()> {
        let mut off = 0usize;
        while off < buf.len() {
            let n = unsafe {
                libc::recv(
                    fd,
                    buf[off..].as_mut_ptr().cast::<libc::c_void>(),
                    buf.len() - off,
                    0,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "hwc socket closed"));
            }
            off += n as usize;
        }
        Ok(())
    }

    fn send_all(fd: i32, buf: &[u8]) -> io::Result<()> {
        let mut off = 0usize;
        while off < buf.len() {
            let n = unsafe {
                libc::send(
                    fd,
                    buf[off..].as_ptr().cast::<libc::c_void>(),
                    buf.len() - off,
                    libc::MSG_NOSIGNAL,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            off += n as usize;
        }
        Ok(())
    }

    /// Receive a single file descriptor sent over a Unix socket via `SCM_RIGHTS` with a 1-byte payload.
    fn recv_fd(sock: i32) -> io::Result<i32> {
        let mut dummy = [0u8; 1];
        let mut iov = libc::iovec {
            iov_base: dummy.as_mut_ptr().cast::<libc::c_void>(),
            iov_len: 1,
        };
        #[repr(C, align(8))]
        struct CmsgBuf([u8; 64]);
        let mut cmsg_buf = CmsgBuf([0u8; 64]);
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.0.as_mut_ptr().cast::<libc::c_void>();
        msg.msg_controllen = unsafe { libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) as _ };

        loop {
            let n = unsafe { libc::recvmsg(sock, &mut msg, 0) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "hwc fd eof"));
            }
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                if !cmsg.is_null()
                    && (*cmsg).cmsg_level == libc::SOL_SOCKET
                    && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                {
                    let mut fd: i32 = -1;
                    std::ptr::copy_nonoverlapping(
                        libc::CMSG_DATA(cmsg),
                        (&mut fd as *mut i32).cast::<u8>(),
                        std::mem::size_of::<i32>(),
                    );
                    if fd >= 0 {
                        return Ok(fd);
                    }
                }
            }
            return Err(io::Error::new(io::ErrorKind::InvalidData, "missing SCM_RIGHTS fd"));
        }
    }

    /// Parse `(width, height)` configured for the Redroid display from `/proc/cmdline`
    /// (`androidboot.redroid_width=...`, `androidboot.redroid_height=...`).
    fn read_redroid_display_dims() -> (u32, u32) {
        let mut w = 720u32;
        let mut h = 1280u32;
        if let Ok(cmdline) = std::fs::read_to_string("/proc/cmdline") {
            for tok in cmdline.split_whitespace() {
                if let Some(v) = tok.strip_prefix("androidboot.redroid_width=") {
                    if let Ok(n) = v.parse::<u32>() {
                        if n > 0 && n <= 4096 {
                            w = n;
                        }
                    }
                } else if let Some(v) = tok.strip_prefix("androidboot.redroid_height=") {
                    if let Ok(n) = v.parse::<u32>() {
                        if n > 0 && n <= 4096 {
                            h = n;
                        }
                    }
                }
            }
        }
        (w, h)
    }

    fn run_hwc_session(sock: i32) {
        /// AOSP `gralloc.default` / `gralloc.redroid.so` `private_handle_t::sMagic`.
        const GRALLOC_DEFAULT_MAGIC: u32 = 0x3141_592;
        let (default_w, default_h) = read_redroid_display_dims();
        let mut pictures = crate::host_picture::HostPictures::open();
        let mut hdr = [0u8; 64];
        loop {
            if recv_exact(sock, &mut hdr).is_err() {
                return;
            }
            let prime_fd = match recv_fd(sock) {
                Ok(fd) => fd,
                Err(_) => return,
            };

            let magic = u32::from_le_bytes(hdr[0x10..0x14].try_into().unwrap());
            let w18 = u32::from_le_bytes(hdr[0x18..0x1c].try_into().unwrap());
            let h1c = u32::from_le_bytes(hdr[0x1c..0x20].try_into().unwrap());
            let p28 = u32::from_le_bytes(hdr[0x28..0x2c].try_into().unwrap());

            let (width, height, pitch, offset) = if magic == GRALLOC_DEFAULT_MAGIC {
                // AOSP `gralloc.redroid.so`: +0x18 = buffer size, +0x1c = byte offset.
                (default_w, default_h, default_w * 4, h1c as usize)
            } else if w18 > 0 && w18 <= 4096 && h1c > 0 && h1c <= 4096 {
                // `gralloc.gbm.so` / cros_gralloc: +0x18 = width, +0x1c = height, +0x28 = pitch.
                (w18, h1c, p28, 0usize)
            } else {
                // Unknown private_handle_t layout: fall back to configured Redroid display dims.
                (default_w, default_h, default_w * 4, 0usize)
            };

            if width > 0 && width <= 4096 && height > 0 && height <= 4096 {
                if let Some(Err(e)) = pictures.as_mut().map(|p| p.fetch(prime_fd, width, height)) {
                    eprintln!("[ordovm-guestd] picture from the host: {e}");
                }
                let _ = copy_prime_fd_to_seqlock(prime_fd, width, height, pitch, offset);
            }
            unsafe {
                libc::close(prime_fd);
            }
            // Always ACK immediately so SurfaceFlinger never stalls.
            if send_all(sock, b"ok").is_err() {
                return;
            }
        }
    }

    fn copy_prime_fd_to_seqlock(
        prime_fd: i32,
        width: u32,
        height: u32,
        pitch: u32,
        byte_offset: usize,
    ) -> io::Result<()> {
        let row_bytes = (width as usize) * 4;
        let stride = if (pitch as usize) >= row_bytes {
            pitch as usize
        } else if pitch >= width {
            (pitch as usize) * 4
        } else {
            row_bytes
        };
        let frame_bytes = stride
            .checked_mul(height as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "frame overflow"))?;
        let map_len = byte_offset
            .checked_add(frame_bytes)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "offset overflow"))?;
        let out_pixel_bytes = row_bytes * (height as usize);
        let needed_cap = (STREAM_HEADER_LEN + out_pixel_bytes).max(STREAM_DEFAULT_CAP);

        // Check actual backing size via fstat to prevent SIGBUS on unexpected buffers.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(prime_fd, &mut st) } == 0 && st.st_size > 0 && (st.st_size as usize) < map_len {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "prime fd shorter than frame"));
        }

        let src_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                prime_fd,
                0,
            )
        };
        if src_ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }

        let copy_res = (|| -> io::Result<()> {
            let mut guard = STREAM.lock().unwrap_or_else(|e| e.into_inner());
            let need_alloc = guard.as_ref().is_none_or(|s| s.buf.cap < needed_cap);
            if need_alloc {
                let buf = FrameBuffer::new(needed_cap)?;
                let pfns = page_frames(buf.ptr as usize, buf.cap)?;
                // Initialize static header fields once.
                unsafe {
                    std::ptr::write_bytes(buf.ptr, 0, STREAM_HEADER_LEN);
                    std::ptr::copy_nonoverlapping(STREAM_MAGIC.as_ptr(), buf.ptr, 4);
                    std::ptr::copy_nonoverlapping(1u32.to_le_bytes().as_ptr(), buf.ptr.add(4), 4);
                }
                *guard = Some(StreamState {
                    buf,
                    pfns,
                    last_len: 0,
                    seq: 0,
                    last_change: Instant::now(),
                    size: (0, 0),
                });
            }
            let st = guard.as_mut().unwrap();
            // Android often composes the same picture again. Publishing it would look like a
            // change to everyone who watches the sequence number.
            // SAFETY: both buffers hold `height` rows of `row_bytes` at these strides, and only
            // this thread, which holds the lock, writes to the stream buffer.
            let unchanged = st.seq != 0
                && st.size == (width, height)
                && (0..height as usize).all(|y| unsafe {
                    let new = (src_ptr as *const u8).add(byte_offset + y * stride);
                    let old = st.buf.ptr.add(STREAM_HEADER_LEN + y * row_bytes);
                    std::slice::from_raw_parts(new, row_bytes) == std::slice::from_raw_parts(old, row_bytes)
                });
            if unchanged {
                return Ok(());
            }
            let next_seq = st.seq.wrapping_add(2).max(2);
            let odd_seq = next_seq - 1;
            let dst = st.buf.ptr;
            unsafe {
                let seq_begin = &*(dst.add(8) as *const AtomicU32);
                let seq_end = &*(dst.add(24) as *const AtomicU32);
                // Seqlock begin (odd = write in progress).
                seq_begin.store(odd_seq, Ordering::Release);
                fence(Ordering::SeqCst);

                std::ptr::copy_nonoverlapping(width.to_le_bytes().as_ptr(), dst.add(12), 4);
                std::ptr::copy_nonoverlapping(height.to_le_bytes().as_ptr(), dst.add(16), 4);
                // Format 1 = RGBA8888 (matches Android PIXEL_FORMAT_RGBA_8888 / AB24).
                std::ptr::copy_nonoverlapping(1u32.to_le_bytes().as_ptr(), dst.add(20), 4);

                let src_bytes = (src_ptr as *const u8).add(byte_offset);
                let pix_dst = dst.add(STREAM_HEADER_LEN);
                if stride == row_bytes {
                    std::ptr::copy_nonoverlapping(src_bytes, pix_dst, out_pixel_bytes);
                } else {
                    for y in 0..(height as usize) {
                        std::ptr::copy_nonoverlapping(
                            src_bytes.add(y * stride),
                            pix_dst.add(y * row_bytes),
                            row_bytes,
                        );
                    }
                }

                // Seqlock commit (even = consistent frame ready for zero-copy host read).
                fence(Ordering::SeqCst);
                seq_end.store(next_seq, Ordering::Release);
                seq_begin.store(next_seq, Ordering::Release);
            }
            st.seq = next_seq;
            st.last_len = STREAM_HEADER_LEN + out_pixel_bytes;
            st.last_change = Instant::now();
            st.size = (width, height);
            Ok(())
        })();

        unsafe {
            libc::munmap(src_ptr, map_len);
        }
        copy_res
    }

    /// Run `screencap` (raw output) and read its stdout into the buffer, growing it as needed.
    /// Returns the number of bytes captured.
    pub fn read_screencap(slot: &mut Option<FrameBuffer>) -> io::Result<usize> {
        let mut child = Command::new("screencap")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let pid = child.id();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let watchdog = std::thread::spawn(move || {
            if done_rx.recv_timeout(TIMEOUT).is_err() {
                unsafe {
                    libc::kill(pid as i32, libc::SIGKILL);
                }
            }
        });

        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut len = 0usize;
        let result = loop {
            if slot.as_ref().is_none_or(|b| b.cap == len) {
                let wanted = slot.as_ref().map_or(4 << 20, |b| b.cap * 2);
                let mut bigger = FrameBuffer::new(wanted)?;
                if let Some(old) = slot.as_mut() {
                    bigger.as_mut_slice()[..len].copy_from_slice(&old.as_mut_slice()[..len]);
                }
                *slot = Some(bigger);
            }
            let buffer = slot.as_mut().expect("buffer allocated above").as_mut_slice();
            match stdout.read(&mut buffer[len..]) {
                Ok(0) => break Ok(len),
                Ok(n) => len += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        };
        let status = child.wait();
        let _ = done_tx.send(());
        let _ = watchdog.join();
        let len = result?;
        match status {
            Ok(s) if s.success() && len > 16 => Ok(len),
            Ok(s) => Err(io::Error::other(format!("screencap exited with {s}, {len} bytes"))),
            Err(e) => Err(e),
        }
    }

    /// Guest physical page frame numbers backing `len` bytes at virtual address `addr`.
    pub fn page_frames(addr: usize, len: usize) -> io::Result<Vec<u64>> {
        const PRESENT: u64 = 1 << 63;
        const PFN_MASK: u64 = (1 << 55) - 1;
        let count = len.div_ceil(PAGE);
        let pagemap = File::open("/proc/self/pagemap")?;
        let mut raw = vec![0u8; count * 8];
        pagemap.read_exact_at(&mut raw, ((addr / PAGE) * 8) as u64)?;
        raw.chunks_exact(8)
            .enumerate()
            .map(|(i, chunk)| {
                let entry = u64::from_ne_bytes(chunk.try_into().unwrap());
                if entry & PRESENT == 0 {
                    return Err(io::Error::other(format!("frame page {i} is not present")));
                }
                Ok(entry & PFN_MASK)
            })
            .collect()
    }
}
