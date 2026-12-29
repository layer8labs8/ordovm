//! Minimal Android binder client: talks to `/dev/binder` directly, so system services can be
//! called without starting a Java process.
//!
//! One thread owns the connection. It makes synchronous calls and, between them, collects the
//! one-way calls other processes make to our own objects ([`Binder::wait_incoming`]).

use crate::parcel::{ParcelReader, ParcelWriter, RemoteBinder};
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

const MAP_SIZE: usize = 1024 * 1024 - 2 * 4096;

const BINDER_WRITE_READ: u32 = 0xC030_6201;
const BINDER_SET_MAX_THREADS: u32 = 0x4004_6205;
const BINDER_VERSION: u32 = 0xC004_6209;
const BINDER_CURRENT_PROTOCOL_VERSION: i32 = 8;

const BC_TRANSACTION: u32 = 0x4040_6300;
const BC_REPLY: u32 = 0x4040_6301;
const BC_FREE_BUFFER: u32 = 0x4008_6303;
const BC_ACQUIRE: u32 = 0x4004_6305;
const BC_RELEASE: u32 = 0x4004_6306;
const BC_INCREFS_DONE: u32 = 0x4010_6308;
const BC_ACQUIRE_DONE: u32 = 0x4010_6309;
const BC_ENTER_LOOPER: u32 = 0x0000_630C;

const BR_ERROR: u32 = 0x8004_7200;
const BR_TRANSACTION: u32 = 0x8040_7202;
const BR_REPLY: u32 = 0x8040_7203;
const BR_DEAD_REPLY: u32 = 0x0000_7205;
const BR_INCREFS: u32 = 0x8010_7207;
const BR_ACQUIRE: u32 = 0x8010_7208;
const BR_FAILED_REPLY: u32 = 0x0000_7211;
const BR_FROZEN_REPLY: u32 = 0x0000_7212;

const TF_ONE_WAY: u32 = 0x01;
const TF_ACCEPT_FDS: u32 = 0x10;

#[repr(C)]
#[derive(Clone, Copy)]
struct TransactionData {
    /// Handle (outgoing) or our object id (incoming).
    target: u64,
    cookie: u64,
    code: u32,
    flags: u32,
    sender_pid: i32,
    sender_euid: u32,
    data_size: u64,
    offsets_size: u64,
    buffer: u64,
    offsets: u64,
}
const TRANSACTION_LEN: usize = std::mem::size_of::<TransactionData>();

#[repr(C)]
struct WriteRead {
    write_size: u64,
    write_consumed: u64,
    write_buffer: u64,
    read_size: u64,
    read_consumed: u64,
    read_buffer: u64,
}

/// A call made by another process to one of our objects.
pub struct Incoming {
    /// Id given to [`ParcelWriter::local_binder`].
    pub object: u64,
    pub code: u32,
    pub data: Vec<u8>,
}

pub struct Binder {
    file: File,
    map: *mut libc::c_void,
    /// Commands to send with the next ioctl.
    out: Vec<u8>,
    incoming: VecDeque<Incoming>,
}

// SAFETY: the mapping is private to this struct, which is only used by one thread at a time.
unsafe impl Send for Binder {}

impl Drop for Binder {
    fn drop(&mut self) {
        // SAFETY: unmaps the mapping created in `open`.
        unsafe {
            libc::munmap(self.map, MAP_SIZE);
        }
    }
}

fn timed_out(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, format!("binder {what} timed out"))
}

impl Binder {
    pub fn open() -> io::Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open("/dev/binder")?;
        let fd = file.as_raw_fd();
        let mut version = 0i32;
        // SAFETY: plain ioctl writing one i32.
        if unsafe { libc::ioctl(fd, BINDER_VERSION as _, &mut version) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if version != BINDER_CURRENT_PROTOCOL_VERSION {
            return Err(io::Error::other(format!("binder protocol version {version}")));
        }
        // SAFETY: maps the driver's receive buffer read-only.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                MAP_SIZE,
                libc::PROT_READ,
                libc::MAP_PRIVATE | libc::MAP_NORESERVE,
                fd,
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let max_threads = 0u32;
        // SAFETY: plain ioctl reading one u32. This thread serves all incoming calls.
        unsafe {
            libc::ioctl(fd, BINDER_SET_MAX_THREADS as _, &max_threads);
        }
        Ok(Self {
            file,
            map,
            out: BC_ENTER_LOOPER.to_le_bytes().to_vec(),
            incoming: VecDeque::new(),
        })
    }

    fn command(&mut self, cmd: u32, payload: &[u8]) {
        self.out.extend_from_slice(&cmd.to_le_bytes());
        self.out.extend_from_slice(payload);
    }

    /// Send queued commands and read whatever the driver has, waiting until `deadline`.
    fn exchange(&mut self, deadline: Instant) -> io::Result<Vec<u8>> {
        loop {
            let mut buf = vec![0u8; 4096];
            let mut wr = WriteRead {
                write_size: self.out.len() as u64,
                write_consumed: 0,
                write_buffer: self.out.as_ptr() as u64,
                read_size: buf.len() as u64,
                read_consumed: 0,
                read_buffer: buf.as_mut_ptr() as u64,
            };
            // SAFETY: both buffers outlive the call and their sizes are given to the driver.
            let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), BINDER_WRITE_READ as _, &mut wr) };
            let err = io::Error::last_os_error();
            self.out.drain(..(wr.write_consumed as usize).min(self.out.len()));
            if rc < 0 && !matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) {
                return Err(err);
            }
            if wr.read_consumed > 0 {
                buf.truncate(wr.read_consumed as usize);
                return Ok(buf);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(timed_out("call"));
            }
            let mut pfd = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: polls one valid descriptor.
            unsafe {
                libc::poll(&mut pfd, 1, left.as_millis().clamp(1, i32::MAX as u128) as i32);
            }
        }
    }

    /// Copy a received transaction out of the shared buffer and give the buffer back. Binder
    /// handles inside it are acquired first, so they stay usable.
    fn take_buffer(&mut self, t: &TransactionData) -> Vec<u8> {
        if t.buffer == 0 {
            return Vec::new();
        }
        // SAFETY: the driver placed `data_size` / `offsets_size` bytes at these addresses in
        // our read-only mapping; they stay valid until BC_FREE_BUFFER is sent.
        let data = unsafe { std::slice::from_raw_parts(t.buffer as *const u8, t.data_size as usize) }.to_vec();
        let count = t.offsets_size as usize / 8;
        for i in 0..count {
            // SAFETY: as above; the offsets array follows the data.
            let off = unsafe { std::ptr::read_unaligned((t.offsets as *const u64).add(i)) } as usize;
            if data.get(off..off + 4) == Some(&crate::parcel::BINDER_TYPE_HANDLE.to_le_bytes()[..]) {
                if let Some(handle) = data.get(off + 8..off + 12) {
                    let handle: [u8; 4] = handle.try_into().unwrap();
                    self.command(BC_ACQUIRE, &handle);
                }
            }
        }
        self.command(BC_FREE_BUFFER, &t.buffer.to_le_bytes());
        data
    }

    /// Handle everything in one read. Returns the reply to the call in progress, if any.
    fn process(&mut self, buf: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let mut reply = None;
        let mut pos = 0;
        while let Some(cmd) = buf.get(pos..pos + 4) {
            let cmd = u32::from_le_bytes(cmd.try_into().unwrap());
            pos += 4;
            // Bits 16..30 of a command are the size of its payload.
            let len = ((cmd >> 16) & 0x3fff) as usize;
            let payload = buf
                .get(pos..pos + len)
                .ok_or_else(|| io::Error::other("truncated binder command"))?;
            pos += len;
            match cmd {
                BR_INCREFS => self.command(BC_INCREFS_DONE, payload),
                BR_ACQUIRE => self.command(BC_ACQUIRE_DONE, payload),
                BR_TRANSACTION | BR_REPLY => {
                    debug_assert_eq!(len, TRANSACTION_LEN);
                    // SAFETY: `payload` holds exactly one `TransactionData`.
                    let t = unsafe { std::ptr::read_unaligned(payload.as_ptr().cast::<TransactionData>()) };
                    let data = self.take_buffer(&t);
                    if cmd == BR_REPLY {
                        const TF_STATUS_CODE: u32 = 0x08;
                        if t.flags & TF_STATUS_CODE != 0 {
                            let status = data.get(..4).map(|b| i32::from_le_bytes(b.try_into().unwrap()));
                            return Err(io::Error::other(format!("binder call failed: status {status:?}")));
                        }
                        reply = Some(data);
                    } else {
                        if t.flags & TF_ONE_WAY == 0 {
                            // Nobody makes blocking calls to our objects; answer with "no data".
                            self.transaction(BC_REPLY, 0, 0, 0, &ParcelWriter::default());
                        }
                        self.incoming.push_back(Incoming { object: t.target, code: t.code, data });
                    }
                }
                BR_DEAD_REPLY => return Err(io::Error::other("binder service is gone")),
                BR_FAILED_REPLY | BR_FROZEN_REPLY | BR_ERROR => {
                    return Err(io::Error::other(format!("binder call failed ({cmd:#x})")));
                }
                _ => {}
            }
        }
        Ok(reply)
    }

    /// Queue a transaction. `parcel` must stay alive until the commands are sent.
    fn transaction(&mut self, cmd: u32, handle: u32, code: u32, flags: u32, parcel: &ParcelWriter) {
        let t = TransactionData {
            target: handle as u64,
            cookie: 0,
            code,
            flags: flags | TF_ACCEPT_FDS,
            sender_pid: 0,
            sender_euid: 0,
            data_size: parcel.data.len() as u64,
            offsets_size: (parcel.objects.len() * 8) as u64,
            buffer: parcel.data.as_ptr() as u64,
            offsets: parcel.objects.as_ptr() as u64,
        };
        // SAFETY: `TransactionData` is a plain `repr(C)` struct without padding.
        let bytes = unsafe {
            std::slice::from_raw_parts((&t as *const TransactionData).cast::<u8>(), TRANSACTION_LEN)
        };
        self.command(cmd, bytes);
    }

    /// Make a synchronous call and return the reply parcel.
    pub fn call(&mut self, handle: u32, code: u32, parcel: &ParcelWriter, timeout: Duration) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        self.transaction(BC_TRANSACTION, handle, code, 0, parcel);
        loop {
            let buf = self.exchange(deadline)?;
            if let Some(reply) = self.process(&buf)? {
                return Ok(reply);
            }
        }
    }

    /// Next call to one of our objects, or `None` after `timeout`.
    pub fn wait_incoming(&mut self, timeout: Duration) -> io::Result<Option<Incoming>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(call) = self.incoming.pop_front() {
                return Ok(Some(call));
            }
            match self.exchange(deadline) {
                Ok(buf) => {
                    self.process(&buf)?;
                }
                Err(e) if e.kind() == io::ErrorKind::TimedOut => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }

    pub fn release(&mut self, binder: RemoteBinder) {
        self.command(BC_RELEASE, &binder.handle.to_le_bytes());
    }

    /// Look up a system service by name.
    pub fn service(&mut self, name: &str) -> io::Result<RemoteBinder> {
        const CHECK_SERVICE: u32 = 2;
        let mut p = ParcelWriter::request("android.os.IServiceManager");
        p.str16(Some(name));
        let reply = self.call(0, CHECK_SERVICE, &p, Duration::from_secs(5))?;
        let mut r = ParcelReader::new(&reply);
        r.exception()
            .and_then(|()| r.binder())
            .map_err(|e| io::Error::other(e.to_string()))?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("service `{name}` is not running")))
    }
}
