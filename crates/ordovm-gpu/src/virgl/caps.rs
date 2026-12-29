//! What the guest is told about the graphics card.

use super::formats;
use super::tgsi::{MAX_BLOCKS, MAX_SAMPLERS};
use crate::gl::{self, Gl};

/// Capability set numbers of the virtio specification.
pub const VIRGL: u32 = 1;
pub const VIRGL2: u32 = 2;

/// Highest number of anything the guest may know, plus one.
const FORMATS: u32 = 443;

const BLOCK_SIZE: u32 = 64 * 1024;
const CONTEXT_FLAGS: u32 = 0x821E;
const ROBUST_ACCESS: i32 = 4;

struct Writer(Vec<u8>);

impl Writer {
    fn u(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn all(&mut self, values: &[u32]) {
        values.iter().for_each(|&v| self.u(v));
    }

    fn f(&mut self, v: f32) {
        self.u(v.to_bits());
    }

    fn mask(&mut self, wanted: impl Fn(u32) -> bool) {
        let mut words = [0u32; 16];
        for n in (0..FORMATS).filter(|&n| wanted(n)) {
            words[n as usize / 32] |= 1 << (n % 32);
        }
        self.all(&words);
    }
}

pub fn supported(gl: &Gl) -> impl Fn(u32) -> Option<formats::Format> + use<> {
    let astc = gl.has("GL_KHR_texture_compression_astc_ldr");
    let s3tc = gl.has("GL_EXT_texture_compression_s3tc");
    move |n| {
        let missing = (formats::is_astc(n) && !astc) || ((105..=112).contains(&n) && !s3tc);
        formats::texture(n).filter(|_| !missing)
    }
}

/// The structure `virgl_caps_v2` of Mesa.
pub fn describe(gl: &Gl) -> Vec<u8> {
    let format = supported(gl);
    let render = |n| format(n).is_some_and(|f| f.render);
    let depth = |n| format(n).is_some_and(|f| !f.is_colour());
    let mut w = Writer(Vec::with_capacity(1500));
    w.u(2);
    w.mask(|n| format(n).is_some());
    w.mask(render);
    w.mask(depth);
    // Everything else about vertices is taken for granted.
    w.mask(|n| n == 124);
    let features = [
        0,  // blending per colour buffer: enable
        1,  // blending per colour buffer: function
        2,  // arrays of cube maps
        4,  // drawing that depends on a query
        5,  // first instance
        6,  // primitive restart
        7,  // separate blend equations
        8,  // instance number
        9,  // instance divisor
        10, // seamless cube maps
        11, // occlusion queries
        12, // timer queries
        13, // pausing transform feedback
        14, // multisampled textures
        16, // no depth clipping
        18, // uniform buffers
        19, // colours outside of zero to one
        22, // level query
        28, // drawing if a query has counted nothing
        29, // coarse and fine derivatives
    ];
    w.u(features.iter().fold(0, |bits, bit| bits | 1 << bit));
    let limit = |name, most: i32| gl.integer(name).clamp(0, most) as u32;
    w.all(&[
        330,                 // GLSL version
        limit(0x88FF, 2048), // texture array layers
        4,                   // transform feedback buffers
        1,                   // dual source targets
        limit(0x8824, 8),    // colour buffers
        limit(0x910E, 4),    // samples
        0x3C7F,              // primitives: points to triangle fans, and those with neighbours
        limit(0x8C2B, 1 << 27), // buffer textures
        MAX_BLOCKS,          // uniform buffers
        1,                   // viewports
        4,                   // components to gather
    ]);
    let (point, line) = (gl.float(0x0B12), gl.float(0x846E));
    for v in [1.0, point, 1.0, point, 1.0, line, 1.0, line, gl.float(0x84FD)] {
        w.f(v);
    }
    w.all(&[
        256,             // geometry vertices
        1024,            // geometry components
        32,              // vertex outputs
        16,              // vertex attributes
        0,               // patch varyings
        -8i32 as u32,    // texel offsets
        7,
        -8i32 as u32,    // gather offsets
        7,
        limit(0x919F, 256).max(1), // alignment of buffer textures
        limit(0x8A34, 256).max(1), // alignment of uniform buffers
        0,               // alignment of storage buffers
        // Capabilities: invariant, texture views, copying between formats, precise, mixed colour
        // formats, sRGB control, transfers, copy transfers, depth from zero, filling textures (Mesa 25 forgets
        // which one if it has to do that by itself). Browsers do not work
        // without the ninth: nothing outside of a buffer can be read.
        (u32::from(gl.integer(CONTEXT_FLAGS) & ROBUST_ACCESS != 0) << 9) | 1 | 1 << 1 | 1 << 3 | 1 << 4 | 1 << 15 | 1 << 17 | 1 << 18 | 1 << 26 | 1 << 27 | 1 << 30,
    ]);
    w.all(&[0; 8]); // sample positions
    w.u(2048); // vertex stride
    w.all(&[0; 5]); // storage buffers and images
    w.all(&[0; 8]); // compute shaders
    w.all(&[limit(gl::MAX_TEXTURE_SIZE, 16384), limit(0x8073, 2048), limit(0x851C, 16384)]);
    w.all(&[0; 15]); // storage buffers and atomic counters, combined and per stage
    w.u(22); // which of the fields below are filled in
    w.mask(|n| format(n).is_some_and(|f| !f.compressed()));
    w.mask(|n| matches!(n, 1 | 2 | 7 | 8 | 67 | 94 | 131 | 134));
    w.u(1 << 16); // mirror once
    w.u(0); // video memory
    let mut name = [0u8; 64];
    let renderer = gl.string(gl::RENDERER);
    // The guest puts "virgl (...)" around it.
    for (to, from) in name.iter_mut().take(54).zip(renderer.bytes().filter(u8::is_ascii)) {
        *to = from;
    }
    w.0.extend_from_slice(&name);
    w.f(gl.float(0x84FF)); // anisotropy
    w.u(MAX_SAMPLERS);
    w.mask(|n| render(n) || depth(n));
    w.all(&[BLOCK_SIZE; 6]);
    w.all(&[0; 1 + 32 * 4]); // video
    w.all(&[BLOCK_SIZE, 0, 0]);
    w.0
}
