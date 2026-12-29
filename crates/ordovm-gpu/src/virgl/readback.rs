//! Pictures from the graphics card for the screen, as fast as they can be had.
//!
//! The driver's own way is to read the card's memory piece by piece. It is faster to let the card
//! put the picture into a buffer and to read that. Such a buffer is not cached: reading it is
//! slow too, unless it is done with the instructions that were made for it.

use std::ffi::c_void;
use std::rc::Rc;

use crate::gl::Gl;

const READ: u32 = 1;
const PERSISTENT: u32 = 0x40;
const COHERENT: u32 = 0x80;
const PIXEL_PACK_BUFFER: u32 = 0x88EB;
const PACK_ROW_LENGTH: u32 = 0x0D02;

/// The part of a picture: left, top, width and height.
pub type Part = [i32; 4];

pub struct Readback {
    gl: Rc<Gl>,
    buffer: u32,
    /// Where the buffer is in memory, for as long as it exists.
    from: *const u8,
    size: usize,
}

impl Readback {
    pub fn new(gl: &Rc<Gl>) -> Self {
        Self { gl: gl.clone(), buffer: 0, from: std::ptr::null(), size: 0 }
    }

    /// Red, green, blue and "opaque" of a part of `texture`, which must have it, and four bytes
    /// for each pixel. `None` if the driver does not want to.
    pub fn read(&mut self, texture: u32, [x, y, width, height]: Part) -> Option<Vec<u8>> {
        let len = usize::try_from(width).ok()? * usize::try_from(height).ok()? * 4;
        if !self.make_room(len) {
            return None;
        }
        let mut pixels = Vec::with_capacity(len);
        // SAFETY: the renderer lives on the thread of its context. The driver writes `len` bytes
        // into the buffer, which has room for them, and is done with it after `finish`. The
        // copy initializes all of `pixels`.
        unsafe {
            const RGBA: u32 = crate::gl::RGBA;
            const BYTES: u32 = crate::gl::UNSIGNED_BYTE;
            let start: *mut c_void = std::ptr::null_mut();
            (self.gl.bind_buffer)(PIXEL_PACK_BUFFER, self.buffer);
            // Left to itself, Intel's driver takes the width of the texture instead of the part's.
            (self.gl.pixel_store)(PACK_ROW_LENGTH, width);
            (self.gl.get_texture_sub_image)(texture, 0, x, y, 0, width, height, 1, RGBA, BYTES, len as i32, start);
            (self.gl.pixel_store)(PACK_ROW_LENGTH, 0);
            (self.gl.bind_buffer)(PIXEL_PACK_BUFFER, 0);
            if self.gl.check("while reading a picture").is_err() {
                return None;
            }
            (self.gl.finish)();
            copy_opaque(self.from, pixels.as_mut_ptr(), len);
            pixels.set_len(len);
        }
        Some(pixels)
    }

    fn make_room(&mut self, len: usize) -> bool {
        if len <= self.size {
            return true;
        }
        self.free();
        let size = len.next_multiple_of(1 << 20);
        let flags = READ | PERSISTENT | COHERENT;
        // SAFETY: as above; without data, the driver only reserves the memory.
        let from = unsafe {
            (self.gl.create_buffers)(1, &mut self.buffer);
            (self.gl.buffer_storage)(self.buffer, size as isize, std::ptr::null(), flags);
            (self.gl.map_buffer)(self.buffer, 0, size as isize, flags)
        };
        if from.is_null() || self.gl.check("while making room for a picture").is_err() {
            self.free();
            return false;
        }
        (self.from, self.size) = (from.cast(), size);
        true
    }

    fn free(&mut self) {
        // SAFETY: as above; nobody keeps `from`. Zero is not a buffer, and not an error.
        unsafe { (self.gl.delete_buffers)(1, &self.buffer) };
        (self.buffer, self.from, self.size) = (0, std::ptr::null(), 0);
    }
}

impl Drop for Readback {
    fn drop(&mut self) {
        self.free();
    }
}

/// Copy pixels, and let nothing shine through them.
///
/// # Safety
/// `len` bytes at `from` can be read and at `to` be written. It is a multiple of four, and both
/// are aligned for that.
unsafe fn copy_opaque(from: *const u8, to: *mut u8, len: usize) {
    let mut done = 0;
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("sse4.1") && from.align_offset(16) == 0 {
        done = len / 16 * 16;
        // SAFETY: as the caller promises, and the processor has the instructions.
        unsafe { stream(from, to, done) };
    }
    for at in (done..len).step_by(4) {
        // SAFETY: as the caller promises.
        unsafe {
            let pixel = from.add(at).cast::<u32>().read_unaligned();
            to.add(at).cast::<u32>().write_unaligned(pixel | OPAQUE);
        }
    }
}

const OPAQUE: u32 = u32::from_le_bytes([0, 0, 0, 255]);

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn stream(from: *const u8, to: *mut u8, len: usize) {
    use std::arch::x86_64::*;
    let opaque = _mm_set1_epi32(OPAQUE as i32);
    // SAFETY: `len` is a multiple of 16 within both, and `from` is aligned to it.
    unsafe {
        _mm_mfence();
        for at in (0..len).step_by(16) {
            let pixels = _mm_stream_load_si128(from.add(at).cast());
            _mm_storeu_si128(to.add(at).cast(), _mm_or_si128(pixels, opaque));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pixel_is_copied_and_opaque() {
        #[repr(align(16))]
        struct Aligned([u8; 80]);
        let from = Aligned(std::array::from_fn(|i| i as u8));
        for (start, len) in [(0, 80), (0, 36), (4, 60), (0, 4), (0, 0)] {
            let mut to = vec![7; len];
            // SAFETY: both have `len` bytes.
            unsafe { copy_opaque(from.0[start..].as_ptr(), to.as_mut_ptr(), len) };
            let wanted: Vec<u8> = (start..start + len).map(|i| if i % 4 == 3 { 255 } else { i as u8 }).collect();
            assert_eq!(to, wanted, "{len} bytes from {start}");
        }
    }
}
