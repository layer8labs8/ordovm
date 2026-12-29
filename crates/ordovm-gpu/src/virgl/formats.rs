//! Pixel and vertex formats of the guest, and what they are in OpenGL.

pub const RED: u32 = 0x1903;
pub const GREEN: u32 = 0x1904;
pub const BLUE: u32 = 0x1905;
pub const ALPHA: u32 = 0x1906;
pub const RGB: u32 = 0x1907;
pub const RGBA: u32 = 0x1908;
pub const BGRA: u32 = 0x80E1;
pub const RG: u32 = 0x8227;
const RED_INTEGER: u32 = 0x8D94;
const RG_INTEGER: u32 = 0x8228;
const RGBA_INTEGER: u32 = 0x8D99;
pub const DEPTH_COMPONENT: u32 = 0x1902;
pub const STENCIL_INDEX: u32 = 0x1901;
pub const DEPTH_STENCIL: u32 = 0x84F9;

pub const BYTE: u32 = 0x1400;
pub const UNSIGNED_BYTE: u32 = 0x1401;
pub const SHORT: u32 = 0x1402;
pub const UNSIGNED_SHORT: u32 = 0x1403;
pub const INT: u32 = 0x1404;
pub const UNSIGNED_INT: u32 = 0x1405;
pub const FLOAT: u32 = 0x1406;
pub const HALF_FLOAT: u32 = 0x140B;
const DOUBLE: u32 = 0x140A;
const U4444_REV: u32 = 0x8365;
const U1555_REV: u32 = 0x8366;
const U565: u32 = 0x8363;
const U8888: u32 = 0x8035;
const U2101010_REV: u32 = 0x8368;
const I2101010_REV: u32 = 0x8D9F;
const U10F11F11F_REV: u32 = 0x8C3B;
const U5999_REV: u32 = 0x8C3E;
const U24_8: u32 = 0x84FA;
const F32_U24_8_REV: u32 = 0x8DAD;

const ZERO: u32 = 0;
const ONE: u32 = 1;

const PLAIN: [u32; 4] = [RED, GREEN, BLUE, ALPHA];
const OPAQUE: [u32; 4] = [RED, GREEN, BLUE, ONE];
const LUMINANCE: [u32; 4] = [RED, RED, RED, ONE];
const LUMINANCE_ALPHA: [u32; 4] = [RED, RED, RED, GREEN];
const ALPHA_ONLY: [u32; 4] = [ZERO, ZERO, ZERO, RED];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Numbers {
    /// Everything a shader sees as `float`.
    Float,
    Signed,
    Unsigned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub internal: u32,
    pub format: u32,
    pub kind: u32,
    /// Bytes per pixel, or per block for compressed formats.
    pub bytes: u32,
    pub block: (u32, u32),
    /// Where a shader finds red, green, blue and alpha.
    pub swizzle: [u32; 4],
    /// Can be drawn into.
    pub render: bool,
    /// Depth sits in the low bits, where OpenGL wants the high ones.
    pub rotate: bool,
}

impl Format {
    pub fn compressed(&self) -> bool {
        self.kind == 0
    }

    pub fn has_depth(&self) -> bool {
        matches!(self.format, DEPTH_COMPONENT | DEPTH_STENCIL)
    }

    pub fn has_stencil(&self) -> bool {
        matches!(self.format, STENCIL_INDEX | DEPTH_STENCIL)
    }

    pub fn is_colour(&self) -> bool {
        !self.has_depth() && !self.has_stencil()
    }

    pub fn numbers(&self) -> Numbers {
        match (self.format, self.kind) {
            (RED_INTEGER | RG_INTEGER | RGBA_INTEGER, BYTE | SHORT | INT) => Numbers::Signed,
            (RED_INTEGER | RG_INTEGER | RGBA_INTEGER, _) => Numbers::Unsigned,
            _ => Numbers::Float,
        }
    }

    /// Bytes of a line and of a whole picture of this size.
    pub fn size(&self, width: u32, height: u32) -> (u32, u32) {
        let line = width.div_ceil(self.block.0) * self.bytes;
        (line, line * height.div_ceil(self.block.1))
    }
}

/// Texture formats, by the guest's number.
pub fn texture(number: u32) -> Option<Format> {
    let new = |internal, format, kind, bytes, swizzle, render| Format {
        internal,
        format,
        kind,
        bytes,
        block: (1, 1),
        swizzle,
        render,
        rotate: false,
    };
    let colour = |i, f, k, b| Some(new(i, f, k, b, PLAIN, true));
    let opaque = |i, f, k, b| Some(new(i, f, k, b, OPAQUE, true));
    let read = |i, f, k, b, s| Some(new(i, f, k, b, s, false));
    let depth = |i, f, k, b, rotate| Some(Format { rotate, ..new(i, f, k, b, PLAIN, false) });
    let packed = |i, block: (u32, u32), b| Some(Format { block, ..new(i, RGBA, 0, b, PLAIN, false) });
    match number {
        1 => colour(0x8058, BGRA, UNSIGNED_BYTE, 4),
        2 => opaque(0x8058, BGRA, UNSIGNED_BYTE, 4),
        3 => colour(0x8058, BGRA, U8888, 4),
        4 => opaque(0x8058, BGRA, U8888, 4),
        5 => colour(0x8057, BGRA, U1555_REV, 2),
        6 => colour(0x8056, BGRA, U4444_REV, 2),
        7 => opaque(0x8D62, RGB, U565, 2),
        8 => colour(0x8059, RGBA, U2101010_REV, 4),
        9 => read(0x8229, RED, UNSIGNED_BYTE, 1, LUMINANCE),
        10 => read(0x8229, RED, UNSIGNED_BYTE, 1, ALPHA_ONLY),
        12 => read(0x822B, RG, UNSIGNED_BYTE, 2, LUMINANCE_ALPHA),
        16 => depth(0x81A5, DEPTH_COMPONENT, UNSIGNED_SHORT, 2, false),
        18 => depth(0x8CAC, DEPTH_COMPONENT, FLOAT, 4, false),
        19 | 21 => depth(0x88F0, DEPTH_STENCIL, U24_8, 4, true),
        20 | 22 => depth(0x88F0, DEPTH_STENCIL, U24_8, 4, false),
        23 => depth(0x8D48, STENCIL_INDEX, UNSIGNED_BYTE, 1, false),
        28 => colour(0x822E, RED, FLOAT, 4),
        29 => colour(0x8230, RG, FLOAT, 8),
        31 => colour(0x8814, RGBA, FLOAT, 16),
        48 => colour(0x822A, RED, UNSIGNED_SHORT, 2),
        49 => colour(0x822C, RG, UNSIGNED_SHORT, 4),
        51 => colour(0x805B, RGBA, UNSIGNED_SHORT, 8),
        56 => read(0x8F98, RED, SHORT, 2, PLAIN),
        57 => read(0x8F99, RG, SHORT, 4, PLAIN),
        59 => read(0x8F9B, RGBA, SHORT, 8, PLAIN),
        64 => colour(0x8229, RED, UNSIGNED_BYTE, 1),
        65 => colour(0x822B, RG, UNSIGNED_BYTE, 2),
        67 => colour(0x8058, RGBA, UNSIGNED_BYTE, 4),
        68 => opaque(0x8058, RGBA, U8888, 4),
        74 => read(0x8F94, RED, BYTE, 1, PLAIN),
        75 => read(0x8F95, RG, BYTE, 2, PLAIN),
        77 => read(0x8F97, RGBA, BYTE, 4, PLAIN),
        91 => colour(0x822D, RED, HALF_FLOAT, 2),
        92 => colour(0x822F, RG, HALF_FLOAT, 4),
        94 => colour(0x881A, RGBA, HALF_FLOAT, 8),
        98 => colour(0x8C43, RGBA, U8888, 4),
        99 => opaque(0x8C43, RGBA, U8888, 4),
        100 => colour(0x8C43, BGRA, UNSIGNED_BYTE, 4),
        101 => opaque(0x8C43, BGRA, UNSIGNED_BYTE, 4),
        104 => colour(0x8C43, RGBA, UNSIGNED_BYTE, 4),
        105 => packed(0x83F0, (4, 4), 8),
        106 => packed(0x83F1, (4, 4), 8),
        107 => packed(0x83F2, (4, 4), 16),
        108 => packed(0x83F3, (4, 4), 16),
        109 => packed(0x8C4C, (4, 4), 8),
        110 => packed(0x8C4D, (4, 4), 8),
        111 => packed(0x8C4E, (4, 4), 16),
        112 => packed(0x8C4F, (4, 4), 16),
        113 => packed(0x8DBB, (4, 4), 8),
        114 => packed(0x8DBC, (4, 4), 8),
        115 => packed(0x8DBD, (4, 4), 16),
        116 => packed(0x8DBE, (4, 4), 16),
        121 => colour(0x8058, RGBA, U8888, 4),
        122 => opaque(0x8057, BGRA, U1555_REV, 2),
        124 => opaque(0x8C3A, RGB, U10F11F11F_REV, 4),
        125 => read(0x8C3D, RGB, U5999_REV, 4, OPAQUE),
        126 => depth(0x8CAD, DEPTH_STENCIL, F32_U24_8_REV, 8, false),
        131 => colour(0x8059, BGRA, U2101010_REV, 4),
        134 => opaque(0x8058, RGBA, UNSIGNED_BYTE, 4),
        155 => read(0x822D, RED, HALF_FLOAT, 2, ALPHA_ONLY),
        156 => read(0x822D, RED, HALF_FLOAT, 2, LUMINANCE),
        157 => read(0x822F, RG, HALF_FLOAT, 4, LUMINANCE_ALPHA),
        159 => read(0x822E, RED, FLOAT, 4, ALPHA_ONLY),
        160 => read(0x822E, RED, FLOAT, 4, LUMINANCE),
        161 => read(0x8230, RG, FLOAT, 8, LUMINANCE_ALPHA),
        177 => colour(0x8232, RED_INTEGER, UNSIGNED_BYTE, 1),
        178 => colour(0x8238, RG_INTEGER, UNSIGNED_BYTE, 2),
        180 => colour(0x8D7C, RGBA_INTEGER, UNSIGNED_BYTE, 4),
        181 => colour(0x8231, RED_INTEGER, BYTE, 1),
        182 => colour(0x8237, RG_INTEGER, BYTE, 2),
        184 => colour(0x8D8E, RGBA_INTEGER, BYTE, 4),
        185 => colour(0x8234, RED_INTEGER, UNSIGNED_SHORT, 2),
        186 => colour(0x823A, RG_INTEGER, UNSIGNED_SHORT, 4),
        188 => colour(0x8D76, RGBA_INTEGER, UNSIGNED_SHORT, 8),
        189 => colour(0x8233, RED_INTEGER, SHORT, 2),
        190 => colour(0x8239, RG_INTEGER, SHORT, 4),
        192 => colour(0x8D88, RGBA_INTEGER, SHORT, 8),
        193 => colour(0x8236, RED_INTEGER, UNSIGNED_INT, 4),
        194 => colour(0x823C, RG_INTEGER, UNSIGNED_INT, 8),
        196 => colour(0x8D70, RGBA_INTEGER, UNSIGNED_INT, 16),
        197 => colour(0x8235, RED_INTEGER, INT, 4),
        198 => colour(0x823B, RG_INTEGER, INT, 8),
        200 => colour(0x8D82, RGBA_INTEGER, INT, 16),
        // ETC1 is a subset of ETC2.
        226 | 269 => packed(0x9274, (4, 4), 8),
        270 => packed(0x9275, (4, 4), 8),
        271 => packed(0x9276, (4, 4), 8),
        272 => packed(0x9277, (4, 4), 8),
        273 => packed(0x9278, (4, 4), 16),
        274 => packed(0x9279, (4, 4), 16),
        275 => packed(0x9270, (4, 4), 8),
        276 => packed(0x9271, (4, 4), 8),
        277 => packed(0x9272, (4, 4), 16),
        278 => packed(0x9273, (4, 4), 16),
        230 => opaque(0x8C43, RGBA, UNSIGNED_BYTE, 4),
        236 => opaque(0x881A, RGBA, HALF_FLOAT, 8),
        239 => opaque(0x8814, RGBA, FLOAT, 16),
        253 => colour(0x906F, RGBA_INTEGER, U2101010_REV, 4),
        255 => packed(0x8E8C, (4, 4), 16),
        256 => packed(0x8E8D, (4, 4), 16),
        257 => packed(0x8E8E, (4, 4), 16),
        258 => packed(0x8E8F, (4, 4), 16),
        279..=292 => packed(0x93B0 + number - 279, ASTC[(number - 279) as usize], 16),
        293..=306 => packed(0x93D0 + number - 293, ASTC[(number - 293) as usize], 16),
        308 => opaque(0x8059, RGBA, U2101010_REV, 4),
        _ => None,
    }
}

const ASTC: [(u32, u32); 14] = [
    (4, 4),
    (5, 4),
    (5, 5),
    (6, 5),
    (6, 6),
    (8, 5),
    (8, 6),
    (8, 8),
    (10, 5),
    (10, 6),
    (10, 8),
    (10, 10),
    (12, 10),
    (12, 12),
];

pub fn is_astc(number: u32) -> bool {
    (279..=306).contains(&number)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VertexFormat {
    /// Number of components, or `BGRA`.
    pub size: i32,
    pub kind: u32,
    pub normalized: bool,
    pub numbers: Numbers,
}

/// Formats of vertex attributes, by the guest's number.
pub fn vertex(number: u32) -> Option<VertexFormat> {
    let new = |size, kind, normalized, numbers| Some(VertexFormat { size, kind, normalized, numbers });
    // Runs of formats with one, two, three and four components.
    let run = |first: u32, kind, normalized, numbers| new((number - first) as i32 + 1, kind, normalized, numbers);
    use Numbers::{Float, Signed, Unsigned};
    match number {
        1 | 2 => new(BGRA as i32, UNSIGNED_BYTE, true, Float),
        8 => new(4, U2101010_REV, true, Float),
        123 => new(4, U2101010_REV, false, Float),
        172 => new(4, I2101010_REV, false, Float),
        173 => new(4, I2101010_REV, true, Float),
        131 => new(BGRA as i32, U2101010_REV, true, Float),
        176 => new(BGRA as i32, I2101010_REV, true, Float),
        124 => new(3, U10F11F11F_REV, false, Float),
        24..=27 => run(24, DOUBLE, false, Float),
        134 => new(4, UNSIGNED_BYTE, true, Float),
        28..=31 => run(28, FLOAT, false, Float),
        32..=35 => run(32, UNSIGNED_INT, true, Float),
        36..=39 => run(36, UNSIGNED_INT, false, Float),
        40..=43 => run(40, INT, true, Float),
        44..=47 => run(44, INT, false, Float),
        48..=51 => run(48, UNSIGNED_SHORT, true, Float),
        52..=55 => run(52, UNSIGNED_SHORT, false, Float),
        56..=59 => run(56, SHORT, true, Float),
        60..=63 => run(60, SHORT, false, Float),
        64..=67 => run(64, UNSIGNED_BYTE, true, Float),
        69..=72 => run(69, UNSIGNED_BYTE, false, Float),
        74..=77 => run(74, BYTE, true, Float),
        82..=85 => run(82, BYTE, false, Float),
        87..=90 => run(87, 0x140C, false, Float),
        91..=94 => run(91, HALF_FLOAT, false, Float),
        177..=180 => run(177, UNSIGNED_BYTE, false, Unsigned),
        181..=184 => run(181, BYTE, false, Signed),
        185..=188 => run(185, UNSIGNED_SHORT, false, Unsigned),
        189..=192 => run(189, SHORT, false, Signed),
        193..=196 => run(193, UNSIGNED_INT, false, Unsigned),
        197..=200 => run(197, INT, false, Signed),
        _ => None,
    }
}
