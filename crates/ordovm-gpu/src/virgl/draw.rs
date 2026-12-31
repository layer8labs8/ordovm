//! Putting a context's state into OpenGL, and drawing.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use super::context::{Context, Data, Name, Object, Query, STAGES, Sub, Surface, Words, dirty};
use super::formats::{Format, Numbers};
use super::resource::{self, Buffer, Region, Storage};
use super::tgsi::{MAX_BLOCKS, MAX_SAMPLERS, StreamLayout, Variant};
use super::watch::Heaviest;
use super::{Outcome, Renderer};
use crate::gl::{self, Gl};

const DEPTH_ATTACHMENT: u32 = 0x8D00;
const STENCIL_ATTACHMENT: u32 = 0x8D20;
const DEPTH_STENCIL_ATTACHMENT: u32 = 0x821A;
const FRONT: u32 = 0x0404;
const BACK: u32 = 0x0405;
const FRONT_AND_BACK: u32 = 0x0408;
const READ_FRAMEBUFFER: u32 = 0x8CA8;
/// The first of the six.
const CUBE_SIDE: u32 = 0x8515;
const LOWER_LEFT: u32 = 0x8CA1;
const UPPER_LEFT: u32 = 0x8CA2;
const SCISSOR_TEST: u32 = 0x0C11;
const RASTERIZER_DISCARD: u32 = 0x8C89;
const UNIFORM_BUFFER: u32 = 0x8A11;
const TRANSFORM_FEEDBACK: u32 = 0x8E22;

/// The kind of query that asks for the time.
const TIMESTAMP: u32 = 2;
const GL_TIMESTAMP: u32 = 0x8E28;

/// More programs than any app has; a guest that goes on forever starts over.
const MOST_PROGRAMS: usize = 4096;

struct Program {
    gl: Rc<Gl>,
    name: u32,
    has_alpha_test: bool,
    has_clip_planes: bool,
}

impl Drop for Program {
    fn drop(&mut self) {
        // SAFETY: the name is ours, and this is the thread of the context.
        unsafe { (self.gl.delete_program)(self.name) }
    }
}

#[derive(PartialEq, Eq, Hash)]
struct ProgramKey {
    vertex: u64,
    geometry: Option<u64>,
    fragment: u64,
    variant: Variant,
}

/// Linked programs, shared by all contexts: apps have many shaders in common.
#[derive(Default)]
pub struct Programs {
    linked: HashMap<ProgramKey, Option<Rc<Program>>>,
}

impl Programs {
    /// The same number for the same shader, whoever sent it.
    pub fn identify(&self, text: &str, stream: &StreamLayout) -> u64 {
        let mut hasher = DefaultHasher::new();
        (text, stream).hash(&mut hasher);
        hasher.finish()
    }
}

/// Small data that changes with every drawing.
pub struct Streamer {
    buffer: Buffer,
    at: u32,
    alignment: u32,
}

impl Streamer {
    const SIZE: u32 = 8 << 20;

    pub fn new(gl: &Rc<Gl>) -> Self {
        let alignment = gl.integer(0x8A34).clamp(16, 4096) as u32;
        Self { buffer: Buffer::new(gl, Self::SIZE), at: 0, alignment }
    }

    /// Start over if one more drawing may not fit. What was streamed before is gone then.
    fn make_room(&mut self, gl: &Gl) -> bool {
        let full = self.at + STAGES as u32 * (MAX_BLOCKS + 1) * (64 << 10) > Self::SIZE;
        if full {
            // SAFETY: drawings that are under way keep the old contents.
            unsafe { (gl.invalidate_buffer)(self.buffer.name) };
            self.at = 0;
        }
        full
    }

    fn reserve(&mut self, size: u32) -> u32 {
        let at = self.at;
        self.at = (at + size).next_multiple_of(self.alignment);
        at
    }
}

fn compare(function: u32) -> u32 {
    0x0200 + (function & 7)
}

fn blend_factor(factor: u32, opaque: bool, alpha: bool) -> u32 {
    let (zero, one) = (0, 1);
    match factor {
        1 => one,
        2 => 0x0300,
        3 => 0x0302,
        // Pictures without alpha read as if it were one.
        4 if opaque => one,
        4 => 0x0304,
        5 => 0x0306,
        6 if opaque && !alpha => zero,
        6 => 0x0308,
        7 => 0x8001,
        8 => 0x8003,
        9 => 0x88F9,
        10 => 0x8589,
        0x12 => 0x0301,
        0x13 => 0x0303,
        0x14 if opaque => zero,
        0x14 => 0x0305,
        0x15 => 0x0307,
        0x17 => 0x8002,
        0x18 => 0x8004,
        0x19 => 0x88FA,
        0x1A => 0x88FB,
        _ => zero,
    }
}

fn blend_equation(function: u32) -> u32 {
    [0x8006, 0x800A, 0x800B, 0x8007, 0x8008][function.min(4) as usize]
}

fn stencil_operation(operation: u32) -> u32 {
    [0x1E00, 0, 0x1E01, 0x1E02, 0x1E03, 0x8507, 0x8508, 0x150A][operation as usize & 7]
}

impl Renderer {
    fn switch(&self, what: u32, on: bool) {
        // SAFETY: the renderer lives on the thread of its context, here and below.
        unsafe { if on { (self.gl.enable)(what) } else { (self.gl.disable)(what) } }
    }

    /// OpenGL stops counting for the context it worked for.
    pub(super) fn leave(&mut self) {
        if let Some((..)) = self.active.take() {
            for target in std::mem::take(&mut self.counting) {
                // SAFETY: see `switch`; the query was begun by `resume`.
                unsafe { (self.gl.end_query)(target) };
            }
        }
    }

    fn enter(&mut self, current: (u32, u32), sub: &mut Sub) {
        if self.active == Some(current) {
            return;
        }
        self.leave();
        self.active = Some(current);
        sub.dirty = dirty::ALL;
        for handle in sub.running.clone() {
            if let Some(Object { data: Data::Query(q), .. }) = sub.objects.get_mut(&handle) {
                self.resume(q);
            }
        }
    }

    fn resume(&mut self, q: &mut Query) {
        let Some(target) = query_target(q.kind) else { return };
        let mut name = 0;
        // SAFETY: see `switch`.
        unsafe {
            (self.gl.create_queries)(target, 1, &mut name);
            (self.gl.begin_query)(target, name);
        }
        q.parts.push(Name::new(&self.gl, name, |gl| gl.delete_queries));
        self.counting.push(target);
    }

    pub(super) fn begin_query(&mut self, current: (u32, u32), sub: &mut Sub, handle: u32) -> Outcome {
        self.enter(current, sub);
        let Some(Object { data: Data::Query(q), .. }) = sub.objects.get_mut(&handle) else {
            return Err("no such query".into());
        };
        if q.running {
            return Err("the query is running already".into());
        }
        q.parts.clear();
        q.running = true;
        self.resume(q);
        sub.running.push(handle);
        Ok(())
    }

    pub(super) fn end_query(&mut self, current: (u32, u32), sub: &mut Sub, handle: u32) -> Outcome {
        self.enter(current, sub);
        let Some(Object { data: Data::Query(q), .. }) = sub.objects.get_mut(&handle) else {
            return Err("no such query".into());
        };
        if q.kind == TIMESTAMP {
            // It has no beginning: the graphics card writes down when it gets here.
            let mut name = 0;
            // SAFETY: see `switch`.
            unsafe {
                (self.gl.create_queries)(GL_TIMESTAMP, 1, &mut name);
                (self.gl.query_counter)(name, GL_TIMESTAMP);
            }
            q.parts = vec![Name::new(&self.gl, name, |gl| gl.delete_queries)];
            return Ok(());
        }
        if !std::mem::take(&mut q.running) {
            return Ok(());
        }
        sub.running.retain(|h| *h != handle);
        let place = query_target(q.kind).and_then(|target| self.counting.iter().position(|t| *t == target));
        if let Some(i) = place {
            let target = self.counting.remove(i);
            // SAFETY: see `switch`.
            unsafe { (self.gl.end_query)(target) };
        }
        Ok(())
    }

    /// What a query has counted. `None` if that is not known yet and `wait` is not set.
    fn counted(&self, q: &Query, wait: bool) -> Option<u64> {
        const QUERY_RESULT: u32 = 0x8866;
        const QUERY_RESULT_AVAILABLE: u32 = 0x8867;
        let mut sum = 0u64;
        for part in &q.parts {
            let (mut value, mut known) = (0, 1);
            // SAFETY: see `switch`; asked for the result, the call waits until it is known.
            unsafe {
                if !wait {
                    (self.gl.get_query)(part.name, QUERY_RESULT_AVAILABLE, &mut known);
                }
                if known == 0 {
                    return None;
                }
                (self.gl.get_query)(part.name, QUERY_RESULT, &mut value);
            }
            sum += value;
        }
        Some(if matches!(q.kind, 1 | 11) { sum.min(1) } else { sum })
    }

    /// Whether the guest wants to see what it draws now.
    fn wanted(&self, sub: &Sub) -> bool {
        let Some(condition) = sub.condition else { return true };
        let Some(Object { data: Data::Query(q), .. }) = sub.objects.get(&condition.query) else { return true };
        // Nobody knows what was counted before a restore.
        if q.parts.is_empty() {
            return true;
        }
        self.counted(q, condition.wait).is_none_or(|count| (count != 0) != condition.inverted)
    }

    /// The guest reads the result from memory, once it says that it is there.
    pub(super) fn query_result(&mut self, sub: &mut Sub, handle: u32) -> Outcome {
        const DONE: u32 = 1;
        let Some(Object { data: Data::Query(q), .. }) = sub.objects.get(&handle) else {
            return Err("no such query".into());
        };
        self.watch.settle();
        let sum = self.counted(q, true).unwrap_or_default();
        let mut state = [0u8; 16];
        state[4..8].copy_from_slice(&8u32.to_le_bytes());
        state[8..].copy_from_slice(&sum.to_le_bytes());
        let pages = q.result.pages.borrow();
        let written = pages.write(&self.mem, q.offset.into(), &state)
            && pages.write(&self.mem, q.offset.into(), &DONE.to_le_bytes());
        if written { Ok(()) } else { Err("no memory for the result".into()) }
    }

    fn attach(&self, framebuffer: u32, point: u32, s: Option<(u32, u32, u32, (u32, u32))>) {
        let gl = &self.gl;
        // SAFETY: see `switch`; levels and layers that do not exist are errors of the driver.
        unsafe {
            match s {
                None => (gl.framebuffer_texture)(framebuffer, point, 0, 0),
                Some((texture, target, level, layers)) => {
                    let flat = matches!(target, resource::TEXTURE_2D | resource::TEXTURE_2D_MULTISAMPLE | 0x84F5 | 0x0DE0);
                    if flat || layers.0 != layers.1 {
                        (gl.framebuffer_texture)(framebuffer, point, texture, level as i32);
                    } else if target == resource::TEXTURE_CUBE {
                        // Intel's driver for Windows refuses sides as layers. Nothing reads what is bound here.
                        (gl.bind_framebuffer)(READ_FRAMEBUFFER, framebuffer);
                        (gl.framebuffer_texture_2d)(READ_FRAMEBUFFER, point, CUBE_SIDE.wrapping_add(layers.0), texture, level as i32);
                    } else {
                        (gl.framebuffer_texture_layer)(framebuffer, point, texture, level as i32, layers.0 as i32);
                    }
                }
            }
        }
    }

    fn framebuffer(&mut self, sub: &mut Sub) -> Result<u32, String> {
        let surfaces = sub.colours.iter().map(Option::as_ref).chain([sub.depth_surface.as_ref()]);
        let key: Vec<u64> = surfaces.map(|s| s.map_or(0, |s| s.id)).collect();
        if key.iter().all(|id| *id == 0) {
            return Err("nothing to draw into".into());
        }
        if let Some(name) = sub.framebuffers.get(&key) {
            return Ok(name.name);
        }
        let mut name = 0;
        // SAFETY: see `switch`.
        unsafe { (self.gl.create_framebuffers)(1, &mut name) };
        let owned = Name::new(&self.gl, name, |gl| gl.delete_framebuffers);
        let place = |s: &Rc<Surface>| Some((s.texture.name, s.texture.target, s.level, s.layers));
        let mut buffers = [0u32; 8];
        for (i, s) in sub.colours.iter().enumerate().filter_map(|(i, s)| Some((i, s.as_ref()?))) {
            let point = gl::COLOR_ATTACHMENT0 + i as u32;
            self.attach(name, point, place(s));
            buffers[i] = point;
        }
        if let Some(s) = &sub.depth_surface {
            self.attach(name, attachment(s.format), place(s));
        }
        // SAFETY: see `switch`.
        let status = unsafe {
            (self.gl.framebuffer_draw_buffers)(name, sub.colours.len().max(1) as i32, buffers.as_ptr());
            (self.gl.framebuffer_status)(name, gl::FRAMEBUFFER)
        };
        if status != gl::FRAMEBUFFER_COMPLETE {
            return Err(format!("the pictures to draw into do not fit together ({status:#x})"));
        }
        if sub.framebuffers.len() >= 256 {
            sub.framebuffers.clear();
        }
        sub.framebuffers.insert(key, owned);
        Ok(name)
    }

    pub(super) fn clear(&mut self, current: (u32, u32), sub: &mut Sub, w: &Words) -> Outcome {
        self.enter(current, sub);
        if !self.wanted(sub) {
            return Ok(());
        }
        let framebuffer = self.framebuffer(sub)?;
        let buffers = w.u(0);
        let depth = f64::from_bits(u64::from(w.u(5)) | u64::from(w.u(6)) << 32) as f32;
        let stencil = w.u(7) as i32;
        let gl = &self.gl;
        // SAFETY: see `switch`.
        unsafe {
            // Intel's drivers clear nothing but the first picture of one that is not bound.
            (gl.bind_framebuffer)(gl::FRAMEBUFFER, framebuffer);
            // Clearing covers everything, whatever drawing is limited to.
            (gl.disable)(SCISSOR_TEST);
            (gl.disable)(RASTERIZER_DISCARD);
        }
        for (i, s) in sub.colours.iter().enumerate().filter_map(|(i, s)| Some((i, s.as_ref()?))) {
            if buffers >> (2 + i) & 1 != 0 {
                self.clear_colour(framebuffer, i as u32, s, std::array::from_fn(|c| w.u(1 + c)));
            }
        }
        if let Some(s) = &sub.depth_surface {
            self.clear_depth(framebuffer, buffers, s, depth, stencil);
        }
        sub.dirty |= dirty::BLEND | dirty::DEPTH | dirty::RASTER | dirty::SCISSOR;
        Ok(())
    }

    /// Clear a part of a picture that need not be one of those that are drawn into.
    pub(super) fn clear_surface(&mut self, sub: &mut Sub, w: &Words) -> Outcome {
        if w.bit(0, 0) && !self.wanted(sub) {
            return Ok(());
        }
        let Some(Object { data: Data::Surface(s), .. }) = sub.objects.get(&w.u(1)) else {
            return Err(format!("no surface {}", w.u(1)));
        };
        let point = attachment(s.format);
        let framebuffer = self.blitters[1].name;
        self.leave();
        self.attach(framebuffer, point, Some((s.texture.name, s.texture.target, s.level, s.layers)));
        let i = |n| (w.u(n) as i32).max(0);
        let gl = &self.gl;
        // SAFETY: see `switch`.
        unsafe {
            (gl.disable)(RASTERIZER_DISCARD);
            (gl.enable)(SCISSOR_TEST);
            (gl.scissor)(i(6), i(7), i(8), i(9));
        }
        let buffers = w.bits(0, 1, 3);
        if !s.format.is_colour() {
            let depth = f64::from_bits(u64::from(w.u(2)) | u64::from(w.u(3)) << 32) as f32;
            self.clear_depth(framebuffer, buffers, s, depth, w.u(5) as i32);
        } else if buffers & 4 != 0 {
            // SAFETY: see `switch`.
            unsafe { (gl.framebuffer_draw_buffers)(framebuffer, 1, &point) };
            self.clear_colour(framebuffer, 0, s, std::array::from_fn(|c| w.u(2 + c)));
        }
        self.switch(SCISSOR_TEST, false);
        self.attach(framebuffer, point, None);
        Ok(())
    }

    /// `value` is what the kind of numbers in the picture says.
    fn clear_colour(&self, framebuffer: u32, i: u32, s: &Surface, value: [u32; 4]) {
        const COLOR: u32 = 0x1800;
        let gl = &self.gl;
        // SAFETY: see `switch`; every pointer has the four values that go with the kind of picture.
        unsafe {
            (gl.colour_mask)(i, 1, 1, 1, 1);
            match s.format.numbers() {
                Numbers::Float => (gl.clear_float)(framebuffer, COLOR, i as i32, value.map(f32::from_bits).as_ptr()),
                Numbers::Signed => (gl.clear_int)(framebuffer, COLOR, i as i32, value.map(|v| v as i32).as_ptr()),
                Numbers::Unsigned => (gl.clear_uint)(framebuffer, COLOR, i as i32, value.as_ptr()),
            }
        }
    }

    fn clear_depth(&self, framebuffer: u32, buffers: u32, s: &Surface, depth: f32, stencil: i32) {
        let gl = &self.gl;
        let depth_too = buffers & 1 != 0 && s.format.has_depth();
        let stencil_too = buffers & 2 != 0 && s.format.has_stencil();
        // SAFETY: see `switch`; both pointers have the one value that is asked for.
        unsafe {
            (gl.depth_mask)(1);
            (gl.stencil_mask)(FRONT_AND_BACK, 0xff);
            match (depth_too, stencil_too) {
                (true, true) => (gl.clear_depth_stencil)(framebuffer, 0x84F9, 0, depth, stencil),
                (true, false) => (gl.clear_float)(framebuffer, 0x1801, 0, &depth),
                (false, true) => (gl.clear_int)(framebuffer, 0x1802, 0, &stencil),
                _ => {}
            }
        }
    }

    pub(super) fn draw(&mut self, current: (u32, u32), sub: &mut Sub, w: &Words) -> Outcome {
        self.enter(current, sub);
        let mode = w.u(2);
        if !matches!(mode, 0..=6 | 10..=13) {
            return Err(format!("primitive {mode}"));
        }
        if (w.u(1) == 0 && w.u(11) == 0) || !self.wanted(sub) {
            return Ok(());
        }
        let program = self.prepare(sub, mode)?;
        let (count, instances) = (w.u(1), w.u(4).max(1));
        self.watch.drawing(Heaviest { mode, count, instances, indexed: w.u(3) != 0 });
        let feedback = self.start_feedback(sub, &program, mode);
        let (start, count, instances) = (w.u(0), w.u(1) as i32, w.u(4).max(1) as i32);
        const PRIMITIVE_RESTART: u32 = 0x8F9D;
        if w.u(3) != 0 {
            let (_, size, offset) = sub.index_buffer.as_ref().ok_or("no indices")?;
            let kind = match size {
                1 => super::formats::UNSIGNED_BYTE,
                2 => super::formats::UNSIGNED_SHORT,
                4 => super::formats::UNSIGNED_INT,
                _ => return Err(format!("indices of {size} bytes")),
            };
            // The offset has the first index in it already; the start only repeats it.
            let at = *offset as usize;
            self.switch(PRIMITIVE_RESTART, w.u(7) != 0);
            // SAFETY: see `switch`; indices come from a buffer, and the context is a robust one:
            // what is outside of a buffer reads as nothing.
            unsafe {
                if w.u(7) != 0 {
                    (self.gl.restart_index)(w.u(8));
                }
                let (bias, first) = (w.u(5) as i32, w.u(6));
                (self.gl.draw_elements_instanced)(mode, count, kind, at as *const _, instances, bias, first);
            }
        } else {
            // SAFETY: as above.
            unsafe { (self.gl.draw_arrays_instanced)(mode, start as i32, count, instances, w.u(6)) };
        }
        if feedback {
            // SAFETY: `start_feedback` has started it. Paused, it does not get in the way.
            unsafe {
                (self.gl.pause_feedback)();
                (self.gl.bind_feedback)(TRANSFORM_FEEDBACK, 0);
            }
        }
        Ok(())
    }

    fn start_feedback(&mut self, sub: &mut Sub, program: &Program, mode: u32) -> bool {
        let writes = sub.last_shader().is_some_and(|s| !s.stream.outputs.is_empty());
        if !writes || sub.stream_targets.iter().all(Option::is_none) {
            return false;
        }
        let made = sub.last_shader().and_then(|s| s.code.makes());
        let primitive = made.unwrap_or(match mode {
            0 => 0,
            1..=3 | 10 | 11 => 1,
            _ => 4,
        });
        if let Some((name, of, with)) = &sub.feedback {
            if (*of, *with) == (program.name, primitive) {
                // SAFETY: see `switch`.
                unsafe {
                    (self.gl.bind_feedback)(TRANSFORM_FEEDBACK, name.name);
                    (self.gl.resume_feedback)();
                }
                return true;
            }
            self.stop_feedback(sub);
        }
        let mut name = 0;
        // SAFETY: see `switch`.
        unsafe {
            (self.gl.create_feedbacks)(1, &mut name);
            for (i, t) in sub.stream_targets.iter().enumerate().filter_map(|(i, t)| Some((i as u32, t.as_ref()?))) {
                if let Storage::Buffer(b) = &t.resource.storage {
                    (self.gl.feedback_buffer)(name, i, b.name, t.offset as isize, (t.size & !3) as isize);
                }
            }
            (self.gl.bind_feedback)(TRANSFORM_FEEDBACK, name);
            (self.gl.begin_feedback)(primitive);
        }
        sub.feedback = Some((Name::new(&self.gl, name, |gl| gl.delete_feedbacks), program.name, primitive));
        true
    }

    pub(super) fn stop_feedback(&mut self, sub: &mut Sub) {
        if let Some((name, ..)) = sub.feedback.take() {
            // SAFETY: see `switch`; a feedback that is kept is one that was begun.
            unsafe {
                (self.gl.bind_feedback)(TRANSFORM_FEEDBACK, name.name);
                (self.gl.end_feedback)();
                (self.gl.bind_feedback)(TRANSFORM_FEEDBACK, 0);
            }
        }
    }

    fn variant(&self, sub: &Sub) -> Variant {
        let (blend, raster, depth) = (Words(&sub.blend), Words(&sub.raster), Words(&sub.depth));
        let elements = |n| sub.elements.as_ref().map_or(0, |e| e.mask(n));
        let colours = |n| {
            let with = |(i, s): (usize, &Option<Rc<Surface>>)| s.as_ref().filter(|s| s.format.numbers() == n).map(|_| 1 << i);
            sub.colours.iter().enumerate().filter_map(with).fold(0, |a, b| a | b)
        };
        let second = |factor: u32| matches!(factor, 9 | 10 | 0x19 | 0x1A);
        let factors = [4, 9, 17, 22].map(|at| blend.bits(3, at, 5));
        Variant {
            signed_attributes: elements(Numbers::Signed),
            unsigned_attributes: elements(Numbers::Unsigned),
            signed_colours: colours(Numbers::Signed),
            unsigned_colours: colours(Numbers::Unsigned),
            colours: sub.colours.len() as u32,
            dual_source: blend.bit(3, 0) && factors.into_iter().any(second),
            flat_colours: raster.bit(1, 0),
            two_sided: raster.bit(1, 5),
            sprite_coords: if sub.points && raster.bit(1, 7) { raster.u(3) } else { 0 },
            sprites_from_last: sub.points && raster.bit(1, 6),
            clip_planes: if sub.last_shader().is_some_and(|s| s.code.clips()) { 0 } else { raster.bits(4, 24, 8) },
            alpha_test: if depth.bit(1, 8) { depth.bits(1, 9, 3) + 1 } else { 0 },
            clamp_vertex: raster.bit(1, 16),
            clamp_fragment: raster.bit(1, 17),
        }
    }

    fn program(&mut self, sub: &Sub) -> Result<Rc<Program>, String> {
        let (Some(vertex), Some(fragment)) = (&sub.stages[0].shader, &sub.stages[1].shader) else {
            return Err("no usable shader".into());
        };
        let geometry = sub.stages[2].shader.as_ref();
        let variant = self.variant(sub);
        let key = ProgramKey { vertex: vertex.id, geometry: geometry.map(|g| g.id), fragment: fragment.id, variant };
        if let Some(known) = self.programs.linked.get(&key) {
            return known.clone().ok_or_else(|| "a shader that did not compile".into());
        }
        let none = StreamLayout::default();
        let link = || -> Result<Program, String> {
            let last = geometry.unwrap_or(vertex);
            let stream = if geometry.is_none() { &vertex.stream } else { &none };
            let v = vertex.code.glsl(&key.variant, &vertex.code, geometry.is_none(), stream)?;
            let g = geometry.map(|g| g.code.glsl(&key.variant, &vertex.code, true, &g.stream)).transpose()?;
            let f = fragment.code.glsl(&key.variant, &last.code, false, &none)?;
            let text = || format!("{v}\n{}\n{f}", g.as_deref().unwrap_or_default());
            tracing::trace!("program:\n{}", text());
            let name = self.gl.link(&v, g.as_deref(), &f).map_err(|e| format!("{e}\n{}", text()))?;
            Ok(Program { gl: self.gl.clone(), name, has_alpha_test: key.variant.alpha_test > 0, has_clip_planes: key.variant.clip_planes != 0 })
        };
        let program = link().map(Rc::new);
        if self.programs.linked.len() >= MOST_PROGRAMS {
            self.programs.linked.clear();
        }
        self.programs.linked.insert(key, program.as_ref().ok().cloned());
        program
    }

    /// Give OpenGL everything that has changed since the last drawing.
    fn prepare(&mut self, sub: &mut Sub, mode: u32) -> Result<Rc<Program>, String> {
        let points = sub.last_shader().and_then(|s| s.code.makes()).unwrap_or(mode) == 0;
        if points != sub.points {
            sub.points = points;
            sub.dirty |= dirty::PROGRAM;
        }
        // What fails is left for the next try.
        let changed = sub.dirty;
        let has = |what: u32| changed & what != 0;
        if has(dirty::FRAMEBUFFER) {
            let name = self.framebuffer(sub)?;
            // SAFETY: see `switch`.
            unsafe { (self.gl.bind_framebuffer)(gl::FRAMEBUFFER, name) };
        }
        let program = match &sub.program {
            Some(p) if !has(dirty::PROGRAM) => p.clone(),
            _ => self.program(sub)? as Rc<dyn std::any::Any>,
        };
        let program: Rc<Program> = program.downcast().map_err(|_| "program")?;
        if has(dirty::PROGRAM) {
            // SAFETY: see `switch`.
            unsafe { (self.gl.use_program)(program.name) };
            sub.program = Some(program.clone());
        }
        if program.has_alpha_test && has(dirty::PROGRAM | dirty::DEPTH) {
            // SAFETY: the shader has this uniform at this place.
            unsafe { (self.gl.uniform_1f)(0, Words(&sub.depth).f(4)) };
        }
        if program.has_clip_planes && has(dirty::PROGRAM | dirty::MISC) {
            // SAFETY: the shader has these eight vectors at this place.
            unsafe { (self.gl.uniform_4fv)(1, 8, sub.clip_planes.as_ptr()) };
        }
        if has(dirty::BLEND) {
            self.apply_blend(sub);
        }
        if has(dirty::DEPTH) {
            self.apply_depth(sub);
        }
        if has(dirty::RASTER | dirty::VIEWPORT | dirty::PROGRAM) {
            self.apply_raster(sub);
        }
        if has(dirty::SCISSOR | dirty::RASTER) {
            let [low, high] = sub.scissor;
            let (x, y) = ((low & 0xffff) as i32, (low >> 16) as i32);
            let (right, bottom) = ((high & 0xffff) as i32, (high >> 16) as i32);
            self.switch(SCISSOR_TEST, Words(&sub.raster).bit(1, 14));
            // SAFETY: see `switch`.
            unsafe { (self.gl.scissor)(x, y, (right - x).max(0), (bottom - y).max(0)) };
        }
        if has(dirty::MISC) {
            let [r, g, b, a] = sub.blend_colour;
            self.switch(0x8E51, sub.sample_mask.is_some_and(|m| m != u32::MAX));
            self.switch(0x8C36, sub.min_samples > 1);
            // SAFETY: see `switch`.
            unsafe {
                (self.gl.blend_colour)(r, g, b, a);
                (self.gl.sample_mask)(0, sub.sample_mask.unwrap_or(u32::MAX));
                (self.gl.min_sample_shading)(1.0);
            }
        }
        if has(dirty::VERTICES) {
            self.apply_vertices(sub)?;
        }
        let changed = match self.streamer.make_room(&self.gl) {
            true => changed | ((dirty::CONSTANTS | dirty::BLOCKS) * 7),
            false => changed,
        };
        for stage in 0..STAGES {
            self.apply_stage(sub, stage, changed);
        }
        sub.dirty = 0;
        Ok(program)
    }

    fn apply_blend(&self, sub: &Sub) {
        const BLEND: u32 = 0x0BE2;
        let w = Words(&sub.blend);
        let gl = &self.gl;
        for i in 0..sub.colours.len().max(1) {
            let at = 3 + if w.bit(1, 0) { i } else { 0 };
            let n = i as u32;
            let opaque = sub.colours.get(i).and_then(Option::as_ref).is_some_and(|s| s.format.swizzle[3] == 1);
            // SAFETY: see `switch`.
            unsafe {
                if w.bit(at, 0) {
                    let factor = |bits, alpha| blend_factor(w.bits(at, bits, 5), opaque, alpha);
                    (gl.enable_i)(BLEND, n);
                    (gl.blend_equation)(n, blend_equation(w.bits(at, 1, 3)), blend_equation(w.bits(at, 14, 3)));
                    (gl.blend_func)(n, factor(4, false), factor(9, false), factor(17, true), factor(22, true));
                } else {
                    (gl.disable_i)(BLEND, n);
                }
                let write = |bit: u32| u8::from(sub.blend.is_empty() || w.bit(at, 27 + bit));
                (gl.colour_mask)(n, write(0), write(1), write(2), write(3));
            }
        }
        const OPERATIONS: [u32; 16] = [
            0x1500, 0x1508, 0x1504, 0x150C, 0x1502, 0x150A, 0x1506, 0x150E, 0x1501, 0x1509, 0x1505, 0x150D, 0x1503,
            0x150B, 0x1507, 0x150F,
        ];
        self.switch(0x0BF2, w.bit(1, 1));
        self.switch(0x0BD0, w.bit(1, 2));
        self.switch(0x809E, w.bit(1, 3));
        self.switch(0x809F, w.bit(1, 4));
        // SAFETY: see `switch`.
        unsafe { (gl.logic_op)(OPERATIONS[w.bits(2, 0, 4) as usize]) };
    }

    fn apply_depth(&self, sub: &Sub) {
        let w = Words(&sub.depth);
        let gl = &self.gl;
        self.switch(0x0B71, w.bit(1, 0));
        self.switch(0x0B90, w.bit(2, 0));
        let both = w.bit(3, 0);
        // SAFETY: see `switch`.
        unsafe {
            (gl.depth_mask)(w.bit(1, 1).into());
            (gl.depth_func)(compare(w.bits(1, 2, 3)));
            for (face, at, reference) in [(FRONT, 2, 0), (BACK, if both { 3 } else { 2 }, if both { 8 } else { 0 })] {
                let reference = (sub.stencil_reference >> reference & 0xff) as i32;
                (gl.stencil_func)(face, compare(w.bits(at, 1, 3)), reference, w.bits(at, 13, 8));
                let operation = |bits| stencil_operation(w.bits(at, bits, 3));
                (gl.stencil_op)(face, operation(4), operation(10), operation(7));
                (gl.stencil_mask)(face, w.bits(at, 21, 8));
            }
        }
    }

    fn apply_raster(&self, sub: &Sub) {
        let w = Words(&sub.raster);
        let gl = &self.gl;
        let [sx, sy, sz, tx, ty, tz] = sub.viewport;
        // Lines are stored from the top, OpenGL counts them from the bottom: what is up for the
        // guest is down for OpenGL, for pictures, windows and shaders alike. Only what depends
        // on left and right turns has to be told.
        let flipped = sy < 0.0;
        let zero_to_one = w.bit(1, 2);
        let (near, far) = if zero_to_one { (tz, tz + sz) } else { (tz - sz, tz + sz) };
        self.switch(0x0B44, w.bits(1, 8, 2) != 0);
        self.switch(0x864F, !w.bit(1, 1));
        self.switch(RASTERIZER_DISCARD, w.bit(1, 3));
        self.switch(0x8037, w.bit(1, 20));
        self.switch(0x2A02, w.bit(1, 18));
        self.switch(0x2A01, w.bit(1, 19));
        self.switch(0x8642, w.bit(1, 24));
        self.switch(0x809D, w.bit(1, 25));
        self.switch(0x0B20, w.bit(1, 26));
        let planes = w.bits(4, 24, 8);
        (0..8).for_each(|i| self.switch(0x3000 + i, planes >> i & 1 == 1));
        // SAFETY: see `switch`.
        unsafe {
            (gl.clip_control)(if flipped { UPPER_LEFT } else { LOWER_LEFT }, if zero_to_one { 0x935F } else { 0x935E });
            (gl.viewport_f)(0, tx - sx.abs(), ty - sy.abs(), sx.abs() * 2.0, sy.abs() * 2.0);
            (gl.depth_range)(0, near.into(), far.into());
            (gl.cull_face)([BACK, FRONT, BACK, FRONT_AND_BACK][w.bits(1, 8, 2) as usize]);
            (gl.front_face)(if w.bit(1, 15) != flipped { 0x0900 } else { 0x0901 });
            (gl.polygon_mode)(FRONT_AND_BACK, [0x1B02, 0x1B01, 0x1B00, 0x1B02][w.bits(1, 10, 2) as usize]);
            (gl.polygon_offset)(w.f(7), w.f(6));
            (gl.line_width)(w.f(5).clamp(1.0, 8.0));
            (gl.point_size)(w.f(2).max(1.0));

            (gl.provoking_vertex)(if w.bit(1, 4) { 0x8E4D } else { 0x8E4E });
        }
    }

    fn apply_vertices(&self, sub: &Sub) -> Outcome {
        let elements = sub.elements.as_ref().ok_or("no vertex layout")?;
        let array = elements.array.name;
        let nothing = Default::default();
        for (i, e) in elements.list.iter().enumerate() {
            let from = sub.vertex_buffers.get(e.buffer as usize).unwrap_or(&nothing);
            let name = match from.resource.as_deref().map(|r| &r.storage) {
                Some(Storage::Buffer(b)) => b.name,
                _ => 0,
            };
            let at = u64::from(from.offset) + u64::from(e.offset);
            // SAFETY: see `switch`; reading past the end is harmless in a robust context.
            unsafe { (self.gl.vertex_buffer)(array, i as u32, name, at as isize, from.stride.min(2048) as i32) };
        }
        let indices = match sub.index_buffer.as_ref().map(|(r, ..)| &r.storage) {
            Some(Storage::Buffer(b)) => b.name,
            _ => 0,
        };
        // SAFETY: see `switch`.
        unsafe {
            if indices != 0 {
                // Some drivers take "none" for a mistake.
                (self.gl.element_buffer)(array, indices);
            }
            (self.gl.bind_vertex_array)(array);
            if !elements.ready.replace(true) {
                // Intel's drivers ignore the function that would do this without binding the array.
                for (i, e) in elements.list.iter().enumerate().filter(|(_, e)| e.format.numbers != Numbers::Float) {
                    (self.gl.attribute_format_i)(i as u32, e.format.size, e.format.kind, 0);
                }
            }
        }
        Ok(())
    }

    fn apply_stage(&mut self, sub: &Sub, stage: usize, changed: u32) {
        let state = &sub.stages[stage];
        let Some(shader) = &state.shader else { return };
        let has = |what: u32| changed & (what << stage | dirty::PROGRAM) != 0;
        for &n in shader.code.samplers.keys() {
            let unit = stage as u32 * MAX_SAMPLERS + n;
            // SAFETY: see `switch`.
            unsafe {
                if has(dirty::VIEWS) {
                    (self.gl.bind_texture_unit)(unit, state.views.get(&n).map_or(0, |v| v.name));
                }
                if has(dirty::SAMPLERS) {
                    (self.gl.bind_sampler)(unit, state.samplers.get(&n).map_or(0, |s| s.name));
                }
            }
        }
        for (&n, &vectors) in &shader.code.blocks {
            let binding = stage as u32 * MAX_BLOCKS + n;
            // The shader may look at all of it.
            let need = (vectors * 16).min(64 << 10);
            let bind = |r: &Self, name: u32, at: u32, size: u32| {
                // SAFETY: see `switch`; the range is inside of the buffer.
                unsafe { (r.gl.bind_buffer_range)(UNIFORM_BUFFER, binding, name, at as isize, size as isize) }
            };
            if n == 0 {
                if !has(dirty::CONSTANTS) {
                    continue;
                }
                let mut data: Vec<u8> = Vec::with_capacity(need as usize);
                data.extend(state.constants.iter().take(need as usize / 4).flat_map(|v| v.to_le_bytes()));
                data.resize(need as usize, 0);
                let at = self.streamer.reserve(need);
                self.streamer.buffer.write(at, &data);
                bind(self, self.streamer.buffer.name, at, need);
            } else if has(dirty::BLOCKS) {
                let from = state.blocks.get(&n).and_then(|b| Some((b, b.resource.as_ref()?)));
                let from = from.and_then(|(b, r)| match &r.storage {
                    Storage::Buffer(buffer) => Some((buffer, b.offset, buffer.size.saturating_sub(b.offset))),
                    _ => None,
                });
                match from {
                    Some((buffer, offset, left)) if left >= need => bind(self, buffer.name, offset, need),
                    short => {
                        let at = self.streamer.reserve(need);
                        self.streamer.buffer.write(at, &vec![0; need as usize]);
                        if let Some((buffer, offset, left)) = short.filter(|s| s.2 > 0) {
                            let to = self.streamer.buffer.name;
                            // SAFETY: `left` bytes follow `offset`, and `need` is more than that.
                            unsafe { (self.gl.copy_buffer)(buffer.name, to, offset as isize, at as isize, left as isize) };
                        }
                        bind(self, self.streamer.buffer.name, at, need);
                    }
                }
            }
        }
    }

    pub(super) fn blit(&mut self, c: &mut Context, w: &Words) -> Outcome {
        if w.bit(0, 11) && c.subs.get(&c.current).is_some_and(|sub| !self.wanted(sub)) {
            return Ok(());
        }
        let (to, from) = (self.find(c, w.u(3))?, self.find(c, w.u(12))?);
        let see = |r: &resource::Resource, format| r.seen_as(&self.gl, format).ok_or_else(|| format!("format {format}"));
        let ((to_texture, to_format), (from_texture, from_format)) = (see(&to, w.u(5))?, see(&from, w.u(14))?);
        let (mask, linear) = (w.bits(0, 0, 8), w.bits(0, 8, 2) == 1);
        let colour = mask & 0xf != 0 && to_format.is_colour() && from_format.is_colour();
        let depth = mask & 0x10 != 0 && to_format.has_depth() && from_format.has_depth();
        let stencil = mask & 0x20 != 0 && to_format.has_stencil() && from_format.has_stencil();
        let buffers = (u32::from(colour) * 0x4000) | (u32::from(depth) * 0x100) | (u32::from(stencil) * 0x400);
        if buffers == 0 {
            return Err(format!("nothing in common: {} to {}", w.u(14), w.u(5)));
        }
        let (point, from_point) = (attachment(to_format), attachment(from_format));
        // Someone's scissor must not cut the copy, nor must the copy change it for good.
        self.leave();
        let i = |n| w.u(n) as i32;
        let limited = w.bit(0, 10);
        self.switch(SCISSOR_TEST, limited);
        if limited {
            let (x, y) = ((w.u(1) & 0xffff) as i32, (w.u(1) >> 16) as i32);
            let (right, bottom) = ((w.u(2) & 0xffff) as i32, (w.u(2) >> 16) as i32);
            // SAFETY: see `switch`.
            unsafe { (self.gl.scissor)(x, y, (right - x).max(0), (bottom - y).max(0)) };
        }
        let whole = matches!(from_format.numbers(), Numbers::Float) && !depth && !stencil;
        let filter = if linear && whole { 0x2601 } else { 0x2600 };
        let [read, draw] = [self.blitters[0].name, self.blitters[1].name];
        let (to_depth, from_depth) = (w.u(11).clamp(1, 2048), w.u(20).max(1));
        for layer in 0..to_depth {
            let from_layer = w.u(17) + layer * from_depth / to_depth;
            let to_layer = w.u(8) + layer;
            self.attach(read, from_point, Some((from_texture.name, from_texture.target, w.u(13), (from_layer, from_layer))));
            self.attach(draw, point, Some((to_texture.name, to_texture.target, w.u(4), (to_layer, to_layer))));
            // SAFETY: see `switch`.
            unsafe {
                if colour {
                    (self.gl.framebuffer_read_buffer)(read, point);
                    (self.gl.framebuffer_draw_buffers)(draw, 1, &point);
                }
                let (x, y, tx, ty) = (i(15), i(16), i(6), i(7));
                let (right, bottom) = (x.wrapping_add(i(18)), y.wrapping_add(i(19)));
                let (to_right, to_bottom) = (tx.wrapping_add(i(9)), ty.wrapping_add(i(10)));
                (self.gl.blit_framebuffer)(read, draw, x, y, right, bottom, tx, ty, to_right, to_bottom, buffers, filter);
                // A picture without alpha has something there all the same.
                if colour && from_format.swizzle[3] == 1 && to_format.swizzle[3] != 1 && whole && !limited {
                    let (left, top) = (tx.min(to_right), ty.min(to_bottom));
                    (self.gl.enable)(SCISSOR_TEST);
                    (self.gl.scissor)(left, top, i(9).wrapping_abs(), i(10).wrapping_abs());
                    (self.gl.colour_mask)(0, 0, 0, 0, 1);
                    (self.gl.disable)(RASTERIZER_DISCARD);
                    (self.gl.clear_float)(draw, 0x1800, 0, [1.0f32; 4].as_ptr());
                    (self.gl.disable)(SCISSOR_TEST);
                }
            }
        }
        self.attach(read, from_point, None);
        self.attach(draw, point, None);
        Ok(())
    }

    pub(super) fn copy_region(&mut self, c: &mut Context, w: &Words) -> Outcome {
        let (to, from) = (self.find(c, w.u(0))?, self.find(c, w.u(5))?);
        let i = |n| w.u(n) as i32;
        match (&from.storage, &to.storage) {
            (Storage::Buffer(a), Storage::Buffer(b)) => {
                let (at, size, target) = (w.u(7), w.u(10), w.u(2));
                let inside = |start: u32, b: &Buffer| u64::from(start) + u64::from(size) <= u64::from(b.size);
                if !inside(at, a) || !inside(target, b) {
                    return Err("outside of the buffer".into());
                }
                // SAFETY: both ranges are inside of their buffers.
                unsafe { (self.gl.copy_buffer)(a.name, b.name, at as isize, target as isize, size as isize) };
            }
            (Storage::Texture(a, a_format), Storage::Texture(b, b_format)) => {
                let (width, height, depth) = (w.u(10), w.u(11), w.u(12));
                // OpenGL also copies blocks of compressed pictures to pixels as large as they are, but
                // not every driver counts right then. Guests are not told that it works.
                if (a_format.block, a_format.bytes) != (b_format.block, b_format.bytes) {
                    return Err("between textures whose formats do not have the same block".into());
                }
                from.has(a_format, w.u(6), &Region { x: w.u(7), y: w.u(8), z: w.u(9), width, height, depth })?;
                to.has(b_format, w.u(1), &Region { x: w.u(2), y: w.u(3), z: w.u(4), width, height, depth })?;
                // SAFETY: see `switch`; both regions exist.
                unsafe {
                    (self.gl.copy_image)(
                        a.name, a.target, i(6), i(7), i(8), i(9), b.name, b.target, i(1), i(2), i(3), i(4), i(10), i(11),
                        i(12),
                    );
                }
            }
            _ => return Err("between a buffer and a texture".into()),
        }
        Ok(())
    }
}

/// Where pictures of a format belong when something is drawn into them.
fn attachment(format: Format) -> u32 {
    match (format.has_depth(), format.has_stencil()) {
        (true, true) => DEPTH_STENCIL_ATTACHMENT,
        (true, false) => DEPTH_ATTACHMENT,
        (false, true) => STENCIL_ATTACHMENT,
        (false, false) => gl::COLOR_ATTACHMENT0,
    }
}

/// OpenGL's name for what a query counts.
fn query_target(kind: u32) -> Option<u32> {
    match kind {
        0 => Some(0x8914),
        1 => Some(0x8C2F),
        4 => Some(0x88BF),
        11 => Some(0x8D6A),
        5 => Some(0x8C87),
        6 => Some(0x8C88),
        _ => None,
    }
}
