//! Mesa's intermediate shader language (TGSI), as text, to GLSL.
//!
//! TGSI registers have no type, so they are bits (`uvec4`) here too, and every instruction reads
//! them as what it needs. Stages meet by the names of their outputs and inputs.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// Samplers and uniform blocks per shader; decides the binding numbers of every stage.
pub const MAX_SAMPLERS: u32 = 16;
pub const MAX_BLOCKS: u32 = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    Vertex = 0,
    Fragment = 1,
    Geometry = 2,
}

impl Stage {
    fn letter(self) -> char {
        ['V', 'F', 'G'][self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum File {
    In,
    Out,
    Temp,
    Const,
    Imm,
    Addr,
    Sv,
    Samp,
}

#[derive(Debug, Clone, PartialEq)]
struct Index {
    base: i32,
    /// GLSL expression that is added to `base`.
    relative: Option<String>,
}

#[derive(Debug, Clone)]
struct Reg {
    file: File,
    block: i32,
    /// Which corner, for inputs of geometry shaders.
    vertex: Option<Index>,
    index: Index,
    swizzle: String,
    negate: bool,
    absolute: bool,
}

#[derive(Debug, Clone)]
struct Decl {
    first: i32,
    last: i32,
    mask: String,
    semantic: String,
    number: u32,
    modifiers: Vec<String>,
}

#[derive(Debug, Clone)]
struct Instr {
    op: String,
    saturate: bool,
    args: Vec<String>,
}

/// One value written to a buffer after the vertex shader (transform feedback).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StreamOutput {
    pub register: u32,
    pub start: u32,
    pub count: u32,
    pub buffer: u32,
    /// In 32-bit words.
    pub offset: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct StreamLayout {
    /// In 32-bit words, one per buffer.
    pub strides: [u32; 4],
    pub outputs: Vec<StreamOutput>,
}

/// What the generated code depends on besides the shader itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Variant {
    /// Vertex attributes that arrive as signed / unsigned integers (bit per attribute).
    pub signed_attributes: u32,
    pub unsigned_attributes: u32,
    /// Colour buffers that hold signed / unsigned integers (bit per buffer).
    pub signed_colours: u32,
    pub unsigned_colours: u32,
    pub colours: u32,
    pub dual_source: bool,
    pub flat_colours: bool,
    pub two_sided: bool,
    /// Texture coordinates replaced by the position inside a point.
    pub sprite_coords: u32,
    /// Those positions go down from the last line instead of up from the first one.
    pub sprites_from_last: bool,
    /// Planes that cut something off without the shader's doing (bit per plane).
    pub clip_planes: u32,
    /// Comparison of the alpha test plus one; 0 is off.
    pub alpha_test: u32,
    /// Colours are kept between zero and one, before and after the fragments.
    pub clamp_vertex: bool,
    pub clamp_fragment: bool,
}

#[derive(Debug, Clone)]
pub struct Shader {
    pub stage: Stage,
    properties: BTreeMap<String, String>,
    inputs: Vec<Decl>,
    outputs: Vec<Decl>,
    system: Vec<Decl>,
    temps: Vec<Decl>,
    addresses: i32,
    /// Size of every constant buffer in vectors.
    pub blocks: BTreeMap<u32, u32>,
    /// Sampler number to GLSL type.
    pub samplers: BTreeMap<u32, String>,
    immediates: Vec<[u32; 4]>,
    code: Vec<Instr>,
}

type Res<T> = Result<T, String>;

fn between(text: &str, open: char, close: char) -> Res<(&str, &str)> {
    let start = text.find(open).ok_or_else(|| format!("`{open}` missing in `{text}`"))?;
    let mut depth = 0;
    for (i, c) in text[start..].char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Ok((&text[start + 1..start + i], &text[start + i + 1..]));
            }
        }
    }
    Err(format!("`{close}` missing in `{text}`"))
}

fn number(text: &str) -> Res<i32> {
    text.trim().parse().map_err(|_| format!("`{text}` is not a number"))
}

fn range(text: &str) -> Res<(i32, i32)> {
    match text.split_once("..") {
        Some((a, b)) => Ok((number(a)?, number(b)?)),
        None => number(text).map(|n| (n, n)),
    }
}

/// `text` that may only hold component letters.
fn components(text: &str) -> Res<String> {
    if !text.is_empty() && text.len() <= 4 && text.chars().all(|c| "xyzw".contains(c)) {
        Ok(text.to_string())
    } else {
        Err(format!("`{text}` are not components"))
    }
}

fn index(text: &str) -> Res<Index> {
    let text = text.trim();
    if text.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
        return Ok(Index { base: number(text)?, relative: None });
    }
    let (name, rest) = text.split_once('[').ok_or_else(|| format!("index `{text}`"))?;
    let (n, rest) = rest.split_once(']').ok_or_else(|| format!("index `{text}`"))?;
    let rest = rest.strip_prefix('.').ok_or_else(|| format!("index `{text}`"))?;
    let (component, offset) = rest.split_at(rest.len().min(1));
    let component = components(component)?;
    let base = match offset.trim() {
        "" => 0,
        o => number(o.strip_prefix('+').unwrap_or(o))?,
    };
    let n = number(n)?;
    let relative = match name {
        "ADDR" => format!("A{n}.{component}"),
        "TEMP" => format!("int(T{n}.{component})"),
        _ => return Err(format!("index `{text}`")),
    };
    Ok(Index { base, relative: Some(relative) })
}

fn register(text: &str) -> Res<Reg> {
    let mut text = text.trim();
    let negate = text.starts_with('-');
    text = text.strip_prefix('-').unwrap_or(text);
    let absolute = text.starts_with('|');
    text = text.trim_matches('|');
    let name = text.split('[').next().unwrap_or_default();
    let file = match name {
        "IN" => File::In,
        "OUT" => File::Out,
        "TEMP" => File::Temp,
        "CONST" => File::Const,
        "IMM" => File::Imm,
        "ADDR" => File::Addr,
        "SV" => File::Sv,
        "SAMP" => File::Samp,
        _ => return Err(format!("register `{text}`")),
    };
    let (first, mut rest) = between(text, '[', ']')?;
    let (mut block, mut vertex, mut at) = (0, None, index(first)?);
    if rest.starts_with('[') {
        let (second, after) = between(rest, '[', ']')?;
        if file == File::In {
            vertex = Some(at);
        } else if at.relative.is_some() {
            return Err(format!("`{text}` chooses a buffer while running"));
        } else {
            block = at.base;
        }
        (at, rest) = (index(second)?, after);
    }
    if rest.starts_with('(') {
        rest = between(rest, '(', ')')?.1;
    }
    let swizzle = match rest.strip_prefix('.') {
        Some(s) => components(s)?,
        None => "xyzw".into(),
    };
    Ok(Reg { file, block, vertex, index: at, swizzle, negate, absolute })
}

fn declaration(rest: &str) -> Res<(String, Decl, Vec<String>)> {
    let mut parts = rest.split(',').map(str::trim);
    let head = parts.next().unwrap_or_default();
    let name = head.split('[').next().unwrap_or_default().to_string();
    let (mut dims, mut after) = between(head, '[', ']')?;
    let mut block = None;
    if after.starts_with('[') {
        // Inputs of geometry shaders have empty brackets for the corner.
        block = if dims.is_empty() { None } else { Some(number(dims)?) };
        (dims, after) = between(after, '[', ']')?;
    }
    let (first, last) = range(dims)?;
    if first < 0 || last < first || last > 4096 {
        return Err(format!("declaration `{rest}`"));
    }
    let mask = match after.strip_prefix('.') {
        Some(m) => components(m)?,
        None => "xyzw".into(),
    };
    let words: Vec<String> = parts.map(str::to_string).collect();
    let mut decl =
        Decl { first, last, mask, semantic: String::new(), number: block.unwrap_or(0) as u32, modifiers: Vec::new() };
    if matches!(name.as_str(), "IN" | "OUT" | "SV") {
        for word in &words {
            if word.starts_with("ARRAY(") {
                continue;
            }
            if decl.semantic.is_empty() {
                let (semantic, n) = match word.split_once('[') {
                    Some((s, _)) => (s, number(between(word, '[', ']')?.0)?),
                    None => (word.as_str(), 0),
                };
                if !semantic.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(format!("semantic `{word}`"));
                }
                decl.semantic = semantic.to_string();
                decl.number = n as u32;
            } else {
                decl.modifiers.push(word.clone());
            }
        }
    }
    Ok((name, decl, words))
}

fn immediate(rest: &str) -> Res<[u32; 4]> {
    let kind = rest.split_whitespace().nth(1).unwrap_or("FLT32");
    let (values, _) = between(rest, '{', '}')?;
    let mut bits = [0; 4];
    for (slot, text) in bits.iter_mut().zip(values.split(',').map(str::trim)) {
        let bad = || format!("immediate `{text}`");
        *slot = if let Some(hex) = text.strip_prefix("0x") {
            u32::from_str_radix(hex, 16).map_err(|_| bad())?
        } else if kind == "FLT32" {
            text.parse::<f32>().map_err(|_| bad())?.to_bits()
        } else if text.starts_with('-') {
            text.parse::<i32>().map_err(|_| bad())? as u32
        } else {
            text.parse().map_err(|_| bad())?
        };
    }
    Ok(bits)
}

/// GLSL name of a texture target, how many coordinates it has, and whether it compares depths.
fn target(name: &str) -> Res<(&'static str, usize, bool)> {
    Ok(match name {
        "BUFFER" => ("Buffer", 1, false),
        "1D" => ("1D", 1, false),
        "2D" => ("2D", 2, false),
        "RECT" => ("2DRect", 2, false),
        "3D" => ("3D", 3, false),
        "CUBE" => ("Cube", 3, false),
        "1D_ARRAY" | "1DARRAY" => ("1DArray", 2, false),
        "2D_ARRAY" | "2DARRAY" => ("2DArray", 3, false),
        "CUBE_ARRAY" | "CUBEARRAY" => ("CubeArray", 4, false),
        "SHADOW1D" => ("1DShadow", 1, true),
        "SHADOW2D" => ("2DShadow", 2, true),
        "SHADOWRECT" => ("2DRectShadow", 2, true),
        "SHADOW1D_ARRAY" | "SHADOW1DARRAY" => ("1DArrayShadow", 2, true),
        "SHADOW2D_ARRAY" | "SHADOW2DARRAY" => ("2DArrayShadow", 3, true),
        "SHADOWCUBE" => ("CubeShadow", 3, true),
        "SHADOWCUBE_ARRAY" | "SHADOWCUBEARRAY" => ("CubeArrayShadow", 4, true),
        "2D_MSAA" | "2DMS" => ("2DMS", 2, false),
        "2D_ARRAY_MSAA" | "2DMSARRAY" => ("2DMSArray", 3, false),
        _ => return Err(format!("texture target `{name}`")),
    })
}

impl Shader {
    pub fn parse(text: &str) -> Res<Self> {
        // Everything below takes a letter for a byte.
        if !text.is_ascii() {
            return Err("letters that no shader has".into());
        }
        let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
        let stage = match lines.next() {
            Some("VERT") => Stage::Vertex,
            Some("FRAG") => Stage::Fragment,
            Some("GEOM") => Stage::Geometry,
            other => return Err(format!("shader stage {other:?} is not supported")),
        };
        let mut s = Self {
            stage,
            properties: BTreeMap::new(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            system: Vec::new(),
            temps: Vec::new(),
            addresses: 0,
            blocks: BTreeMap::new(),
            samplers: BTreeMap::new(),
            immediates: Vec::new(),
            code: Vec::new(),
        };
        let mut views: BTreeMap<u32, (String, String)> = BTreeMap::new();
        for line in lines {
            if let Some(rest) = line.strip_prefix("PROPERTY ") {
                if let Some((name, value)) = rest.split_once(' ') {
                    s.properties.insert(name.to_string(), value.trim().to_string());
                }
            } else if let Some(rest) = line.strip_prefix("DCL ") {
                let (name, decl, words) = declaration(rest)?;
                match name.as_str() {
                    "IN" => s.inputs.push(decl),
                    "OUT" => s.outputs.push(decl),
                    "SV" => s.system.push(decl),
                    "TEMP" => s.temps.push(decl),
                    "ADDR" => s.addresses = s.addresses.max(decl.last + 1),
                    "CONST" => {
                        if decl.number >= MAX_BLOCKS {
                            return Err(format!("constant buffer {}", decl.number));
                        }
                        let size = s.blocks.entry(decl.number).or_default();
                        *size = (*size).max(decl.last as u32 + 1);
                    }
                    "SVIEW" => {
                        let word = |n| words.get(n).cloned().unwrap_or_default();
                        for i in decl.first..=decl.last {
                            views.insert(i as u32, (word(0), word(1)));
                        }
                    }
                    "SAMP" => {}
                    _ => return Err(format!("declaration `{line}`")),
                }
            } else if line.starts_with("IMM") {
                s.immediates.push(immediate(line)?);
            } else {
                let line = line.split_once(':').filter(|(n, _)| number(n).is_ok()).map_or(line, |(_, r)| r.trim());
                let line = line.split(" :").next().unwrap_or(line);
                let (op, args) = line.split_once(' ').unwrap_or((line, ""));
                let op = op.replace("_PRECISE", "");
                let (op, saturate) = match op.strip_suffix("_SAT") {
                    Some(op) => (op.to_string(), true),
                    None => (op, false),
                };
                let args = args.split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect();
                s.code.push(Instr { op, saturate, args });
            }
        }
        // The type of a sampler is only known from the instructions that use it.
        for i in &s.code {
            let Some(at) = i.args.iter().position(|a| a.starts_with("SAMP[")) else { continue };
            let sampler = register(&i.args[at])?;
            if !(0..MAX_SAMPLERS as i32).contains(&sampler.index.base) {
                return Err(format!("sampler `{}`", i.args[at]));
            }
            let first = sampler.index.base as u32;
            let (kind, ..) = target(i.args.get(at + 1).map_or("", String::as_str))?;
            // One that is chosen while the shader runs is any of those that follow and are alike.
            let alike = |n: &u32| *n == first || (sampler.index.relative.is_some() && views.contains_key(n) && views.get(n) == views.get(&first));
            for n in (first..MAX_SAMPLERS).take_while(alike) {
                let prefix = match views.get(&n).map(|(_, numbers)| numbers.as_str()) {
                    Some("SINT") => "i",
                    Some("UINT") => "u",
                    _ => "",
                };
                s.samplers.insert(n, format!("{prefix}sampler{kind}"));
            }
        }
        Ok(s)
    }

    /// Whether it cuts off what is on the wrong side of a plane.
    pub fn clips(&self) -> bool {
        self.outputs.iter().any(|d| d.semantic == "CLIPDIST")
    }

    fn property(&self, name: &str) -> &str {
        self.properties.get(name).map_or("", String::as_str)
    }

    /// What a geometry shader makes, as a primitive of OpenGL without strips.
    pub fn makes(&self) -> Option<u32> {
        let kind = self.property("GS_OUTPUT_PRIMITIVE");
        (self.stage == Stage::Geometry).then_some(match kind {
            "POINTS" => 0,
            "LINE_STRIP" | "LINES" => 1,
            _ => 4,
        })
    }

    /// Names that the next stage can read.
    fn written(&self) -> BTreeSet<String> {
        self.outputs.iter().flat_map(|d| (d.first..=d.last).filter_map(move |i| self.output(d, i))).collect()
    }

    /// Name of an output. A geometry shader reads and writes, so its names are different ones.
    fn output(&self, d: &Decl, register: i32) -> Option<String> {
        varying(d, register, if self.stage == Stage::Geometry { 'g' } else { 'v' })
    }

    /// The program's text. Only what `previous`, the shader before this one, has written is read;
    /// vertex shaders do not care. `last` means that the next ones are the fragments.
    pub fn glsl(&self, v: &Variant, previous: &Shader, last: bool, stream: &StreamLayout) -> Res<String> {
        let mut g = Generator { s: self, v, previous, last, stream, out: String::new() };
        g.header()?;
        g.out.push_str("void main() {\n");
        g.start();
        for i in &self.code {
            g.instruction(i).map_err(|e| format!("{e} in `{} {}`", i.op, i.args.join(", ")))?;
        }
        if self.stage != Stage::Geometry {
            g.finish();
        }
        g.out.push_str("}\n");
        if self.stage != Stage::Geometry && self.code.iter().any(|i| i.op == "RET") {
            // An early return still has to hand over the outputs.
            let mut end = Generator { s: self, v, previous, last, stream, out: String::new() };
            end.finish();
            return Ok(g.out.replace("return;\n", &format!("{}return;\n", end.out)));
        }
        Ok(g.out)
    }
}

/// Name of a value passed between stages; `None` for what the fixed parts of the pipeline take.
fn varying(d: &Decl, register: i32, writer: char) -> Option<String> {
    let n = d.number + (register - d.first) as u32;
    match d.semantic.as_str() {
        "GENERIC" | "TEXCOORD" | "COLOR" | "BCOLOR" | "FOG" => Some(format!("{writer}_{}_{n}", d.semantic)),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Type {
    Float,
    Int,
    Uint,
}

struct Generator<'a> {
    s: &'a Shader,
    v: &'a Variant,
    previous: &'a Shader,
    /// What it writes is drawn, not read by another shader.
    last: bool,
    stream: &'a StreamLayout,
    out: String,
}

impl Generator<'_> {
    /// Name of an input that the stage before has written.
    fn input(&self, d: &Decl, register: i32) -> Option<String> {
        varying(d, register, if self.previous.stage == Stage::Geometry { 'g' } else { 'v' })
    }

    /// Corners of what a geometry shader gets.
    fn corners(&self) -> Res<(&'static str, i32)> {
        Ok(match self.s.property("GS_INPUT_PRIMITIVE") {
            "POINTS" => ("points", 1),
            "LINES" | "LINE_STRIP" | "LINE_LOOP" => ("lines", 2),
            "LINES_ADJACENCY" | "LINE_STRIP_ADJACENCY" => ("lines_adjacency", 4),
            "TRIANGLES" | "TRIANGLE_STRIP" | "TRIANGLE_FAN" => ("triangles", 3),
            "TRIANGLES_ADJACENCY" | "TRIANGLE_STRIP_ADJACENCY" => ("triangles_adjacency", 6),
            other => return Err(format!("geometry of `{other}`")),
        })
    }

    fn header(&mut self) -> Res<()> {
        let s = self.s;
        let corners = if s.stage == Stage::Geometry { Some(self.corners()?) } else { None };
        let inputs: Vec<(&Decl, Option<String>)> =
            s.inputs.iter().flat_map(|d| (d.first..=d.last).map(move |i| (d, i))).map(|(d, i)| (d, self.input(d, i))).collect();
        let colours = self.colours();
        let o = &mut self.out;
        o.push_str("#version 450 core\n");
        for (&n, &size) in &s.blocks {
            // Uniforms of both stages share their names, so each has its own.
            let binding = s.stage as u32 * MAX_BLOCKS + n;
            let stage = s.stage.letter();
            _ = writeln!(o, "layout(std140, binding = {binding}) uniform {stage}Block{n} {{ uvec4 {stage}C{n}[{size}]; }};");
        }
        for (&n, kind) in &s.samplers {
            let binding = s.stage as u32 * MAX_SAMPLERS + n;
            let stage = s.stage.letter();
            _ = writeln!(o, "layout(binding = {binding}) uniform {kind} {stage}S{n};");
        }
        for (n, i) in s.immediates.iter().enumerate() {
            _ = writeln!(o, "const uvec4 I{n} = uvec4({}u, {}u, {}u, {}u);", i[0], i[1], i[2], i[3]);
        }
        let mut seen = BTreeSet::new();
        if s.stage == Stage::Vertex {
            for d in &s.inputs {
                for i in d.first..=d.last {
                    let kind = match () {
                        _ if self.v.signed_attributes >> i & 1 == 1 => "ivec4",
                        _ if self.v.unsigned_attributes >> i & 1 == 1 => "uvec4",
                        _ => "vec4",
                    };
                    _ = writeln!(o, "layout(location = {i}) in {kind} a_{i};");
                }
            }
        }
        if let Some((from, count)) = corners {
            let vertices = s.property("GS_MAX_OUTPUT_VERTICES").parse::<u32>().unwrap_or(0).min(1024);
            let times = s.property("GS_INVOCATIONS").parse::<u32>().unwrap_or(1).clamp(1, 32);
            let to = match s.makes() {
                Some(0) => "points",
                Some(1) => "line_strip",
                _ => "triangle_strip",
            };
            _ = writeln!(o, "layout({from}, invocations = {times}) in;\nlayout({to}, max_vertices = {vertices}) out;");
            let written = self.previous.written();
            for name in inputs.iter().filter_map(|(_, name)| name.as_ref()) {
                if seen.insert(name.clone()) {
                    _ = match written.contains(name) {
                        true => writeln!(o, "in vec4 {name}[];"),
                        false => writeln!(o, "const vec4 {name}[{count}] = vec4[]({});", vec!["vec4(0.0, 0.0, 0.0, 1.0)"; count as usize].join(", ")),
                    };
                }
            }
        }
        if s.stage != Stage::Fragment {
            for d in &s.outputs {
                if d.semantic == "POSITION" && d.modifiers.iter().any(|m| m == "INVARIANT") {
                    o.push_str("invariant gl_Position;\n");
                }
                for name in (d.first..=d.last).filter_map(|i| s.output(d, i)) {
                    if seen.insert(name.clone()) {
                        _ = writeln!(o, "out vec4 {name};");
                    }
                }
            }
            if self.last && self.v.clip_planes != 0 {
                o.push_str("layout(location = 1) uniform vec4 clip_planes[8];\n");
            }
            let stream = self.stream;
            for (n, so) in stream.outputs.iter().enumerate() {
                let (b, at, stride) = (so.buffer, so.offset * 4, stream.strides[so.buffer as usize & 3] * 4);
                let kind = ["float", "vec2", "vec3", "vec4"][(so.count.clamp(1, 4) - 1) as usize];
                _ = writeln!(o, "layout(xfb_buffer = {b}, xfb_offset = {at}, xfb_stride = {stride}) out {kind} x_{n};");
            }
        } else {
            let written = self.previous.written();
            for (d, name) in inputs {
                let has = |m: &str| d.modifiers.iter().any(|x| x == m);
                let colour = matches!(d.semantic.as_str(), "COLOR" | "BCOLOR");
                let how = match () {
                    _ if has("CONSTANT") || (colour && self.v.flat_colours && !has("PERSPECTIVE")) => "flat",
                    _ if has("LINEAR") => "noperspective",
                    _ => "smooth",
                };
                let place = if has("CENTROID") {
                    "centroid "
                } else if has("SAMPLE") {
                    "sample "
                } else {
                    ""
                };
                let place = if how == "flat" { "" } else { place };
                if let Some(name) = name.filter(|name| seen.insert(name.clone())) {
                    if written.contains(&name) {
                        _ = writeln!(o, "{how} {place}in vec4 {name};");
                    } else {
                        _ = writeln!(o, "const vec4 {name} = vec4(0.0, 0.0, 0.0, 1.0);");
                    }
                    let back = name.replace("COLOR", "BCOLOR");
                    if self.v.two_sided && d.semantic == "COLOR" && written.contains(&back) {
                        _ = writeln!(o, "{how} {place}in vec4 {back};");
                    }
                }
            }
            for n in 0..colours {
                let kind = match () {
                    _ if self.v.signed_colours >> n & 1 == 1 => "ivec4",
                    _ if self.v.unsigned_colours >> n & 1 == 1 => "uvec4",
                    _ => "vec4",
                };
                let place = if self.v.dual_source { format!("0, index = {n}") } else { n.to_string() };
                _ = writeln!(o, "layout(location = {place}) out {kind} f_{n};");
            }
            if self.v.alpha_test > 0 {
                o.push_str("layout(location = 0) uniform float alpha_reference;\n");
            }
        }
        Ok(())
    }

    /// How many colours the fragment shader hands over.
    fn colours(&self) -> u32 {
        if self.v.dual_source {
            return 2;
        }
        let all = self.s.property("FS_COLOR0_WRITES_ALL_CBUFS") == "1";
        let written = self.s.outputs.iter().filter(|d| d.semantic == "COLOR");
        let written = written.map(|d| d.number + (d.last - d.first) as u32 + 1).max().unwrap_or(0);
        if all { self.v.colours.max(written) } else { written }.min(8)
    }

    fn count(list: &[Decl]) -> i32 {
        list.iter().map(|d| d.last + 1).max().unwrap_or(0)
    }

    fn start(&mut self) {
        let s = self.s;
        let arrays: Vec<bool> = s.temps.iter().map(|d| self.temp_array(d)).collect();
        let o = &mut self.out;
        for (d, array) in s.temps.iter().zip(arrays) {
            if array {
                _ = writeln!(o, "uvec4 TA{}[{}];", d.first, d.last - d.first + 1);
            } else {
                for i in d.first..=d.last {
                    _ = writeln!(o, "uvec4 T{i} = uvec4(0u);");
                }
            }
        }
        for i in 0..s.addresses {
            _ = writeln!(o, "ivec4 A{i} = ivec4(0);");
        }
        let outputs = Self::count(&s.outputs);
        if outputs > 0 {
            _ = writeln!(o, "uvec4 O[{outputs}];");
            for i in 0..outputs {
                _ = writeln!(o, "O[{i}] = uvec4(0u);");
            }
        }
        if s.stage != Stage::Fragment {
            return;
        }
        let written = self.previous.written();
        let sprite_coord = "vec4(sprite_coord, 0.0, 1.0)";
        let pcoord = s.inputs.iter().any(|d| d.semantic == "PCOORD");
        if self.v.sprite_coords != 0 || pcoord {
            // Which way they go is measured: Intel's drivers look at OpenGL's switches for it only
            // when they start to use a program, and turn it around with what is up.
            let sign = if self.v.sprites_from_last { ">" } else { "<" };
            _ = writeln!(o, "vec2 sprite_coord = gl_PointCoord;");
            _ = writeln!(o, "if (dFdy(gl_PointCoord.y) * dFdy(gl_FragCoord.y) {sign} 0.0) sprite_coord.y = 1.0 - sprite_coord.y;");
        }
        for d in &s.inputs {
            for i in d.first..=d.last {
                let name = varying(d, i, if self.previous.stage == Stage::Geometry { 'g' } else { 'v' });
                let sprite = matches!(d.semantic.as_str(), "TEXCOORD" | "GENERIC")
                    && self.v.sprite_coords >> (d.number + (i - d.first) as u32).min(31) & 1 == 1;
                let half = if s.property("FS_COORD_PIXEL_CENTER") == "INTEGER" { "0.5" } else { "0.0" };
                let value = match (d.semantic.as_str(), name) {
                    ("PCOORD", _) => sprite_coord.into(),
                    _ if sprite => sprite_coord.into(),
                    ("POSITION", _) => format!("(gl_FragCoord - vec4({half}, {half}, 0.0, 0.0))"),
                    ("FACE", _) => "vec4(gl_FrontFacing ? 1.0 : -1.0, 0.0, 0.0, 1.0)".into(),
                    ("PRIMID", _) => "intBitsToFloat(ivec4(gl_PrimitiveID))".into(),
                    ("LAYER", _) => "intBitsToFloat(ivec4(gl_Layer))".into(),
                    ("COLOR", Some(name)) if self.v.two_sided && written.contains(&name.replace("COLOR", "BCOLOR")) => {
                        format!("(gl_FrontFacing ? {name} : {})", name.replace("COLOR", "BCOLOR"))
                    }
                    (_, Some(name)) => name,
                    _ => "vec4(0.0, 0.0, 0.0, 1.0)".into(),
                };
                _ = writeln!(o, "vec4 N{i} = {value};");
            }
        }
    }

    /// Hand the outputs over to the fixed parts of the pipeline and the next stage.
    fn finish(&mut self) {
        let s = self.s;
        let all = s.property("FS_COLOR0_WRITES_ALL_CBUFS") == "1" && !self.v.dual_source;
        let colours = self.colours();
        let o = &mut self.out;
        for d in &s.outputs {
            for i in d.first..=d.last {
                let value = format!("uintBitsToFloat(O[{i}])");
                let n = d.number + (i - d.first) as u32;
                match (s.stage, d.semantic.as_str()) {
                    (Stage::Vertex | Stage::Geometry, "POSITION") => _ = writeln!(o, "gl_Position = {value};"),
                    (Stage::Vertex | Stage::Geometry, "PSIZE") => _ = writeln!(o, "gl_PointSize = {value}.x;"),
                    (Stage::Geometry, "PRIMID") => _ = writeln!(o, "gl_PrimitiveID = int(O[{i}].x);"),
                    (Stage::Geometry, "LAYER") => _ = writeln!(o, "gl_Layer = int(O[{i}].x);"),
                    (Stage::Vertex | Stage::Geometry, "CLIPDIST") => {
                        for (c, letter) in d.mask.chars().enumerate() {
                            _ = writeln!(o, "gl_ClipDistance[{}] = {value}.{letter};", n as usize * 4 + c);
                        }
                    }
                    (Stage::Vertex | Stage::Geometry, _) => {
                        if let Some(name) = s.output(d, i) {
                            let clamp = self.v.clamp_vertex && self.last && d.semantic.ends_with("COLOR");
                            let value = if clamp { format!("clamp({value}, 0.0, 1.0)") } else { value };
                            _ = writeln!(o, "{name}.{0} = {value}.{0};", d.mask);
                        }
                    }
                    (Stage::Fragment, "COLOR") => {
                        let value = if self.v.clamp_fragment { format!("clamp({value}, 0.0, 1.0)") } else { value };
                        if n == 0 && self.v.alpha_test > 0 {
                            let test = match self.v.alpha_test - 1 {
                                0 => "false".into(),
                                7 => "true".into(),
                                f => format!("{value}.w {} alpha_reference", ["", "<", "==", "<=", ">", "!=", ">="][f as usize % 7]),
                            };
                            _ = writeln!(o, "if (!({test})) discard;");
                        }
                        for to in if all && n == 0 { 0..colours } else { n..(n + 1).min(colours) } {
                            _ = match () {
                                _ if self.v.signed_colours >> to & 1 == 1 => writeln!(o, "f_{to} = ivec4(O[{i}]);"),
                                _ if self.v.unsigned_colours >> to & 1 == 1 => writeln!(o, "f_{to} = O[{i}];"),
                                _ => writeln!(o, "f_{to} = {value};"),
                            };
                        }
                    }
                    (Stage::Fragment, "POSITION") => _ = writeln!(o, "gl_FragDepth = {value}.z;"),
                    (Stage::Fragment, "SAMPLEMASK") => _ = writeln!(o, "gl_SampleMask[0] = int(O[{i}].x);"),
                    _ => {}
                }
            }
        }
        if s.stage != Stage::Fragment && self.last {
            let find = |name: &str| s.outputs.iter().find(|d| d.semantic == name);
            if let Some(d) = find("CLIPVERTEX").or_else(|| find("POSITION")) {
                for i in (0..8).filter(|i| self.v.clip_planes >> i & 1 == 1) {
                    _ = writeln!(o, "gl_ClipDistance[{i}] = dot(clip_planes[{i}], uintBitsToFloat(O[{}]));", d.first);
                }
            }
        }
        for (n, so) in self.stream.outputs.iter().enumerate() {
            if so.register as i32 >= Self::count(&s.outputs) {
                continue;
            }
            let start = so.start.min(3) as usize;
            let letters = &"xyzw"[start..(start + so.count.clamp(1, 4) as usize).min(4)];
            _ = writeln!(o, "x_{n} = uintBitsToFloat(O[{}]).{letters};", so.register);
        }
    }

    /// Registers that are addressed while the shader runs have to be an array.
    fn temp_array(&self, d: &Decl) -> bool {
        d.last > d.first
            && self.s.code.iter().flat_map(|i| &i.args).any(|a| {
                a.contains("TEMP[ADDR") && register(a).is_ok_and(|r| (d.first..=d.last).contains(&r.index.base))
            })
    }

    /// Input `i`, of the corner that `r` names if it is one of a geometry shader.
    fn read(&self, r: &Reg, i: i32) -> Res<(String, Type)> {
        let name = match self.s.stage {
            Stage::Fragment => format!("N{i}"),
            Stage::Vertex if self.v.signed_attributes >> i & 1 == 1 => return Ok((format!("a_{i}"), Type::Int)),
            Stage::Vertex if self.v.unsigned_attributes >> i & 1 == 1 => return Ok((format!("a_{i}"), Type::Uint)),
            Stage::Vertex => format!("a_{i}"),
            Stage::Geometry => {
                let d = self.s.inputs.iter().find(|d| (d.first..=d.last).contains(&i)).ok_or("undeclared input")?;
                if d.semantic == "PRIMID" {
                    return Ok(("ivec4(gl_PrimitiveIDIn)".into(), Type::Int));
                }
                let last = self.corners()?.1 - 1;
                let corner = match r.vertex.as_ref().ok_or("an input without a corner")? {
                    Index { base, relative: None } => base.clamp(&0, &last).to_string(),
                    Index { base, relative: Some(extra) } => format!("clamp({extra} + {base}, 0, {last})"),
                };
                match (d.semantic.as_str(), self.input(d, i)) {
                    ("POSITION", _) => format!("gl_in[{corner}].gl_Position"),
                    ("PSIZE", _) => format!("vec4(gl_in[{corner}].gl_PointSize)"),
                    ("CLIPDIST", _) => {
                        let from = (d.number as i32 + i - d.first) * 4;
                        let all: Vec<_> = (from..from + 4).map(|n| format!("gl_in[{corner}].gl_ClipDistance[{n}]")).collect();
                        format!("vec4({})", all.join(", "))
                    }
                    (_, Some(name)) => format!("{name}[{corner}]"),
                    (other, None) => return Err(format!("input {other}")),
                }
            }
        };
        Ok((name, Type::Float))
    }

    /// The register's bits and the type they come in.
    fn place(&self, r: &Reg) -> Res<(String, Type)> {
        let at = |base: i32| match &r.index.relative {
            Some(extra) => format!("{extra} + {base}"),
            None => base.to_string(),
        };
        let i = r.index.base;
        let within = |count: i32| if (0..count).contains(&i) || r.index.relative.is_some() { Ok(()) } else { Err("register out of range") };
        Ok(match r.file {
            File::Temp => {
                let d = self.s.temps.iter().find(|d| (d.first..=d.last).contains(&i)).ok_or("undeclared register")?;
                if self.temp_array(d) {
                    (format!("TA{}[{}]", d.first, at(i - d.first)), Type::Uint)
                } else if r.index.relative.is_some() {
                    return Err("relative register".into());
                } else {
                    (format!("T{i}"), Type::Uint)
                }
            }
            File::Out => {
                within(Self::count(&self.s.outputs))?;
                (format!("O[{}]", at(i)), Type::Uint)
            }
            File::Const => {
                let size = *self.s.blocks.get(&(r.block as u32)).ok_or("undeclared constants")? as i32;
                within(size)?;
                let place = match r.index.relative {
                    // Reading past the end must not leave the buffer.
                    Some(_) => format!("clamp({}, 0, {})", at(i), size - 1),
                    None => at(i),
                };
                (format!("{}C{}[{place}]", self.s.stage.letter(), r.block), Type::Uint)
            }
            File::Imm => {
                within(self.s.immediates.len() as i32)?;
                (format!("I{i}"), Type::Uint)
            }
            File::Addr => {
                within(self.s.addresses)?;
                (format!("A{i}"), Type::Int)
            }
            File::In => {
                within(Self::count(&self.s.inputs))?;
                let Some(extra) = &r.index.relative else { return self.read(r, i) };
                // The inputs that belong together, as an array to choose from.
                let d = self.s.inputs.iter().find(|d| (d.first..=d.last).contains(&i)).ok_or("undeclared input")?;
                let list = (d.first..=d.last).map(|i| self.read(r, i)).collect::<Res<Vec<_>>>()?;
                let kind = list[0].1;
                if list.iter().any(|(_, k)| *k != kind) {
                    return Err("inputs of different kinds".into());
                }
                let vector = match kind {
                    Type::Float => "vec4",
                    Type::Int => "ivec4",
                    Type::Uint => "uvec4",
                };
                let names: Vec<_> = list.into_iter().map(|(name, _)| name).collect();
                (format!("{vector}[]({})[clamp({extra} + {}, 0, {})]", names.join(", "), i - d.first, d.last - d.first), kind)
            }
            File::Sv => {
                let d = self.s.system.iter().find(|d| (d.first..=d.last).contains(&i)).ok_or("undeclared value")?;
                match d.semantic.as_str() {
                    "VERTEXID" => ("ivec4(gl_VertexID)".into(), Type::Int),
                    "PRIMID" if self.s.stage == Stage::Geometry => ("ivec4(gl_PrimitiveIDIn)".into(), Type::Int),
                    "PRIMID" => ("ivec4(gl_PrimitiveID)".into(), Type::Int),
                    "INVOCATIONID" => ("ivec4(gl_InvocationID)".into(), Type::Int),
                    "INSTANCEID" => ("ivec4(gl_InstanceID)".into(), Type::Int),
                    "FACE" => ("ivec4(gl_FrontFacing ? -1 : 0)".into(), Type::Int),
                    "POSITION" => ("gl_FragCoord".into(), Type::Float),
                    "SAMPLEID" => ("ivec4(gl_SampleID)".into(), Type::Int),
                    "SAMPLEPOS" => ("vec4(gl_SamplePosition, 0.0, 0.0)".into(), Type::Float),
                    "SAMPLEMASK" => ("ivec4(gl_SampleMaskIn[0])".into(), Type::Int),
                    "HELPER_INVOCATION" => ("ivec4(gl_HelperInvocation ? -1 : 0)".into(), Type::Int),
                    other => return Err(format!("system value {other}")),
                }
            }
            File::Samp => return Err("sampler as a value".into()),
        })
    }

    /// Four components of argument `n`, as `want`.
    fn arg(&self, i: &Instr, n: usize, want: Type) -> Res<String> {
        let r = register(i.args.get(n).ok_or("argument missing")?)?;
        let (place, have) = self.place(&r)?;
        let swizzle = match r.swizzle.len() {
            1 => r.swizzle.repeat(4),
            4 => r.swizzle.clone(),
            _ => return Err("components".into()),
        };
        let mut e = if swizzle == "xyzw" { place } else { format!("{place}.{swizzle}") };
        e = match (have, want) {
            (Type::Uint, Type::Float) => format!("uintBitsToFloat({e})"),
            (Type::Int, Type::Float) => format!("intBitsToFloat({e})"),
            (Type::Float, Type::Uint) => format!("floatBitsToUint({e})"),
            (Type::Float, Type::Int) => format!("floatBitsToInt({e})"),
            (Type::Uint, Type::Int) => format!("ivec4({e})"),
            (Type::Int, Type::Uint) => format!("uvec4({e})"),
            _ => e,
        };
        if r.absolute {
            e = format!("abs({e})");
        }
        if r.negate {
            e = match want {
                Type::Uint => format!("uvec4(-ivec4({e}))"),
                _ => format!("(-{e})"),
            };
        }
        Ok(e)
    }

    /// Store four components of type `have` into the first argument.
    fn store(&mut self, i: &Instr, value: &str, have: Type) -> Res<()> {
        let mut to = register(i.args.first().ok_or("destination missing")?)?;
        // The letters say which components are written, each from its own position.
        let mask = std::mem::replace(&mut to.swizzle, "xyzw".into());
        let (place, kind) = self.place(&to)?;
        if !matches!(to.file, File::Temp | File::Out | File::Addr) {
            return Err("destination".into());
        }
        let value = if i.saturate { format!("clamp({value}, 0.0, 1.0)") } else { value.to_string() };
        let value = match (have, kind) {
            (Type::Float, Type::Int) => format!("floatBitsToInt({value})"),
            (Type::Float, _) => format!("floatBitsToUint({value})"),
            (Type::Int, Type::Uint) => format!("uvec4({value})"),
            (Type::Uint, Type::Int) => format!("ivec4({value})"),
            _ => value,
        };
        _ = if mask == "xyzw" {
            writeln!(self.out, "{place} = {value};")
        } else {
            writeln!(self.out, "{place}.{mask} = ({value}).{mask};")
        };
        Ok(())
    }

    fn instruction(&mut self, i: &Instr) -> Res<()> {
        use Type::{Float, Int, Uint};
        let f = |n| self.arg(i, n, Float);
        let s = |n| self.arg(i, n, Int);
        let u = |n| self.arg(i, n, Uint);
        // All ones or zero, as integers want their truth.
        let truth = |c: String| format!("(uvec4({c}) * 0xffffffffu)");
        let (value, kind) = match i.op.as_str() {
            "NOP" => return Ok(()),
            "MOV" => {
                let from = register(i.args.get(1).ok_or("argument missing")?)?;
                if from.negate || from.absolute || i.saturate { (f(1)?, Float) } else { (u(1)?, Uint) }
            }
            "ADD" => (format!("({} + {})", f(1)?, f(2)?), Float),
            "MUL" => (format!("({} * {})", f(1)?, f(2)?), Float),
            "DIV" => (format!("({} / {})", f(1)?, f(2)?), Float),
            "MAD" | "FMA" => (format!("({} * {} + {})", f(1)?, f(2)?, f(3)?), Float),
            "LRP" => (format!("mix({2}, {1}, {0})", f(1)?, f(2)?, f(3)?), Float),
            "MIN" => (format!("min({}, {})", f(1)?, f(2)?), Float),
            "MAX" => (format!("max({}, {})", f(1)?, f(2)?), Float),
            "DP2" => (format!("vec4(dot({}.xy, {}.xy))", f(1)?, f(2)?), Float),
            "DP3" => (format!("vec4(dot({}.xyz, {}.xyz))", f(1)?, f(2)?), Float),
            "DP4" => (format!("vec4(dot({}, {}))", f(1)?, f(2)?), Float),
            "FRC" => (format!("fract({})", f(1)?), Float),
            "FLR" => (format!("floor({})", f(1)?), Float),
            "CEIL" => (format!("ceil({})", f(1)?), Float),
            "TRUNC" => (format!("trunc({})", f(1)?), Float),
            "ROUND" => (format!("roundEven({})", f(1)?), Float),
            "SSG" => (format!("sign({})", f(1)?), Float),
            "SQRT" => (format!("sqrt({})", f(1)?), Float),
            "RCP" => (format!("(1.0 / {}).xxxx", f(1)?), Float),
            "RSQ" => (format!("inversesqrt({}).xxxx", f(1)?), Float),
            "EX2" => (format!("exp2({}).xxxx", f(1)?), Float),
            "LG2" => (format!("log2({}).xxxx", f(1)?), Float),
            "SIN" => (format!("sin({}).xxxx", f(1)?), Float),
            "COS" => (format!("cos({}).xxxx", f(1)?), Float),
            "POW" => (format!("pow({}, {}).xxxx", f(1)?, f(2)?), Float),
            "DDX" => (format!("dFdx({})", f(1)?), Float),
            "DDY" => (format!("dFdy({})", f(1)?), Float),
            "DDX_FINE" => (format!("dFdxFine({})", f(1)?), Float),
            "DDY_FINE" => (format!("dFdyFine({})", f(1)?), Float),
            "CMP" => (format!("mix({2}, {1}, lessThan({0}, vec4(0.0)))", f(1)?, f(2)?, f(3)?), Float),
            "SLT" => (format!("vec4(lessThan({}, {}))", f(1)?, f(2)?), Float),
            "SGE" => (format!("vec4(greaterThanEqual({}, {}))", f(1)?, f(2)?), Float),
            "SGT" => (format!("vec4(greaterThan({}, {}))", f(1)?, f(2)?), Float),
            "SLE" => (format!("vec4(lessThanEqual({}, {}))", f(1)?, f(2)?), Float),
            "SEQ" => (format!("vec4(equal({}, {}))", f(1)?, f(2)?), Float),
            "SNE" => (format!("vec4(notEqual({}, {}))", f(1)?, f(2)?), Float),
            "FSLT" => (truth(format!("lessThan({}, {})", f(1)?, f(2)?)), Uint),
            "FSGE" => (truth(format!("greaterThanEqual({}, {})", f(1)?, f(2)?)), Uint),
            "FSEQ" => (truth(format!("equal({}, {})", f(1)?, f(2)?)), Uint),
            "FSNE" => (truth(format!("notEqual({}, {})", f(1)?, f(2)?)), Uint),
            "ISLT" => (truth(format!("lessThan({}, {})", s(1)?, s(2)?)), Uint),
            "ISGE" => (truth(format!("greaterThanEqual({}, {})", s(1)?, s(2)?)), Uint),
            "USLT" => (truth(format!("lessThan({}, {})", u(1)?, u(2)?)), Uint),
            "USGE" => (truth(format!("greaterThanEqual({}, {})", u(1)?, u(2)?)), Uint),
            "USEQ" => (truth(format!("equal({}, {})", u(1)?, u(2)?)), Uint),
            "USNE" => (truth(format!("notEqual({}, {})", u(1)?, u(2)?)), Uint),
            "UCMP" => {
                // Not with `mix`: Intel's drivers for Windows make zero of it for two constant integers.
                let first = truth(format!("notEqual({}, uvec4(0u))", u(1)?));
                (format!("(({1} & {0}) | ({2} & ~{0}))", first, u(2)?, u(3)?), Uint)
            }
            "F2I" => (format!("ivec4({})", f(1)?), Int),
            "F2U" => (format!("uvec4({})", f(1)?), Uint),
            "I2F" => (format!("vec4({})", s(1)?), Float),
            "U2F" => (format!("vec4({})", u(1)?), Float),
            "IABS" => (format!("abs({})", s(1)?), Int),
            "INEG" => (format!("(-{})", s(1)?), Int),
            "ISSG" => (format!("sign({})", s(1)?), Int),
            "IMIN" => (format!("min({}, {})", s(1)?, s(2)?), Int),
            "IMAX" => (format!("max({}, {})", s(1)?, s(2)?), Int),
            "UMIN" => (format!("min({}, {})", u(1)?, u(2)?), Uint),
            "UMAX" => (format!("max({}, {})", u(1)?, u(2)?), Uint),
            "UADD" => (format!("({} + {})", u(1)?, u(2)?), Uint),
            "UMUL" => (format!("({} * {})", u(1)?, u(2)?), Uint),
            "UMAD" => (format!("({} * {} + {})", u(1)?, u(2)?, u(3)?), Uint),
            "IDIV" => (format!("({} / {})", s(1)?, s(2)?), Int),
            "UDIV" => (format!("({} / {})", u(1)?, u(2)?), Uint),
            "MOD" => (format!("({} % {})", s(1)?, s(2)?), Int),
            "UMOD" => (format!("({} % {})", u(1)?, u(2)?), Uint),
            "NOT" => (format!("(~{})", u(1)?), Uint),
            "AND" => (format!("({} & {})", u(1)?, u(2)?), Uint),
            "OR" => (format!("({} | {})", u(1)?, u(2)?), Uint),
            "XOR" => (format!("({} ^ {})", u(1)?, u(2)?), Uint),
            "SHL" => (format!("({} << ({} & 31u))", u(1)?, u(2)?), Uint),
            "USHR" => (format!("({} >> ({} & 31u))", u(1)?, u(2)?), Uint),
            "ISHR" => (format!("({} >> ({} & 31u))", s(1)?, u(2)?), Int),
            "LSB" => (format!("findLSB({})", u(1)?), Int),
            "IMSB" => (format!("findMSB({})", s(1)?), Int),
            "UMSB" => (format!("findMSB({})", u(1)?), Int),
            "POPC" => (format!("bitCount({})", u(1)?), Int),
            "BREV" => (format!("bitfieldReverse({})", u(1)?), Uint),
            "PK2H" => (format!("uvec4(packHalf2x16({}.xy))", f(1)?), Uint),
            "UP2H" => (format!("unpackHalf2x16({}.x).xyxy", u(1)?), Float),
            "IMUL_HI" | "UMUL_HI" => {
                let (call, kind, vector) = if i.op == "UMUL_HI" { ("umulExtended", Uint, "uvec4") } else { ("imulExtended", Int, "ivec4") };
                let (a, b) = (self.arg(i, 1, kind)?, self.arg(i, 2, kind)?);
                _ = writeln!(self.out, "{{ {vector} high; {vector} low; {call}({a}, {b}, high, low);");
                self.store(i, "high", kind)?;
                self.out.push_str("}\n");
                return Ok(());
            }
            "IBFE" | "UBFE" | "BFI" => {
                let mut parts = Vec::new();
                for c in "xyzw".chars() {
                    parts.push(match i.op.as_str() {
                        "IBFE" => format!("uint(bitfieldExtract({0}.{c}, int({1}.{c} & 31u), int({2}.{c} & 31u)))", s(1)?, u(2)?, u(3)?),
                        "UBFE" => format!("bitfieldExtract({0}.{c}, int({1}.{c} & 31u), int({2}.{c} & 31u))", u(1)?, u(2)?, u(3)?),
                        "BFI" => {
                            let (base, insert, at, bits) = (u(1)?, u(2)?, s(3)?, s(4)?);
                            format!("bitfieldInsert({base}.{c}, {insert}.{c}, {at}.{c} & 31, {bits}.{c} & 63)")
                        }
                        _ => return Err("instruction".into()),
                    });
                }
                (format!("uvec4({})", parts.join(", ")), Uint)
            }
            "ARL" => (format!("ivec4(floor({}))", f(1)?), Int),
            "ARR" => (format!("ivec4(roundEven({}))", f(1)?), Int),
            "UARL" => (s(1)?, Int),
            "INTERP_CENTROID" | "INTERP_SAMPLE" | "INTERP_OFFSET" => {
                let from = register(i.args.get(1).ok_or("argument missing")?)?;
                let d = self.s.inputs.iter().find(|d| (d.first..=d.last).contains(&from.index.base));
                let name = d.and_then(|d| self.input(d, from.index.base)).ok_or("input")?;
                let call = match i.op.as_str() {
                    "INTERP_CENTROID" => format!("interpolateAtCentroid({name})"),
                    "INTERP_SAMPLE" => format!("interpolateAtSample({name}, {}.x)", s(2)?),
                    _ => format!("interpolateAtOffset({name}, {}.xy)", f(2)?),
                };
                (format!("{call}.{}", from.swizzle), Float)
            }
            "EMIT" => {
                self.finish();
                self.out.push_str("EmitVertex();\n");
                return Ok(());
            }
            "ENDPRIM" => {
                self.out.push_str("EndPrimitive();\n");
                return Ok(());
            }
            "KILL" => {
                self.out.push_str("discard;\n");
                return Ok(());
            }
            "KILL_IF" => {
                let line = format!("if (any(lessThan({}, vec4(0.0)))) discard;\n", self.arg(i, 0, Float)?);
                self.out.push_str(&line);
                return Ok(());
            }
            "IF" | "UIF" => {
                let test = match i.op.as_str() {
                    "IF" => format!("{}.x != 0.0", self.arg(i, 0, Float)?),
                    _ => format!("{}.x != 0u", self.arg(i, 0, Uint)?),
                };
                _ = writeln!(self.out, "if ({test}) {{");
                return Ok(());
            }
            "ELSE" => {
                self.out.push_str("} else {\n");
                return Ok(());
            }
            "ENDIF" | "ENDLOOP" => {
                self.out.push_str("}\n");
                return Ok(());
            }
            "BGNLOOP" => {
                self.out.push_str("while (true) {\n");
                return Ok(());
            }
            "BRK" => {
                self.out.push_str("break;\n");
                return Ok(());
            }
            "CONT" => {
                self.out.push_str("continue;\n");
                return Ok(());
            }
            "RET" => {
                self.out.push_str("return;\n");
                return Ok(());
            }
            "END" => return Ok(()),
            _ if i.args.iter().any(|a| a.starts_with("SAMP[")) => self.texture(i)?,
            _ => return Err("instruction".into()),
        };
        self.store(i, &value, kind)
    }

    fn texture(&self, i: &Instr) -> Res<(String, Type)> {
        let at = i.args.iter().position(|a| a.starts_with("SAMP[")).ok_or("sampler missing")?;
        let Index { base, relative } = register(&i.args[at])?.index;
        let first = base as u32;
        let (mut value, kind) = self.texture_of(i, at, first)?;
        let Some(extra) = relative else { return Ok((value, kind)) };
        // GLSL wants to know the sampler, so there is a choice of all that it can be.
        let alike = |n: &u32| self.s.samplers.contains_key(n) && self.s.samplers.get(n) == self.s.samplers.get(&first);
        for n in (first + 1..MAX_SAMPLERS).take_while(alike) {
            value = format!("({extra} >= {} ? {} : {value})", n - first, self.texture_of(i, at, n)?.0);
        }
        Ok((value, kind))
    }

    /// What the instruction reads from sampler `n`, which is argument `at`.
    fn texture_of(&self, i: &Instr, at: usize, n: u32) -> Res<(String, Type)> {
        let stage = self.s.stage.letter();
        let (kind, size, shadow) = target(i.args.get(at + 1).map_or("", String::as_str))?;
        // One declaration has to do for all uses of a sampler.
        let declared = self.s.samplers.get(&n).ok_or("undeclared sampler")?;
        if !declared.ends_with(&format!("sampler{kind}")) {
            return Err("a sampler with two kinds of textures".into());
        }
        let result = match declared.as_bytes()[0] {
            b'i' => Type::Int,
            b'u' => Type::Uint,
            _ => Type::Float,
        };
        let offset = match i.args.get(at + 2) {
            Some(text) => {
                let r = register(text)?;
                let values = self.s.immediates.get(r.index.base as usize).filter(|_| r.file == File::Imm);
                let values = values.ok_or("texture offset that is not constant")?;
                let plane = size - usize::from(kind.contains("Array"));
                let letters = r.swizzle.bytes().chain(std::iter::repeat(b'x'));
                let picked: Vec<String> = letters.take(plane).map(|c| (values[b"xyzw".iter().position(|x| *x == c).unwrap_or(0)] as i32).to_string()).collect();
                Some(match plane {
                    1 => picked[0].clone(),
                    _ => format!("ivec{plane}({})", picked.join(", ")),
                })
            }
            None => None,
        };
        let vector = |letters: &str| -> &'static str { ["", ".x", ".xy", ".xyz", ""][letters.len()] };
        let pick = vector(&"xyzw"[..size]);
        let name = if offset.is_some() { "Offset" } else { "" };
        let extra = offset.map(|o| format!(", {o}")).unwrap_or_default();
        let ms = kind.contains("2DMS");
        // Kinds that have a single level.
        let rect = kind.contains("Rect") || kind == "Buffer";
        let whole = |call: String| match (shadow, result) {
            (true, _) => format!("vec4({call})"),
            _ => call,
        };
        match i.op.as_str() {
            "TXF" | "TXF_LZ" => {
                let c = self.arg(i, 1, Type::Int)?;
                let level = match () {
                    _ if rect => String::new(),
                    _ if ms || i.op == "TXF" => format!(", {c}.w"),
                    _ => ", 0".into(),
                };
                return Ok((format!("texelFetch{name}({stage}S{n}, {c}{pick}{level}{extra})"), result));
            }
            "TXQ" => {
                let level = if ms || rect { String::new() } else { format!(", {}.x", self.arg(i, 1, Type::Int)?) };
                let size_of = format!("textureSize({stage}S{n}{level})");
                let fill = match size {
                    1 => "0, 0, ",
                    2 => "0, ",
                    _ => "",
                };
                let levels = if ms || rect { "1".into() } else { format!("textureQueryLevels({stage}S{n})") };
                return Ok((format!("ivec4({size_of}, {fill}{levels})"), Type::Int));
            }
            "TXQS" => return Ok((format!("ivec4(textureSamples({stage}S{n}))"), Type::Int)),
            _ => {}
        }
        let c = self.arg(i, 1, Type::Float)?;
        // Depth to compare with: it follows the coordinates, at the third place or later.
        let (coords, separate) = match (shadow, size) {
            (false, _) => (format!("{c}{pick}"), None),
            (true, 1 | 2) => (format!("{c}.xyz"), None),
            (true, 3) => (c.clone(), None),
            _ => (c.clone(), Some(format!("{}.x", self.arg(i, 2, Type::Float)?))),
        };
        let reference = separate.map(|r| format!(", {r}")).unwrap_or_default();
        // GLSL has no level or bias for some comparing samplers.
        let plain = matches!(kind, "2DArrayShadow" | "CubeShadow" | "CubeArrayShadow");
        let zero = if kind == "CubeShadow" { "vec3(0.0)" } else { "vec2(0.0)" };
        let level = |l: String| match () {
            _ if rect => format!("texture{name}({stage}S{n}, {coords}{extra})"),
            _ if kind == "CubeArrayShadow" => format!("texture({stage}S{n}, {coords}{reference})"),
            _ if plain => format!("textureGrad{name}({stage}S{n}, {coords}, {zero}, {zero}{extra})"),
            _ => format!("textureLod{name}({stage}S{n}, {coords}, {l}{extra})"),
        };
        let bias = |b: String| match () {
            _ if plain || rect => format!("texture{name}({stage}S{n}, {coords}{reference}{extra})"),
            _ => format!("texture{name}({stage}S{n}, {coords}{extra}, {b})"),
        };
        let call = match i.op.as_str() {
            // Only fragment shaders know how coarse a picture they need.
            "TEX" | "TEX2" if self.s.stage != Stage::Fragment => level("0.0".into()),
            "TEX" | "TEX2" => format!("texture{name}({stage}S{n}, {coords}{reference}{extra})"),
            "TEX_LZ" => level("0.0".into()),
            "TXP" => format!("textureProj{name}({stage}S{n}, {c}{extra})"),
            "TXB" => bias(format!("{c}.w")),
            "TXB2" => bias(format!("{}.x", self.arg(i, 2, Type::Float)?)),
            "TXL" => level(format!("{c}.w")),
            "TXL2" => level(format!("{}.x", self.arg(i, 2, Type::Float)?)),
            "TXD" => {
                let plane = match kind {
                    "Cube" | "CubeShadow" | "CubeArray" | "3D" => ".xyz",
                    "1D" | "1DArray" | "1DShadow" | "1DArrayShadow" => ".x",
                    _ => ".xy",
                };
                let (x, y) = (self.arg(i, 2, Type::Float)?, self.arg(i, 3, Type::Float)?);
                format!("textureGrad{name}({stage}S{n}, {coords}, {x}{plane}, {y}{plane}{extra})")
            }
            "TG4" if shadow => {
                let (at, compare) = match size {
                    2 => (format!("{c}.xy"), format!("{c}.z")),
                    3 => (format!("{c}.xyz"), format!("{c}.w")),
                    _ => (c.clone(), reference.trim_start_matches(", ").to_string()),
                };
                return Ok((format!("textureGather{name}({stage}S{n}, {at}, {compare}{extra})"), result));
            }
            "TG4" => {
                let r = register(i.args.get(2).ok_or("argument missing")?)?;
                let first = r.swizzle.as_bytes()[0];
                let component = self.s.immediates.get(r.index.base as usize).filter(|_| r.file == File::Imm);
                let component = component.map_or(0, |v| v[b"xyzw".iter().position(|x| *x == first).unwrap_or(0)] & 3);
                return Ok((format!("textureGather{name}({stage}S{n}, {coords}{extra}, {component})"), result));
            }
            "LODQ" => return Ok((format!("vec4(textureQueryLod({stage}S{n}, {c}{pick}), 0.0, 0.0)"), Type::Float)),
            _ => return Err("instruction".into()),
        };
        Ok((whole(call), result))
    }
}
