//! `ping` on behalf of guests. Programs may not send such packets themselves without special
//! rights, but systems offer it as a service.

use std::net::Ipv4Addr;
use std::time::Duration;

/// Ask `host` to send `data` back. `None` if it does not.
#[cfg(windows)]
pub fn echo(host: Ipv4Addr, data: &[u8], timeout: Duration) -> Option<Vec<u8>> {
    use std::ffi::c_void;
    #[repr(C)]
    struct Options {
        ttl: u8,
        tos: u8,
        flags: u8,
        size: u8,
        data: *mut u8,
    }
    #[repr(C)]
    struct Reply {
        address: u32,
        status: u32,
        round_trip_ms: u32,
        data_size: u16,
        reserved: u16,
        data: *const u8,
        options: Options,
    }
    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn IcmpCreateFile() -> *mut c_void;
        fn IcmpCloseHandle(handle: *mut c_void) -> i32;
        fn IcmpSendEcho(
            handle: *mut c_void,
            address: u32,
            data: *const c_void,
            data_size: u16,
            options: *const Options,
            reply: *mut c_void,
            reply_size: u32,
            timeout_ms: u32,
        ) -> u32;
    }
    const FAILED: *mut c_void = usize::MAX as *mut c_void;
    let size = u16::try_from(data.len()).ok()?;
    // Room for one reply, its data and an error message, as the documentation asks for, in words
    // so that the reply is aligned.
    let mut buffer = vec![0u64; (size_of::<Reply>() + data.len() + 8 + 16).div_ceil(8)];
    let bytes = (buffer.len() * 8) as u32;
    // SAFETY: the pointers belong to buffers of the sizes given, and the handle is closed once.
    // Windows puts a `Reply` at the start of the buffer when it reports at least one.
    unsafe {
        let handle = IcmpCreateFile();
        if handle == FAILED {
            return None;
        }
        let count = IcmpSendEcho(
            handle,
            u32::from_ne_bytes(host.octets()),
            data.as_ptr().cast(),
            size,
            std::ptr::null(),
            buffer.as_mut_ptr().cast(),
            bytes,
            timeout.as_millis() as u32,
        );
        IcmpCloseHandle(handle);
        let reply = &*buffer.as_ptr().cast::<Reply>();
        if count == 0 || reply.status != 0 {
            return None;
        }
        let range = buffer.as_ptr().cast::<u8>().addr()..buffer.as_ptr().addr() + bytes as usize;
        let length = usize::from(reply.data_size);
        let inside = range.contains(&reply.data.addr()) && reply.data.addr() + length <= range.end;
        inside.then(|| std::slice::from_raw_parts(reply.data, length).to_vec())
    }
}

/// Not done on other systems yet.
#[cfg(not(windows))]
pub fn echo(_: Ipv4Addr, _: &[u8], _: Duration) -> Option<Vec<u8>> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn this_computer_answers() {
        for size in [0, 56, 1400] {
            let data: Vec<u8> = (0..size).map(|i| i as u8).collect();
            assert_eq!(echo(Ipv4Addr::LOCALHOST, &data, Duration::from_secs(2)), Some(data));
        }
        // Set aside for documentation: nobody has it.
        assert_eq!(echo(Ipv4Addr::new(192, 0, 2, 1), b"x", Duration::from_millis(300)), None);
    }
}
