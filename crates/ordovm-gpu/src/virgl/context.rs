//! What a guest program has set up: its objects and the state of its next drawing.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use super::formats::{Numbers, VertexFormat};
use super::resource::{Resource, Texture};
use super::tgsi::{Shader, StreamLayout};
use crate::gl::Gl;

/// Words of a command; what is missing reads as zero.
#[derive(Clone, Copy)]
pub struct Words<'a>(pub &'a [u32]);

impl Words<'_> {
    pub fn u(&self, i: usize) -> u32 {
        self.0.get(i).copied().unwrap_or(0)
    }

    pub fn f(&self, i: usize) -> f32 {
        f32::from_bits(self.u(i))
    }

    pub fn bit(&self, i: usize, bit: u32) -> bool {
        self.u(i) >> bit & 1 == 1
    }

    pub fn bits(&self, i: usize, at: u32, count: u32) -> u32 {
        self.u(i) >> at & ((1 << count) - 1)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

/// A name of any kind that OpenGL frees on request.
pub struct Name {
    gl: Rc<Gl>,
    pub name: u32,
    free: fn(&Gl) -> unsafe extern "system" fn(i32, *const u32),
}

impl Name {
    pub fn new(gl: &Rc<Gl>, name: u32, free: fn(&Gl) -> unsafe extern "system" fn(i32, *const u32)) -> Self {
        Self { gl: gl.clone(), name, free }
    }
}

impl Drop for Name {
    fn drop(&mut self) {
        // SAFETY: the name is ours, and this is the thread of the context.
        unsafe { (self.free)(&self.gl)(1, &self.name) }
    }
}

pub struct ShaderObject {
    pub id: u64,
    pub code: Shader,
    pub stream: StreamLayout,
}

pub struct Element {
    pub offset: u32,
    pub buffer: u32,
    pub format: VertexFormat,
}

pub struct Elements {
    pub array: Name,
    pub list: Vec<Element>,
    /// Attributes with whole numbers have been set.
    pub ready: Cell<bool>,
}

impl Elements {
    pub fn mask(&self, numbers: Numbers) -> u32 {
        self.list.iter().enumerate().filter(|(_, e)| e.format.numbers == numbers).fold(0, |m, (i, _)| m | 1 << i)
    }
}

pub struct Surface {
    /// Never given twice.
    pub id: u64,
    pub texture: Rc<Texture>,
    pub format: super::formats::Format,
    pub level: u32,
    pub layers: (u32, u32),
}

pub struct Query {
    pub kind: u32,
    pub result: Rc<Resource>,
    pub offset: u32,
    pub running: bool,
    /// More than one when other programs drew in between.
    pub parts: Vec<Name>,
}

/// Drawing that depends on what a query has counted.
#[derive(Debug, Clone, Copy)]
pub struct Condition {
    pub query: u32,
    /// Draw if nothing was counted, instead of if something was.
    pub inverted: bool,
    pub wait: bool,
}

pub struct StreamTarget {
    pub resource: Rc<Resource>,
    pub offset: u32,
    pub size: u32,
}

pub enum Data {
    /// Fixed state, read from the words of the command when it is used.
    Plain,
    /// `None` if it could not be understood: drawing with it does nothing.
    Shader(Option<Rc<ShaderObject>>),
    Elements(Rc<Elements>),
    View(Rc<Texture>),
    Sampler(Rc<Name>),
    Surface(Rc<Surface>),
    Query(Query),
    StreamTarget(Rc<StreamTarget>),
}

pub struct Object {
    /// The commands that made it, to make it again after a restore.
    pub commands: Vec<u32>,
    pub words: Vec<u32>,
    pub data: Data,
}

#[derive(Default, Clone)]
pub struct VertexBuffer {
    pub stride: u32,
    pub offset: u32,
    pub resource: Option<Rc<Resource>>,
}

#[derive(Default, Clone)]
pub struct UniformBuffer {
    pub offset: u32,
    pub resource: Option<Rc<Resource>>,
}

/// Vertex, fragment, geometry: numbers of the protocol.
pub const STAGES: usize = 3;

#[derive(Default)]
pub struct StageState {
    pub shader: Option<Rc<ShaderObject>>,
    pub constants: Vec<u32>,
    pub blocks: BTreeMap<u32, UniformBuffer>,
    pub views: BTreeMap<u32, Rc<Texture>>,
    pub samplers: BTreeMap<u32, Rc<Name>>,
}

/// Which parts of the state OpenGL does not know yet.
pub mod dirty {
    pub const BLEND: u32 = 1;
    pub const DEPTH: u32 = 1 << 1;
    pub const RASTER: u32 = 1 << 2;
    pub const VIEWPORT: u32 = 1 << 3;
    pub const SCISSOR: u32 = 1 << 4;
    pub const FRAMEBUFFER: u32 = 1 << 5;
    pub const VERTICES: u32 = 1 << 6;
    pub const PROGRAM: u32 = 1 << 7;
    pub const MISC: u32 = 1 << 8;
    /// Shifted by the stage.
    pub const VIEWS: u32 = 1 << 16;
    pub const SAMPLERS: u32 = 1 << 19;
    pub const CONSTANTS: u32 = 1 << 22;
    pub const BLOCKS: u32 = 1 << 25;
    pub const ALL: u32 = u32::MAX;
}

/// Shader text that comes in several commands.
pub struct Upload {
    pub handle: u32,
    pub text: Vec<u8>,
    pub total: usize,
    pub stage: u32,
    pub stream: StreamLayout,
    pub commands: Vec<u32>,
}

#[derive(Default)]
pub struct Sub {
    pub objects: HashMap<u32, Object>,
    /// The last command of every kind of state, to repeat it after a restore.
    pub commands: BTreeMap<(u32, u32, u32), Vec<u32>>,
    pub upload: Option<Upload>,
    pub dirty: u32,

    pub blend: Vec<u32>,
    pub depth: Vec<u32>,
    pub raster: Vec<u32>,
    pub elements: Option<Rc<Elements>>,
    pub stages: [StageState; STAGES],
    pub viewport: [f32; 6],
    pub scissor: [u32; 2],
    pub blend_colour: [f32; 4],
    /// What is on the wrong side of one of these is cut off, if the rasterizer says so.
    pub clip_planes: [f32; 32],
    pub stencil_reference: u32,
    pub sample_mask: Option<u32>,
    pub min_samples: u32,
    pub colours: Vec<Option<Rc<Surface>>>,
    pub depth_surface: Option<Rc<Surface>>,
    pub framebuffers: HashMap<Vec<u64>, Name>,
    /// The program in use; its type is a matter of the drawing code.
    pub program: Option<Rc<dyn std::any::Any>>,
    /// The last drawing was of points.
    pub points: bool,
    pub vertex_buffers: Vec<VertexBuffer>,
    pub index_buffer: Option<(Rc<Resource>, u32, u32)>,
    pub stream_targets: Vec<Option<Rc<StreamTarget>>>,
    /// The running transform feedback: object, program, primitive.
    pub feedback: Option<(Name, u32, u32)>,
    pub running: Vec<u32>,
    pub condition: Option<Condition>,
}

#[derive(Default)]
pub struct Context {
    /// Resources that the guest's kernel lets this program use.
    pub attached: HashSet<u32>,
    pub current: u32,
    pub subs: HashMap<u32, Sub>,
    /// How often the graphics card got stuck with its work.
    pub strikes: u32,
}

impl Sub {
    /// The shader before the fragments: its output is what is drawn.
    pub fn last_shader(&self) -> Option<&Rc<ShaderObject>> {
        self.stages[2].shader.as_ref().or(self.stages[0].shader.as_ref())
    }
}
