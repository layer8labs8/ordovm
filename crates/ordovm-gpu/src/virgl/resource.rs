//! Textures and buffers: on the graphics card, with a copy in guest memory that is only as
//! current as the last transfer.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use ordovm_mem::GuestMemory;
use serde::{Deserialize, Serialize};

use super::formats::{self, Format};
use crate::gl::Gl;

pub const TEXTURE_2D: u32 = 0x0DE1;
pub const TEXTURE_3D: u32 = 0x806F;
const TEXTURE_BUFFER: u32 = 0x8C2A;
const TEXTURE_1D: u32 = 0x0DE0;
pub const TEXTURE_CUBE: u32 = 0x8513;
const TEXTURE_RECTANGLE: u32 = 0x84F5;
const TEXTURE_1D_ARRAY: u32 = 0x8C18;
pub const TEXTURE_2D_ARRAY: u32 = 0x8C1A;
const TEXTURE_CUBE_ARRAY: u32 = 0x9009;
pub const TEXTURE_2D_MULTISAMPLE: u32 = 0x9100;
const TEXTURE_2D_MULTISAMPLE_ARRAY: u32 = 0x9102;

const DYNAMIC_STORAGE: u32 = 0x0100;
const BIND_STAGING: u32 = 1 << 19;

/// Larger transfers are mistakes.
const MOST_BYTES: u64 = 512 << 20;

/// What the guest asked for when it made a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Description {
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub layers: u32,
    pub last_level: u32,
    pub samples: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
}

/// Where the pixels of a region are in guest memory.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub offset: u64,
    pub stride: u32,
    pub layer_stride: u32,
}

/// Pieces of guest memory that look like one.
#[derive(Debug, Clone, Default)]
pub struct Pages {
    /// Offset, guest address, length.
    entries: Vec<(u64, u64, u32)>,
    size: u64,
}

impl Pages {
    pub fn new(entries: &[(u64, u32)]) -> Self {
        let mut pages = Self::default();
        for &(address, len) in entries {
            pages.entries.push((pages.size, address, len));
            pages.size += u64::from(len);
        }
        pages
    }

    pub fn list(&self) -> Vec<(u64, u32)> {
        self.entries.iter().map(|&(_, address, len)| (address, len)).collect()
    }

    fn each(&self, mut offset: u64, len: usize, mut f: impl FnMut(u64, std::ops::Range<usize>) -> bool) -> bool {
        if offset.checked_add(len as u64).is_none_or(|end| end > self.size) {
            return false;
        }
        let mut done = 0;
        let mut i = self.entries.partition_point(|&(start, ..)| start <= offset).saturating_sub(1);
        while done < len {
            let Some(&(start, address, size)) = self.entries.get(i) else { return false };
            let skip = offset - start;
            let n = (len - done).min((u64::from(size) - skip) as usize);
            if n > 0 && !f(address + skip, done..done + n) {
                return false;
            }
            done += n;
            offset += n as u64;
            i += 1;
        }
        true
    }

    #[must_use]
    pub fn read(&self, mem: &GuestMemory, offset: u64, to: &mut [u8]) -> bool {
        self.each(offset, to.len(), |address, part| mem.read_slice(address, &mut to[part]).is_ok())
    }

    #[must_use]
    pub fn write(&self, mem: &GuestMemory, offset: u64, from: &[u8]) -> bool {
        self.each(offset, from.len(), |address, part| mem.write_slice(address, &from[part]).is_ok())
    }
}

/// A texture name that is freed with its last user.
pub struct Texture {
    gl: Rc<Gl>,
    pub name: u32,
    pub target: u32,
}

impl Texture {
    pub fn new(gl: &Rc<Gl>, name: u32, target: u32) -> Self {
        Self { gl: gl.clone(), name, target }
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        // SAFETY: the name is ours, and this is the thread of the context.
        unsafe { (self.gl.delete_textures)(1, &self.name) }
    }
}

pub struct Buffer {
    gl: Rc<Gl>,
    pub name: u32,
    pub size: u32,
}

impl Buffer {
    pub fn new(gl: &Rc<Gl>, size: u32) -> Self {
        let mut name = 0;
        // SAFETY: without data, the driver only reserves the memory.
        unsafe {
            (gl.create_buffers)(1, &mut name);
            (gl.buffer_storage)(name, size.max(16) as isize, std::ptr::null(), DYNAMIC_STORAGE);
        }
        Self { gl: gl.clone(), name, size }
    }

    pub fn write(&self, offset: u32, data: &[u8]) {
        if u64::from(offset) + data.len() as u64 <= u64::from(self.size) && !data.is_empty() {
            // SAFETY: within the buffer, and the driver copies the data.
            unsafe { (self.gl.buffer_sub_data)(self.name, offset as isize, data.len() as isize, data.as_ptr().cast()) }
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: as for textures.
        unsafe { (self.gl.delete_buffers)(1, &self.name) }
    }
}

pub enum Storage {
    /// Only guest memory: a stopover for transfers.
    Guest,
    Buffer(Buffer),
    Texture(Rc<Texture>, Format),
}

pub struct Resource {
    pub description: Description,
    pub storage: Storage,
    pub pages: RefCell<Pages>,
    /// The same pixels in other formats.
    views: RefCell<HashMap<u32, Rc<Texture>>>,
}

pub fn unpack_target(target: u32, samples: u32) -> Option<u32> {
    Some(match (target, samples > 1) {
        (1, false) => TEXTURE_1D,
        (2, false) => TEXTURE_2D,
        (2, true) => TEXTURE_2D_MULTISAMPLE,
        (3, false) => TEXTURE_3D,
        (4, false) => TEXTURE_CUBE,
        (5, false) => TEXTURE_RECTANGLE,
        (6, false) => TEXTURE_1D_ARRAY,
        (7, false) => TEXTURE_2D_ARRAY,
        (7, true) => TEXTURE_2D_MULTISAMPLE_ARRAY,
        (8, false) => TEXTURE_CUBE_ARRAY,
        _ => return None,
    })
}

impl Resource {
    pub fn new(gl: &Rc<Gl>, mut d: Description) -> Result<Self, String> {
        if d.target == 0 && d.last_level != 0 {
            return Err(format!("a buffer with {} smaller ones", d.last_level));
        }
        // What the texture does not have must not be in its description: regions are checked with it.
        if d.samples > 1 && d.last_level != 0 {
            return Err(format!("a multisampled texture with {} smaller ones", d.last_level));
        }
        if matches!(d.target, 1 | 6) {
            d.height = 1;
        }
        let storage = if d.target == 0 && d.bind & BIND_STAGING != 0 {
            Storage::Guest
        } else if d.target == 0 {
            if u64::from(d.width) > MOST_BYTES {
                return Err(format!("a buffer of {} bytes", d.width));
            }
            Storage::Buffer(Buffer::new(gl, d.width))
        } else {
            let format = formats::texture(d.format).ok_or_else(|| format!("texture format {}", d.format))?;
            let target = unpack_target(d.target, d.samples).ok_or_else(|| format!("texture kind {}", d.target))?;
            Storage::Texture(Rc::new(texture(gl, target, &format, &d)?), format)
        };
        Ok(Self { description: d, storage, pages: RefCell::default(), views: RefCell::default() })
    }

    pub fn level_size(&self, level: u32) -> (u32, u32, u32) {
        let d = &self.description;
        let small = |n: u32| (n >> level.min(31)).max(1);
        match d.target {
            3 => (small(d.width), small(d.height), small(d.depth)),
            4 => (small(d.width), small(d.height), 6),
            6..=8 => (small(d.width), small(d.height), d.layers.max(1)),
            _ => (small(d.width), small(d.height), 1),
        }
    }

    /// Size of a level without any padding.
    pub fn bytes(&self, level: u32) -> usize {
        let (width, height, depth) = self.level_size(level);
        match &self.storage {
            Storage::Guest => 0,
            Storage::Buffer(b) => b.size as usize,
            Storage::Texture(_, format) => format.size(width, height).1 as usize * depth as usize,
        }
    }

    /// The whole resource, seen in another format of the same size.
    pub fn seen_as(&self, gl: &Rc<Gl>, format: u32) -> Option<(Rc<Texture>, Format)> {
        let Storage::Texture(texture, own) = &self.storage else { return None };
        let wanted = formats::texture(format)?;
        if wanted.internal == own.internal || !wanted.is_colour() {
            return Some((texture.clone(), wanted));
        }
        let mut views = self.views.borrow_mut();
        let view = views.entry(wanted.internal).or_insert_with(|| {
            let layers = if texture.target == TEXTURE_3D { 1 } else { self.level_size(0).2 };
            Rc::new(view(gl, texture, texture.target, wanted.internal, (0, self.description.last_level + 1), (0, layers)))
        });
        Some((view.clone(), wanted))
    }

    /// Whether a level has all of a region. Blocks of compressed pictures may stick out at the edges.
    pub fn has(&self, format: &Format, level: u32, r: &Region) -> Result<(), String> {
        let (width, height, depth) = self.level_size(level);
        let fits = |at: u32, size: u32, whole: u32| at.checked_add(size).is_some_and(|end| end <= whole);
        let fine = level <= self.description.last_level
            && fits(r.x, r.width, width.next_multiple_of(format.block.0))
            && fits(r.y, r.height, height.next_multiple_of(format.block.1))
            && fits(r.z, r.depth, depth);
        fine.then_some(()).ok_or_else(|| format!("{r:?} is outside of level {level} ({width}x{height}x{depth})"))
    }

    /// Check a region, and fill in what the guest left out of the layout.
    fn plan(&self, format: &Format, level: u32, r: &Region, l: &mut Layout) -> Result<(u32, u32, u64), String> {
        self.has(format, level, r)?;
        let (width, height, _) = self.level_size(level);
        let (line, slice) = format.size(r.width, r.height);
        let lines = r.height.div_ceil(format.block.1);
        if l.stride == 0 {
            l.stride = format.size(width, height).0;
        }
        if l.layer_stride == 0 {
            l.layer_stride = l.stride.saturating_mul(height.div_ceil(format.block.1));
        }
        if l.stride < line && lines > 1 {
            return Err(format!("lines of {line} bytes every {}", l.stride));
        }
        let total = u64::from(l.layer_stride) * u64::from(r.depth.max(1) - 1)
            + u64::from(l.stride) * u64::from(lines.max(1) - 1)
            + u64::from(line);
        if total > MOST_BYTES || u64::from(slice) * u64::from(r.depth) > MOST_BYTES {
            return Err("too large".into());
        }
        Ok((line, lines, total))
    }

    /// Copy pixels to the graphics card. `read` fetches a run of bytes.
    pub fn upload(
        &self,
        gl: &Gl,
        level: u32,
        r: Region,
        mut l: Layout,
        read: impl FnOnce(u64, &mut [u8]) -> bool,
    ) -> Result<(), String> {
        const OUTSIDE: &str = "outside of the memory of the resource";
        let (texture, format) = match &self.storage {
            Storage::Guest => return Ok(()),
            Storage::Buffer(buffer) => {
                if u64::from(r.x) + u64::from(r.width) > u64::from(buffer.size) {
                    return Err("outside of the buffer".into());
                }
                let mut data = vec![0; r.width as usize];
                if !read(l.offset, &mut data) {
                    return Err(OUTSIDE.into());
                }
                buffer.write(r.x, &data);
                return Ok(());
            }
            Storage::Texture(..) if r.width == 0 || r.height == 0 || r.depth == 0 => return Ok(()),
            Storage::Texture(..) if self.description.samples > 1 => return Err("multisampled".into()),
            Storage::Texture(texture, format) => (texture, format),
        };
        let (line, lines, total) = self.plan(format, level, &r, &mut l)?;
        let mut data = vec![0; total as usize];
        if !read(l.offset, &mut data) {
            return Err(OUTSIDE.into());
        }
        if l.stride != line || (l.layer_stride != line * lines && r.depth > 1) {
            let mut tight = Vec::with_capacity((line * lines * r.depth) as usize);
            for z in 0..r.depth as usize {
                for y in 0..lines as usize {
                    let start = z * l.layer_stride as usize + y * l.stride as usize;
                    tight.extend_from_slice(&data[start..start + line as usize]);
                }
            }
            data = tight;
        }
        if format.rotate {
            rotate(&mut data, 8);
        }
        let (x, y, z) = (r.x as i32, r.y as i32, r.z as i32);
        let (w, h, d) = (r.width as i32, r.height as i32, r.depth as i32);
        let (level, from) = (level as i32, data.as_ptr().cast());
        // The last blocks of a compressed picture may stick out, but not in OpenGL's eyes.
        let (whole_width, whole_height, _) = self.level_size(level as u32);
        let (cw, ch) = (w.min(whole_width as i32 - x), h.min(whole_height as i32 - y));
        // SAFETY: `plan` checked the region, and `data` holds exactly its pixels without padding.
        unsafe {
            match (texture.target, format.compressed()) {
                (TEXTURE_1D, _) => (gl.texture_sub_image_1d)(texture.name, level, x, w, format.format, format.kind, from),
                (TEXTURE_2D | TEXTURE_RECTANGLE | TEXTURE_1D_ARRAY, true) => {
                    let size = data.len() as i32;
                    (gl.compressed_sub_image_2d)(texture.name, level, x, y, cw, ch, format.internal, size, from);
                }
                (_, true) => {
                    let size = data.len() as i32;
                    (gl.compressed_sub_image_3d)(texture.name, level, x, y, z, cw, ch, d, format.internal, size, from);
                }
                (TEXTURE_1D_ARRAY, _) => {
                    (gl.texture_sub_image_2d)(texture.name, level, x, z, w, d, format.format, format.kind, from);
                }
                (TEXTURE_2D | TEXTURE_RECTANGLE, _) => {
                    (gl.texture_sub_image_2d)(texture.name, level, x, y, w, h, format.format, format.kind, from);
                }
                _ => (gl.texture_sub_image_3d)(texture.name, level, x, y, z, w, h, d, format.format, format.kind, from),
            }
        }
        Ok(())
    }

    /// Give all pixels of a region the same value, which is `pixel` in the format of the resource.
    pub fn fill(&self, gl: &Gl, level: u32, r: Region, mut pixel: [u8; 16]) -> Result<(), String> {
        let (texture, format) = match &self.storage {
            Storage::Guest => return Ok(()),
            Storage::Texture(texture, format) if !format.compressed() => (texture, format),
            _ => return Err("cannot be filled".into()),
        };
        self.plan(format, level, &r, &mut Layout { offset: 0, stride: 0, layer_stride: 0 })?;
        if format.rotate {
            rotate(&mut pixel[..4], 8);
        }
        let [x, y, z, w, h, d] = [r.x, r.y, r.z, r.width, r.height, r.depth].map(|v| v as i32);
        let (y, z, h, d) = if texture.target == TEXTURE_1D_ARRAY { (z, 0, d, 1) } else { (y, z, h, d) };
        let (level, from) = (level as i32, pixel.as_ptr().cast());
        // SAFETY: `plan` checked the region, and no format has pixels of more than 16 bytes.
        unsafe { (gl.clear_texture)(texture.name, level, x, y, z, w, h, d, format.format, format.kind, from) };
        Ok(())
    }

    /// Copy pixels from the graphics card. `write` stores a run of bytes.
    pub fn download(
        &self,
        gl: &Gl,
        level: u32,
        r: Region,
        mut l: Layout,
        mut write: impl FnMut(u64, &[u8]) -> bool,
    ) -> Result<(), String> {
        const OUTSIDE: &str = "outside of the memory of the resource";
        let (texture, format) = match &self.storage {
            Storage::Guest => return Ok(()),
            Storage::Buffer(buffer) => {
                if u64::from(r.x) + u64::from(r.width) > u64::from(buffer.size) {
                    return Err("outside of the buffer".into());
                }
                let mut data = vec![0u8; r.width as usize];
                // SAFETY: within the buffer, and `data` has room for it.
                unsafe {
                    (gl.get_buffer_sub_data)(buffer.name, r.x as isize, data.len() as isize, data.as_mut_ptr().cast());
                }
                return if write(l.offset, &data) { Ok(()) } else { Err(OUTSIDE.into()) };
            }
            Storage::Texture(..) if r.width == 0 || r.height == 0 || r.depth == 0 => return Ok(()),
            Storage::Texture(..) if self.description.samples > 1 => return Err("multisampled".into()),
            Storage::Texture(texture, format) => (texture, format),
        };
        let (line, lines, _) = self.plan(format, level, &r, &mut l)?;
        let mut data = vec![0u8; line as usize * lines as usize * r.depth as usize];
        let (x, y, z) = (r.x as i32, r.y as i32, r.z as i32);
        let (w, h, d) = (r.width as i32, r.height as i32, r.depth as i32);
        let (whole_width, whole_height, _) = self.level_size(level);
        let (cw, ch) = (w.min(whole_width as i32 - x), h.min(whole_height as i32 - y));
        let (y, h, z, d) = if texture.target == TEXTURE_1D_ARRAY { (z, d, 0, 1) } else { (y, h, z, d) };
        let (level, size, to) = (level as i32, data.len() as i32, data.as_mut_ptr().cast());
        // SAFETY: `plan` checked the region; the driver writes at most `size` bytes.
        unsafe {
            if format.compressed() {
                (gl.get_compressed_sub_image)(texture.name, level, x, y, z, cw, ch, d, size, to);
            } else {
                (gl.get_texture_sub_image)(texture.name, level, x, y, z, w, h, d, format.format, format.kind, size, to);
            }
        }
        if format.rotate {
            rotate(&mut data, 24);
        }
        let stored = if l.stride == line && (r.depth == 1 || l.layer_stride == line * lines) {
            write(l.offset, &data)
        } else {
            data.chunks(line as usize).enumerate().all(|(i, bytes)| {
                let (z, y) = (i as u64 / u64::from(lines), i as u64 % u64::from(lines));
                write(l.offset + z * u64::from(l.layer_stride) + y * u64::from(l.stride), bytes)
            })
        };
        if stored { Ok(()) } else { Err(OUTSIDE.into()) }
    }
}

/// Depth in the low 24 bits and stencil above, to and from OpenGL's order.
fn rotate(data: &mut [u8], bits: u32) {
    for pixel in data.as_chunks_mut::<4>().0 {
        let value = u32::from_le_bytes(*pixel).rotate_left(bits);
        *pixel = value.to_le_bytes();
    }
}

fn texture(gl: &Rc<Gl>, target: u32, format: &Format, d: &Description) -> Result<Texture, String> {
    let (levels, w, h) = (d.last_level as i32 + 1, d.width as i32, d.height.max(1) as i32);
    let layers = d.layers.max(1) as i32;
    let largest = d.width.max(d.height).max(1);
    if d.width == 0 || largest > 16384 || d.layers > 2048 || d.depth > 2048 || d.last_level > largest.ilog2() {
        return Err(format!("a texture like {d:?}"));
    }
    let mut name = 0;
    // SAFETY: sizes are within what every card can do; the driver reports what it cannot.
    unsafe {
        (gl.create_textures)(target, 1, &mut name);
        let i = format.internal;
        match target {
            TEXTURE_1D => (gl.texture_storage_1d)(name, levels, i, w),
            TEXTURE_1D_ARRAY => (gl.texture_storage_2d)(name, levels, i, w, layers),
            TEXTURE_3D => (gl.texture_storage_3d)(name, levels, i, w, h, d.depth.max(1) as i32),
            TEXTURE_2D_ARRAY | TEXTURE_CUBE_ARRAY => (gl.texture_storage_3d)(name, levels, i, w, h, layers),
            TEXTURE_2D_MULTISAMPLE => (gl.texture_storage_2d_ms)(name, d.samples as i32, i, w, h, 1),
            TEXTURE_2D_MULTISAMPLE_ARRAY => (gl.texture_storage_3d_ms)(name, d.samples as i32, i, w, h, layers, 1),
            _ => (gl.texture_storage_2d)(name, levels, i, w, h),
        }
    }
    let texture = Texture { gl: gl.clone(), name, target };
    gl.check("while making a texture").map_err(|e| format!("{e}: {d:?}"))?;
    Ok(texture)
}

/// Another look at (a part of) a texture.
pub fn view(gl: &Rc<Gl>, of: &Texture, target: u32, internal: u32, levels: (u32, u32), layers: (u32, u32)) -> Texture {
    let mut name = 0;
    // SAFETY: a name that was never bound, as views need; the driver checks the rest.
    unsafe {
        (gl.gen_textures)(1, &mut name);
        (gl.texture_view)(name, target, of.name, internal, levels.0, levels.1, layers.0, layers.1);
    }
    Texture { gl: gl.clone(), name, target }
}

/// The pixels `first` to `last` of a buffer, for shaders to look up.
pub fn view_of_buffer(gl: &Rc<Gl>, of: &Buffer, format: &Format, first: u32, last: u32) -> Result<Texture, String> {
    let pixel = u64::from(format.size(1, 1).0);
    let start = u64::from(first) * pixel;
    // The size of the buffer may not be a multiple of a pixel's.
    let end = ((u64::from(last) + 1) * pixel).min(u64::from(of.size) / pixel * pixel);
    if end <= start {
        return Err(format!("a view of {first} to {last} in a buffer of {} bytes", of.size));
    }
    let mut name = 0;
    // SAFETY: the range is inside of the buffer, which lives as long as the texture needs it.
    unsafe {
        (gl.create_textures)(TEXTURE_BUFFER, 1, &mut name);
        (gl.texture_buffer)(name, format.internal, of.name, start as isize, (end - start) as isize);
    }
    Ok(Texture { gl: gl.clone(), name, target: TEXTURE_BUFFER })
}
