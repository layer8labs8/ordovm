//! The graphics card as the guest's Mesa driver `virtio_gpu` ("virgl") sees it: resources, and
//! streams of drawing commands that are carried out with OpenGL.

mod caps;
mod context;
mod draw;
mod formats;
mod packed;
mod readback;
mod resource;
mod tgsi;
mod watch;

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use ordovm_mem::GuestMemory;
use serde::{Deserialize, Serialize};

use crate::gl::Gl;
use crate::{Gpu, GpuError, GpuInfo};
use context::{Context, Data, Element, Elements, Name, Object, Query, Sub, Surface, Upload, Words, dirty};
use context::{Condition, STAGES, ShaderObject, StreamTarget, UniformBuffer, VertexBuffer};
use packed::Packed;
pub use resource::{Description, Layout, Region};
use resource::{Pages, Resource, Storage};
use tgsi::{Shader, StreamLayout, StreamOutput};

pub const CAPSET_VIRGL: u32 = caps::VIRGL;
pub const CAPSET_VIRGL2: u32 = caps::VIRGL2;

/// Length of the first version of the capabilities.
const CAPS_V1: usize = 308;

mod command {
    pub const CREATE_OBJECT: u32 = 1;
    pub const BIND_OBJECT: u32 = 2;
    pub const DESTROY_OBJECT: u32 = 3;
    pub const SET_VIEWPORT: u32 = 4;
    pub const SET_FRAMEBUFFER: u32 = 5;
    pub const SET_VERTEX_BUFFERS: u32 = 6;
    pub const CLEAR: u32 = 7;
    pub const DRAW: u32 = 8;
    pub const INLINE_WRITE: u32 = 9;
    pub const SET_SAMPLER_VIEWS: u32 = 10;
    pub const SET_INDEX_BUFFER: u32 = 11;
    pub const SET_CONSTANTS: u32 = 12;
    pub const SET_STENCIL_REFERENCE: u32 = 13;
    pub const SET_BLEND_COLOUR: u32 = 14;
    pub const SET_CLIP_PLANES: u32 = 23;
    pub const SET_SCISSOR: u32 = 15;
    pub const BLIT: u32 = 16;
    pub const COPY_REGION: u32 = 17;
    pub const BIND_SAMPLERS: u32 = 18;
    pub const BEGIN_QUERY: u32 = 19;
    pub const END_QUERY: u32 = 20;
    pub const QUERY_RESULT: u32 = 21;
    pub const SET_SAMPLE_MASK: u32 = 24;
    pub const SET_STREAM_TARGETS: u32 = 25;
    pub const SET_CONDITION: u32 = 26;
    pub const SET_UNIFORM_BUFFER: u32 = 27;
    pub const SET_SUB: u32 = 28;
    pub const CREATE_SUB: u32 = 29;
    pub const DESTROY_SUB: u32 = 30;
    pub const BIND_SHADER: u32 = 31;
    pub const SET_MIN_SAMPLES: u32 = 33;
    pub const TRANSFER: u32 = 43;
    pub const COPY_TRANSFER: u32 = 45;
    pub const CLEAR_TEXTURE: u32 = 47;
    pub const LINK_SHADER: u32 = 52;
    pub const CLEAR_SURFACE: u32 = 62;
}

mod kind {
    pub const BLEND: u32 = 1;
    pub const RASTERIZER: u32 = 2;
    pub const DEPTH: u32 = 3;
    pub const SHADER: u32 = 4;
    pub const ELEMENTS: u32 = 5;
    pub const VIEW: u32 = 6;
    pub const SAMPLER: u32 = 7;
    pub const SURFACE: u32 = 8;
    pub const QUERY: u32 = 9;
    pub const STREAM_TARGET: u32 = 10;
}

type Outcome = Result<(), String>;

/// Everything on the graphics card, as data. See [`Renderer::save`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    resources: Vec<SavedResource>,
    contexts: Vec<SavedContext>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SavedResource {
    id: u32,
    description: Description,
    pages: Vec<(u64, u32)>,
    /// One per mipmap level; empty for what cannot be read back.
    levels: Vec<Packed>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SavedContext {
    id: u32,
    attached: Vec<u32>,
    current: u32,
    subs: Vec<(u32, Vec<u32>)>,
}

const TEXTURE_CUBE_MAP_SEAMLESS: u32 = 0x884F;

pub struct Renderer {
    // Fields are dropped in this order: the context has to be the last one.
    contexts: HashMap<u32, Context>,
    resources: HashMap<u32, Rc<Resource>>,
    programs: draw::Programs,
    streamer: draw::Streamer,
    readback: readback::Readback,
    /// For copies from one picture to another.
    blitters: [Name; 2],
    /// Every sampler can say whether it looks over the edges of a cube's sides.
    cube_edges: bool,
    /// Whose state OpenGL has at the moment.
    active: Option<(u32, u32)>,
    /// What OpenGL counts right now.
    counting: Vec<u32>,
    surfaces: u64,
    watch: watch::Watch,
    /// How often the graphics card had to be set up anew.
    recoveries: u32,
    complaints: HashMap<String, u32>,
    mem: Arc<GuestMemory>,
    caps: Vec<u8>,
    gl: Rc<Gl>,
    gpu: Gpu,
}

impl Renderer {
    pub fn new(mem: Arc<GuestMemory>) -> Result<Self, GpuError> {
        let gpu = Gpu::new()?;
        let gl = gpu.gl.clone();
        let mut names = [0; 2];
        let cube_edges = gl.has("GL_ARB_seamless_cubemap_per_texture");
        // SAFETY: the context is current on this thread, here and everywhere below: neither it nor
        // the renderer can leave the thread.
        unsafe {
            const UNPACK_ALIGNMENT: u32 = 0x0CF5;
            const PACK_ALIGNMENT: u32 = 0x0D05;
            const FRAMEBUFFER_SRGB: u32 = 0x8DB9;
            (gl.pixel_store)(UNPACK_ALIGNMENT, 1);
            (gl.pixel_store)(PACK_ALIGNMENT, 1);
            // Only has an effect on sRGB pictures.
            (gl.enable)(FRAMEBUFFER_SRGB);
            if !cube_edges {
                (gl.enable)(TEXTURE_CUBE_MAP_SEAMLESS);
            }
            (gl.create_framebuffers)(2, names.as_mut_ptr());
        }
        let blitters = names.map(|name| Name::new(&gl, name, |gl| gl.delete_framebuffers));
        gl.check("while starting")?;
        Ok(Self {
            contexts: HashMap::new(),
            resources: HashMap::new(),
            programs: draw::Programs::default(),
            streamer: draw::Streamer::new(&gl),
            readback: readback::Readback::new(&gl),
            blitters,
            cube_edges,
            active: None,
            counting: Vec::new(),
            surfaces: 0,
            watch: watch::Watch::new(&gl),
            recoveries: 0,
            complaints: HashMap::new(),
            mem,
            caps: caps::describe(&gl),
            gl,
            gpu,
        })
    }

    pub fn info(&self) -> GpuInfo {
        self.gpu.info()
    }

    /// The capabilities for the guest, in the version that it asks for.
    pub fn capset(&self, id: u32) -> Option<Vec<u8>> {
        match id {
            CAPSET_VIRGL => {
                let mut caps = self.caps[..CAPS_V1].to_vec();
                caps[0] = 1;
                Some(caps)
            }
            CAPSET_VIRGL2 => Some(self.caps.clone()),
            _ => None,
        }
    }

    /// Say what went wrong, but not over and over.
    fn complain(&mut self, what: String) {
        let count = self.complaints.entry(what.clone()).or_default();
        *count += 1;
        if *count == 1 {
            tracing::warn!("graphics: {what}");
        }
        if self.complaints.len() > 1000 {
            self.complaints.clear();
        }
    }

    /// Different problems so far, with how often they came up.
    pub fn problems(&self) -> Vec<(String, u32)> {
        self.complaints.iter().map(|(what, count)| (what.clone(), *count)).collect()
    }

    pub fn create_resource(&mut self, id: u32, description: Description) -> bool {
        match Resource::new(&self.gl, description) {
            Ok(resource) => {
                self.resources.insert(id, Rc::new(resource));
                true
            }
            Err(e) => {
                self.complain(format!("resource: {e}"));
                false
            }
        }
    }

    pub fn destroy_resource(&mut self, id: u32) {
        self.resources.remove(&id);
    }

    pub fn attach_pages(&mut self, id: u32, pages: &[(u64, u32)]) -> bool {
        self.resources.get(&id).map(|r| *r.pages.borrow_mut() = Pages::new(pages)).is_some()
    }

    pub fn create_context(&mut self, id: u32) {
        let mut context = Context::default();
        context.subs.insert(0, Sub { dirty: dirty::ALL, ..Sub::default() });
        self.contexts.insert(id, context);
    }

    pub fn destroy_context(&mut self, id: u32) {
        self.leave();
        self.contexts.remove(&id);
    }

    pub fn attach_resource(&mut self, context: u32, resource: u32, attached: bool) {
        if let Some(c) = self.contexts.get_mut(&context) {
            if attached {
                c.attached.insert(resource);
            } else {
                c.attached.remove(&resource);
            }
        }
    }

    /// Move pixels between guest memory and the graphics card.
    pub fn transfer(&mut self, id: u32, to_card: bool, level: u32, region: Region, layout: Layout) -> bool {
        let Some(r) = self.resources.get(&id).cloned() else { return false };
        let copied = self.copy(&r, &r, to_card, level, region, layout);
        drop(r);
        if !to_card && self.recover() {
            return false;
        }
        match copied {
            Ok(()) => true,
            Err(e) => {
                self.complain(format!("transfer: {e}"));
                false
            }
        }
    }

    fn copy(&mut self, r: &Resource, memory: &Resource, to_card: bool, level: u32, region: Region, layout: Layout) -> Outcome {
        tracing::trace!("transfer to card {to_card} {} level {level} {region:?} {layout:?}", r.description.format);
        if !to_card {
            self.watch.settle();
        }
        let pages = memory.pages.borrow();
        if to_card {
            r.upload(&self.gl, level, region, layout, |at, to| pages.read(&self.mem, at, to))?;
        } else {
            r.download(&self.gl, level, region, layout, |at, from| pages.write(&self.mem, at, from))?;
        }
        self.gl.check("during a transfer").map_err(|e| e.to_string())
    }

    /// Width and height of a picture.
    pub fn size(&self, id: u32) -> Option<(u32, u32)> {
        self.resources.get(&id).map(|r| (r.description.width, r.description.height))
    }

    /// What a part of a two-dimensional picture shows, as red, green, blue and "opaque": `width` x
    /// `height` pixels from `x`, `y` on. Reading takes time, so ask for no more than has changed.
    pub fn picture(&mut self, id: u32, part: [u32; 4]) -> Option<Vec<u8>> {
        self.watch.settle();
        let seen = self.look_at(id, part);
        if self.recover() { self.look_at(id, part) } else { seen }
    }

    fn look_at(&mut self, id: u32, [x, y, width, height]: [u32; 4]) -> Option<Vec<u8>> {
        const BGRA: [u32; 2] = [1, 2];
        const RGBA: [u32; 2] = [67, 134];
        const GREY: u32 = 64;
        let r = self.resources.get(&id)?;
        let d = r.description;
        if d.target != 2 || !(d.format == GREY || BGRA.contains(&d.format) || RGBA.contains(&d.format)) {
            return None;
        }
        let inside = |at: u32, size: u32, whole: u32| at.checked_add(size).is_some_and(|end| end <= whole);
        if !inside(x, width, d.width) || !inside(y, height, d.height) || width == 0 || height == 0 {
            return None;
        }
        if let Storage::Texture(texture, _) = &r.storage && d.format != GREY {
            return self.readback.read(texture.name, [x, y, width, height].map(|v| v as i32));
        }
        let region = Region { x, y, z: 0, width, height, depth: 1 };
        let mut pixels = Vec::new();
        let layout = Layout { offset: 0, stride: 0, layer_stride: 0 };
        let read = r.download(&self.gl, 0, region, layout, |_, bytes| {
            pixels.extend_from_slice(bytes);
            true
        });
        read.ok()?;
        Some(pixels.iter().flat_map(|v| [*v, *v, *v, 255]).collect())
    }

    /// Hand the work so far to the graphics card.
    pub fn flush(&mut self) {
        // SAFETY: see `new`.
        unsafe { (self.gl.flush)() };
    }

    /// Carry out the commands of a context. Those that make no sense are left out.
    pub fn submit(&mut self, context: u32, words: &[u32]) -> bool {
        let Some(mut c) = self.contexts.remove(&context) else { return false };
        self.watch.look();
        self.run(context, &mut c, words);
        self.watch.sent(context);
        self.contexts.insert(context, c);
        self.recover();
        true
    }

    /// How often the graphics card had to be set up again so far.
    pub fn recoveries(&self) -> u32 {
        self.recoveries
    }

    /// If the graphics card got stuck, set everything up again. Whoever it got stuck with must
    /// not draw any more: it would only happen again.
    fn recover(&mut self) -> bool {
        const SCISSOR_TEST: u32 = 0x0C11;
        const RASTERIZER_DISCARD: u32 = 0x8C89;
        let suspect = self.watch.suspect();
        if !self.watch.is_lost() {
            if suspect.is_none() {
                return false;
            }
            self.leave();
            // SAFETY: see `new`. Whoever draws next sets everything again.
            unsafe {
                (self.gl.disable)(SCISSOR_TEST);
                (self.gl.disable)(RASTERIZER_DISCARD);
                (self.gl.colour_mask)(0, 1, 1, 1, 1);
            }
            if self.watch.draws() {
                return false;
            }
        }
        self.start_over(suspect)
    }

    fn start_over(&mut self, culprit: Option<watch::Culprit>) -> bool {
        const TRIES: u32 = 5;
        // Where the driver says nothing, what was drawn before can still be read.
        let saved = self.describe(!self.watch.is_lost());
        let started = (0..TRIES).find_map(|n| {
            // The driver may need a moment.
            std::thread::sleep(std::time::Duration::from_millis(200) * n.min(1));
            Self::new(self.mem.clone()).ok()
        });
        let Some(new) = started else {
            self.complain("the graphics card got stuck and does not come back".into());
            return false;
        };
        let mut old = std::mem::replace(self, new);
        self.watch.after_loss(&old.watch);
        self.recoveries = old.recoveries + 1;
        self.complaints = std::mem::take(&mut old.complaints);
        let strikes: Vec<(u32, u32)> = old.contexts.iter().map(|(id, c)| (*id, c.strikes)).collect();
        // Its names would be taken for those of the new one otherwise.
        old.gpu.enter();
        drop(old);
        self.gpu.enter();
        self.restore(&saved);
        for (id, strikes) in strikes {
            if let Some(c) = self.contexts.get_mut(&id) {
                c.strikes = strikes + u32::from(culprit.is_some_and(|(guilty, _)| guilty == id));
            }
        }
        for id in saved.resources.iter().filter(|r| r.levels.is_empty()).map(|r| r.id) {
            let Some(r) = self.resources.get(&id).cloned() else { continue };
            let mut offset = 0;
            for level in 0..=r.description.last_level {
                let (width, height, depth) = r.level_size(level);
                let region = Region { x: 0, y: 0, z: 0, width, height, depth };
                // Not everything has a copy in the guest.
                let _ = self.copy(&r, &r, true, level, region, Layout { offset, stride: 0, layer_stride: 0 });
                offset += r.bytes(level) as u64;
            }
        }
        match culprit {
            Some((id, drawing)) => tracing::warn!(
                "graphics: the graphics card got stuck and was started again. Program {id} may not draw any more; its largest drawing: {drawing:?}"
            ),
            None => tracing::warn!("graphics: the graphics card was started again"),
        }
        true
    }

    fn run(&mut self, id: u32, c: &mut Context, words: &[u32]) {
        let mut at = 0;
        while at < words.len() && c.strikes < 2 {
            let header = words[at];
            let (code, object, len) = (header & 0xff, header >> 8 & 0xff, (header >> 16) as usize);
            let Some(body) = words.get(at + 1..at + 1 + len) else {
                self.complain(format!("command {code} is cut off"));
                break;
            };
            if let Err(e) = self.command(id, c, code, object, header, body) {
                self.complain(format!("command {code}: {e}"));
            }
            if let Err(e) = self.gl.check("") {
                self.complain(format!("command {code} of {object}: {e}"));
            }
            at += 1 + len;
        }
    }

    fn find(&self, c: &Context, id: u32) -> Result<Rc<Resource>, String> {
        let found = self.resources.get(&id).filter(|_| c.attached.contains(&id));
        found.cloned().ok_or_else(|| format!("no resource {id}"))
    }

    fn command(&mut self, id: u32, c: &mut Context, code: u32, object: u32, header: u32, body: &[u32]) -> Outcome {
        use command as c_;
        let w = Words(body);
        match code {
            0 | c_::LINK_SHADER => return Ok(()),
            c_::SET_SUB => {
                if !c.subs.contains_key(&w.u(0)) {
                    return Err("no such sub-context".into());
                }
                c.current = w.u(0);
                return Ok(());
            }
            c_::CREATE_SUB => {
                c.subs.entry(w.u(0)).or_insert_with(|| Sub { dirty: dirty::ALL, ..Sub::default() });
                return Ok(());
            }
            c_::DESTROY_SUB => {
                self.leave();
                if w.u(0) != 0 {
                    c.subs.remove(&w.u(0));
                    c.current = 0;
                }
                return Ok(());
            }
            c_::INLINE_WRITE => {
                let (level, region, layout) = place(&w, 0);
                let r = self.find(c, w.u(0))?;
                let bytes: Vec<u8> = body.get(11..).unwrap_or_default().iter().flat_map(|v| v.to_le_bytes()).collect();
                return r.upload(&self.gl, level, region, layout, |at, to| {
                    let part = bytes.get(at as usize..).and_then(|b| b.get(..to.len()));
                    part.map(|b| to.copy_from_slice(b)).is_some()
                });
            }
            c_::CLEAR_TEXTURE => {
                let region = Region { x: w.u(2), y: w.u(3), z: w.u(4), width: w.u(5), height: w.u(6), depth: w.u(7) };
                let pixel: [[u8; 4]; 4] = std::array::from_fn(|n| w.u(8 + n).to_le_bytes());
                return self.find(c, w.u(0))?.fill(&self.gl, w.u(1), region, *pixel.as_flattened().as_array().unwrap());
            }
            c_::TRANSFER => {
                let (level, region, layout) = place(&w, w.u(11));
                let r = self.find(c, w.u(0))?;
                return self.copy(&r, &r, w.u(12) != 2, level, region, layout);
            }
            c_::COPY_TRANSFER => {
                let (level, region, layout) = place(&w, w.u(12));
                let (r, memory) = (self.find(c, w.u(0))?, self.find(c, w.u(11))?);
                return self.copy(&r, &memory, !w.bit(13, 1), level, region, layout);
            }
            c_::DRAW if c.strikes > 0 || self.watch.rests() => return Ok(()),
            c_::BLIT => return self.blit(c, &w),
            c_::COPY_REGION => return self.copy_region(c, &w),
            _ => {}
        }
        let current = (id, c.current);
        let mut sub = c.subs.remove(&c.current).ok_or("no sub-context")?;
        let result = self.sub_command(current, c, &mut sub, code, object, header, body);
        c.subs.insert(c.current, sub);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn sub_command(
        &mut self,
        current: (u32, u32),
        c: &Context,
        sub: &mut Sub,
        code: u32,
        object: u32,
        header: u32,
        body: &[u32],
    ) -> Outcome {
        use command as c_;
        let w = Words(body);
        // Remember what a restore has to repeat. Commands for a stage or slot do not replace
        // those for another one.
        let key = match code {
            c_::SET_VIEWPORT | c_::SET_FRAMEBUFFER | c_::SET_VERTEX_BUFFERS | c_::SET_INDEX_BUFFER => Some((0, 0)),
            c_::SET_STENCIL_REFERENCE | c_::SET_BLEND_COLOUR | c_::SET_SCISSOR | c_::SET_SAMPLE_MASK => Some((0, 0)),
            c_::SET_STREAM_TARGETS | c_::SET_MIN_SAMPLES | c_::SET_CONDITION | c_::SET_CLIP_PLANES => Some((0, 0)),
            c_::SET_SAMPLER_VIEWS | c_::BIND_SAMPLERS | c_::SET_CONSTANTS | c_::SET_UNIFORM_BUFFER => {
                Some((w.u(0), w.u(1)))
            }
            c_::BIND_SHADER => Some((w.u(1), 0)),
            c_::BIND_OBJECT => Some((object, 0)),
            _ => None,
        };
        if let Some((a, b)) = key {
            let kept = sub.commands.entry((code, a, b)).or_default();
            kept.clear();
            kept.push(header);
            kept.extend_from_slice(body);
        }
        let stage = |n: u32| if n < STAGES as u32 { Ok(n as usize) } else { Err(format!("shader stage {n}")) };
        match code {
            c_::CREATE_OBJECT => return self.create_object(c, sub, object, header, body),
            c_::DESTROY_OBJECT => {
                let running = matches!(sub.objects.get(&w.u(0)), Some(Object { data: Data::Query(q), .. }) if q.running);
                if running {
                    self.end_query(current, sub, w.u(0))?;
                }
                if let Some(Object { data: Data::Surface(s), .. }) = sub.objects.remove(&w.u(0)) {
                    sub.framebuffers.retain(|key, _| !key.contains(&s.id));
                }
            }
            c_::BIND_OBJECT => {
                let words = |sub: &Sub| sub.objects.get(&w.u(0)).map(|o| o.words.clone()).unwrap_or_default();
                match object {
                    kind::BLEND => {
                        sub.blend = words(sub);
                        sub.dirty |= dirty::BLEND | dirty::PROGRAM;
                    }
                    kind::DEPTH => {
                        sub.depth = words(sub);
                        sub.dirty |= dirty::DEPTH | dirty::PROGRAM;
                    }
                    kind::RASTERIZER => {
                        sub.raster = words(sub);
                        sub.dirty |= dirty::RASTER | dirty::VIEWPORT | dirty::SCISSOR | dirty::PROGRAM;
                    }
                    kind::ELEMENTS => {
                        sub.elements = match sub.objects.get(&w.u(0)) {
                            Some(Object { data: Data::Elements(e), .. }) => Some(e.clone()),
                            _ => None,
                        };
                        sub.dirty |= dirty::VERTICES | dirty::PROGRAM;
                    }
                    _ => return Err(format!("object {object} cannot be bound")),
                }
            }
            c_::BIND_SHADER => {
                let shader = match sub.objects.get(&w.u(0)) {
                    Some(Object { data: Data::Shader(s), .. }) => s.clone(),
                    _ => None,
                };
                if w.u(1) >= STAGES as u32 {
                    return if w.u(0) == 0 { Ok(()) } else { Err(format!("shader stage {}", w.u(1))) };
                }
                let fits = shader.as_ref().is_none_or(|s| s.code.stage as u32 == w.u(1));
                sub.stages[w.u(1) as usize].shader = shader.filter(|_| fits);
                sub.dirty |= dirty::PROGRAM;
                if !fits {
                    return Err(format!("a shader for another stage than {}", w.u(1)));
                }
            }
            c_::SET_VIEWPORT => {
                if w.u(0) == 0 {
                    sub.viewport = std::array::from_fn(|i| w.f(1 + i));
                    sub.dirty |= dirty::VIEWPORT;
                }
            }
            c_::SET_SCISSOR => {
                if w.u(0) == 0 {
                    sub.scissor = [w.u(1), w.u(2)];
                    sub.dirty |= dirty::SCISSOR;
                }
            }
            c_::SET_FRAMEBUFFER => {
                let surface = |handle| match sub.objects.get(&handle) {
                    Some(Object { data: Data::Surface(s), .. }) => Some(s.clone()),
                    _ => None,
                };
                let count = w.u(0).min(8) as usize;
                let (colours, depth) = ((0..count).map(|i| surface(w.u(2 + i))).collect(), surface(w.u(1)));
                (sub.colours, sub.depth_surface) = (colours, depth);
                sub.dirty |= dirty::FRAMEBUFFER | dirty::PROGRAM | dirty::BLEND;
            }
            c_::SET_VERTEX_BUFFERS => {
                sub.vertex_buffers = (0..(w.len() / 3).min(32))
                    .map(|i| VertexBuffer {
                        stride: w.u(i * 3),
                        offset: w.u(i * 3 + 1),
                        resource: self.find(c, w.u(i * 3 + 2)).ok(),
                    })
                    .collect();
                sub.dirty |= dirty::VERTICES;
            }
            c_::SET_INDEX_BUFFER => {
                sub.index_buffer = None;
                sub.dirty |= dirty::VERTICES;
                if w.u(0) != 0 {
                    let buffer = self.find(c, w.u(0))?;
                    if !matches!(buffer.storage, Storage::Buffer(_)) {
                        return Err("indices that are not in a buffer".into());
                    }
                    sub.index_buffer = Some((buffer, w.u(1), w.u(2)));
                }
            }
            // Guests clear what stages have that are not on offer.
            c_::SET_CONSTANTS if w.u(0) >= STAGES as u32 && w.len() <= 2 => {}
            c_::SET_CONSTANTS => {
                let s = stage(w.u(0))?;
                let data = body.get(2..).unwrap_or_default();
                if w.u(1) == 0 {
                    let kept = &mut sub.stages[s].constants;
                    kept.clear();
                    kept.extend_from_slice(data);
                    sub.dirty |= dirty::CONSTANTS << s;
                } else if !data.is_empty() {
                    return Err("constants outside of the first buffer".into());
                }
            }
            c_::SET_UNIFORM_BUFFER => {
                let s = stage(w.u(0))?;
                let block = match w.u(4) {
                    0 => UniformBuffer::default(),
                    handle => UniformBuffer { offset: w.u(2), resource: Some(self.find(c, handle)?) },
                };
                sub.stages[s].blocks.insert(w.u(1), block);
                sub.dirty |= dirty::BLOCKS << s;
            }
            c_::SET_SAMPLER_VIEWS => {
                if w.u(0) >= STAGES as u32 && body.iter().skip(2).all(|h| *h == 0) {
                    return Ok(());
                }
                let s = stage(w.u(0))?;
                for (slot, handle) in (w.u(1)..tgsi::MAX_SAMPLERS).zip(body.iter().skip(2)) {
                    match sub.objects.get(handle) {
                        Some(Object { data: Data::View(v), .. }) => sub.stages[s].views.insert(slot, v.clone()),
                        _ => sub.stages[s].views.remove(&slot),
                    };
                }
                sub.dirty |= dirty::VIEWS << s;
            }
            c_::BIND_SAMPLERS => {
                if w.u(0) >= STAGES as u32 && body.iter().skip(2).all(|h| *h == 0) {
                    return Ok(());
                }
                let s = stage(w.u(0))?;
                for (slot, handle) in (w.u(1)..tgsi::MAX_SAMPLERS).zip(body.iter().skip(2)) {
                    match sub.objects.get(handle) {
                        Some(Object { data: Data::Sampler(n), .. }) => sub.stages[s].samplers.insert(slot, n.clone()),
                        _ => sub.stages[s].samplers.remove(&slot),
                    };
                }
                sub.dirty |= dirty::SAMPLERS << s;
            }
            c_::SET_STENCIL_REFERENCE => {
                sub.stencil_reference = w.u(0);
                sub.dirty |= dirty::DEPTH;
            }
            c_::SET_BLEND_COLOUR => {
                sub.blend_colour = std::array::from_fn(|i| w.f(i));
                sub.dirty |= dirty::MISC;
            }
            c_::SET_CLIP_PLANES => {
                sub.clip_planes = std::array::from_fn(|i| w.f(i));
                sub.dirty |= dirty::MISC;
            }
            c_::SET_SAMPLE_MASK => {
                sub.sample_mask = Some(w.u(0));
                sub.dirty |= dirty::MISC;
            }
            c_::SET_MIN_SAMPLES => {
                sub.min_samples = w.u(0);
                sub.dirty |= dirty::MISC;
            }
            c_::SET_STREAM_TARGETS => {
                // Without targets it is on hold, and may go on where it was.
                if w.len() > 1 && w.u(0) == 0 {
                    self.stop_feedback(sub);
                }
                sub.stream_targets = body
                    .iter()
                    .skip(1)
                    .take(4)
                    .map(|handle| match sub.objects.get(handle) {
                        Some(Object { data: Data::StreamTarget(t), .. }) => Some(t.clone()),
                        _ => None,
                    })
                    .collect();
            }
            c_::SET_CONDITION => {
                let condition = Condition { query: w.u(0), inverted: w.u(1) != 0, wait: w.u(2) & 1 == 0 };
                sub.condition = (condition.query != 0).then_some(condition);
            }
            c_::BEGIN_QUERY => return self.begin_query(current, sub, w.u(0)),
            c_::END_QUERY => return self.end_query(current, sub, w.u(0)),
            c_::QUERY_RESULT => return self.query_result(sub, w.u(0)),
            c_::CLEAR => return self.clear(current, sub, &w),
            c_::CLEAR_SURFACE => return self.clear_surface(sub, &w),
            c_::DRAW => return self.draw(current, sub, &w),
            // Stipples, tessellation, storage buffers, images,
            // compute: the capabilities do not offer them, but guests reset some of them.
            22 | 32 | 34..=36 | 38..=40 | 44 | 46 | 51 => {}
            _ => return Err("not supported".into()),
        }
        Ok(())
    }

    fn create_object(&mut self, c: &Context, sub: &mut Sub, kind: u32, header: u32, body: &[u32]) -> Outcome {
        let w = Words(body);
        let handle = w.u(0);
        let data = match kind {
            kind::BLEND | kind::RASTERIZER | kind::DEPTH => Data::Plain,
            kind::SHADER => return self.shader_part(sub, header, body),
            kind::ELEMENTS => Data::Elements(Rc::new(self.elements(&w)?)),
            kind::VIEW => Data::View(Rc::new(self.sampler_view(c, &w)?)),
            kind::SAMPLER => Data::Sampler(Rc::new(self.sampler(&w))),
            kind::SURFACE => {
                let resource = self.find(c, w.u(1))?;
                let (texture, format) = resource.seen_as(&self.gl, w.u(2)).ok_or_else(|| format!("surface format {}", w.u(2)))?;
                let layers = (w.u(4) & 0xffff, w.u(4) >> 16);
                self.surfaces += 1;
                Data::Surface(Rc::new(Surface { id: self.surfaces, texture, format, level: w.u(3), layers }))
            }
            kind::QUERY => Data::Query(Query {
                kind: w.u(1) & 0xffff,
                offset: w.u(2),
                result: self.find(c, w.u(3))?,
                running: false,
                parts: Vec::new(),
            }),
            kind::STREAM_TARGET => {
                Data::StreamTarget(Rc::new(StreamTarget { resource: self.find(c, w.u(1))?, offset: w.u(2), size: w.u(3) }))
            }
            _ => return Err(format!("object kind {kind}")),
        };
        let mut commands = vec![header];
        commands.extend_from_slice(body);
        sub.objects.insert(handle, Object { commands, words: body.to_vec(), data });
        Ok(())
    }

    /// Shaders come as text, in several parts if they are long.
    fn shader_part(&mut self, sub: &mut Sub, header: u32, body: &[u32]) -> Outcome {
        const MOST: usize = 4 << 20;
        let w = Words(body);
        let (handle, offset) = (w.u(0), w.u(2));
        let outputs = w.u(4).min(64) as usize;
        let start = 5 + if outputs > 0 { 4 + 2 * outputs } else { 0 };
        let text: Vec<u8> = body.get(start..).unwrap_or_default().iter().flat_map(|v| v.to_le_bytes()).collect();
        let more = offset >> 31 == 1;
        if !more {
            let mut stream = StreamLayout::default();
            if outputs > 0 {
                stream.strides = std::array::from_fn(|i| w.u(5 + i));
                stream.outputs = (0..outputs)
                    .map(|i| {
                        let at = 9 + i * 2;
                        StreamOutput {
                            register: w.bits(at, 0, 8),
                            start: w.bits(at, 8, 2),
                            count: w.bits(at, 10, 3),
                            buffer: w.bits(at, 13, 3) & 3,
                            offset: w.bits(at, 16, 16),
                        }
                    })
                    .collect();
            }
            let total = offset as usize;
            sub.upload = Some(Upload { handle, text: Vec::new(), total, stage: w.u(1), stream, commands: Vec::new() });
        }
        let upload = sub.upload.as_mut().filter(|u| u.handle == handle && u.total <= MOST).ok_or("a part without a start")?;
        if more && (offset & 0x7fff_ffff) as usize != upload.text.len() {
            sub.upload = None;
            return Err("a part is missing".into());
        }
        upload.text.extend_from_slice(&text);
        upload.commands.push(header);
        upload.commands.extend_from_slice(body);
        if upload.text.len() < upload.total {
            return Ok(());
        }
        let Some(upload) = sub.upload.take() else { return Ok(()) };
        let end = upload.text.iter().position(|b| *b == 0).unwrap_or(upload.text.len());
        let text = String::from_utf8_lossy(&upload.text[..end]).into_owned();
        tracing::trace!("shader {handle}:\n{text}");
        let shader = Shader::parse(&text);
        let problem = shader.as_ref().err().cloned();
        let shader = shader.ok().map(|code| {
            Rc::new(ShaderObject { id: self.programs.identify(&text, &upload.stream), code, stream: upload.stream })
        });
        sub.objects.insert(
            handle,
            Object { commands: upload.commands, words: Vec::new(), data: Data::Shader(shader) },
        );
        match problem {
            Some(e) => {
                tracing::debug!("shader for stage {}:\n{text}", upload.stage);
                Err(format!("shader: {e}"))
            }
            None => Ok(()),
        }
    }

    fn elements(&mut self, w: &Words) -> Result<Elements, String> {
        let gl = &self.gl;
        let mut array = 0;
        // SAFETY: see `new`; attribute numbers are within the 16 that every card has.
        unsafe { (gl.create_vertex_arrays)(1, &mut array) };
        let array = Name::new(gl, array, |gl| gl.delete_vertex_arrays);
        let mut list = Vec::new();
        for i in 0..((w.len().max(1) - 1) / 4).min(16) {
            let at = 1 + i * 4;
            let number = w.u(at + 3);
            let format = formats::vertex(number).ok_or_else(|| format!("vertex format {number}"))?;
            let (n, name) = (i as u32, array.name);
            // SAFETY: as above.
            unsafe {
                (gl.enable_attribute)(name, n);
                if format.numbers == formats::Numbers::Float {
                    (gl.attribute_format)(name, n, format.size, format.kind, format.normalized.into(), 0);
                }
                (gl.attribute_binding)(name, n, n);
                (gl.binding_divisor)(name, n, w.u(at + 1));
            }
            list.push(Element { offset: w.u(at), buffer: w.u(at + 2), format });
        }
        Ok(Elements { array, list, ready: Cell::new(false) })
    }

    fn sampler_view(&mut self, c: &Context, w: &Words) -> Result<resource::Texture, String> {
        const SWIZZLE_R: u32 = 0x8E42;
        const DEPTH_STENCIL_TEXTURE_MODE: u32 = 0x90EA;
        let resource = self.find(c, w.u(1))?;
        let (texture, own) = match &resource.storage {
            Storage::Texture(texture, own) => (texture, own),
            Storage::Buffer(buffer) => {
                let number = w.u(2) & 0xff_ffff;
                let format = formats::texture(number).filter(|f| !f.compressed() && f.is_colour());
                let format = format.ok_or_else(|| format!("view format {number} of a buffer"))?;
                let view = resource::view_of_buffer(&self.gl, buffer, &format, w.u(3), w.u(4))?;
                return self.gl.check("while making a view").map(|()| view).map_err(|e| format!("{e}: format {number} of a buffer"));
            }
            Storage::Guest => return Err("a view of nothing".into()),
        };
        let (number, target) = (w.u(2) & 0xff_ffff, w.u(2) >> 24);
        // Views of the stencil part of a depth texture.
        let stencil = matches!(number, 23 | 136..=138);
        let format = match () {
            _ if own.is_colour() => formats::texture(number).ok_or_else(|| format!("view format {number}"))?,
            _ => *own,
        };
        let d = &resource.description;
        let target = match target {
            0 => texture.target,
            t => resource::unpack_target(t, d.samples).ok_or("view kind")?,
        };
        let levels = (w.u(4) & 0xff, w.u(4) >> 8 & 0xff);
        let first = levels.0.min(d.last_level);
        let layers = resource.level_size(0).2;
        let (from, to) = (w.u(3) & 0xffff, w.u(3) >> 16);
        let from = from.min(layers - 1);
        let count = match target {
            resource::TEXTURE_3D | resource::TEXTURE_2D | resource::TEXTURE_2D_MULTISAMPLE => 1,
            _ => to.clamp(from, layers - 1) - from + 1,
        };
        let from = if target == resource::TEXTURE_3D { 0 } else { from };
        let levels = (first, levels.1.clamp(first, d.last_level) - first + 1);
        let view = resource::view(&self.gl, texture, target, format.internal, levels, (from, count));
        for i in 0..4 {
            let value = match w.bits(5, i * 3, 3) {
                n @ 0..=3 => format.swizzle[n as usize],
                5 => 1,
                _ => 0,
            };
            // SAFETY: see `new`.
            unsafe { (self.gl.texture_parameter)(view.name, SWIZZLE_R + i, value as i32) };
        }
        if stencil && own.has_depth() {
            // SAFETY: as above.
            unsafe { (self.gl.texture_parameter)(view.name, DEPTH_STENCIL_TEXTURE_MODE, formats::STENCIL_INDEX as i32) };
        }
        self.gl.check("while making a view").map_err(|e| format!("{e}: format {number} of {d:?}"))?;
        Ok(view)
    }

    fn sampler(&mut self, w: &Words) -> Name {
        const REPEAT: [u32; 8] = [0x2901, 0x812F, 0x812F, 0x812D, 0x8370, 0x8743, 0x8743, 0x8743];
        let gl = &self.gl;
        let mut name = 0;
        let (min, mip, mag) = (w.bits(1, 9, 1), w.bits(1, 11, 2), w.bits(1, 13, 1));
        // Without smaller pictures the limit only tells whether the picture counts as made smaller.
        // Intel's drivers would take the smaller picture all the same.
        let (min, mag, least) = match mip {
            0 | 1 => (0x2700 + min + mip * 2, mag, w.f(3)),
            _ => (0x2600 + min, if w.f(3) > 0.0 { min } else { mag }, w.f(3).min(0.0)),
        };
        let border: [f32; 4] = std::array::from_fn(|i| w.f(5 + i));
        // SAFETY: see `new`; `border` has the four values that OpenGL reads.
        unsafe {
            (gl.create_samplers)(1, &mut name);
            for (i, parameter) in [0x2802, 0x2803, 0x8072].into_iter().enumerate() {
                (gl.sampler_i)(name, parameter, REPEAT[w.bits(1, i as u32 * 3, 3) as usize] as i32);
            }
            (gl.sampler_i)(name, 0x2801, min as i32);
            (gl.sampler_i)(name, 0x2800, 0x2600 + mag as i32);
            (gl.sampler_f)(name, 0x8501, w.f(2));
            (gl.sampler_f)(name, 0x813A, least);
            (gl.sampler_f)(name, 0x813B, w.f(4));
            if w.bit(1, 15) {
                (gl.sampler_i)(name, 0x884C, 0x884E);
            }
            if self.cube_edges {
                (gl.sampler_i)(name, TEXTURE_CUBE_MAP_SEAMLESS, w.bit(1, 19).into());
            }
            (gl.sampler_i)(name, 0x884D, 0x0200 + w.bits(1, 16, 3) as i32);
            let anisotropy = w.bits(1, 20, 5);
            if anisotropy > 1 {
                (gl.sampler_f)(name, 0x84FE, anisotropy as f32);
            }
            (gl.sampler_border_f)(name, 0x1004, border.as_ptr());
        }
        Name::new(gl, name, |gl| gl.delete_samplers)
    }

    /// Everything on the graphics card, so that [`Self::restore`] can put it back.
    pub fn save(&mut self) -> Saved {
        self.watch.settle();
        self.recover();
        self.describe(true)
    }

    /// Without the pixels, only what there is.
    fn describe(&mut self, pixels: bool) -> Saved {
        self.leave();
        let mut saved = Saved::default();
        for (&id, r) in &self.resources {
            let mut levels = Vec::new();
            for level in (0..=r.description.last_level).filter(|_| pixels) {
                let (width, height, depth) = r.level_size(level);
                let region = Region { x: 0, y: 0, z: 0, width, height, depth };
                let mut data = Vec::new();
                let layout = Layout { offset: 0, stride: 0, layer_stride: 0 };
                let read = r.download(&self.gl, level, region, layout, |_, bytes| {
                    data.extend_from_slice(bytes);
                    true
                });
                if read.is_ok() && self.gl.check("").is_ok() && !data.is_empty() {
                    levels.push(Packed::new(&data));
                }
            }
            let pages = r.pages.borrow().list();
            saved.resources.push(SavedResource { id, description: r.description, pages, levels });
        }
        for (&id, c) in &self.contexts {
            let mut subs = Vec::new();
            for (&number, sub) in &c.subs {
                let mut words = Vec::new();
                sub.objects.values().for_each(|o| words.extend_from_slice(&o.commands));
                // Shaders and layouts before the state that refers to them: all objects are first.
                sub.commands.values().for_each(|c| words.extend_from_slice(c));
                // A shader that is still on its way.
                sub.upload.iter().for_each(|u| words.extend_from_slice(&u.commands));
                subs.push((number, words));
            }
            let attached = c.attached.iter().copied().collect();
            saved.contexts.push(SavedContext { id, attached, current: c.current, subs });
        }
        saved
    }

    /// Forget everything and go on from `saved`.
    pub fn restore(&mut self, saved: &Saved) {
        self.leave();
        self.contexts.clear();
        self.resources.clear();
        for r in &saved.resources {
            if !self.create_resource(r.id, r.description) {
                continue;
            }
            self.attach_pages(r.id, &r.pages);
            let resource = self.resources[&r.id].clone();
            for (level, data) in r.levels.iter().enumerate() {
                let (width, height, depth) = resource.level_size(level as u32);
                let region = Region { x: 0, y: 0, z: 0, width, height, depth };
                let Some(data) = data.unpack(resource.bytes(level as u32)) else { continue };
                let layout = Layout { offset: 0, stride: 0, layer_stride: 0 };
                let result = resource.upload(&self.gl, level as u32, region, layout, |at, to| {
                    let part = data.get(at as usize..).and_then(|b| b.get(..to.len()));
                    part.map(|b| to.copy_from_slice(b)).is_some()
                });
                if let Err(e) = result {
                    self.complain(format!("restore: {e}"));
                }
            }
        }
        for c in &saved.contexts {
            self.create_context(c.id);
            let Some(mut context) = self.contexts.remove(&c.id) else { continue };
            context.attached = c.attached.iter().copied().collect();
            for (number, words) in &c.subs {
                context.subs.entry(*number).or_insert_with(|| Sub { dirty: dirty::ALL, ..Sub::default() });
                context.current = *number;
                self.run(c.id, &mut context, words);
            }
            context.current = c.current;
            self.contexts.insert(c.id, context);
        }
        if let Err(e) = self.gl.check("after a restore") {
            self.complain(e.to_string());
        }
    }
}

/// Level, region and layout as in the commands that move pixels.
fn place(w: &Words, offset: u32) -> (u32, Region, Layout) {
    let region = Region { x: w.u(5), y: w.u(6), z: w.u(7), width: w.u(8), height: w.u(9), depth: w.u(10) };
    (w.u(1), region, Layout { offset: offset.into(), stride: w.u(3), layer_stride: w.u(4) })
}

impl Saved {
    /// Their numbers.
    pub fn resources(&self) -> impl Iterator<Item = u32> {
        self.resources.iter().map(|r| r.id)
    }

    /// Bytes that the pixels take.
    pub fn size(&self) -> usize {
        self.resources.iter().flat_map(|r| &r.levels).map(Packed::len).sum()
    }
}

#[cfg(test)]
mod tests;
