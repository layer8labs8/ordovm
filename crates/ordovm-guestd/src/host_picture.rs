//! Pictures that Android drew on the host's graphics card are only there; their memory in the
//! guest is whatever was copied last. This asks the graphics driver for the current pixels.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;

const DEVICE: &str = "/dev/dri/renderD128";

/// Buffers of a screen that are in turn on display, and a spare one.
const KEPT: usize = 4;

/// `_IOWR('d', number, size)` or `_IOW`.
const fn ioctl_number(direction: u32, number: u32, size: usize) -> u32 {
    direction << 30 | (size as u32) << 16 | (b'd' as u32) << 8 | number
}

const GEM_CLOSE: u32 = ioctl_number(1, 0x09, size_of::<[u32; 2]>());
const PRIME_FD_TO_HANDLE: u32 = ioctl_number(3, 0x2e, size_of::<[u32; 3]>());
const GETPARAM: u32 = ioctl_number(3, 0x43, size_of::<[u64; 2]>());
const TRANSFER_FROM_HOST: u32 = ioctl_number(3, 0x46, size_of::<[u32; 11]>());
const WAIT: u32 = ioctl_number(3, 0x48, size_of::<[u32; 2]>());

const PARAM_3D_FEATURES: u64 = 1;

pub struct HostPictures {
    device: File,
    /// Buffers the driver knows by number, the latest last. They are kept because telling the
    /// host about them takes as long as copying a picture.
    handles: Vec<u32>,
}

impl HostPictures {
    /// `None` if Android draws on its CPU.
    pub fn open() -> Option<Self> {
        let device = OpenOptions::new().read(true).write(true).open(DEVICE).ok()?;
        let pictures = Self { device, handles: Vec::new() };
        let mut has_3d = 0u32;
        let mut question = [PARAM_3D_FEATURES, (&raw mut has_3d) as u64];
        // SAFETY: the driver writes one word to the address in the question.
        unsafe { pictures.ask(GETPARAM, &mut question).ok()? };
        (has_3d != 0).then_some(pictures)
    }

    /// # Safety
    /// `question` has to be what the driver expects for `number`.
    unsafe fn ask<T>(&self, number: u32, question: &mut T) -> io::Result<()> {
        loop {
            // SAFETY: up to the caller.
            let result = unsafe { libc::ioctl(self.device.as_raw_fd(), number as _, question as *mut T) };
            if result == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) {
                return Err(error);
            }
        }
    }

    /// Copy the current pixels to the memory behind the buffer `fd`, and wait for them.
    pub fn fetch(&mut self, fd: i32, width: u32, height: u32) -> io::Result<()> {
        let mut import = [0u32, 0, fd as u32];
        // SAFETY: handle, flags, file descriptor.
        unsafe { self.ask(PRIME_FD_TO_HANDLE, &mut import)? };
        let handle = import[0];
        if let Some(at) = self.handles.iter().position(|h| *h == handle) {
            self.handles.remove(at);
        } else if self.handles.len() == KEPT {
            let oldest = self.handles.remove(0);
            // SAFETY: handle and padding.
            unsafe { self.ask(GEM_CLOSE, &mut [oldest, 0])? };
        }
        self.handles.push(handle);
        // SAFETY: handle, box (x, y, z, width, height, depth), level, offset, two strides.
        unsafe { self.ask(TRANSFER_FROM_HOST, &mut [handle, 0, 0, 0, width, height, 1, 0, 0, 0, 0])? };
        // SAFETY: handle and flags.
        unsafe { self.ask(WAIT, &mut [handle, 0]) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_match_the_headers_of_linux() {
        assert_eq!(GEM_CLOSE, 0x4008_6409);
        assert_eq!(PRIME_FD_TO_HANDLE, 0xc00c_642e);
        assert_eq!(GETPARAM, 0xc010_6443);
        assert_eq!(TRANSFER_FROM_HOST, 0xc02c_6446);
        assert_eq!(WAIT, 0xc008_6448);
    }
}
