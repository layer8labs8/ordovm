//! Rendering on the graphics card of this computer, without a window.
//!
//! This is the host's half of GPU support. Android's image already has the other half: Mesa's
//! `virtio_gpu` driver, which sends its drawing commands ("virgl") through the virtual graphics
//! card. What is still missing between the two is the part that understands those commands; until
//! then Android draws with its CPUs.

mod gl;
pub mod virgl;
#[cfg(windows)]
mod wgl;

use std::rc::Rc;
use std::time::{Duration, Instant};

pub use gl::Gl;
#[cfg(windows)]
use wgl::Offscreen;

#[derive(Debug, thiserror::Error)]
pub enum GpuError {
    #[error("no usable OpenGL on this computer: {0}")]
    Unavailable(String),
    #[error("{what}: {log}")]
    Shader { what: &'static str, log: String },
    #[error("OpenGL error {0:#x} {1}")]
    Gl(u32, &'static str),
}

/// What the graphics card and its driver call themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuInfo {
    pub vendor: String,
    pub renderer: String,
    /// Major and minor OpenGL version.
    pub version: (i32, i32),
    pub max_texture_size: i32,
}

impl GpuInfo {
    /// Drivers that draw with the CPU gain nothing over what Android does by itself.
    pub fn is_software(&self) -> bool {
        let name = self.renderer.to_lowercase();
        ["gdi generic", "llvmpipe", "softpipe", "swiftshader", "basic render"].iter().any(|s| name.contains(s))
    }
}

/// An OpenGL context of its own, bound to the thread that made it.
pub struct Gpu {
    gl: Rc<Gl>,
    // Dropped last: `gl` is of no use without it.
    _context: Offscreen,
}

/// No context can be made on this system yet.
#[cfg(not(windows))]
struct Offscreen;

#[cfg(not(windows))]
impl Offscreen {
    fn new() -> Result<(Self, Gl), GpuError> {
        Err(GpuError::Unavailable("not supported on this system yet".into()))
    }

    fn enter(&self) {}
}

/// How fast full screens are drawn and read back.
#[derive(Debug, Clone, Copy)]
pub struct Speed {
    pub draw: Duration,
    pub draw_and_read: Duration,
}

impl Gpu {
    pub fn new() -> Result<Self, GpuError> {
        let (context, gl) = Offscreen::new()?;
        Ok(Self { gl: Rc::new(gl), _context: context })
    }

    /// Make this the context that OpenGL's functions work on.
    pub(crate) fn enter(&self) {
        self._context.enter();
    }

    pub fn info(&self) -> GpuInfo {
        GpuInfo {
            vendor: self.gl.string(gl::VENDOR),
            renderer: self.gl.string(gl::RENDERER),
            version: (self.gl.integer(gl::MAJOR_VERSION), self.gl.integer(gl::MINOR_VERSION)),
            max_texture_size: self.gl.integer(gl::MAX_TEXTURE_SIZE),
        }
    }

    /// Draw with a fragment shader into a picture of its own and return its RGBA pixels, bottom
    /// line first. `seconds` reaches the shader as `time`.
    pub fn render(&self, target: &Target, program: &Program, seconds: f32) -> Result<(), GpuError> {
        let gl = &self.gl;
        // SAFETY: the context is current on this thread (`Gpu` is neither `Send` nor `Sync`), and
        // the names belong to it.
        unsafe {
            (gl.bind_framebuffer)(gl::FRAMEBUFFER, target.framebuffer);
            (gl.viewport)(0, 0, target.width, target.height);
            (gl.use_program)(program.name);
            (gl.uniform_1f)(program.time, seconds);
            (gl.uniform_2f)(program.size, target.width as f32, target.height as f32);
            (gl.bind_vertex_array)(program.vertices);
            (gl.draw_arrays)(gl::TRIANGLES, 0, 3);
        }
        gl.check("while drawing")
    }

    pub fn read(&self, target: &Target, pixels: &mut Vec<u8>) -> Result<(), GpuError> {
        let gl = &self.gl;
        pixels.resize(target.width as usize * target.height as usize * 4, 0);
        // SAFETY: as in `render`; the buffer has room for every pixel, and four bytes per pixel
        // need no padding between lines.
        unsafe {
            (gl.bind_framebuffer)(gl::FRAMEBUFFER, target.framebuffer);
            let to = pixels.as_mut_ptr().cast();
            (gl.read_pixels)(0, 0, target.width, target.height, gl::RGBA, gl::UNSIGNED_BYTE, to);
        }
        gl.check("while reading pixels")
    }

    /// A picture to draw into.
    pub fn target(&self, width: u32, height: u32) -> Result<Target, GpuError> {
        let gl = &self.gl;
        let mut target = Target { width: width as i32, height: height as i32, framebuffer: 0, texture: 0 };
        // SAFETY: as in `render`.
        let status = unsafe {
            (gl.gen_textures)(1, &mut target.texture);
            (gl.bind_texture)(gl::TEXTURE_2D, target.texture);
            (gl.tex_storage_2d)(gl::TEXTURE_2D, 1, gl::RGBA8, target.width, target.height);
            (gl.gen_framebuffers)(1, &mut target.framebuffer);
            (gl.bind_framebuffer)(gl::FRAMEBUFFER, target.framebuffer);
            let (point, kind) = (gl::COLOR_ATTACHMENT0, gl::TEXTURE_2D);
            (gl.framebuffer_texture_2d)(gl::FRAMEBUFFER, point, kind, target.texture, 0);
            (gl.check_framebuffer_status)(gl::FRAMEBUFFER)
        };
        gl.check("while making a picture")?;
        if status != gl::FRAMEBUFFER_COMPLETE {
            return Err(GpuError::Gl(status, "(framebuffer status)"));
        }
        Ok(target)
    }

    /// Compile the body of a fragment shader that sets `colour` from `gl_FragCoord`, `size` and
    /// `time`.
    pub fn program(&self, body: &str) -> Result<Program, GpuError> {
        const VERTEX: &str = "#version 330 core\n\
            void main() {\n\
                vec2 corner = vec2(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0);\n\
                gl_Position = vec4(corner, 0.0, 1.0);\n\
            }\n";
        let fragment =
            format!("#version 330 core\nuniform float time;\nuniform vec2 size;\nout vec4 colour;\nvoid main() {{\n{body}\n}}\n");
        let gl = &self.gl;
        let name = gl.link(VERTEX, None, &fragment)?;
        let mut vertices = 0;
        // SAFETY: as in `render`; the names of the uniforms end with a zero byte.
        let (time, size) = unsafe {
            (gl.gen_vertex_arrays)(1, &mut vertices);
            (
                (gl.get_uniform_location)(name, c"time".as_ptr()),
                (gl.get_uniform_location)(name, c"size".as_ptr()),
            )
        };
        gl.check("while making a program")?;
        Ok(Program { name, vertices, time, size })
    }

    /// Draw something like a busy app screen many times, for about half a second.
    pub fn measure(&self, width: u32, height: u32) -> Result<Speed, GpuError> {
        let target = self.target(width, height)?;
        let program = self.program(
            "vec2 p = gl_FragCoord.xy / size; vec3 c = vec3(0.0);\n\
             for (int i = 0; i < 12; i++) {\n\
                 vec2 q = p - vec2(0.5 + 0.4 * sin(time + float(i)), 0.5 + 0.4 * cos(time * 0.7 + float(i)));\n\
                 c += vec3(0.4, 0.2, 0.7) * smoothstep(0.2, 0.0, length(q));\n\
             }\n\
             colour = vec4(c, 1.0);",
        )?;
        let mut pixels = Vec::new();
        let mut time = |read: bool| -> Result<Duration, GpuError> {
            let started = Instant::now();
            let mut frames = 0;
            while frames < 5 || started.elapsed() < Duration::from_millis(250) {
                self.render(&target, &program, frames as f32 * 0.01)?;
                if read {
                    self.read(&target, &mut pixels)?;
                } else {
                    // SAFETY: as in `render`. Waits until the frame is really done.
                    unsafe { (self.gl.finish)() };
                }
                frames += 1;
            }
            Ok(started.elapsed() / frames)
        };
        // The first frames include compiling for the card.
        time(true)?;
        Ok(Speed { draw: time(false)?, draw_and_read: time(true)? })
    }
}

/// A picture in the memory of the graphics card. It lives as long as its [`Gpu`].
pub struct Target {
    width: i32,
    height: i32,
    framebuffer: u32,
    texture: u32,
}

/// A compiled shader. It lives as long as its [`Gpu`].
pub struct Program {
    name: u32,
    vertices: u32,
    time: i32,
    size: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Some drivers get stuck when several threads draw. A real run has only one that does.
    pub(crate) fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
        static DRAWING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        DRAWING.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn software_drivers_are_recognized() {
        let info = |renderer: &str| GpuInfo {
            vendor: String::new(),
            renderer: renderer.into(),
            version: (4, 5),
            max_texture_size: 0,
        };
        assert!(info("llvmpipe (LLVM 15.0)").is_software());
        assert!(info("GDI Generic").is_software());
        assert!(!info("Intel(R) UHD Graphics 620").is_software());
    }

    /// Computers without a graphics card (build servers) have nothing to test here.
    #[test]
    fn pictures_come_back_as_they_were_drawn() {
        let _turn = one_at_a_time();
        let gpu = match Gpu::new() {
            Ok(gpu) => gpu,
            Err(e @ GpuError::Unavailable(_)) => return eprintln!("skipped: {e}"),
            Err(e) => panic!("{e}"),
        };
        assert!(gpu.info().version >= (3, 3), "{:?}", gpu.info());
        let target = gpu.target(64, 32).unwrap();
        let split = gpu.program("colour = gl_FragCoord.x < 16.0 ? vec4(1.0, 0.0, 0.0, 1.0) : vec4(0.0, time, 1.0, 0.0);");
        gpu.render(&target, &split.unwrap(), 1.0).unwrap();
        let mut pixels = Vec::new();
        gpu.read(&target, &mut pixels).unwrap();
        assert_eq!(pixels.len(), 64 * 32 * 4);
        for (i, pixel) in pixels.chunks(4).enumerate() {
            assert_eq!(pixel, if i % 64 < 16 { [255, 0, 0, 255] } else { [0, 255, 255, 0] }, "pixel {i}");
        }

        let broken = gpu.program("colour = nonsense;");
        assert!(matches!(broken, Err(GpuError::Shader { log, .. }) if log.contains("nonsense")));

        // A second one, as for a second device, on another thread.
        std::thread::spawn(|| Gpu::new().unwrap().info()).join().unwrap();
        gpu.render(&target, &gpu.program("colour = vec4(1.0);").unwrap(), 0.0).unwrap();
    }
}
