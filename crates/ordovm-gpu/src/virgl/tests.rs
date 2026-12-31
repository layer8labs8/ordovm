use super::*;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;
const RGBA8: u32 = 67;
const Z24S8: u32 = 19;
const FLOAT2: u32 = 29;
const FLOAT4: u32 = 31;

const VERTEX: &str = "VERT
DCL IN[0]
DCL IN[1]
DCL OUT[0], POSITION
DCL OUT[1], GENERIC[0]
DCL CONST[0][0..1]
IMM[0] FLT32 {    0.0000,     1.0000,     0.0000,     0.0000}
  0: MAD OUT[0], IN[0].xyxx, IMM[0].yyxx, IMM[0].xxxy
  1: MUL OUT[1], IN[1], CONST[0][1]
  2: END
";
const PLAIN: &str = "FRAG
PROPERTY FS_COLOR0_WRITES_ALL_CBUFS 1
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
  0: MOV OUT[0], IN[0]
  1: END
";
const TEXTURED: &str = "FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
DCL SAMP[0]
DCL SVIEW[0], 2D, FLOAT
DCL TEMP[0], LOCAL
  0: MOV TEMP[0].xy, IN[0].xyyy
  1: TEX TEMP[0], TEMP[0], SAMP[0], 2D
  2: MOV OUT[0], TEMP[0]
  3: END
";

/// Commands as Mesa writes them.
#[derive(Default, Clone)]
struct Stream(Vec<u32>);

impl Stream {
    fn add(&mut self, code: u32, object: u32, body: &[u32]) -> &mut Self {
        self.0.push(code | object << 8 | (body.len() as u32) << 16);
        self.0.extend_from_slice(body);
        self
    }

    fn object(&mut self, kind: u32, body: &[u32]) -> &mut Self {
        self.add(command::CREATE_OBJECT, kind, body)
    }

    fn bind(&mut self, kind: u32, handle: u32) -> &mut Self {
        self.add(command::BIND_OBJECT, kind, &[handle])
    }

    fn shader(&mut self, handle: u32, stage: u32, text: &str) -> &mut Self {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        let total = bytes.len() as u32;
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        let words: Vec<u32> = bytes.chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
        // In two parts, as long ones come.
        let (first, second) = words.split_at(words.len() / 2);
        let mut body = vec![handle, stage, total, 300, 0];
        body.extend_from_slice(first);
        self.object(kind::SHADER, &body);
        let mut body = vec![handle, stage, (first.len() as u32 * 4) | 1 << 31, 300, 0];
        body.extend_from_slice(second);
        self.object(kind::SHADER, &body).add(command::BIND_SHADER, 0, &[handle, stage])
    }

    fn viewport(&mut self, flipped: bool) -> &mut Self {
        let (w, h) = (WIDTH as f32 / 2.0, HEIGHT as f32 / 2.0);
        let values = [w, if flipped { -h } else { h }, 0.5, w, h, 0.5].map(f32::to_bits);
        let mut body = vec![0];
        body.extend_from_slice(&values);
        self.add(command::SET_VIEWPORT, 0, &body)
    }

    fn clear(&mut self, buffers: u32, colour: [f32; 4], depth: f64, stencil: u32) -> &mut Self {
        let c = colour.map(f32::to_bits);
        let d = depth.to_bits();
        self.add(command::CLEAR, 0, &[buffers, c[0], c[1], c[2], c[3], d as u32, (d >> 32) as u32, stencil])
    }

    fn draw(&mut self, start: u32, count: u32, mode: u32) -> &mut Self {
        self.add(command::DRAW, 0, &[start, count, mode, 0, 1, 0, 0, 0, 0, 0, u32::MAX, 0])
    }

    fn rasterizer(&mut self, handle: u32, flags: u32) -> &mut Self {
        let one = 1f32.to_bits();
        self.object(kind::RASTERIZER, &[handle, 1 << 1 | flags, one, 0, 0, one, 0, 0, 0]).bind(kind::RASTERIZER, handle)
    }
}

struct Bench {
    renderer: Renderer,
    mem: Arc<GuestMemory>,
    /// The last field, so that the renderer is gone before it is the turn of the next one.
    _turn: std::sync::MutexGuard<'static, ()>,
}

const SCREEN: u32 = 1;
const VERTICES: u32 = 2;
const DEPTH: u32 = 3;
const PICTURE: u32 = 4;
const RESULT: u32 = 5;

impl Bench {
    /// Computers without a graphics card have nothing to test here.
    fn new() -> Option<Self> {
        let turn = crate::tests::one_at_a_time();
        let mem = Arc::new(GuestMemory::with_mib(4).unwrap());
        let renderer = match Renderer::new(mem.clone()) {
            Ok(r) => r,
            Err(e @ GpuError::Unavailable(_)) => {
                eprintln!("skipped: {e}");
                return None;
            }
            Err(e) => panic!("{e}"),
        };
        let mut bench = Self { renderer, mem, _turn: turn };
        let r = &mut bench.renderer;
        r.create_context(1);
        let picture = |format, width, height| Description {
            target: 2,
            format,
            bind: 0,
            width,
            height,
            depth: 1,
            layers: 1,
            last_level: 0,
            samples: 0,
        };
        let buffer = |width, bind| Description { target: 0, format: 64, bind, ..picture(64, width, 1) };
        for (id, description) in [
            (SCREEN, picture(RGBA8, WIDTH, HEIGHT)),
            (VERTICES, buffer(4096, 1 << 4)),
            (DEPTH, picture(Z24S8, WIDTH, HEIGHT)),
            (PICTURE, picture(RGBA8, 2, 2)),
            (RESULT, buffer(16, 1 << 19)),
        ] {
            assert!(r.create_resource(id, description));
            // In two pieces that are not next to each other.
            let at = u64::from(id) * 0x20000;
            assert!(r.attach_pages(id, &[(at, 4096), (at + 0x10000, 0x8000)]));
            r.attach_resource(1, id, true);
        }
        Some(bench)
    }

    fn run(&mut self, stream: &Stream) {
        assert!(self.renderer.submit(1, &stream.0));
        self.fine();
    }

    fn fine(&self) {
        assert_eq!(self.renderer.problems(), Vec::new());
    }

    fn read(&mut self, id: u32) -> Vec<[u8; 4]> {
        let region = Region { x: 0, y: 0, z: 0, width: WIDTH, height: HEIGHT, depth: 1 };
        let layout = Layout { offset: 0, stride: WIDTH * 4, layer_stride: 0 };
        assert!(self.renderer.transfer(id, false, 0, region, layout));
        let mut data = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        let at = u64::from(id) * 0x20000;
        self.mem.read_slice(at, &mut data[..4096]).unwrap();
        self.mem.read_slice(at + 0x10000, &mut data[4096..]).unwrap();
        data.chunks(4).map(|c| c.try_into().unwrap()).collect()
    }

    fn vertices(&mut self, list: &[[f32; 6]]) {
        let bytes: Vec<u8> = list.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        self.mem.write_slice(u64::from(VERTICES) * 0x20000, &bytes).unwrap();
        let region = Region { x: 0, y: 0, z: 0, width: bytes.len() as u32, height: 1, depth: 1 };
        let layout = Layout { offset: 0, stride: 0, layer_stride: 0 };
        assert!(self.renderer.transfer(VERTICES, true, 0, region, layout));
    }
}

fn at(pixels: &[[u8; 4]], x: u32, y: u32) -> [u8; 4] {
    pixels[(y * WIDTH + x) as usize]
}

/// A window with everything set up but the fragment shader.
fn setup() -> Stream {
    let mut s = Stream::default();
    s.object(kind::SURFACE, &[10, SCREEN, RGBA8, 0, 0])
        .object(kind::SURFACE, &[11, DEPTH, Z24S8, 0, 0])
        .add(command::SET_FRAMEBUFFER, 0, &[1, 11, 10])
        .object(kind::BLEND, &[12, 0, 0, 0xf << 27, 0, 0, 0, 0, 0, 0, 0])
        .bind(kind::BLEND, 12)
        .object(kind::DEPTH, &[13, 0, 0, 0, 0])
        .bind(kind::DEPTH, 13)
        .rasterizer(14, 0)
        .object(kind::ELEMENTS, &[15, 0, 0, 0, FLOAT2, 8, 0, 0, FLOAT4])
        .bind(kind::ELEMENTS, 15)
        .add(command::SET_VERTEX_BUFFERS, 0, &[24, 0, VERTICES])
        .shader(16, 0, VERTEX)
        .viewport(false);
    let one = 1f32.to_bits();
    s.add(command::SET_CONSTANTS, 0, &[0, 0, 0, 0, 0, 0, one, one, one, one]);
    s
}

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

/// Covers the half with y from -1 to 0, against the clock when y goes up.
const LOW: [[f32; 6]; 6] = [
    [-1.0, -1.0, 1.0, 0.0, 0.0, 1.0],
    [1.0, -1.0, 1.0, 0.0, 0.0, 1.0],
    [1.0, 0.0, 1.0, 0.0, 0.0, 1.0],
    [-1.0, -1.0, 1.0, 0.0, 0.0, 1.0],
    [1.0, 0.0, 1.0, 0.0, 0.0, 1.0],
    [-1.0, 0.0, 1.0, 0.0, 0.0, 1.0],
];

#[test]
fn the_capabilities_have_the_size_that_mesa_expects() {
    let Some(bench) = Bench::new() else { return };
    assert_eq!(bench.renderer.capset(CAPSET_VIRGL).unwrap().len(), 77 * 4);
    assert_eq!(bench.renderer.capset(CAPSET_VIRGL2).unwrap().len(), 346 * 4);
    assert!(bench.renderer.capset(3).is_none());
}

#[test]
fn triangles_land_where_the_guest_expects_them() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&LOW);
    let mut s = setup();
    s.shader(17, 1, PLAIN).clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0).draw(0, 6, 4);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!((at(&pixels, 5, 0), at(&pixels, 63, 15)), (RED, RED), "low y is the first line");
    assert_eq!((at(&pixels, 5, 16), at(&pixels, 63, 31)), (BLUE, BLUE));

    let mut s = Stream::default();
    s.viewport(true).clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0).draw(0, 6, 4);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!((at(&pixels, 5, 15), at(&pixels, 5, 16)), (BLUE, RED), "and the last one when flipped");

    // Seen from the first line down, these triangles go with the clock, and against it if flipped.
    for (flipped, counter_clockwise, front, seen) in [
        (false, true, true, true),
        (false, true, false, false),
        (true, true, true, false),
        (true, true, false, true),
        (false, false, true, false),
        (true, false, true, true),
    ] {
        let cull = if front { 1 << 8 } else { 2 << 8 };
        let mut s = Stream::default();
        s.viewport(flipped).rasterizer(20, cull | u32::from(counter_clockwise) << 15);
        s.clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0).draw(0, 6, 4);
        bench.run(&s);
        let found = at(&bench.read(SCREEN), 5, if flipped { 20 } else { 5 }) == RED;
        assert_eq!(found, seen, "flipped {flipped}, counter-clockwise {counter_clockwise}, front {front}");
    }
}

#[test]
fn textures_blending_and_depth() {
    let Some(mut bench) = Bench::new() else { return };
    let corners = [[-1.0, -1.0, 0.0, 0.0], [1.0, -1.0, 1.0, 0.0], [-1.0, 1.0, 0.0, 1.0], [1.0, 1.0, 1.0, 1.0]];
    bench.vertices(&corners.map(|[x, y, u, v]| [x, y, u, v, 0.0, 1.0]));
    let mut picture = Vec::new();
    [RED, GREEN, BLUE, [255, 255, 255, 0]].iter().for_each(|p| picture.push(u32::from_le_bytes(*p)));
    let mut inline = vec![PICTURE, 0, 0, 8, 0, 0, 0, 0, 2, 2, 1];
    inline.extend_from_slice(&picture);
    let nearest = 2 | 2 << 3 | 2 << 6 | 2 << 11;
    let mut s = setup();
    s.shader(17, 1, TEXTURED)
        .add(command::INLINE_WRITE, 0, &inline)
        // Red and blue change places.
        .object(kind::VIEW, &[18, PICTURE, RGBA8 | 2 << 24, 0, 0, 2 | 1 << 3 | 3 << 9])
        .object(kind::SAMPLER, &[19, nearest, 0, 0, 0, 0, 0, 0, 0])
        .add(command::SET_SAMPLER_VIEWS, 0, &[1, 0, 18])
        .add(command::BIND_SAMPLERS, 0, &[1, 0, 19])
        .clear(7, [0.0, 0.0, 0.0, 1.0], 0.5, 0x7f)
        // Source over destination, by alpha.
        .object(kind::BLEND, &[21, 0, 0, 1 | 3 << 4 | 0x13 << 9 | 1 << 17 | 0x13 << 22 | 0xf << 27, 0, 0, 0, 0, 0, 0, 0])
        .bind(kind::BLEND, 21)
        .draw(0, 4, 5);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    let corners = [at(&pixels, 1, 1), at(&pixels, 62, 1), at(&pixels, 1, 30), at(&pixels, 62, 30)];
    assert_eq!(corners, [BLUE, GREEN, RED, [0, 0, 0, 255]]);

    // Depth in the low bits, stencil in the high ones, there and back.
    let depth = bench.read(DEPTH);
    let value = u32::from_le_bytes(at(&depth, 9, 9));
    assert_eq!(value >> 24, 0x7f);
    assert!((value & 0xff_ffff).abs_diff(0x80_0000) <= 1, "{value:#x}");
    let region = Region { x: 0, y: 0, z: 0, width: WIDTH, height: HEIGHT, depth: 1 };
    assert!(bench.renderer.transfer(DEPTH, true, 0, region, Layout { offset: 0, stride: 0, layer_stride: 0 }));
    assert_eq!(bench.read(DEPTH), depth);

    // Blended vertices are at a depth of 0.5: nothing is less than that, everything is equal.
    let mut s = Stream::default();
    s.object(kind::DEPTH, &[22, 1 | 1 << 1 | 1 << 2, 0, 0, 0]).bind(kind::DEPTH, 22);
    s.clear(4, [1.0; 4], 0.0, 0).draw(0, 4, 5);
    bench.run(&s);
    assert_eq!(at(&bench.read(SCREEN), 1, 1), [255; 4]);
}

#[test]
fn a_part_of_a_picture_can_be_cleared() {
    let Some(mut bench) = Bench::new() else { return };
    let half = 0.5f64.to_bits();
    let [red, blue] = [RED, BLUE].map(|c| c.map(|v| (f32::from(v) / 255.0).to_bits()));
    let mut s = setup();
    // Neither the scissor nor the mask of the drawings counts, and both are the same afterwards.
    s.add(command::SET_SCISSOR, 0, &[0, 1 | 1 << 16, 2 | 2 << 16]).rasterizer(20, 1 << 14);
    s.clear(7, [0.0, 1.0, 0.0, 1.0], 1.0, 0)
        .add(command::CLEAR_SURFACE, 0, &[4 << 1, 10, red[0], red[1], red[2], red[3], 8, 4, 16, 2])
        .add(command::CLEAR_SURFACE, 0, &[3 << 1, 11, half as u32, (half >> 32) as u32, 0, 0x7f, 8, 4, 16, 2]);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!([(8, 4), (23, 5)].map(|(x, y)| at(&pixels, x, y)), [RED; 2]);
    assert_eq!([(7, 4), (24, 5), (8, 3), (23, 6)].map(|(x, y)| at(&pixels, x, y)), [GREEN; 4]);
    let depth = bench.read(DEPTH);
    let [inside, outside] = [(8, 4), (7, 4)].map(|(x, y)| u32::from_le_bytes(at(&depth, x, y)));
    assert_eq!((inside >> 24, outside), (0x7f, 0xff_ffff));
    assert!((inside & 0xff_ffff).abs_diff(0x80_0000) <= 1, "{inside:#x}");

    // Only the stencil, and a picture that nobody draws into.
    let mut s = Stream::default();
    s.object(kind::SURFACE, &[30, PICTURE, RGBA8, 0, 0])
        .add(command::CLEAR_SURFACE, 0, &[2 << 1, 11, 0, 0, 0, 1, 8, 4, 1, 1])
        .add(command::CLEAR_SURFACE, 0, &[4 << 1, 30, blue[0], blue[1], blue[2], blue[3], 0, 0, 2, 2])
        .add(command::COPY_REGION, 0, &[SCREEN, 0, 0, 0, 0, PICTURE, 0, 0, 0, 0, 2, 2, 1]);
    bench.run(&s);
    let value = u32::from_le_bytes(at(&bench.read(DEPTH), 8, 4));
    assert_eq!(value, inside & 0xff_ffff | 1 << 24);
    assert_eq!(at(&bench.read(SCREEN), 1, 1), BLUE);

    // The scissor of the drawings is still there.
    bench.vertices(&LOW);
    let mut s = Stream::default();
    s.shader(17, 1, PLAIN).clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0).draw(0, 6, 4);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!((at(&pixels, 1, 1), at(&pixels, 3, 3)), (RED, BLUE));
}

#[test]
fn textures_can_be_filled() {
    let Some(mut bench) = Bench::new() else { return };
    let green = u32::from_le_bytes(GREEN);
    let mut s = Stream::default();
    s.add(command::CLEAR_TEXTURE, 0, &[SCREEN, 0, 0, 0, 0, WIDTH, HEIGHT, 1, u32::from_le_bytes(BLUE), 0, 0, 0])
        .add(command::CLEAR_TEXTURE, 0, &[SCREEN, 0, 8, 4, 0, 16, 2, 1, green, 0, 0, 0])
        .add(command::CLEAR_TEXTURE, 0, &[DEPTH, 0, 0, 0, 0, WIDTH, HEIGHT, 1, 0x7f12_3456, 0, 0, 0]);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!([(8, 4), (23, 5)].map(|(x, y)| at(&pixels, x, y)), [GREEN; 2]);
    assert_eq!([(7, 4), (24, 5), (8, 3), (23, 6)].map(|(x, y)| at(&pixels, x, y)), [BLUE; 4]);
    assert_eq!(u32::from_le_bytes(at(&bench.read(DEPTH), 9, 9)), 0x7f12_3456);

    let mut s = Stream::default();
    s.add(command::CLEAR_TEXTURE, 0, &[SCREEN, 0, 60, 0, 0, 16, 1, 1, green, 0, 0, 0]);
    assert!(bench.renderer.submit(1, &s.0));
    assert_eq!(bench.renderer.problems().len(), 1, "outside of the picture");
    assert_eq!(at(&bench.read(SCREEN), 63, 0), BLUE);
}

#[test]
fn copies_scale_and_flip() {
    let Some(mut bench) = Bench::new() else { return };
    let mut inline = vec![PICTURE, 0, 0, 8, 0, 0, 0, 0, 2, 2, 1];
    inline.extend([RED, GREEN, BLUE, RED].map(u32::from_le_bytes));
    let mut s = Stream::default();
    s.add(command::INLINE_WRITE, 0, &inline).add(
        command::BLIT,
        0,
        // Upside down, from 2x2 to everything.
        &[0xf, 0, 0, SCREEN, 0, RGBA8, 0, HEIGHT, 0, WIDTH, -(HEIGHT as i32) as u32, 1, PICTURE, 0, RGBA8, 0, 0, 0, 2, 2, 1],
    );
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    let corners = [at(&pixels, 1, 1), at(&pixels, 62, 1), at(&pixels, 1, 30), at(&pixels, 62, 30)];
    assert_eq!(corners, [BLUE, RED, RED, GREEN]);
    let mut s = Stream::default();
    s.add(command::COPY_REGION, 0, &[SCREEN, 0, 8, 1, 0, PICTURE, 0, 0, 0, 0, 2, 2, 1]);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!((at(&pixels, 8, 1), at(&pixels, 9, 1), at(&pixels, 8, 2)), (RED, GREEN, BLUE));
}

#[test]
fn only_what_exists_is_copied() {
    let Some(mut bench) = Bench::new() else { return };
    let picture = |target, format, width, height| Description {
        target,
        format,
        bind: 0,
        width,
        height,
        depth: 1,
        layers: 1,
        last_level: 0,
        samples: 0,
    };
    // Blocks of 4x4 pixels, pixels as large as those blocks, and a line that claims to be high.
    let (blocks, large, line) = (picture(2, 105, 16, 16), picture(2, 59, 16, 16), picture(1, RGBA8, 16, 100));
    for (id, description) in [(20, blocks), (21, large), (22, line)] {
        assert!(bench.renderer.create_resource(id, description), "{:?}", bench.renderer.problems());
        bench.renderer.attach_resource(1, id, true);
    }
    let copy = |to, from, y| {
        let mut s = Stream::default();
        s.add(command::COPY_REGION, 0, &[to, 0, 0, 0, 0, from, 0, 0, y, 0, 4, 1, 1]);
        s
    };
    for (n, (to, from, y)) in [(21, 20, 0), (20, 21, 0), (SCREEN, 21, 0), (SCREEN, 22, 1)].into_iter().enumerate() {
        assert!(bench.renderer.submit(1, &copy(to, from, y).0));
        let refused: u64 = bench.renderer.problems().iter().map(|(_, times)| u64::from(*times)).sum();
        assert_eq!(refused, n as u64 + 1, "{from} to {to}: {:?}", bench.renderer.problems());
    }
    assert!(!bench.renderer.create_resource(23, Description { samples: 4, last_level: 2, ..picture(2, RGBA8, 16, 16) }));
}

#[test]
fn queries_count_and_a_restore_brings_everything_back() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&LOW);
    let mut s = setup();
    s.shader(17, 1, PLAIN)
        .clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0)
        .object(kind::QUERY, &[30, 0, 0, RESULT])
        .add(command::BEGIN_QUERY, 0, &[30])
        .draw(0, 6, 4)
        .add(command::END_QUERY, 0, &[30])
        .add(command::QUERY_RESULT, 0, &[30, 0]);
    bench.run(&s);
    let result = |b: &Bench| {
        let at = u64::from(RESULT) * 0x20000;
        (b.mem.read_u32(at).unwrap(), b.mem.read_u64(at + 8).unwrap())
    };
    assert_eq!(result(&bench), (1, u64::from(WIDTH * HEIGHT / 2)));

    let before = bench.read(SCREEN);
    let saved = bench.renderer.save();
    let saved: Saved = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
    // On another graphics context, with nothing of the first. A thread has one at a time.
    drop(bench);
    let mut bench = Bench::new().unwrap();
    bench.renderer.restore(&saved);
    bench.fine();
    assert_eq!(bench.read(SCREEN), before);
    let mut s = Stream::default();
    s.viewport(true).draw(0, 6, 4);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!((at(&pixels, 5, 5), at(&pixels, 5, 20)), (RED, RED), "the first picture and the new one");
}

#[test]
fn shaders_are_written_in_plain_letters() {
    for wrong in ["VERT\nDCL IN[\u{fffd}]\n", "FRAG\nDCL IN[0]\n  0: MOV OUT[0], CONST[ADDR[0].\u{e9}+1]\n", "\u{e9}"] {
        assert!(Shader::parse(wrong).is_err(), "{wrong}");
    }
}

#[test]
fn shaders_of_all_kinds_compile() {
    let Some(bench) = Bench::new() else { return };
    let fragment = "FRAG
PROPERTY FS_COORD_ORIGIN UPPER_LEFT
PROPERTY FS_COORD_PIXEL_CENTER HALF_INTEGER
DCL IN[0], POSITION, LINEAR
DCL IN[1], GENERIC[0], PERSPECTIVE, CENTROID
DCL IN[2], FACE, CONSTANT
DCL OUT[0], COLOR
DCL OUT[1].z, POSITION
DCL SAMP[0..1]
DCL SVIEW[0], CUBE, FLOAT
DCL SVIEW[1], SHADOW2D, FLOAT
DCL CONST[0][0..3]
DCL CONST[2][0..31]
DCL TEMP[0..3], ARRAY(1), LOCAL
DCL TEMP[4..7], LOCAL
DCL ADDR[0]
IMM[0] FLT32 {    0.5000,    -1.0000,     2.0000,     0.0000}
IMM[1] UINT32 {1, 2, 3, 4294967295}
IMM[2] INT32 {-5, 2, 3, 16}
  0: UARL ADDR[0].x, IMM[1].xxxx
  1: MOV TEMP[ADDR[0].x](1), CONST[2][ADDR[0].x+3]
  2: DP3 TEMP[4].x, IN[1].xyzz, -|IMM[0].xyzz|
  3: RSQ TEMP[4].y, |TEMP[4].xxxx|
  4: FSLT TEMP[5].x, TEMP[4].xxxx, IMM[0].wwww
  5: UIF TEMP[5].xxxx :0
  6:   TEX TEMP[6], IN[1], SAMP[0], CUBE
  7: ELSE :0
  8:   TXL TEMP[6], IN[1], SAMP[1], SHADOW2D
  9: ENDIF
 10: BGNLOOP :0
 11:   USGE TEMP[5].x, TEMP[5].xxxx, IMM[1].wwww
 12:   IF TEMP[5].xxxx :0
 13:     BRK
 14:   ENDIF
 15:   UADD TEMP[5].x, TEMP[5].xxxx, IMM[1].wwww
 16: ENDLOOP :0
 17: UCMP TEMP[7], TEMP[5].xxxx, TEMP[6], TEMP[ADDR[0].x](1)
 18: LRP_SAT TEMP[7], IMM[0].xxxx, TEMP[7], IN[0]
 19: IDIV TEMP[5].x, IMM[2].xxxx, IMM[2].yyyy
 20: I2F TEMP[5].x, TEMP[5].xxxx
 21: DDX TEMP[5].y, IN[1].xxxx
 22: KILL_IF -TEMP[5].yyyy
 23: POW TEMP[5].z, TEMP[5].xxxx, IMM[0].zzzz
 24: MOV OUT[0], TEMP[7]
 25: MOV OUT[1].z, TEMP[5].zzzz
 26: END
";
    let fragment = Shader::parse(fragment).unwrap();
    let vertex = Shader::parse(VERTEX).unwrap();
    let stream = StreamLayout {
        strides: [6, 0, 0, 0],
        outputs: vec![
            StreamOutput { register: 0, start: 0, count: 4, buffer: 0, offset: 0 },
            StreamOutput { register: 1, start: 1, count: 2, buffer: 0, offset: 4 },
        ],
    };
    for alpha_test in 0..=8 {
        let variant = tgsi::Variant { colours: 1, alpha_test, flat_colours: true, two_sided: true, ..Default::default() };
        let v = vertex.glsl(&variant, &vertex, true, &stream).unwrap();
        let f = fragment.glsl(&variant, &vertex, false, &StreamLayout::default()).unwrap();
        if let Err(e) = bench.renderer.gl.link(&v, None, &f) {
            panic!("{e}\n{v}\n{f}");
        }
    }
}

/// Whatever a guest sends, it must not bring the host down.
#[test]
fn nonsense_does_no_harm() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&LOW);
    let mut good = setup();
    good.shader(17, 1, PLAIN).clear(7, [0.0, 0.0, 1.0, 1.0], 1.0, 0).draw(0, 6, 4);
    let mut random = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random as u32
    };
    for _ in 0..300 {
        let mut words = good.0.clone();
        for _ in 0..3 {
            let i = next() as usize % words.len();
            words[i] = match next() % 3 {
                0 => next(),
                1 => next() % 64,
                _ => words[i] ^ 1 << (next() % 32),
            };
        }
        bench.renderer.submit(1, &words);
    }
    let far = Region { x: u32::MAX, y: 1, z: 0, width: 2, height: 1, depth: 1 };
    let layout = Layout { offset: u64::MAX, stride: u32::MAX, layer_stride: u32::MAX };
    assert!(!bench.renderer.transfer(SCREEN, false, 0, far, layout));
    assert!(!bench.renderer.transfer(SCREEN, true, 0, Region { x: 0, ..far }, layout));
    assert!(!bench.renderer.transfer(99, true, 0, far, layout));
    // And it still draws.
    bench.renderer.complaints.clear();
    bench.renderer.destroy_context(1);
    bench.renderer.create_context(1);
    [SCREEN, VERTICES, DEPTH].iter().for_each(|id| bench.renderer.attach_resource(1, *id, true));
    bench.vertices(&LOW);
    bench.run(&good);
    assert_eq!(at(&bench.read(SCREEN), 5, 5), RED);
}

/// What does not fit together is refused, each for its own reason, and drawing goes on.
#[test]
fn what_does_not_fit_together_is_refused() {
    let Some(mut bench) = Bench::new() else { return };
    let refused = |bench: &mut Bench, why: &str, stream: &Stream| {
        assert!(bench.renderer.submit(1, &stream.0));
        let problems = bench.renderer.problems();
        assert!(problems.len() == 1 && problems[0].0.contains(why), "{why}: {problems:?}");
        bench.renderer.complaints.clear();
    };

    let copy = |to: [u32; 4], from: [u32; 4], size: [u32; 3]| {
        let mut s = Stream::default();
        s.add(command::COPY_REGION, 0, &[&[SCREEN][..], &to, &[PICTURE], &from, &size].concat());
        s
    };
    let (start, all) = ([0; 4], [2, 2, 1]);
    bench.run(&copy(start, start, all));
    bench.run(&copy([0, WIDTH - 2, HEIGHT - 2, 0], start, all));
    for (to, from, size) in [
        (start, [1, 0, 0, 0], all),
        ([1, 0, 0, 0], start, all),
        (start, [0, 1, 0, 0], all),
        (start, [0, 0, u32::MAX, 0], all),
        (start, [0, 0, 0, 1], all),
        ([0, WIDTH - 1, 0, 0], start, all),
        ([0, 0, HEIGHT - 1, 0], start, all),
        ([0, 0, 0, 1], start, all),
        (start, start, [2, 3, 1]),
        (start, start, [u32::MAX, 1, 1]),
        (start, start, [2, 2, 2]),
    ] {
        refused(&mut bench, "outside of level", &copy(to, from, size));
    }

    for (id, bind) in [(20, 1 << 5), (21, 1 << 19)] {
        let d = Description { target: 0, format: 64, bind, width: 64, height: 1, depth: 1, layers: 1, last_level: 1, samples: 0 };
        assert!(!bench.renderer.create_resource(id, d));
        assert!(!bench.renderer.create_resource(id, Description { last_level: u32::MAX, ..d }));
    }
    bench.renderer.complaints.clear();

    bench.vertices(&LOW);
    let mut good = setup();
    good.shader(17, 1, PLAIN).clear(7, [0.0, 0.0, 1.0, 1.0], 1.0, 0).draw(0, 6, 4);
    bench.run(&good);
    let mut s = Stream::default();
    refused(&mut bench, "not in a buffer", s.add(command::SET_INDEX_BUFFER, 0, &[PICTURE, 4, 0]));
    let mut s = Stream::default();
    refused(&mut bench, "no indices", s.add(command::DRAW, 0, &[0, 6, 4, 1, 1, 0, 0, 0, 0, 0, u32::MAX, 0]));
    let mut s = Stream::default();
    refused(&mut bench, "another stage", s.add(command::BIND_SHADER, 0, &[17, 0]));
    bench.run(&good);
    assert_eq!(at(&bench.read(SCREEN), 5, 5), RED);
}

/// Letters come in small pieces through a buffer that only the guest has.
#[test]
fn pieces_arrive_by_way_of_a_staging_buffer() {
    let Some(mut bench) = Bench::new() else { return };
    let letter: Vec<u8> = (1..=15).collect();
    bench.mem.write_slice(u64::from(RESULT) * 0x20000 + 256, &letter).unwrap();
    let grey = Description { target: 2, format: 64, bind: 0, width: 32, height: 32, depth: 1, layers: 1, last_level: 0, samples: 0 };
    assert!(bench.renderer.create_resource(6, grey));
    bench.renderer.attach_resource(1, 6, true);
    let mut s = Stream::default();
    // 5x3 pixels at 7, 9.
    s.add(command::COPY_TRANSFER, 0, &[6, 0, 0, 5, 15, 7, 9, 0, 5, 3, 1, RESULT, 256, 1]);
    bench.run(&s);
    assert_eq!(bench.renderer.size(6), Some((32, 32)));
    let pixels = bench.renderer.picture(6, [0, 0, 32, 32]).unwrap();
    let line = |y: usize| (7..12).map(|x| pixels[(y * 32 + x) * 4]).collect::<Vec<_>>();
    assert_eq!([line(9), line(10), line(11)].concat(), letter);
    let part = bench.renderer.picture(6, [8, 10, 2, 2]).unwrap();
    assert_eq!(part, [7, 8, 12, 13].iter().flat_map(|&v| [v, v, v, 255]).collect::<Vec<u8>>());
    assert_eq!(bench.renderer.picture(6, [31, 0, 2, 1]), None);
}

const LETTERS: &str = "VERT
DCL IN[0]
DCL IN[1]
DCL IN[2]
DCL OUT[0], POSITION
DCL OUT[1], GENERIC[0]
DCL OUT[2], GENERIC[1]
DCL CONST[0][0..1]
DCL TEMP[0..1], LOCAL
IMM[0] FLT32 {    0.0000,     1.0000,     0.0000,     0.0000}
  0: U2F TEMP[0].xy, IN[2].xyyy
  1: MUL OUT[2].xy, TEMP[0].xyyy, CONST[0][1].xyyy
  2: MOV OUT[0].xy, IN[0].xyxx
  3: MOV OUT[0].zw, IMM[0].xxxy
  4: MOV OUT[1], IN[1]
  5: END
";
const COVERED: &str = "FRAG
DCL IN[0], GENERIC[0], LINEAR
DCL IN[1], GENERIC[1], LINEAR
DCL OUT[0], COLOR
DCL SAMP[0]
DCL SVIEW[0], 2D, FLOAT
DCL TEMP[0], LOCAL
  0: TEX TEMP[0], IN[1].xyyy, SAMP[0], 2D
  1: MUL OUT[0], IN[0], TEMP[0].xxxx
  2: END
";

/// Android's letters: indices, a first vertex that is not zero, and whole numbers.
#[test]
fn vertices_with_whole_numbers() {
    let Some(mut bench) = Bench::new() else { return };
    let indices = Description { target: 0, format: 64, bind: 1 << 5, width: 4096, height: 1, depth: 1, layers: 1, last_level: 0, samples: 0 };
    assert!(bench.renderer.create_resource(6, indices));
    bench.renderer.attach_resource(1, 6, true);
    let mut picture = vec![PICTURE, 0, 0, 8, 0, 0, 0, 0, 2, 2, 1];
    picture.extend([u32::MAX, 0, u32::MAX, 0]);
    let mut result = Vec::new();
    for first in [0u32, 3] {
        for (format, name) in [(186, "whole"), (53, "scaled")] {
            let mut data = vec![0u8; first as usize * 16];
            for (x, y, u, v) in [(-1f32, -1f32, 0u16, 0u16), (-1.0, 1.0, 0, 2), (1.0, -1.0, 2, 0), (1.0, 1.0, 2, 2)] {
                data.extend(x.to_le_bytes().into_iter().chain(y.to_le_bytes()).chain(GREEN));
                data.extend(u.to_le_bytes().into_iter().chain(v.to_le_bytes()));
            }
            let words = |b: &[u8]| b.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect::<Vec<_>>();
            let mut vertices = vec![VERTICES, 0, 0, 16, 0, 0, 0, 0, data.len() as u32, 1, 1];
            vertices.extend(words(&data));
            let mut order = vec![6, 0, 0, 32, 0, 0, 0, 0, 12, 1, 1];
            order.extend([1 << 16, 2 | 2 << 16, 1 | 3 << 16]);
            let half = 0.5f32.to_bits();
            let nearest = 2 | 2 << 3 | 2 << 6 | 2 << 11;
            let mut s = setup();
            s.add(command::INLINE_WRITE, 0, &picture)
                .add(command::INLINE_WRITE, 0, &vertices)
                .add(command::INLINE_WRITE, 0, &order)
                .shader(30, 0, if format == 186 { LETTERS.to_string() } else { LETTERS.replace("U2F", "MOV") }.as_str())
                .shader(17, 1, COVERED)
                .object(kind::VIEW, &[18, PICTURE, RGBA8 | 2 << 24, 0, 0, 1 << 3 | 2 << 6 | 3 << 9])
                .object(kind::SAMPLER, &[19, nearest, 0, 0, 0, 0, 0, 0, 0])
                .add(command::SET_SAMPLER_VIEWS, 0, &[1, 0, 18])
                .add(command::BIND_SAMPLERS, 0, &[1, 0, 19])
                .add(command::SET_CONSTANTS, 0, &[0, 0, 0, 0, 0, 0, half, half, 0, 0])
                .object(kind::ELEMENTS, &[31, 0, 0, 0, FLOAT2, 0, 0, 1, 67, 0, 0, 2, format])
                .bind(kind::ELEMENTS, 31)
                .add(command::SET_VERTEX_BUFFERS, 0, &[16, 0, VERTICES, 16, 8, VERTICES, 16, 12, VERTICES])
                .add(command::SET_INDEX_BUFFER, 0, &[6, 2, 0])
                .clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0)
                .add(command::DRAW, 0, &[0, 6, 4, 1, 1, first, 0, 0, 0, 0, u32::MAX, 0]);
            bench.run(&s);
            let pixels = bench.read(SCREEN);
            result.push((first, name, [at(&pixels, 9, 9), at(&pixels, 50, 9)]));
        }
    }
    assert!(result.iter().all(|r| r.2 == [GREEN, [0; 4]]), "{result:?}");
}

#[test]
fn every_side_of_a_cube_is_filled_and_scaled() {
    const CUBE: u32 = 6;
    const SIDE: u32 = 8;
    let Some(mut bench) = Bench::new() else { return };
    let description =
        Description { target: 4, format: RGBA8, bind: 0, width: SIDE, height: SIDE, depth: 1, layers: 6, last_level: 3, samples: 0 };
    assert!(bench.renderer.create_resource(CUBE, description));
    let memory = u64::from(CUBE) * 0x20000;
    assert!(bench.renderer.attach_pages(CUBE, &[(memory, 0x8000)]));
    bench.renderer.attach_resource(1, CUBE, true);
    let colour = |side: u32| [40 * side as u8, 255 - 40 * side as u8, 7, 255];
    let whole = Layout { offset: 0, stride: 0, layer_stride: 0 };
    for side in 0..6 {
        bench.mem.write_slice(memory, &colour(side).repeat((SIDE * SIDE) as usize)).unwrap();
        let region = Region { x: 0, y: 0, z: side, width: SIDE, height: SIDE, depth: 1 };
        assert!(bench.renderer.transfer(CUBE, true, 0, region, whole));
    }
    // Every level from the one above, as for the smaller pictures of a texture.
    let mut s = Stream::default();
    for level in 1..=3 {
        let (large, small) = (SIDE >> (level - 1), SIDE >> level);
        for side in 0..6 {
            let to = [CUBE, level, RGBA8, 0, 0, side, small, small, 1];
            let from = [CUBE, level - 1, RGBA8, 0, 0, side, large, large, 1];
            s.add(command::BLIT, 0, &[&[0xf | 1 << 8, 0, 0][..], &to, &from].concat());
        }
    }
    bench.run(&s);
    for level in 0..=3 {
        for side in 0..6 {
            let size = SIDE >> level;
            let region = Region { x: 0, y: 0, z: side, width: size, height: size, depth: 1 };
            assert!(bench.renderer.transfer(CUBE, false, level, region, whole));
            let mut pixel = [0u8; 4];
            bench.mem.read_slice(memory, &mut pixel).unwrap();
            assert_eq!(pixel, colour(side), "side {side} of level {level}");
        }
    }
    bench.fine();
}

/// A map of a game: one big model, drawn in pieces that differ in their texture.
#[test]
fn pieces_of_a_model_have_their_own_textures() {
    const INDICES: u32 = 6;
    const OTHER: u32 = 7;
    const PIECES: u32 = 8;
    let Some(mut bench) = Bench::new() else { return };
    let indices = Description { target: 0, format: 64, bind: 1 << 5, width: 4096, height: 1, depth: 1, layers: 1, last_level: 0, samples: 0 };
    let other = Description { target: 2, format: RGBA8, bind: 0, width: 2, height: 2, ..indices };
    for (id, description) in [(INDICES, indices), (OTHER, other)] {
        assert!(bench.renderer.create_resource(id, description));
        bench.renderer.attach_resource(1, id, true);
    }
    let mut corners = Vec::new();
    let mut order = Vec::new();
    for piece in 0..PIECES {
        let (left, right) = (piece as f32 / 4.0 - 1.0, (piece + 1) as f32 / 4.0 - 1.0);
        corners.extend([(left, -1.0), (right, -1.0), (left, 1.0), (right, 1.0)].map(|(x, y)| [x, y, 0.5, 0.5, 0.0, 1.0]));
        order.extend([0, 1, 2, 2, 1, 3].map(|i| piece * 4 + i));
    }
    bench.vertices(&corners);
    let nearest = 2 | 2 << 3 | 2 << 6 | 2 << 11;
    let mut s = setup();
    for (id, colour) in [(PICTURE, RED), (OTHER, GREEN)] {
        s.add(command::INLINE_WRITE, 0, &[&[id, 0, 0, 8, 0, 0, 0, 0, 2, 2, 1][..], &[u32::from_le_bytes(colour); 4]].concat())
            .object(kind::VIEW, &[40 + id, id, RGBA8 | 2 << 24, 0, 0, 1 << 3 | 2 << 6 | 3 << 9]);
    }
    s.add(command::INLINE_WRITE, 0, &[&[INDICES, 0, 0, 0, 0, 0, 0, 0, order.len() as u32 * 4, 1, 1][..], &order].concat())
        .shader(17, 1, TEXTURED)
        .object(kind::SAMPLER, &[19, nearest, 0, 0, 0, 0, 0, 0, 0])
        .add(command::BIND_SAMPLERS, 0, &[1, 0, 19])
        .clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0);
    for piece in 0..PIECES {
        let id = if piece % 2 == 0 { PICTURE } else { OTHER };
        s.add(command::SET_SAMPLER_VIEWS, 0, &[1, 0, 40 + id]);
        // Mesa says where a piece starts twice: in bytes here, and once more in the drawing.
        s.add(command::SET_INDEX_BUFFER, 0, &[INDICES, 4, piece * 6 * 4]);
        s.add(command::DRAW, 0, &[piece * 6, 6, 4, 1, 1, 0, 0, 0, 0, 0, u32::MAX, 0]);
    }
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    let found: Vec<_> = (0..PIECES).map(|p| at(&pixels, p * 8 + 4, 9)).collect();
    assert_eq!(found, [RED, GREEN].repeat(PIECES as usize / 2));
}

const GEOMETRY: &str = "GEOM
PROPERTY GS_INPUT_PRIMITIVE TRIANGLES
PROPERTY GS_OUTPUT_PRIMITIVE TRIANGLE_STRIP
PROPERTY GS_MAX_OUTPUT_VERTICES 3
PROPERTY GS_INVOCATIONS 1
DCL IN[][0], POSITION
DCL IN[][1..2], ARRAY(1), GENERIC[0]
DCL OUT[0], POSITION
DCL OUT[1], GENERIC[0]
DCL TEMP[0..1], LOCAL
DCL ADDR[0]
IMM[0] FLT32 {    1.0000,     0.0000,    -1.0000,     0.0000}
IMM[1] INT32 {0, 3, 1, 0}
  0: MOV TEMP[0].x, IMM[1].xxxx
  1: BGNLOOP :0
  2:   ISGE TEMP[0].y, TEMP[0].xxxx, IMM[1].yyyy
  3:   UIF TEMP[0].yyyy :0
  4:     BRK
  5:   ENDIF
  6:   UARL ADDR[0].x, TEMP[0].xxxx
  7:   MUL OUT[0], IN[ADDR[0].x][0], IMM[0].xzxx
  8:   UARL ADDR[0].x, IMM[1].xxxx
  9:   MOV OUT[1], IN[1][ADDR[0].x+1](1).yxzw
 10:   EMIT IMM[1].xxxx
 11:   UADD TEMP[0].x, TEMP[0].xxxx, IMM[1].zzzz
 12: ENDLOOP :0
 13: ENDPRIM IMM[1].xxxx
 14: END
";

/// It turns the picture upside down, and red into green.
#[test]
fn geometry_shaders_change_what_is_drawn() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&LOW);
    let mut s = setup();
    s.shader(17, 1, PLAIN).shader(18, 2, GEOMETRY).clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0).draw(0, 6, 4);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!((at(&pixels, 5, 5), at(&pixels, 5, 20)), (BLUE, GREEN));
    // Without it, everything is as it was.
    let mut s = Stream::default();
    s.add(command::BIND_SHADER, 0, &[0, 2]).clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0).draw(0, 6, 4);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!((at(&pixels, 5, 5), at(&pixels, 5, 20)), (RED, BLUE));
}

#[test]
fn shaders_look_things_up_in_buffers() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&LOW);
    let lookup = "FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
DCL SAMP[0]
DCL SVIEW[0], BUFFER, FLOAT
DCL TEMP[0..1], LOCAL
IMM[0] UINT32 {3, 0, 1, 2}
  0: TXQ TEMP[0].x, IMM[0].yyyy, SAMP[0], BUFFER
  1: USNE TEMP[0].x, TEMP[0].xxxx, IMM[0].xxxx
  2: UIF TEMP[0].xxxx :0
  3:   KILL
  4: ENDIF
  5: TXF TEMP[1], IMM[0].wwww, SAMP[0], BUFFER
  6: MOV OUT[0], TEMP[1]
  7: END
";
    const BUFFER: u32 = 40;
    let d = Description { target: 0, format: 64, bind: 1 << 3, width: 32, height: 1, depth: 1, layers: 1, last_level: 0, samples: 0 };
    assert!(bench.renderer.create_resource(BUFFER, d));
    bench.renderer.attach_resource(1, BUFFER, true);
    // Three pixels from the fifth one on (cards want views to begin at such places), of which the last is green.
    let colours = [RED, RED, RED, RED, RED, BLUE, GREEN, BLUE].map(u32::from_le_bytes);
    let mut inline = vec![BUFFER, 0, 0, 0, 0, 0, 0, 0, 32, 1, 1];
    inline.extend_from_slice(&colours);
    let mut s = setup();
    s.shader(17, 1, lookup)
        .add(command::INLINE_WRITE, 0, &inline)
        .object(kind::VIEW, &[18, BUFFER, RGBA8, 4, 6, 1 << 3 | 2 << 6 | 3 << 9])
        .add(command::SET_SAMPLER_VIEWS, 0, &[1, 0, 18])
        .clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0)
        .draw(0, 6, 4);
    bench.run(&s);
    assert_eq!(at(&bench.read(SCREEN), 5, 5), GREEN);
}

#[test]
fn drawing_can_depend_on_a_query_and_time_passes() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&LOW);
    let mut s = setup();
    s.shader(17, 1, PLAIN)
        .clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0)
        // One that counts something and one that does not.
        .object(kind::QUERY, &[30, 0, 0, RESULT])
        .object(kind::QUERY, &[31, 0, 0, RESULT])
        .object(kind::QUERY, &[32, 2, 0, RESULT])
        .add(command::END_QUERY, 0, &[32])
        .add(command::BEGIN_QUERY, 0, &[30])
        .draw(0, 6, 4)
        .add(command::END_QUERY, 0, &[30])
        .add(command::BEGIN_QUERY, 0, &[31])
        .add(command::END_QUERY, 0, &[31])
        .add(command::QUERY_RESULT, 0, &[32, 0]);
    bench.run(&s);
    let time = |b: &Bench| b.mem.read_u64(u64::from(RESULT) * 0x20000 + 8).unwrap();
    let first = time(&bench);
    for (query, inverted, drawn) in [(30, 0, true), (30, 1, false), (31, 0, false), (31, 1, true), (0, 0, true)] {
        let mut s = Stream::default();
        s.add(command::SET_CONDITION, 0, &[0, 0, 0])
            .clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0)
            .add(command::SET_CONDITION, 0, &[query, inverted, 0])
            .draw(0, 6, 4);
        bench.run(&s);
        let expected = if drawn { RED } else { BLUE };
        assert_eq!(at(&bench.read(SCREEN), 5, 5), expected, "query {query}, inverted {inverted}");
    }
    let mut s = Stream::default();
    s.add(command::END_QUERY, 0, &[32]).add(command::QUERY_RESULT, 0, &[32, 0]);
    bench.run(&s);
    let passed = time(&bench) - first;
    assert!((1000..60_000_000_000).contains(&passed), "{passed} ns");
}

/// As after a drawing that never ended. A real one would stop the screen of this computer, too.
#[test]
fn a_card_that_was_started_again_draws_for_all_but_the_one_it_got_stuck_with() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&LOW);
    let mut good = setup();
    good.shader(17, 1, PLAIN).clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0).draw(0, 6, 4);
    bench.renderer.create_context(2);
    [SCREEN, VERTICES, DEPTH].iter().for_each(|id| bench.renderer.attach_resource(2, *id, true));
    bench.run(&good);
    assert!(bench.renderer.submit(2, &good.0));
    assert_eq!(at(&bench.read(SCREEN), 5, 5), RED);
    assert!(bench.renderer.watch.draws() && bench.renderer.watch.draws());
    assert_eq!(bench.renderer.watch.suspect(), None);
    assert!(!bench.renderer.recover());

    let mut again = Stream::default();
    again.clear(4, [0.0, 1.0, 0.0, 1.0], 1.0, 0).draw(0, 6, 4);
    assert!(bench.renderer.start_over(Some((2, Default::default()))));
    assert_eq!(bench.renderer.recoveries(), 1);
    bench.mem.write_slice(u64::from(SCREEN) * 0x20000, &[0; 4096]).unwrap();
    assert_eq!(at(&bench.read(SCREEN), 5, 5), RED);
    assert!(bench.renderer.submit(2, &again.0));
    assert_eq!(at(&bench.read(SCREEN), 5, 5), GREEN);
    let mut other = Stream::default();
    other.clear(4, [0.0, 0.0, 1.0, 1.0], 1.0, 0).draw(0, 6, 4);
    bench.run(&other);
    let pixels = bench.read(SCREEN);
    assert_eq!((at(&pixels, 5, 5), at(&pixels, 5, 20)), (RED, BLUE), "the first one goes on");

    // Too often: nobody draws for a while, but the rest works.
    assert!(bench.renderer.start_over(None) && bench.renderer.start_over(None));
    bench.run(&again);
    assert_eq!(at(&bench.read(SCREEN), 5, 5), GREEN);
}

/// Windows have any size and place, and the way that is the fastest is a different one for some.
#[test]
fn parts_of_a_picture_are_read_as_they_are() {
    const LARGE: u32 = 6;
    const SIZE: (u32, u32) = (1024, 640);
    let Some(mut bench) = Bench::new() else { return };
    let whole = Region { x: 0, y: 0, z: 0, width: SIZE.0, height: SIZE.1, depth: 1 };
    let description =
        Description { target: 2, format: 2, bind: 0, width: SIZE.0, height: SIZE.1, depth: 1, layers: 1, last_level: 0, samples: 0 };
    assert!(bench.renderer.create_resource(LARGE, description));
    assert!(bench.renderer.attach_pages(LARGE, &[(0x10_0000, SIZE.0 * SIZE.1 * 4)]));
    let pixels: Vec<u8> = (0..SIZE.1).flat_map(|y| (0..SIZE.0).flat_map(move |x| [x as u8, y as u8, (x >> 8 | y >> 8 << 4) as u8, 0])).collect();
    bench.mem.write_slice(0x10_0000, &pixels).unwrap();
    assert!(bench.renderer.transfer(LARGE, true, 0, whole, Layout { offset: 0, stride: 0, layer_stride: 0 }));
    for [x, y, w, h] in [[0, 0, 1024, 640], [0, 28, 820, 507], [1, 1, 1, 1], [359, 591, 456, 49], [3, 5, 17, 33], [0, 0, 1023, 640], [7, 0, 512, 9]] {
        let seen = bench.renderer.picture(LARGE, [x, y, w, h]).unwrap();
        let wanted: Vec<u8> = (y..y + h).flat_map(|y| (x..x + w).flat_map(move |x| [(x >> 8 | y >> 8 << 4) as u8, y as u8, x as u8, 255])).collect();
        assert!(seen == wanted, "{w}x{h} at {x},{y}");
        // And the way of transfers.
        let part = Region { x, y, z: 0, width: w, height: h, depth: 1 };
        let layout = Layout { offset: 0, stride: w * 4, layer_stride: 0 };
        bench.mem.write_slice(0x10_0000, &vec![0; pixels.len()]).unwrap();
        assert!(bench.renderer.transfer(LARGE, false, 0, part, layout));
        let mut seen = vec![0; wanted.len()];
        bench.mem.read_slice(0x10_0000, &mut seen).unwrap();
        let same = seen.as_chunks::<4>().0.iter().zip(wanted.as_chunks::<4>().0).all(|(a, b)| a[..3] == [b[2], b[1], b[0]]);
        assert!(same, "transfer of {w}x{h} at {x},{y}");
    }
    bench.fine();
}

#[test]
fn every_picture_that_is_drawn_into_can_be_cleared() {
    let Some(mut bench) = Bench::new() else { return };
    let mut s = setup();
    for id in 100..103 {
        let picture = Description { target: 2, format: RGBA8, bind: 2, width: WIDTH, height: HEIGHT, depth: 1, layers: 1, last_level: 0, samples: 0 };
        assert!(bench.renderer.create_resource(id, picture));
        assert!(bench.renderer.attach_pages(id, &[(0x100000, 0x8000)]));
        bench.renderer.attach_resource(1, id, true);
        s.object(kind::SURFACE, &[id - 30, id, RGBA8, 0, 0]);
    }
    s.add(command::SET_FRAMEBUFFER, 0, &[3, 0, 70, 71, 72])
        .clear(7 << 2, [1.0, 0.0, 0.0, 1.0], 0.0, 0)
        .clear(2 << 2, [0.0, 1.0, 0.0, 1.0], 0.0, 0)
        // Without the first one.
        .add(command::SET_FRAMEBUFFER, 0, &[3, 0, 0, 0, 72])
        .clear(4 << 2, [0.0, 0.0, 1.0, 1.0], 0.0, 0);
    bench.run(&s);
    let seen = [100, 101, 102].map(|id| {
        let region = Region { x: 0, y: 0, z: 0, width: WIDTH, height: HEIGHT, depth: 1 };
        assert!(bench.renderer.transfer(id, false, 0, region, Layout { offset: 0, stride: 0, layer_stride: 0 }));
        let mut pixel = [0; 4];
        bench.mem.read_slice(0x100000 + 400, &mut pixel).unwrap();
        pixel
    });
    assert_eq!(seen, [RED, GREEN, BLUE]);
}

#[test]
fn points_know_where_their_first_line_is() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&[[0.0; 6]]);
    let position = "FRAG\nDCL IN[0].xy, PCOORD, PERSPECTIVE\nDCL OUT[0], COLOR\nIMM[0] FLT32 {0.0, 0.0, 0.0, 1.0}
0: MOV OUT[0].xy, IN[0].xyyy\n1: MOV OUT[0].zw, IMM[0].zzzw\n2: END\n";
    let mut s = setup();
    s.shader(17, 1, position);
    bench.run(&s);
    let one = 1f32.to_bits();
    for (n, (from_last, flipped)) in [(false, false), (true, false), (false, true), (true, true)].into_iter().enumerate() {
        let handle = 60 + n as u32;
        let flags = 1 << 1 | u32::from(from_last) << 6 | 1 << 7;
        let mut s = Stream::default();
        s.object(kind::RASTERIZER, &[handle, flags, 16f32.to_bits(), 0, 0, one, 0, 0, 0])
            .bind(kind::RASTERIZER, handle)
            .viewport(flipped)
            .clear(4, [0.0; 4], 0.0, 0)
            .draw(0, 1, 0);
        bench.run(&s);
        let pixels = bench.read(SCREEN);
        let [first, last] = [9, 22].map(|y| at(&pixels, 25, y)[1]);
        assert_eq!(first > last, from_last, "from the last line {from_last}, flipped {flipped}: {first} {last}");
        assert!(at(&pixels, 25, 9)[0] < at(&pixels, 38, 9)[0]);
        assert!(first.abs_diff(last) > 200, "{first} {last}");
    }
}

#[test]
fn corners_can_come_in_double_precision() {
    let Some(mut bench) = Bench::new() else { return };
    let corners = [[-1.0f64, -1.0], [1.0, -1.0], [-1.0, 1.0], [1.0, 1.0]];
    let words: Vec<f32> = corners.iter().flatten().flat_map(|v| [v.to_bits() as u32, (v.to_bits() >> 32) as u32]).map(f32::from_bits).collect();
    bench.vertices(&[&words[..], &[0.0; 2]].concat().chunks(6).map(|c| c.try_into().unwrap()).collect::<Vec<_>>());
    const DOUBLE2: u32 = 25;
    const DOUBLE_PLAIN: &str = "FRAG\nDCL OUT[0], COLOR\nIMM[0] FLT32 {1.0, 0.0, 0.0, 1.0}\n0: MOV OUT[0], IMM[0]\n1: END\n";
    let mut s = setup();
    s.object(kind::ELEMENTS, &[20, 0, 0, 0, DOUBLE2, 0, 0, 0, DOUBLE2])
        .bind(kind::ELEMENTS, 20)
        .add(command::SET_VERTEX_BUFFERS, 0, &[16, 0, VERTICES])
        .shader(17, 1, DOUBLE_PLAIN)
        .clear(4, [0.0; 4], 0.0, 0)
        .draw(0, 4, 5);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!([(1, 1), (62, 1), (1, 30), (62, 30)].map(|(x, y)| at(&pixels, x, y)), [RED; 4]);
}

#[test]
fn smaller_pictures_are_only_used_when_asked_for() {
    let Some(mut bench) = Bench::new() else { return };
    const LEVELS: u32 = 50;
    let picture = Description { target: 2, format: RGBA8, bind: 8, width: 2, height: 2, depth: 1, layers: 1, last_level: 1, samples: 0 };
    assert!(bench.renderer.create_resource(LEVELS, picture));
    bench.renderer.attach_resource(1, LEVELS, true);
    bench.vertices(&[[-1.0, -1.0], [1.0, -1.0], [-1.0, 1.0], [1.0, 1.0]].map(|[x, y]| [x, y, 0.5, 0.5, 0.0, 1.0]));
    let mut s = setup();
    for (level, size, colour) in [(0, 2, RED), (1, 1, GREEN)] {
        let to = [LEVELS, level, 0, size * 4, 0, 0, 0, 0, size, size, 1];
        s.add(command::INLINE_WRITE, 0, &[&to[..], &vec![u32::from_le_bytes(colour); (size * size) as usize]].concat());
    }
    s.shader(17, 1, TEXTURED)
        .object(kind::VIEW, &[40, LEVELS, RGBA8 | 2 << 24, 0, 1 << 8, 1 << 3 | 2 << 6 | 3 << 9])
        .add(command::SET_SAMPLER_VIEWS, 0, &[1, 0, 40]);
    bench.run(&s);
    let (one, many) = (1f32.to_bits(), 1000f32.to_bits());
    for (handle, mip, colour) in [(30, 2, RED), (31, 0, GREEN)] {
        let mut s = Stream::default();
        s.object(kind::SAMPLER, &[handle, 2 | 2 << 3 | 2 << 6 | mip << 11, 0, one, many, 0, 0, 0, 0])
            .add(command::BIND_SAMPLERS, 0, &[1, 0, handle])
            .clear(4, [0.0; 4], 0.0, 0)
            .draw(0, 4, 5);
        bench.run(&s);
        assert_eq!(at(&bench.read(SCREEN), 30, 9), colour, "sampler {handle}");
    }
}

#[test]
fn a_shader_can_choose_a_texture_while_it_runs() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&[[-1.0, -1.0], [1.0, -1.0], [-1.0, 1.0], [1.0, 1.0]].map(|[x, y]| [x, y, 0.5, 0.5, 0.0, 1.0]));
    const CHOOSING: &str = "FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
DCL SAMP[0]
DCL SAMP[1]
DCL SAMP[2]
DCL SVIEW[0], 2D, FLOAT
DCL SVIEW[1], 2D, FLOAT
DCL SVIEW[2], 2D, FLOAT
DCL CONST[0]
DCL TEMP[0]
DCL ADDR[0..2]
  0: UARL ADDR[2].x, CONST[0].xxxx
  1: TEX TEMP[0], IN[0], SAMP[ADDR[2].x], 2D
  2: MOV OUT[0], TEMP[0]
  3: END
";
    let mut s = setup();
    for (n, colour) in [RED, GREEN, BLUE].into_iter().enumerate() {
        let id = 50 + n as u32;
        let picture = Description { target: 2, format: RGBA8, bind: 8, width: 2, height: 2, depth: 1, layers: 1, last_level: 0, samples: 0 };
        assert!(bench.renderer.create_resource(id, picture));
        bench.renderer.attach_resource(1, id, true);
        s.add(command::INLINE_WRITE, 0, &[&[id, 0, 0, 8, 0, 0, 0, 0, 2, 2, 1][..], &[u32::from_le_bytes(colour); 4]].concat())
            .object(kind::VIEW, &[id - 10, id, RGBA8 | 2 << 24, 0, 0, 1 << 3 | 2 << 6 | 3 << 9]);
    }
    s.shader(17, 1, CHOOSING)
        .object(kind::SAMPLER, &[19, 2 | 2 << 3 | 2 << 6 | 2 << 11, 0, 0, 0, 0, 0, 0, 0])
        .add(command::BIND_SAMPLERS, 0, &[1, 0, 19, 19, 19])
        .add(command::SET_SAMPLER_VIEWS, 0, &[1, 0, 40, 41, 42]);
    for (n, colour) in [(0, RED), (2, BLUE), (1, GREEN)] {
        s.add(command::SET_CONSTANTS, 0, &[1, 0, n, 0, 0, 0]).clear(4, [0.0; 4], 0.0, 0).draw(0, 4, 5);
        bench.run(&s);
        assert_eq!(at(&bench.read(SCREEN), 30, 9), colour, "texture {n}");
        s = Stream::default();
    }
}

#[test]
fn shaders_can_choose_between_two_constants() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&LOW);
    let choice = "FRAG\nDCL OUT[0], COLOR\nDCL CONST[0]\nDCL TEMP[0]\nIMM[0] FLT32 {0.0, 1.0, 0.0, 0.0}
0: UCMP TEMP[0], CONST[0].xxxx, IMM[0].xyxy, IMM[0].yxxy\n1: MOV OUT[0], TEMP[0]\n2: END\n";
    let mut s = setup();
    s.shader(17, 1, choice);
    for (value, colour) in [(0, RED), (1, GREEN), (u32::MAX, GREEN)] {
        s.add(command::SET_CONSTANTS, 0, &[1, 0, value, 0, 0, 0]).clear(4, [0.5; 4], 0.0, 0).draw(0, 6, 4);
        bench.run(&s);
        assert_eq!(at(&bench.read(SCREEN), 5, 5), colour, "{value:#x}");
        s = Stream::default();
    }
}

#[test]
fn planes_cut_off_what_is_behind_them() {
    let Some(mut bench) = Bench::new() else { return };
    bench.vertices(&LOW);
    // Planes two and four: what is left of the middle and right of three quarters goes.
    let mut planes = [0.0f32; 32];
    planes[4..8].copy_from_slice(&[1.0, 0.0, 0.0, 0.0]);
    planes[12..16].copy_from_slice(&[-1.0, 0.0, 0.0, 0.5]);
    let one = 1f32.to_bits();
    let mut s = setup();
    s.shader(17, 1, PLAIN)
        .add(command::SET_CLIP_PLANES, 0, &planes.map(f32::to_bits))
        .object(kind::RASTERIZER, &[60, 1 << 1, one, 0, 0b1010 << 24, one, 0, 0, 0])
        .bind(kind::RASTERIZER, 60)
        .clear(4, [0.0, 0.0, 1.0, 1.0], 0.0, 0)
        .draw(0, 6, 4);
    bench.run(&s);
    let pixels = bench.read(SCREEN);
    assert_eq!([30, 33, 46, 49].map(|x| at(&pixels, x, 5)), [BLUE, RED, RED, BLUE]);
    let mut s = Stream::default();
    s.bind(kind::RASTERIZER, 14).draw(0, 6, 4);
    bench.run(&s);
    assert_eq!(at(&bench.read(SCREEN), 5, 5), RED);
}
