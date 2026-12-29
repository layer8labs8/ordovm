//! OpenGL on Windows. A context needs a window, so there is one that is never shown.

use std::ffi::{CStr, c_char, c_void};
use std::marker::PhantomData;
use std::ptr::{null, null_mut};

use crate::GpuError;
use crate::gl::Gl;

type Handle = *mut c_void;

#[repr(C)]
#[derive(Default)]
struct PixelFormat {
    size: u16,
    version: u16,
    flags: u32,
    pixel_type: u8,
    colour_bits: u8,
    /// Red, green, blue, alpha, accumulation: bits and shifts, all left to the driver.
    details: [u8; 13],
    depth_bits: u8,
    stencil_bits: u8,
    aux_buffers: u8,
    layer_type: u8,
    reserved: u8,
    masks: [u32; 3],
}

const DRAW_TO_WINDOW: u32 = 0x4;
const SUPPORT_OPENGL: u32 = 0x20;

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateWindowExA(
        ex_style: u32,
        class: *const c_char,
        title: *const c_char,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Handle,
        menu: Handle,
        instance: Handle,
        param: *const c_void,
    ) -> Handle;
    fn DestroyWindow(window: Handle) -> i32;
    fn GetDC(window: Handle) -> Handle;
    fn ReleaseDC(window: Handle, dc: Handle) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn ChoosePixelFormat(dc: Handle, format: *const PixelFormat) -> i32;
    fn SetPixelFormat(dc: Handle, index: i32, format: *const PixelFormat) -> i32;
}

#[link(name = "opengl32")]
unsafe extern "system" {
    fn wglCreateContext(dc: Handle) -> Handle;
    fn wglDeleteContext(context: Handle) -> i32;
    fn wglMakeCurrent(dc: Handle, context: Handle) -> i32;
    fn wglGetProcAddress(name: *const c_char) -> *const c_void;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleA(name: *const c_char) -> Handle;
    fn GetProcAddress(module: Handle, name: *const c_char) -> *const c_void;
}

type CreateContextAttribs = unsafe extern "system" fn(Handle, Handle, *const i32) -> Handle;

pub struct Offscreen {
    window: Handle,
    dc: Handle,
    context: Handle,
    /// The context is current on one thread, and so is the window.
    _not_send: PhantomData<*const ()>,
}

fn failed(what: &str) -> GpuError {
    GpuError::Unavailable(format!("{what}: {}", std::io::Error::last_os_error()))
}

impl Offscreen {
    pub fn enter(&self) {
        // SAFETY: the handles are valid for as long as `self`, and this is their thread.
        unsafe { wglMakeCurrent(self.dc, self.context) };
    }

    pub fn new() -> Result<(Self, Gl), GpuError> {
        let mut this = Self { window: null_mut(), dc: null_mut(), context: null_mut(), _not_send: PhantomData };
        // SAFETY: plain system calls with valid arguments. `this` frees what has been made so far
        // when something fails.
        unsafe {
            // `STATIC` is a window class that every program has. Size and place do not matter.
            let (class, none) = (c"STATIC".as_ptr(), null_mut());
            this.window = CreateWindowExA(0, class, c"OrdoVM GPU".as_ptr(), 0, 0, 0, 1, 1, none, none, none, null());
            if this.window.is_null() {
                return Err(failed("cannot create a hidden window"));
            }
            this.dc = GetDC(this.window);
            let format = PixelFormat {
                size: size_of::<PixelFormat>() as u16,
                version: 1,
                flags: DRAW_TO_WINDOW | SUPPORT_OPENGL,
                colour_bits: 32,
                ..Default::default()
            };
            let index = ChoosePixelFormat(this.dc, &format);
            if index == 0 || SetPixelFormat(this.dc, index, &format) == 0 {
                return Err(failed("no pixel format"));
            }
            this.context = wglCreateContext(this.dc);
            if this.context.is_null() || wglMakeCurrent(this.dc, this.context) == 0 {
                return Err(failed("cannot create an OpenGL context"));
            }
            // This one is of whatever kind the driver likes, and only good for asking for a
            // modern one.
            let create = wglGetProcAddress(c"wglCreateContextAttribsARB".as_ptr());
            if create.is_null() {
                return Err(GpuError::Unavailable("the graphics driver is too old".into()));
            }
            let create: CreateContextAttribs = std::mem::transmute(create);
            const MAJOR: i32 = 0x2091;
            const MINOR: i32 = 0x2092;
            const PROFILE: i32 = 0x9126;
            const CORE: i32 = 1;
            const FLAGS: i32 = 0x2094;
            // Shaders cannot read or write outside of their buffers.
            const ROBUST: i32 = 4;
            // And it is said when everything on the graphics card is gone.
            const RESET: i32 = 0x8256;
            const TELL: i32 = 0x8252;
            const KEEP_QUIET: i32 = 0x8261;
            let kinds = [(ROBUST, TELL), (ROBUST, KEEP_QUIET), (0, KEEP_QUIET)];
            let kinds = kinds.iter().flat_map(|k| [(4, 6, k), (4, 5, k)]);
            let modern = kinds.into_iter().find_map(|(major, minor, &(flags, reset))| {
                let end = if reset == TELL { RESET } else { 0 };
                let wanted = [MAJOR, major, MINOR, minor, PROFILE, CORE, FLAGS, flags, end, reset, 0];
                let context = create(this.dc, null_mut(), wanted.as_ptr());
                (!context.is_null()).then_some(context)
            });
            let modern = modern.ok_or_else(|| failed("no OpenGL 4.5 or newer"))?;
            let first = std::mem::replace(&mut this.context, modern);
            let current = wglMakeCurrent(this.dc, modern);
            wglDeleteContext(first);
            if current == 0 {
                return Err(failed("cannot use the OpenGL context"));
            }
            let library = GetModuleHandleA(c"opengl32.dll".as_ptr());
            let gl = Gl::load(|name| find(library, name))?;
            Ok((this, gl))
        }
    }
}

/// The oldest functions come from the library itself, all others from the driver.
fn find(library: Handle, name: &CStr) -> *const c_void {
    // SAFETY: the context is current, and the name ends with a zero byte.
    let function = unsafe { wglGetProcAddress(name.as_ptr()) };
    // Some drivers return small numbers for "unknown".
    match function as isize {
        -1..=3 => unsafe { GetProcAddress(library, name.as_ptr()) },
        _ => function,
    }
}

impl Drop for Offscreen {
    fn drop(&mut self) {
        // SAFETY: the handles are ours or null, and this is the thread that made them.
        unsafe {
            if !self.context.is_null() {
                wglMakeCurrent(null_mut(), null_mut());
                wglDeleteContext(self.context);
            }
            if !self.dc.is_null() {
                ReleaseDC(self.window, self.dc);
            }
            if !self.window.is_null() {
                DestroyWindow(self.window);
            }
        }
    }
}
