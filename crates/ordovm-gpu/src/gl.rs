//! The OpenGL functions in use, looked up when the program runs.

use std::ffi::{CStr, c_char, c_void};

use crate::GpuError;

pub const VENDOR: u32 = 0x1F00;
pub const RENDERER: u32 = 0x1F01;
pub const MAX_TEXTURE_SIZE: u32 = 0x0D33;
pub const MAJOR_VERSION: u32 = 0x821B;
pub const MINOR_VERSION: u32 = 0x821C;
pub const TRIANGLES: u32 = 4;
pub const TEXTURE_2D: u32 = 0x0DE1;
pub const RGBA: u32 = 0x1908;
pub const RGBA8: u32 = 0x8058;
pub const UNSIGNED_BYTE: u32 = 0x1401;
pub const FRAMEBUFFER: u32 = 0x8D40;
pub const COLOR_ATTACHMENT0: u32 = 0x8CE0;
pub const FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const FRAGMENT_SHADER: u32 = 0x8B30;
const VERTEX_SHADER: u32 = 0x8B31;
const GEOMETRY_SHADER: u32 = 0x8DD9;
const COMPILE_STATUS: u32 = 0x8B81;
const LINK_STATUS: u32 = 0x8B82;

macro_rules! functions {
    ($($field:ident = $name:literal ($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        /// Function pointers of one context.
        pub struct Gl {
            $(pub(crate) $field: unsafe extern "system" fn($($arg),*) $(-> $ret)?,)*
        }

        impl Gl {
            /// # Safety
            /// `find` returns functions of the current context, or null.
            pub(crate) unsafe fn load(find: impl Fn(&CStr) -> *const c_void) -> Result<Self, GpuError> {
                $(
                    let $field = find($name);
                    if $field.is_null() {
                        return Err(GpuError::Unavailable(format!("the driver has no {}", $name.to_string_lossy())));
                    }
                )*
                // SAFETY: the functions have the types that OpenGL gives them.
                Ok(unsafe { Self { $($field: std::mem::transmute::<*const c_void, unsafe extern "system" fn($($arg),*) $(-> $ret)?>($field),)* } })
            }
        }
    };
}

functions! {
    get_string = c"glGetString" (u32) -> *const c_char;
    get_integer = c"glGetIntegerv" (u32, *mut i32);
    get_error = c"glGetError" () -> u32;
    reset_status = c"glGetGraphicsResetStatus" () -> u32;
    fence_sync = c"glFenceSync" (u32, u32) -> *const c_void;
    client_wait_sync = c"glClientWaitSync" (*const c_void, u32, u64) -> u32;
    delete_sync = c"glDeleteSync" (*const c_void);
    finish = c"glFinish" ();
    viewport = c"glViewport" (i32, i32, i32, i32);
    draw_arrays = c"glDrawArrays" (u32, i32, i32);
    read_pixels = c"glReadPixels" (i32, i32, i32, i32, u32, u32, *mut c_void);
    gen_textures = c"glGenTextures" (i32, *mut u32);
    bind_texture = c"glBindTexture" (u32, u32);
    tex_storage_2d = c"glTexStorage2D" (u32, i32, u32, i32, i32);
    gen_framebuffers = c"glGenFramebuffers" (i32, *mut u32);
    bind_framebuffer = c"glBindFramebuffer" (u32, u32);
    framebuffer_texture_2d = c"glFramebufferTexture2D" (u32, u32, u32, u32, i32);
    check_framebuffer_status = c"glCheckFramebufferStatus" (u32) -> u32;
    gen_vertex_arrays = c"glGenVertexArrays" (i32, *mut u32);
    bind_vertex_array = c"glBindVertexArray" (u32);
    create_shader = c"glCreateShader" (u32) -> u32;
    shader_source = c"glShaderSource" (u32, i32, *const *const c_char, *const i32);
    compile_shader = c"glCompileShader" (u32);
    get_shader = c"glGetShaderiv" (u32, u32, *mut i32);
    get_shader_log = c"glGetShaderInfoLog" (u32, i32, *mut i32, *mut c_char);
    delete_shader = c"glDeleteShader" (u32);
    create_program = c"glCreateProgram" () -> u32;
    attach_shader = c"glAttachShader" (u32, u32);
    link_program = c"glLinkProgram" (u32);
    get_program = c"glGetProgramiv" (u32, u32, *mut i32);
    get_program_log = c"glGetProgramInfoLog" (u32, i32, *mut i32, *mut c_char);
    delete_program = c"glDeleteProgram" (u32);
    use_program = c"glUseProgram" (u32);
    get_uniform_location = c"glGetUniformLocation" (u32, *const c_char) -> i32;
    uniform_1f = c"glUniform1f" (i32, f32);
    uniform_4fv = c"glUniform4fv" (i32, i32, *const f32);
    uniform_2f = c"glUniform2f" (i32, f32, f32);
    enable = c"glEnable" (u32);
    disable = c"glDisable" (u32);
    enable_i = c"glEnablei" (u32, u32);
    disable_i = c"glDisablei" (u32, u32);
    flush = c"glFlush" ();
    pixel_store = c"glPixelStorei" (u32, i32);
    blend_func = c"glBlendFuncSeparatei" (u32, u32, u32, u32, u32);
    blend_equation = c"glBlendEquationSeparatei" (u32, u32, u32);
    blend_colour = c"glBlendColor" (f32, f32, f32, f32);
    colour_mask = c"glColorMaski" (u32, u8, u8, u8, u8);
    logic_op = c"glLogicOp" (u32);
    depth_func = c"glDepthFunc" (u32);
    depth_mask = c"glDepthMask" (u8);
    depth_range = c"glDepthRangeIndexed" (u32, f64, f64);
    stencil_func = c"glStencilFuncSeparate" (u32, u32, i32, u32);
    stencil_op = c"glStencilOpSeparate" (u32, u32, u32, u32);
    stencil_mask = c"glStencilMaskSeparate" (u32, u32);
    cull_face = c"glCullFace" (u32);
    front_face = c"glFrontFace" (u32);
    polygon_mode = c"glPolygonMode" (u32, u32);
    polygon_offset = c"glPolygonOffset" (f32, f32);
    line_width = c"glLineWidth" (f32);
    point_size = c"glPointSize" (f32);
    provoking_vertex = c"glProvokingVertex" (u32);
    clip_control = c"glClipControl" (u32, u32);
    viewport_f = c"glViewportIndexedf" (u32, f32, f32, f32, f32);
    scissor = c"glScissor" (i32, i32, i32, i32);
    sample_mask = c"glSampleMaski" (u32, u32);
    min_sample_shading = c"glMinSampleShading" (f32);
    restart_index = c"glPrimitiveRestartIndex" (u32);
    create_textures = c"glCreateTextures" (u32, i32, *mut u32);
    delete_textures = c"glDeleteTextures" (i32, *const u32);
    texture_storage_1d = c"glTextureStorage1D" (u32, i32, u32, i32);
    texture_storage_2d = c"glTextureStorage2D" (u32, i32, u32, i32, i32);
    texture_storage_3d = c"glTextureStorage3D" (u32, i32, u32, i32, i32, i32);
    texture_storage_2d_ms = c"glTextureStorage2DMultisample" (u32, i32, u32, i32, i32, u8);
    texture_storage_3d_ms = c"glTextureStorage3DMultisample" (u32, i32, u32, i32, i32, i32, u8);
    texture_view = c"glTextureView" (u32, u32, u32, u32, u32, u32, u32, u32);
    texture_parameter = c"glTextureParameteri" (u32, u32, i32);
    texture_sub_image_1d = c"glTextureSubImage1D" (u32, i32, i32, i32, u32, u32, *const c_void);
    texture_sub_image_2d = c"glTextureSubImage2D" (u32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
    texture_sub_image_3d = c"glTextureSubImage3D" (u32, i32, i32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
    clear_texture = c"glClearTexSubImage" (u32, i32, i32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
    compressed_sub_image_2d = c"glCompressedTextureSubImage2D" (u32, i32, i32, i32, i32, i32, u32, i32, *const c_void);
    compressed_sub_image_3d = c"glCompressedTextureSubImage3D" (u32, i32, i32, i32, i32, i32, i32, i32, u32, i32, *const c_void);
    get_texture_sub_image = c"glGetTextureSubImage" (u32, i32, i32, i32, i32, i32, i32, i32, u32, u32, i32, *mut c_void);
    get_compressed_sub_image = c"glGetCompressedTextureSubImage" (u32, i32, i32, i32, i32, i32, i32, i32, i32, *mut c_void);
    copy_image = c"glCopyImageSubData" (u32, u32, i32, i32, i32, i32, u32, u32, i32, i32, i32, i32, i32, i32, i32);
    texture_buffer = c"glTextureBufferRange" (u32, u32, u32, isize, isize);
    bind_texture_unit = c"glBindTextureUnit" (u32, u32);
    create_samplers = c"glCreateSamplers" (i32, *mut u32);
    delete_samplers = c"glDeleteSamplers" (i32, *const u32);
    sampler_i = c"glSamplerParameteri" (u32, u32, i32);
    sampler_f = c"glSamplerParameterf" (u32, u32, f32);
    sampler_border_f = c"glSamplerParameterfv" (u32, u32, *const f32);
    bind_sampler = c"glBindSampler" (u32, u32);
    create_buffers = c"glCreateBuffers" (i32, *mut u32);
    delete_buffers = c"glDeleteBuffers" (i32, *const u32);
    buffer_storage = c"glNamedBufferStorage" (u32, isize, *const c_void, u32);
    buffer_sub_data = c"glNamedBufferSubData" (u32, isize, isize, *const c_void);
    get_buffer_sub_data = c"glGetNamedBufferSubData" (u32, isize, isize, *mut c_void);
    copy_buffer = c"glCopyNamedBufferSubData" (u32, u32, isize, isize, isize);
    bind_buffer = c"glBindBuffer" (u32, u32);
    map_buffer = c"glMapNamedBufferRange" (u32, isize, isize, u32) -> *mut c_void;
    bind_buffer_range = c"glBindBufferRange" (u32, u32, u32, isize, isize);
    invalidate_buffer = c"glInvalidateBufferData" (u32);
    create_framebuffers = c"glCreateFramebuffers" (i32, *mut u32);
    delete_framebuffers = c"glDeleteFramebuffers" (i32, *const u32);
    framebuffer_texture = c"glNamedFramebufferTexture" (u32, u32, u32, i32);
    framebuffer_texture_layer = c"glNamedFramebufferTextureLayer" (u32, u32, u32, i32, i32);
    framebuffer_draw_buffers = c"glNamedFramebufferDrawBuffers" (u32, i32, *const u32);
    framebuffer_read_buffer = c"glNamedFramebufferReadBuffer" (u32, u32);
    framebuffer_status = c"glCheckNamedFramebufferStatus" (u32, u32) -> u32;
    clear_uint = c"glClearNamedFramebufferuiv" (u32, u32, i32, *const u32);
    clear_int = c"glClearNamedFramebufferiv" (u32, u32, i32, *const i32);
    clear_float = c"glClearNamedFramebufferfv" (u32, u32, i32, *const f32);
    clear_depth_stencil = c"glClearNamedFramebufferfi" (u32, u32, i32, f32, i32);
    blit_framebuffer = c"glBlitNamedFramebuffer" (u32, u32, i32, i32, i32, i32, i32, i32, i32, i32, u32, u32);
    create_vertex_arrays = c"glCreateVertexArrays" (i32, *mut u32);
    delete_vertex_arrays = c"glDeleteVertexArrays" (i32, *const u32);
    enable_attribute = c"glEnableVertexArrayAttrib" (u32, u32);
    attribute_format = c"glVertexArrayAttribFormat" (u32, u32, i32, u32, u8, u32);
    attribute_format_i = c"glVertexAttribIFormat" (u32, i32, u32, u32);
    attribute_binding = c"glVertexArrayAttribBinding" (u32, u32, u32);
    binding_divisor = c"glVertexArrayBindingDivisor" (u32, u32, u32);
    vertex_buffer = c"glVertexArrayVertexBuffer" (u32, u32, u32, isize, i32);
    element_buffer = c"glVertexArrayElementBuffer" (u32, u32);
    draw_arrays_instanced = c"glDrawArraysInstancedBaseInstance" (u32, i32, i32, i32, u32);
    draw_elements_instanced = c"glDrawElementsInstancedBaseVertexBaseInstance" (u32, i32, u32, *const c_void, i32, i32, u32);
    create_queries = c"glCreateQueries" (u32, i32, *mut u32);
    query_counter = c"glQueryCounter" (u32, u32);
    delete_queries = c"glDeleteQueries" (i32, *const u32);
    begin_query = c"glBeginQuery" (u32, u32);
    end_query = c"glEndQuery" (u32);
    get_query = c"glGetQueryObjectui64v" (u32, u32, *mut u64);
    create_feedbacks = c"glCreateTransformFeedbacks" (i32, *mut u32);
    delete_feedbacks = c"glDeleteTransformFeedbacks" (i32, *const u32);
    bind_feedback = c"glBindTransformFeedback" (u32, u32);
    feedback_buffer = c"glTransformFeedbackBufferRange" (u32, u32, u32, isize, isize);
    begin_feedback = c"glBeginTransformFeedback" (u32);
    pause_feedback = c"glPauseTransformFeedback" ();
    resume_feedback = c"glResumeTransformFeedback" ();
    end_feedback = c"glEndTransformFeedback" ();
    get_float = c"glGetFloatv" (u32, *mut f32);
    get_string_i = c"glGetStringi" (u32, u32) -> *const c_char;
}

type GetStatus = unsafe extern "system" fn(u32, u32, *mut i32);
type GetLog = unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char);

// Every call below is sound because a `Gl` is only used on the thread where its context is
// current, and pointers are valid for the length that goes with them.
impl Gl {
    pub(crate) fn string(&self, name: u32) -> String {
        // SAFETY: see above; the driver returns null or a string that lives as long as itself.
        unsafe {
            let s = (self.get_string)(name);
            if s.is_null() { String::new() } else { CStr::from_ptr(s).to_string_lossy().into_owned() }
        }
    }

    pub(crate) fn has(&self, extension: &str) -> bool {
        const EXTENSIONS: u32 = 0x1F03;
        const NUM_EXTENSIONS: u32 = 0x821D;
        (0..self.integer(NUM_EXTENSIONS) as u32).any(|i| {
            // SAFETY: see above; the driver returns null or a string that lives as long as itself.
            unsafe {
                let s = (self.get_string_i)(EXTENSIONS, i);
                !s.is_null() && CStr::from_ptr(s).to_bytes() == extension.as_bytes()
            }
        })
    }

    pub(crate) fn float(&self, name: u32) -> f32 {
        // Room for the names with two values, of which the last one is the largest.
        let mut values = [0.0f32; 2];
        // SAFETY: see above.
        unsafe { (self.get_float)(name, values.as_mut_ptr()) };
        values[0].max(values[1])
    }

    pub(crate) fn integer(&self, name: u32) -> i32 {
        let mut value = 0;
        // SAFETY: see above; the names in use have a single value.
        unsafe { (self.get_integer)(name, &mut value) };
        value
    }

    /// Turn an error of an earlier call into an `Err`.
    pub(crate) fn check(&self, when: &'static str) -> Result<(), GpuError> {
        // SAFETY: see above.
        match unsafe { (self.get_error)() } {
            0 => Ok(()),
            code => Err(GpuError::Gl(code, when)),
        }
    }

    fn succeeded(&self, name: u32, what: &'static str, status: u32, get: GetStatus, log: GetLog) -> Result<(), GpuError> {
        let mut ok = 0;
        let mut text = [0u8; 2048];
        let mut len = 0;
        // SAFETY: see above.
        unsafe {
            get(name, status, &mut ok);
            log(name, text.len() as i32, &mut len, text.as_mut_ptr().cast());
        }
        if ok != 0 {
            return Ok(());
        }
        let len = (len.max(0) as usize).min(text.len());
        Err(GpuError::Shader { what, log: String::from_utf8_lossy(&text[..len]).trim().to_string() })
    }

    fn compile(&self, kind: u32, what: &'static str, source: &str) -> Result<u32, GpuError> {
        let (text, len) = (source.as_ptr().cast::<c_char>(), source.len() as i32);
        // SAFETY: see above; the driver copies the source.
        let shader = unsafe {
            let shader = (self.create_shader)(kind);
            (self.shader_source)(shader, 1, &text, &len);
            (self.compile_shader)(shader);
            shader
        };
        let compiled = self.succeeded(shader, what, COMPILE_STATUS, self.get_shader, self.get_shader_log);
        if compiled.is_err() {
            // SAFETY: see above.
            unsafe { (self.delete_shader)(shader) };
        }
        compiled.map(|()| shader)
    }

    /// Make a program of a vertex shader, perhaps a geometry shader, and a fragment shader.
    pub(crate) fn link(&self, vertex: &str, geometry: Option<&str>, fragment: &str) -> Result<u32, GpuError> {
        let sources = [
            Some((VERTEX_SHADER, "vertex shader", vertex)),
            geometry.map(|text| (GEOMETRY_SHADER, "geometry shader", text)),
            Some((FRAGMENT_SHADER, "fragment shader", fragment)),
        ];
        let mut shaders = Vec::new();
        let mut result = Ok(());
        for (kind, what, source) in sources.into_iter().flatten() {
            match self.compile(kind, what, source) {
                Ok(shader) => shaders.push(shader),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        // SAFETY: see above. Shaders marked for deletion live as long as the program needs them.
        let program = unsafe {
            let program = result.map(|()| {
                let program = (self.create_program)();
                shaders.iter().for_each(|shader| (self.attach_shader)(program, *shader));
                (self.link_program)(program);
                program
            });
            shaders.iter().for_each(|shader| (self.delete_shader)(*shader));
            program?
        };
        let linked = self.succeeded(program, "program", LINK_STATUS, self.get_program, self.get_program_log);
        if linked.is_err() {
            // SAFETY: see above.
            unsafe { (self.delete_program)(program) };
        }
        linked.map(|()| program)
    }
}

