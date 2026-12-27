//! YUV to RGB on the GPU for the desktop renderer.
//!
//! A software decoder hands over 4:2:0 planes (I420, tightly packed). This
//! pass uploads them into three single-channel textures of the window's GL
//! context and draws one quad into an RGBA texture, the shader doing the
//! colour conversion, so the CPU neither converts nor copies RGBA and the
//! upload is 1.5 bytes per pixel instead of 4. The textures persist between
//! frames (no per-frame allocation, unlike an image handed to the toolkit).
//!
//! A hardware decoder's NV12 pictures arrive as EGL images instead (see
//! `gl_dmabuf`): [`YuvPass::draw_nv12`] binds them to two textures, luma and
//! interleaved chroma, and the same kind of pass converts them, nothing
//! uploaded at all.
//!
//! Any shell whose toolkit renders with OpenGL can use it: the Slint shell
//! calls it from its rendering notifier (`apps/hestia-app/src/gl_video.rs`);
//! an egui shell would call it from a `glow` paint callback.
//!
//! It needs OpenGL 3.0 or OpenGL ES 3.0 (single-channel `R8` textures,
//! vertex array objects). Every bit of state it touches is saved and put
//! back, since the toolkit's renderer caches GL state.
//!
//! Independent of Slint and of the decoder types: functions come from a
//! `get_proc_address` loader, pictures as plain slices.

use std::ffi::{CStr, c_char, c_void};
use std::ptr;

pub type GLenum = u32;
pub type GLuint = u32;
type GLint = i32;
type GLsizei = i32;
type GLboolean = u8;
type GLfloat = f32;
type GLsizeiptr = isize;
type GLintptr = isize;
type GLbitfield = u32;

const GL_NO_ERROR: GLenum = 0;
const GL_FALSE: GLboolean = 0;
const GL_TRUE: GLboolean = 1;
const GL_TRIANGLE_STRIP: GLenum = 0x0005;
const GL_CULL_FACE: GLenum = 0x0B44;
const GL_DEPTH_TEST: GLenum = 0x0B71;
const GL_STENCIL_TEST: GLenum = 0x0B90;
const GL_VIEWPORT: GLenum = 0x0BA2;
const GL_BLEND: GLenum = 0x0BE2;
const GL_SCISSOR_TEST: GLenum = 0x0C11;
const GL_COLOR_WRITEMASK: GLenum = 0x0C23;
const GL_UNPACK_ROW_LENGTH: GLenum = 0x0CF2;
const GL_UNPACK_SKIP_ROWS: GLenum = 0x0CF3;
const GL_UNPACK_SKIP_PIXELS: GLenum = 0x0CF4;
const GL_UNPACK_ALIGNMENT: GLenum = 0x0CF5;
const GL_TEXTURE_2D: GLenum = 0x0DE1;
const GL_UNSIGNED_BYTE: GLenum = 0x1401;
const GL_UNSIGNED_SHORT: GLenum = 0x1403;
const GL_FLOAT: GLenum = 0x1406;
const GL_RED: GLenum = 0x1903;
const GL_EXTENSIONS: GLenum = 0x1F03;
const GL_NUM_EXTENSIONS: GLenum = 0x821D;
const GL_RGBA: GLenum = 0x1908;
const GL_VERSION: GLenum = 0x1F02;
const GL_LINEAR: GLint = 0x2601;
const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
const GL_TEXTURE_WRAP_S: GLenum = 0x2802;
const GL_TEXTURE_WRAP_T: GLenum = 0x2803;
const GL_RGBA8: GLint = 0x8058;
const GL_TEXTURE_BINDING_2D: GLenum = 0x8069;
const GL_CLAMP_TO_EDGE: GLint = 0x812F;
const GL_TEXTURE0: GLenum = 0x84C0;
const GL_ACTIVE_TEXTURE: GLenum = 0x84E0;
const GL_VERTEX_ARRAY_BINDING: GLenum = 0x85B5;
const GL_ARRAY_BUFFER: GLenum = 0x8892;
const GL_ARRAY_BUFFER_BINDING: GLenum = 0x8894;
const GL_STREAM_DRAW: GLenum = 0x88E0;
const GL_STATIC_DRAW: GLenum = 0x88E4;
const GL_MAP_WRITE_BIT: GLbitfield = 0x0002;
const GL_MAP_INVALIDATE_BUFFER_BIT: GLbitfield = 0x0008;
const GL_PIXEL_UNPACK_BUFFER: GLenum = 0x88EC;
const GL_PIXEL_UNPACK_BUFFER_BINDING: GLenum = 0x88EF;
const GL_SAMPLER_BINDING: GLenum = 0x8919;
const GL_FRAGMENT_SHADER: GLenum = 0x8B30;
const GL_VERTEX_SHADER: GLenum = 0x8B31;
const GL_COMPILE_STATUS: GLenum = 0x8B81;
const GL_LINK_STATUS: GLenum = 0x8B82;
const GL_CURRENT_PROGRAM: GLenum = 0x8B8D;
const GL_R8: GLint = 0x8229;
const GL_R16: GLint = 0x822A;
const GL_RG16: GLint = 0x822C;
const GL_RG: GLenum = 0x8227;
const GL_RG8: GLint = 0x822B;
const GL_RGB10_A2: GLint = 0x8059;
const GL_COLOR_BUFFER_BIT: GLbitfield = 0x4000;
const GL_UNSIGNED_INT_2_10_10_10_REV: GLenum = 0x8368;
const GL_DRAW_FRAMEBUFFER_BINDING: GLenum = 0x8CA6;
const GL_READ_FRAMEBUFFER: GLenum = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: GLenum = 0x8CA9;
const GL_READ_FRAMEBUFFER_BINDING: GLenum = 0x8CAA;
const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;
const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;
pub(crate) const GL_FRAMEBUFFER: GLenum = 0x8D40;

macro_rules! gl_functions {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        /// The GL entry points the pass uses, loaded once per context.
        #[allow(non_snake_case)]
        pub(crate) struct Gl {
            $(pub(crate) $name: unsafe extern "system" fn($($arg),*) $(-> $ret)?,)*
            /// Sampler objects (GL 3.3, GLES 3.0): their unit bindings
            /// override texture parameters, so they are cleared and restored.
            glBindSampler: Option<unsafe extern "system" fn(GLuint, GLuint)>,
            /// `GL_OES_EGL_image`: a texture from an EGL image (DMA-BUF
            /// pictures). Cleared when the extension is missing.
            glEGLImageTargetTexture2DOES: Option<unsafe extern "system" fn(GLenum, *mut c_void)>,
            /// Indexed extension strings (OpenGL 3.0, OpenGL ES 3.0).
            glGetStringi: Option<unsafe extern "system" fn(GLenum, GLuint) -> *const u8>,
            /// Buffer mapping (OpenGL 3.0, OpenGL ES 3.0), for uploading
            /// planes through a pixel buffer. Both or neither.
            glMapBufferRange: Option<unsafe extern "system" fn(GLenum, GLintptr, GLsizeiptr, GLbitfield) -> *mut c_void>,
            glUnmapBuffer: Option<unsafe extern "system" fn(GLenum) -> GLboolean>,
        }

        impl Gl {
            pub(crate) fn load(get: &dyn Fn(&CStr) -> *const c_void) -> Result<Self, String> {
                let find = |name: &str| {
                    let name = CStr::from_bytes_with_nul(name.as_bytes()).expect("NUL-terminated name");
                    let p = get(name);
                    // Some loaders return small integers for unknown names.
                    (p as usize > 8).then_some(p)
                };
                Ok(Self {
                    $($name: {
                        let p = find(concat!(stringify!($name), "\0"))
                            .ok_or(concat!(stringify!($name), " is unavailable"))?;
                        // SAFETY: the loader returned this entry point for this name.
                        unsafe { std::mem::transmute::<*const c_void, unsafe extern "system" fn($($arg),*) $(-> $ret)?>(p) }
                    },)*
                    // SAFETY: as above, for glBindSampler's signature.
                    glBindSampler: find("glBindSampler\0").map(|p| unsafe {
                        std::mem::transmute::<*const c_void, unsafe extern "system" fn(GLuint, GLuint)>(p)
                    }),
                    // SAFETY: as above, for glEGLImageTargetTexture2DOES's signature.
                    glEGLImageTargetTexture2DOES: find("glEGLImageTargetTexture2DOES\0").map(|p| unsafe {
                        std::mem::transmute::<*const c_void, unsafe extern "system" fn(GLenum, *mut c_void)>(p)
                    }),
                    // SAFETY: as above, for glGetStringi's signature.
                    glGetStringi: find("glGetStringi\0").map(|p| unsafe {
                        std::mem::transmute::<*const c_void, unsafe extern "system" fn(GLenum, GLuint) -> *const u8>(p)
                    }),
                    // SAFETY: as above, for glMapBufferRange's signature.
                    glMapBufferRange: find("glMapBufferRange\0").map(|p| unsafe {
                        std::mem::transmute::<
                            *const c_void,
                            unsafe extern "system" fn(GLenum, GLintptr, GLsizeiptr, GLbitfield) -> *mut c_void,
                        >(p)
                    }),
                    // SAFETY: as above, for glUnmapBuffer's signature.
                    glUnmapBuffer: find("glUnmapBuffer\0").map(|p| unsafe {
                        std::mem::transmute::<*const c_void, unsafe extern "system" fn(GLenum) -> GLboolean>(p)
                    }),
                })
            }
        }
    };
}

gl_functions! {
    glGetError: fn() -> GLenum;
    glGetString: fn(GLenum) -> *const u8;
    glGetIntegerv: fn(GLenum, *mut GLint);
    glGetBooleanv: fn(GLenum, *mut GLboolean);
    glIsEnabled: fn(GLenum) -> GLboolean;
    glEnable: fn(GLenum);
    glDisable: fn(GLenum);
    glColorMask: fn(GLboolean, GLboolean, GLboolean, GLboolean);
    glViewport: fn(GLint, GLint, GLsizei, GLsizei);
    glPixelStorei: fn(GLenum, GLint);
    glActiveTexture: fn(GLenum);
    glGenTextures: fn(GLsizei, *mut GLuint);
    glDeleteTextures: fn(GLsizei, *const GLuint);
    glBindTexture: fn(GLenum, GLuint);
    glTexParameteri: fn(GLenum, GLenum, GLint);
    glTexImage2D: fn(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, *const c_void);
    glTexSubImage2D: fn(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *const c_void);
    glGenFramebuffers: fn(GLsizei, *mut GLuint);
    glDeleteFramebuffers: fn(GLsizei, *const GLuint);
    glBindFramebuffer: fn(GLenum, GLuint);
    glFramebufferTexture2D: fn(GLenum, GLenum, GLenum, GLuint, GLint);
    glCheckFramebufferStatus: fn(GLenum) -> GLenum;
    glCreateShader: fn(GLenum) -> GLuint;
    glShaderSource: fn(GLuint, GLsizei, *const *const c_char, *const GLint);
    glCompileShader: fn(GLuint);
    glGetShaderiv: fn(GLuint, GLenum, *mut GLint);
    glGetShaderInfoLog: fn(GLuint, GLsizei, *mut GLsizei, *mut c_char);
    glDeleteShader: fn(GLuint);
    glCreateProgram: fn() -> GLuint;
    glAttachShader: fn(GLuint, GLuint);
    glBindAttribLocation: fn(GLuint, GLuint, *const c_char);
    glLinkProgram: fn(GLuint);
    glGetProgramiv: fn(GLuint, GLenum, *mut GLint);
    glGetProgramInfoLog: fn(GLuint, GLsizei, *mut GLsizei, *mut c_char);
    glDeleteProgram: fn(GLuint);
    glUseProgram: fn(GLuint);
    glGetUniformLocation: fn(GLuint, *const c_char) -> GLint;
    glUniform1i: fn(GLint, GLint);
    glUniform1f: fn(GLint, GLfloat);
    glUniform2f: fn(GLint, GLfloat, GLfloat);
    glUniform3f: fn(GLint, GLfloat, GLfloat, GLfloat);
    glUniformMatrix3fv: fn(GLint, GLsizei, GLboolean, *const GLfloat);
    glGenBuffers: fn(GLsizei, *mut GLuint);
    glDeleteBuffers: fn(GLsizei, *const GLuint);
    glBindBuffer: fn(GLenum, GLuint);
    glBufferData: fn(GLenum, GLsizeiptr, *const c_void, GLenum);
    glGenVertexArrays: fn(GLsizei, *mut GLuint);
    glDeleteVertexArrays: fn(GLsizei, *const GLuint);
    glBindVertexArray: fn(GLuint);
    glVertexAttribPointer: fn(GLuint, GLint, GLenum, GLboolean, GLsizei, *const c_void);
    glEnableVertexAttribArray: fn(GLuint);
    glDrawArrays: fn(GLenum, GLint, GLsizei);
    glFinish: fn();
    glBlitFramebuffer: fn(GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLbitfield, GLenum);
    glClear: fn(GLbitfield);
    glClearColor: fn(GLfloat, GLfloat, GLfloat, GLfloat);
}

/// One NV12 or 10-bit picture as EGL images, and the conversion to apply.
pub struct Nv12Images {
    /// Luma (`R8`) and interleaved chroma (`GR88`) EGL images; for 10-bit
    /// pictures `R16` and `GR1616`.
    pub images: [*mut c_void; 2],
    /// V on its own, for pictures whose chroma isn't interleaved: the chroma
    /// image above is then U (both `R8`, or `R16` in 10 bits).
    pub v: Option<*mut c_void>,
    /// The picture's size; the target texture gets this size.
    pub width: u32,
    pub height: u32,
    /// The part of the images the picture covers (the images can be larger:
    /// 1088 rows for 1080), in texture coordinates.
    pub scale: [f32; 2],
    pub matrix: [f32; 9],
    pub offset: [f32; 3],
}

/// One 4:2:0 picture: tightly packed planes (chroma rounded up for odd
/// sizes) and the conversion to apply.
pub struct Planes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub width: u32,
    pub height: u32,
    /// Column-major YUV → RGB matrix, applied after subtracting `offset`
    /// (both for values normalised to 0..1).
    pub matrix: [f32; 9],
    pub offset: [f32; 3],
}

/// One 10-bit 4:2:0 picture in P010 layout: 16-bit samples with the value
/// in the top 10 bits, luma then interleaved chroma (U, V), tightly packed
/// (chroma rounded up for odd sizes); and the conversion to apply, for
/// samples normalised to 0..1023 ([`Colorimetry::gpu_conversion_at`]
/// with 10 bits).
///
/// [`Colorimetry::gpu_conversion_at`]: hestia_media::Colorimetry::gpu_conversion_at
pub struct P010Planes<'a> {
    pub y: &'a [u16],
    pub uv: &'a [u16],
    pub width: u32,
    pub height: u32,
    pub matrix: [f32; 9],
    pub offset: [f32; 3],
}

/// The same picture, but as a decoder wrote it: rows wider than the picture,
/// and chroma either in two planes or interleaved in one. The renderer
/// uploads these where they lie, so the stream pays no copy into packed
/// storage. [`Self::uploads`] says whether a set of planes really holds a
/// `width` by `height` picture.
#[derive(Clone, Copy)]
pub struct StridedPlanes<'a> {
    pub y: &'a [u8],
    /// The blue-difference plane, then the red-difference one. With
    /// `chroma_interleaved` both name the same bytes — red one byte after
    /// blue — and only `u` goes up to the GPU.
    pub u: &'a [u8],
    pub v: &'a [u8],
    /// One plane holds both chroma samples of a pixel, next to each other.
    pub chroma_interleaved: bool,
    /// Bytes per row of each plane in memory; 0 for a row exactly as wide as
    /// the plane being uploaded.
    pub row_length: [usize; 3],
    pub width: u32,
    pub height: u32,
    pub matrix: [f32; 9],
    pub offset: [f32; 3],
}

impl<'a> StridedPlanes<'a> {
    /// The uploads for these planes — two for an interleaved picture, three
    /// otherwise — or why these bytes cannot hold the picture they claim.
    fn uploads(&self) -> Result<(Uploads<'a>, Layout), String> {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if w == 0 || h == 0 {
            return Err(format!("empty {w}x{h} picture"));
        }
        // A row of `samples` in memory, or the packed width when no stride
        // was given; never narrower than the picture.
        let row = |plane: usize, samples: usize| -> Result<usize, String> {
            let given = if self.row_length[plane] == 0 {
                samples
            } else {
                self.row_length[plane]
            };
            if given < samples {
                return Err(format!(
                    "plane {plane} rows hold {given} samples, fewer than a picture's {samples}"
                ));
            }
            Ok(given)
        };
        let luma_row = row(0, w)?;
        if self.y.len() < (h - 1) * luma_row + w {
            return Err(format!(
                "luma plane is {} bytes, too few for a {w}x{h} picture",
                self.y.len()
            ));
        }
        let luma = Upload::single(self.y, luma_row as GLsizei, w as GLsizei, h as GLsizei);
        let chroma = |plane: usize| -> Result<Upload<'a>, String> {
            let (data, stride) = (if plane == 1 { self.u } else { self.v }, row(plane, cw)?);
            if data.len() < (ch - 1) * stride + cw {
                return Err(format!(
                    "chroma plane {plane} is {} bytes, too few for a {cw}x{ch} picture",
                    data.len()
                ));
            }
            Ok(Upload::single(data, stride as GLsizei, cw as GLsizei, ch as GLsizei))
        };
        if !self.chroma_interleaved {
            let (u, v) = (chroma(1)?, chroma(2)?);
            return Ok((
                Uploads {
                    parts: [luma, u, v],
                    count: 3,
                },
                Layout::Planar,
            ));
        }
        // Interleaved: the plane is a row of pairs, which GL uploads as RG8,
        // and the red sample has to be the byte after the blue one.
        if !self.row_length[1].is_multiple_of(2) {
            return Err(format!(
                "interleaved chroma rows are {} bytes, not a whole number of pairs",
                self.row_length[1]
            ));
        }
        if self.v.as_ptr() as usize != self.u.as_ptr() as usize + 1 {
            return Err("the interleaved chroma planes are not one plane with red after blue".into());
        }
        let pairs = if self.row_length[1] == 0 {
            cw
        } else {
            self.row_length[1] / 2
        };
        if pairs < cw {
            return Err(format!("interleaved chroma rows hold {pairs} pairs, fewer than {cw}"));
        }
        // A reader ends the blue plane one byte before the last red sample,
        // which it counts as part of the red plane, so the last pair of the
        // last row is in the buffer but not in `u` on its own: the two slices
        // together say how far the bytes reach.
        let reach = self.u.len().max(self.v.len() + 1);
        if reach < (ch - 1) * pairs * 2 + cw * 2 {
            return Err(format!(
                "interleaved chroma planes reach {reach} bytes, too few for a {cw}x{ch} picture"
            ));
        }
        Ok((
            Uploads {
                parts: [
                    luma,
                    Upload::pair(self.u, pairs as GLsizei, cw as GLsizei, ch as GLsizei),
                    // Never uploaded: an interleaved picture samples two
                    // textures, and every plane has to fill a slot.
                    Upload::single(self.v, 0, 0, 0),
                ],
                count: 2,
            },
            Layout::Interleaved,
        ))
    }
}

/// The uploads of one picture: three when chroma is sampled from its own
/// planes, two when it is interleaved (the third slot then stands unused).
struct Uploads<'a> {
    parts: [Upload<'a>; 3],
    count: usize,
}

impl<'a> Uploads<'a> {
    fn used(&self) -> &[Upload<'a>] {
        &self.parts[..self.count]
    }
}

/// One plane going up to the GPU: its bytes, and how they lie in memory.
struct Upload<'a> {
    data: &'a [u8],
    /// `GL_R8`/`GL_RED` for a sample per texel, `GL_RG8`/`GL_RG` for an
    /// interleaved blue/red pair.
    internal: GLint,
    format: GLenum,
    /// Samples (texels) per row in memory, or 0 when a row is exactly as
    /// wide as the part being uploaded.
    row_length: GLsizei,
    width: GLsizei,
    height: GLsizei,
}

impl<'a> Upload<'a> {
    const fn single(data: &'a [u8], row_length: GLsizei, width: GLsizei, height: GLsizei) -> Self {
        Self {
            data,
            internal: GL_R8,
            format: GL_RED,
            row_length,
            width,
            height,
        }
    }

    const fn pair(data: &'a [u8], row_length: GLsizei, width: GLsizei, height: GLsizei) -> Self {
        Self {
            data,
            internal: GL_RG8,
            format: GL_RG,
            row_length,
            width,
            height,
        }
    }
}

/// How the pass's plane textures hold a picture: three planes of one sample
/// each, or a luma plane and an interleaved chroma pair. The shape decides
/// which program samples them, so a change allocates the textures again.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Layout {
    #[default]
    Planar,
    Interleaved,
}

/// The maths the quad is drawn with: a program, the locations of its
/// uniforms, and the values to put in them.
struct Conversion {
    program: GLuint,
    u_matrix: GLint,
    u_offset: GLint,
    /// The interleaved program's `u_scale`, which places a picture inside
    /// textures that may be bigger than it; the three-plane program has no
    /// such uniform.
    u_scale: Option<GLint>,
    scale: [f32; 2],
    matrix: [f32; 9],
    offset: [f32; 3],
}

/// Uploads the planes into the pass's textures, allocating them again when
/// the size or the shape changed. The caller's saved state puts the pixel
/// store and texture bindings back.
unsafe fn upload_planes(
    gl: &Gl,
    o: &mut Objects,
    layout: Layout,
    size: (u32, u32),
    uploads: &[Upload<'_>],
) -> Result<bool, String> {
    unsafe {
        (gl.glBindBuffer)(GL_PIXEL_UNPACK_BUFFER, 0);
        (gl.glPixelStorei)(GL_UNPACK_ALIGNMENT, 1);
        (gl.glPixelStorei)(GL_UNPACK_SKIP_ROWS, 0);
        (gl.glPixelStorei)(GL_UNPACK_SKIP_PIXELS, 0);
        let resized = resize_target(gl, o, size)?;
        if o.planes_size != size || o.planes_layout != layout {
            for (i, upload) in uploads.iter().enumerate() {
                (gl.glActiveTexture)(GL_TEXTURE0 + i as GLenum);
                (gl.glBindTexture)(GL_TEXTURE_2D, o.planes[i]);
                (gl.glTexImage2D)(
                    GL_TEXTURE_2D,
                    0,
                    upload.internal,
                    upload.width,
                    upload.height,
                    0,
                    upload.format,
                    GL_UNSIGNED_BYTE,
                    ptr::null(),
                );
            }
            o.planes_size = size;
            o.planes_layout = layout;
        }
        // Preserve asynchronous PBO uploads for packed I420. A strided
        // plane can share its backing slice with other planes, so upload
        // those rows directly without copying unrelated padding.
        let offsets = if let [y, u, v] = uploads
            && layout == Layout::Planar
            && uploads.iter().all(|part| part.row_length == 0)
        {
            let exact = [y, u, v].map(|part| &part.data[..part.width as usize * part.height as usize]);
            upload_buffer(gl, &mut o.unpack, &mut o.unpack_failed, &exact)
        } else {
            None
        };
        if offsets.is_none() {
            (gl.glBindBuffer)(GL_PIXEL_UNPACK_BUFFER, 0);
        }
        for (i, upload) in uploads.iter().enumerate() {
            (gl.glActiveTexture)(GL_TEXTURE0 + i as GLenum);
            if let Some(bind_sampler) = gl.glBindSampler {
                bind_sampler(i as GLuint, 0);
            }
            (gl.glBindTexture)(GL_TEXTURE_2D, o.planes[i]);
            // Rows in memory can be wider than the picture: this is the only
            // difference between uploading packed planes and strided ones.
            (gl.glPixelStorei)(GL_UNPACK_ROW_LENGTH, upload.row_length);
            (gl.glTexSubImage2D)(
                GL_TEXTURE_2D,
                0,
                0,
                0,
                upload.width,
                upload.height,
                upload.format,
                GL_UNSIGNED_BYTE,
                match &offsets {
                    Some(offsets) => offsets[i] as *const c_void,
                    None => upload.data.as_ptr().cast(),
                },
            );
        }
        if offsets.is_some() {
            (gl.glBindBuffer)(GL_PIXEL_UNPACK_BUFFER, 0);
        }
        (gl.glPixelStorei)(GL_UNPACK_ROW_LENGTH, 0);
        let error = (gl.glGetError)();
        if error != GL_NO_ERROR {
            return Err(format!("GL error {error:#x} uploading the video planes"));
        }
        Ok(resized)
    }
}

/// Draws the quad that turns the bound planes into the target texture.
unsafe fn draw_quad(gl: &Gl, o: &Objects, size: (u32, u32), conversion: &Conversion) {
    unsafe {
        (gl.glBindFramebuffer)(GL_FRAMEBUFFER, o.fbo);
        (gl.glViewport)(0, 0, size.0 as GLsizei, size.1 as GLsizei);
        for cap in DISABLED_CAPS {
            (gl.glDisable)(cap);
        }
        (gl.glColorMask)(GL_TRUE, GL_TRUE, GL_TRUE, GL_TRUE);
        (gl.glUseProgram)(conversion.program);
        (gl.glUniformMatrix3fv)(conversion.u_matrix, 1, GL_FALSE, conversion.matrix.as_ptr());
        let [y, u, v] = conversion.offset;
        (gl.glUniform3f)(conversion.u_offset, y, u, v);
        if let Some(u_scale) = conversion.u_scale {
            let [sx, sy] = conversion.scale;
            (gl.glUniform2f)(u_scale, sx, sy);
        }
        (gl.glBindVertexArray)(o.vao);
        (gl.glDrawArrays)(GL_TRIANGLE_STRIP, 0, 4);
    }
}

const VERTEX_BODY: &str = "
in vec2 a_pos;
out vec2 v_uv;
void main() {
    v_uv = a_pos * 0.5 + 0.5;
    gl_Position = vec4(a_pos, 0.0, 1.0);
}";

// Row 0 of the planes (the picture's top) lands in row 0 of the target
// texture: the top-left origin the toolkit expects of borrowed textures.
// Chroma is sampled bilinearly, which upsamples it more smoothly than the
// CPU path's sample repetition.
const FRAGMENT_BODY: &str = "
uniform sampler2D u_y;
uniform sampler2D u_u;
uniform sampler2D u_v;
uniform mat3 u_matrix;
uniform vec3 u_offset;
in vec2 v_uv;
out vec4 frag_color;
void main() {
    vec3 yuv = vec3(texture(u_y, v_uv).r, texture(u_u, v_uv).r, texture(u_v, v_uv).r) - u_offset;
    frag_color = vec4(clamp(u_matrix * yuv, 0.0, 1.0), 1.0);
}";

// Luma from one texture, both chroma samples from the other (GR88: U in red,
// V in green). The images can be larger than the picture: `u_scale` keeps
// the sampling inside it. With `u_split`, chroma isn't interleaved: `u_uv`
// holds U and `u_v` holds V.
const NV12_FRAGMENT_BODY: &str = "
uniform sampler2D u_y;
uniform sampler2D u_uv;
uniform sampler2D u_v;
uniform bool u_split;
uniform mat3 u_matrix;
uniform vec3 u_offset;
uniform vec2 u_scale;
in vec2 v_uv;
out vec4 frag_color;
// Chroma stops at the centre of the picture's last sample: past it, the
// filter would blend in what lies under the picture (1080p comes in 1088
// rows), which some encoders leave green.
vec2 chroma_uv(vec2 uv) {
    vec2 shown = ceil(floor(u_scale * vec2(textureSize(u_y, 0)) + 0.5) / 2.0);
    return min(uv, (shown - 0.5) / vec2(textureSize(u_uv, 0)));
}
void main() {
    vec2 uv = v_uv * u_scale;
    vec2 cuv = chroma_uv(uv);
    vec2 chroma = u_split ? vec2(texture(u_uv, cuv).r, texture(u_v, cuv).r) : texture(u_uv, cuv).rg;
    vec3 yuv = vec3(texture(u_y, uv).r, chroma) - u_offset;
    frag_color = vec4(clamp(u_matrix * yuv, 0.0, 1.0), 1.0);
}";

// P010: 16-bit normalised samples hold the 10-bit code times 64, so
// `u_sample_scale` (65535 / 65472) turns them into code / 1023 before the
// usual matrix. The result stays in the stream's own (PQ) encoding: R'G'B',
// written to a 10-bit target, not converted to light. Decoder images can be
// larger than the picture: `u_scale` keeps the sampling inside it. With
// `u_split`, chroma isn't interleaved: `u_uv` holds U and `u_v` holds V.
const P010_FRAGMENT_BODY: &str = "
precision highp sampler2D;
uniform sampler2D u_y;
uniform sampler2D u_uv;
uniform sampler2D u_v;
uniform bool u_split;
uniform mat3 u_matrix;
uniform vec3 u_offset;
uniform vec2 u_scale;
uniform float u_sample_scale;
in vec2 v_uv;
out vec4 frag_color;
// Chroma stops at the centre of the picture's last sample: past it, the
// filter would blend in what lies under the picture (1080p comes in 1088
// rows), which some encoders leave green.
vec2 chroma_uv(vec2 uv) {
    vec2 shown = ceil(floor(u_scale * vec2(textureSize(u_y, 0)) + 0.5) / 2.0);
    return min(uv, (shown - 0.5) / vec2(textureSize(u_uv, 0)));
}
void main() {
    vec2 uv = v_uv * u_scale;
    vec2 cuv = chroma_uv(uv);
    vec2 chroma = u_split ? vec2(texture(u_uv, cuv).r, texture(u_v, cuv).r) : texture(u_uv, cuv).rg;
    vec3 yuv = vec3(texture(u_y, uv).r, chroma) * u_sample_scale - u_offset;
    frag_color = vec4(clamp(u_matrix * yuv, 0.0, 1.0), 1.0);
}";

// PQ (SMPTE ST 2084) R'G'B' in BT.2020, as the 10-bit pass writes it, to
// SDR for the window: PQ to light, BT.2020 to BT.709 primaries, the
// brightest channel rolled off with the BT.2390 EETF (in PQ, from the
// source's peak to SDR white), then the sRGB curve. `u_white` is the light
// level that becomes SDR white (BT.2408's 203 cd/m² graphics white).
const TONE_MAP_FRAGMENT_BODY: &str = "
precision highp sampler2D;
uniform sampler2D u_hdr;
uniform float u_source_pq;
uniform float u_white;
uniform float u_white_pq;
uniform bool u_pq;
in vec2 v_uv;
out vec4 frag_color;
const float M1 = 0.1593017578125;
const float M2 = 78.84375;
const float C1 = 0.8359375;
const float C2 = 18.8515625;
const float C3 = 18.6875;
vec3 pq_to_light(vec3 e) {
    vec3 p = pow(clamp(e, 0.0, 1.0), vec3(1.0 / M2));
    return 10000.0 * pow(max(p - C1, 0.0) / (C2 - C3 * p), vec3(1.0 / M1));
}
float light_to_pq(float l) {
    float y = pow(clamp(l / 10000.0, 0.0, 1.0), M1);
    return pow((C1 + C2 * y) / (1.0 + C3 * y), M2);
}
float eetf(float e) {
    float e1 = min(e / u_source_pq, 1.0);
    float top = u_white_pq / u_source_pq;
    float knee = max(1.5 * top - 0.5, 0.0);
    if (e1 <= knee) {
        return e;
    }
    float t = (e1 - knee) / (1.0 - knee);
    float t2 = t * t;
    float t3 = t2 * t;
    float e2 = (2.0 * t3 - 3.0 * t2 + 1.0) * knee + (t3 - 2.0 * t2 + t) * (1.0 - knee) + (-2.0 * t3 + 3.0 * t2) * top;
    return e2 * u_source_pq;
}
vec3 srgb(vec3 l) {
    return mix(l * 12.92, 1.055 * pow(l, vec3(1.0 / 2.4)) - 0.055, step(vec3(0.0031308), l));
}
void main() {
    if (!u_pq) {
        // Already SDR (10-bit video the host sent as SDR).
        frag_color = vec4(texture(u_hdr, v_uv).rgb, 1.0);
        return;
    }
    const mat3 BT2020_TO_BT709 = mat3(
        1.6605, -0.1246, -0.0182,
        -0.5876, 1.1329, -0.1006,
        -0.0728, -0.0083, 1.1187);
    vec3 light = max(BT2020_TO_BT709 * pq_to_light(texture(u_hdr, v_uv).rgb), 0.0);
    float peak = max(max(light.r, light.g), light.b);
    if (peak > 0.0 && u_source_pq > u_white_pq) {
        float mapped = pq_to_light(vec3(eetf(light_to_pq(peak)))).r;
        light *= mapped / peak;
    }
    frag_color = vec4(srgb(clamp(light / u_white, 0.0, 1.0)), 1.0);
}";

/// The light level SDR white stands for when HDR video is shown in SDR
/// (BT.2408 graphics white), in cd/m².
pub const SDR_WHITE_NITS: f32 = 203.0;

/// The PQ (SMPTE ST 2084) signal for `nits` cd/m².
pub fn pq_from_nits(nits: f32) -> f32 {
    const M1: f64 = 0.1593017578125;
    const M2: f64 = 78.84375;
    const C1: f64 = 0.8359375;
    const C2: f64 = 18.8515625;
    const C3: f64 = 18.6875;
    let y = (f64::from(nits) / 10000.0).clamp(0.0, 1.0).powf(M1);
    ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2) as f32
}

/// How a picture fills a window, as the stream view's video scale setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoScale {
    /// Whole, centred, with bars.
    #[default]
    Fit,
    /// Covers the window, centred, its edges cut off.
    Fill,
    /// Covers the window exactly, its aspect ratio changed.
    Stretch,
}

impl VideoScale {
    /// The stream view's `video-scale` value (0 fit, 1 fill, 2 stretch).
    pub fn from_setting(value: i32) -> Self {
        match value {
            1 => Self::Fill,
            2 => Self::Stretch,
            _ => Self::Fit,
        }
    }
}

/// Where a `picture`-sized image goes in a `window`, centred:
/// `(x, y, width, height)` from the window's top-left corner. With
/// [`VideoScale::Fill`] it can start before the window and end past it.
pub fn place_picture(picture: (u32, u32), window: (u32, u32), scale: VideoScale) -> (GLint, GLint, GLint, GLint) {
    let (ww, wh) = (i64::from(window.0), i64::from(window.1));
    if picture.0 == 0 || picture.1 == 0 {
        // No picture size to keep: the whole window.
        return (0, 0, ww as GLint, wh as GLint);
    }
    let (pw, ph) = (i64::from(picture.0), i64::from(picture.1));
    // Is the picture at least as wide as the window, by aspect ratio
    // (cross-multiplied, so exact)?
    let wider = pw * wh >= ph * ww;
    let (w, h) = match scale {
        VideoScale::Stretch => (ww, wh),
        VideoScale::Fit if wider => (ww, (ww * ph / pw).min(wh)),
        VideoScale::Fit => ((wh * pw / ph).min(ww), wh),
        VideoScale::Fill if wider => ((wh * pw / ph).max(ww), wh),
        VideoScale::Fill => (ww, (ww * ph / pw).max(wh)),
    };
    // Rounded down, as the stream view does with whole pixels.
    let start = |outer: i64, inner: i64| (outer - inner).div_euclid(2);
    (start(ww, w) as GLint, start(wh, h) as GLint, w as GLint, h as GLint)
}

/// Whether the context lists `name` (indexed strings on OpenGL 3 and
/// OpenGL ES 3, the single string otherwise).
unsafe fn has_gl_extension(gl: &Gl, name: &str) -> bool {
    unsafe {
        let matches = |s: *const u8| !s.is_null() && CStr::from_ptr(s.cast()).to_bytes() == name.as_bytes();
        if let Some(get_stringi) = gl.glGetStringi {
            let mut count = 0;
            (gl.glGetIntegerv)(GL_NUM_EXTENSIONS, &mut count);
            if (gl.glGetError)() == GL_NO_ERROR {
                return (0..count.max(0) as GLuint).any(|i| matches(get_stringi(GL_EXTENSIONS, i)));
            }
        }
        let all = (gl.glGetString)(GL_EXTENSIONS);
        !all.is_null()
            && CStr::from_ptr(all.cast())
                .to_string_lossy()
                .split_whitespace()
                .any(|e| e == name)
    }
}

/// Whether `GL_VERSION` names OpenGL ES, and its major and minor version.
fn parse_version(version: &str) -> Option<(bool, u32, u32)> {
    let es = version.starts_with("OpenGL ES");
    version.split_whitespace().find_map(|w| {
        let mut parts = w.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts
            .next()?
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>();
        Some((es, major, minor.parse::<u32>().unwrap_or(0)))
    })
}

/// The GLSL dialect for the current context, from its `GL_VERSION`.
fn shader_header(version: &str) -> Result<&'static str, String> {
    match parse_version(version) {
        Some((true, 3.., _)) => Ok("#version 300 es\nprecision highp float;\n"),
        Some((false, 4.., _) | (false, 3, 2..)) => Ok("#version 150\n"),
        Some((false, 3, 1)) => Ok("#version 140\n"),
        Some((false, 3, 0)) => Ok("#version 130\n"),
        _ => Err(format!("needs OpenGL 3 or OpenGL ES 3, the context is {version:?}")),
    }
}

/// Sampler objects are core in OpenGL ES 3.0 and OpenGL 3.3. Older desktop
/// contexts may still hand out an entry point for them (GLX and EGL return
/// one for any name), so the version decides.
fn has_samplers(version: &str) -> bool {
    matches!(
        parse_version(version),
        Some((true, 3.., _) | (false, 4.., _) | (false, 3, 3..))
    )
}

#[derive(Default)]
struct Objects {
    program: GLuint,
    u_matrix: GLint,
    u_offset: GLint,
    vbo: GLuint,
    vao: GLuint,
    /// Y, U, V.
    planes: [GLuint; 3],
    /// The size the plane textures are allocated for.
    planes_size: (u32, u32),
    /// The pixel buffer the planes are uploaded through (0: none yet, or
    /// the context can't map buffers).
    unpack: GLuint,
    /// Whether uploading through `unpack` failed once: client memory from
    /// then on.
    unpack_failed: bool,
    /// Whether they are allocated as three single-sample planes or a luma
    /// plane plus an interleaved chroma pair; a change reallocates them.
    planes_layout: Layout,
    fbo: GLuint,
    target: GLuint,
    size: (u32, u32),
    /// The NV12 program and textures, made for the first NV12 picture.
    nv12: Option<Nv12Objects>,
    /// The 10-bit program, planes and target, made for the first P010
    /// picture.
    p010: Option<P010Objects>,
    /// The PQ-to-SDR program, made for the first 10-bit picture shown in
    /// SDR.
    tone_map: Option<ToneMapObjects>,
}

#[derive(Default)]
struct ToneMapObjects {
    program: GLuint,
    u_source_pq: GLint,
    u_white: GLint,
    u_white_pq: GLint,
    u_pq: GLint,
}

#[derive(Default)]
struct P010Objects {
    program: GLuint,
    u_matrix: GLint,
    u_offset: GLint,
    u_scale: GLint,
    u_v: GLint,
    u_split: GLint,
    /// Luma (`R16`), chroma (`RG16`), uploaded.
    planes: [GLuint; 2],
    /// Luma, chroma (or U), V when separate; their storage comes from a
    /// decoder's EGL images.
    images: [GLuint; 3],
    planes_size: (u32, u32),
    /// The 10-bit (`RGB10_A2`) target and its framebuffer.
    fbo: GLuint,
    target: GLuint,
    size: (u32, u32),
}

#[derive(Default)]
struct Nv12Objects {
    program: GLuint,
    u_matrix: GLint,
    u_offset: GLint,
    u_scale: GLint,
    u_v: GLint,
    u_split: GLint,
    /// Luma, chroma (or U), V when separate; their storage comes from EGL
    /// images.
    textures: [GLuint; 3],
}

/// The conversion pass of one GL context.
pub struct YuvPass {
    gl: Gl,
    header: &'static str,
    /// The context's `GL_VERSION`.
    pub version: String,
    objects: Option<Objects>,
    /// 16-bit normalised textures (`R16`, `RG16`): core in OpenGL 3,
    /// `GL_EXT_texture_norm16` in OpenGL ES.
    norm16: bool,
}

impl YuvPass {
    /// Upload a decoder's pooled I420 planes into the persistent textures.
    pub fn draw_picture(
        &mut self,
        picture: &hestia_media::native_picture::PlanarPicture,
    ) -> Result<(u32, bool), String> {
        let (y, u, v) = picture.planes();
        let (matrix, offset) = picture.colorimetry.gpu_conversion();
        self.draw(&Planes {
            y,
            u,
            v,
            width: picture.width,
            height: picture.height,
            matrix,
            offset,
        })
    }

    /// The context makes textures from EGL images ([`Self::draw_nv12`]).
    pub fn draws_egl_images(&self) -> bool {
        self.gl.glEGLImageTargetTexture2DOES.is_some()
    }

    /// The context can draw 10-bit pictures ([`Self::draw_p010`]).
    pub fn draws_ten_bit(&self) -> bool {
        self.norm16
    }

    /// Converts a 10-bit picture into the pass's 10-bit (`RGB10_A2`) target
    /// texture, a different one from [`Self::draw`]'s; returns it and
    /// whether it was (re)allocated. The values stay in the picture's own
    /// encoding (PQ for HDR10). The context must be current.
    pub fn draw_p010(&mut self, planes: &P010Planes<'_>) -> Result<(GLuint, bool), String> {
        if !self.norm16 {
            return Err("the context has no 16-bit textures (GL_EXT_texture_norm16)".into());
        }
        let (w, h) = (planes.width as usize, planes.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if w == 0 || h == 0 || planes.y.len() < w * h || planes.uv.len() < 2 * cw * ch {
            return Err(format!("short P010 planes for a {w}x{h} picture"));
        }
        // SAFETY: the context is current; every pointer passed below is
        // either null, an offset into the bound pixel buffer, or into the
        // slices checked above.
        unsafe {
            let gl = &self.gl;
            for _ in 0..16 {
                if (gl.glGetError)() == GL_NO_ERROR {
                    break;
                }
            }
            let saved = SavedState::save(gl);
            let result = self.draw_p010_saved(planes);
            saved.restore(&self.gl);
            result
        }
    }

    /// Converts a 10-bit HDR10 (PQ, BT.2020) picture for an SDR window:
    /// [`Self::draw_p010`], then tone-mapped into the RGBA target
    /// [`Self::draw`] uses; returns like it. `source_peak_nits` is the
    /// brightest the content gets (its mastering peak or MaxCLL; 1000 when
    /// unknown): brighter than [`SDR_WHITE_NITS`] rolls off toward white.
    /// `None` for a picture that is SDR already (10-bit video the host sent
    /// as SDR): it is copied as it is.
    pub fn draw_p010_sdr(
        &mut self,
        planes: &P010Planes<'_>,
        source_peak_nits: Option<f32>,
    ) -> Result<(GLuint, bool), String> {
        let (hdr, _) = self.draw_p010(planes)?;
        // SAFETY: the context is current; `hdr` is the pass's own 10-bit
        // target, just drawn.
        unsafe {
            let gl = &self.gl;
            let saved = SavedState::save(gl);
            let result = self.tone_map_saved(hdr, (planes.width, planes.height), source_peak_nits);
            saved.restore(&self.gl);
            result
        }
    }

    unsafe fn tone_map_saved(
        &mut self,
        hdr: GLuint,
        size: (u32, u32),
        source_peak_nits: Option<f32>,
    ) -> Result<(GLuint, bool), String> {
        unsafe {
            let (gl, Some(o)) = (&self.gl, self.objects.as_mut()) else {
                return Err("no GL objects".into());
            };
            if o.tone_map.is_none() {
                o.tone_map = Some(create_tone_map_objects(gl, self.header)?);
            }
            let resized = resize_target(gl, o, size)?;
            let Some(t) = o.tone_map.as_ref() else {
                return Err("no tone-mapping objects".into());
            };
            (gl.glActiveTexture)(GL_TEXTURE0);
            if let Some(bind_sampler) = gl.glBindSampler {
                bind_sampler(0, 0);
            }
            (gl.glBindTexture)(GL_TEXTURE_2D, hdr);
            (gl.glBindFramebuffer)(GL_FRAMEBUFFER, o.fbo);
            (gl.glViewport)(0, 0, size.0 as GLsizei, size.1 as GLsizei);
            for cap in DISABLED_CAPS {
                (gl.glDisable)(cap);
            }
            (gl.glColorMask)(GL_TRUE, GL_TRUE, GL_TRUE, GL_TRUE);
            (gl.glUseProgram)(t.program);
            (gl.glUniform1i)(t.u_pq, GLint::from(source_peak_nits.is_some()));
            let peak = source_peak_nits
                .filter(|nits| nits.is_finite() && *nits > 0.0)
                .unwrap_or(1000.0);
            (gl.glUniform1f)(t.u_source_pq, pq_from_nits(peak));
            (gl.glUniform1f)(t.u_white, SDR_WHITE_NITS);
            (gl.glUniform1f)(t.u_white_pq, pq_from_nits(SDR_WHITE_NITS));
            (gl.glBindVertexArray)(o.vao);
            (gl.glDrawArrays)(GL_TRIANGLE_STRIP, 0, 4);
            match (gl.glGetError)() {
                GL_NO_ERROR => Ok((o.target, resized)),
                e => Err(format!("GL error {e:#x} tone-mapping the 10-bit video")),
            }
        }
    }

    /// Copies the last [`Self::draw_p010`] picture into framebuffer 0 of a
    /// `window`-sized surface, placed as `scale` says with black around it,
    /// the picture's top towards the window's top. The context must be
    /// current and framebuffer 0 the window's.
    pub fn present_ten_bit(&self, window: (u32, u32), scale: VideoScale) -> Result<(), String> {
        let Some(p) = self.objects.as_ref().and_then(|o| o.p010.as_ref()) else {
            return Err("no 10-bit picture drawn".into());
        };
        let (x, y, w, h) = place_picture(p.size, window, scale);
        let gl = &self.gl;
        // SAFETY: the context is current; `p.fbo` is the pass's complete
        // 10-bit framebuffer.
        unsafe {
            let saved = SavedState::save(gl);
            (gl.glBindFramebuffer)(GL_DRAW_FRAMEBUFFER, 0);
            (gl.glViewport)(0, 0, window.0 as GLsizei, window.1 as GLsizei);
            for cap in DISABLED_CAPS {
                (gl.glDisable)(cap);
            }
            (gl.glColorMask)(GL_TRUE, GL_TRUE, GL_TRUE, GL_TRUE);
            // PQ code 0 is black.
            (gl.glClearColor)(0.0, 0.0, 0.0, 1.0);
            (gl.glClear)(GL_COLOR_BUFFER_BIT);
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, p.fbo);
            // The picture's row 0 is its top; framebuffer 0's row 0 is the
            // bottom: the destination rows are flipped.
            let top = window.1 as GLint - y;
            (gl.glBlitFramebuffer)(
                0,
                0,
                p.size.0 as GLint,
                p.size.1 as GLint,
                x,
                top,
                x + w,
                top - h,
                GL_COLOR_BUFFER_BIT,
                GL_LINEAR as GLenum,
            );
            let error = (gl.glGetError)();
            saved.restore(gl);
            match error {
                GL_NO_ERROR => Ok(()),
                e => Err(format!("GL error {e:#x} showing the 10-bit video")),
            }
        }
    }

    /// Makes the window (the framebuffer bound now) fully transparent, over
    /// whatever background the toolkit cleared it with for this frame.
    pub fn clear_window(&self) {
        let gl = &self.gl;
        // SAFETY: the context is current.
        unsafe {
            let saved = SavedState::save(gl);
            for cap in DISABLED_CAPS {
                (gl.glDisable)(cap);
            }
            (gl.glColorMask)(GL_TRUE, GL_TRUE, GL_TRUE, GL_TRUE);
            (gl.glClearColor)(0.0, 0.0, 0.0, 0.0);
            (gl.glClear)(GL_COLOR_BUFFER_BIT);
            saved.restore(gl);
        }
    }

    /// The framebuffer holding the converted 10-bit picture (for tests
    /// reading it back).
    pub fn ten_bit_framebuffer(&self) -> Option<GLuint> {
        self.objects.as_ref()?.p010.as_ref().map(|p| p.fbo)
    }

    unsafe fn draw_p010_saved(&mut self, planes: &P010Planes<'_>) -> Result<(GLuint, bool), String> {
        unsafe {
            if self.objects.is_none() {
                self.objects = Some(create_objects(&self.gl, self.header)?);
            }
            let (gl, Some(o)) = (&self.gl, self.objects.as_mut()) else {
                return Err("no GL objects".into());
            };
            if o.p010.is_none() {
                o.p010 = Some(create_p010_objects(gl, self.header)?);
            }
            let size = (planes.width, planes.height);
            let (w, h) = (size.0 as GLsizei, size.1 as GLsizei);
            let (cw, ch) = (size.0.div_ceil(2) as GLsizei, size.1.div_ceil(2) as GLsizei);
            for (name, value) in [
                (GL_UNPACK_ALIGNMENT, 2),
                (GL_UNPACK_ROW_LENGTH, 0),
                (GL_UNPACK_SKIP_ROWS, 0),
                (GL_UNPACK_SKIP_PIXELS, 0),
            ] {
                (gl.glPixelStorei)(name, value);
            }
            let Some(p) = o.p010.as_mut() else {
                return Err("no P010 objects".into());
            };
            let resized = resize_p010_target(gl, p, size)?;
            let formats = [(GL_R16, GL_RED, w, h), (GL_RG16, GL_RG, cw, ch)];
            if p.planes_size != size {
                for (i, (internal, format, pw, ph)) in formats.into_iter().enumerate() {
                    (gl.glActiveTexture)(GL_TEXTURE0 + i as GLenum);
                    (gl.glBindTexture)(GL_TEXTURE_2D, p.planes[i]);
                    (gl.glTexImage2D)(
                        GL_TEXTURE_2D,
                        0,
                        internal,
                        pw,
                        ph,
                        0,
                        format,
                        GL_UNSIGNED_SHORT,
                        ptr::null(),
                    );
                }
                p.planes_size = size;
            }
            let bytes = |plane: &[u16], len: usize| std::slice::from_raw_parts(plane.as_ptr().cast::<u8>(), len * 2);
            let data = [
                bytes(planes.y, w as usize * h as usize),
                bytes(planes.uv, 2 * cw as usize * ch as usize),
            ];
            let offsets = upload_buffer(gl, &mut o.unpack, &mut o.unpack_failed, &data);
            if offsets.is_none() {
                (gl.glBindBuffer)(GL_PIXEL_UNPACK_BUFFER, 0);
            }
            let Some(p) = o.p010.as_ref() else {
                return Err("no P010 objects".into());
            };
            for (i, (_, format, pw, ph)) in formats.into_iter().enumerate() {
                (gl.glActiveTexture)(GL_TEXTURE0 + i as GLenum);
                if let Some(bind_sampler) = gl.glBindSampler {
                    bind_sampler(i as GLuint, 0);
                }
                (gl.glBindTexture)(GL_TEXTURE_2D, p.planes[i]);
                let source = match &offsets {
                    Some(offsets) => offsets[i] as *const c_void,
                    None => data[i].as_ptr().cast(),
                };
                (gl.glTexSubImage2D)(GL_TEXTURE_2D, 0, 0, 0, pw, ph, format, GL_UNSIGNED_SHORT, source);
            }
            if offsets.is_some() {
                (gl.glBindBuffer)(GL_PIXEL_UNPACK_BUFFER, 0);
            }
            run_p010(
                gl,
                o.vao,
                p,
                &p.planes,
                (planes.matrix, planes.offset, [1.0, 1.0]),
                size,
            )?;
            Ok((p.target, resized))
        }
    }

    /// [`Self::draw_p010`] for a picture in a decoder's GPU memory: luma
    /// (`R16`) and interleaved chroma (`GR1616`) EGL images of P010 planes,
    /// or luma, U and V (`R16` each).
    /// The images are only read.
    pub fn draw_p010_images(&mut self, picture: &Nv12Images) -> Result<(GLuint, bool), String> {
        if !self.norm16 {
            return Err("the context has no 16-bit textures (GL_EXT_texture_norm16)".into());
        }
        if picture.width == 0 || picture.height == 0 || picture.images.iter().chain(&picture.v).any(|i| i.is_null()) {
            return Err("an empty 10-bit picture".into());
        }
        let Some(bind_image) = self.gl.glEGLImageTargetTexture2DOES else {
            return Err("the context cannot make textures from EGL images (GL_OES_EGL_image)".into());
        };
        // SAFETY: the context is current; the images are live EGL images of
        // its display (the caller keeps them until this returns).
        unsafe {
            let gl = &self.gl;
            for _ in 0..16 {
                if (gl.glGetError)() == GL_NO_ERROR {
                    break;
                }
            }
            let saved = SavedState::save(gl);
            let result = self.draw_p010_images_saved(picture, bind_image);
            saved.restore(&self.gl);
            result
        }
    }

    unsafe fn draw_p010_images_saved(
        &mut self,
        picture: &Nv12Images,
        bind_image: unsafe extern "system" fn(GLenum, *mut c_void),
    ) -> Result<(GLuint, bool), String> {
        unsafe {
            if self.objects.is_none() {
                self.objects = Some(create_objects(&self.gl, self.header)?);
            }
            let (gl, Some(o)) = (&self.gl, self.objects.as_mut()) else {
                return Err("no GL objects".into());
            };
            if o.p010.is_none() {
                o.p010 = Some(create_p010_objects(gl, self.header)?);
            }
            let Some(p) = o.p010.as_mut() else {
                return Err("no P010 objects".into());
            };
            let size = (picture.width, picture.height);
            let resized = resize_p010_target(gl, p, size)?;
            for (i, image) in picture.images.into_iter().chain(picture.v).enumerate() {
                (gl.glActiveTexture)(GL_TEXTURE0 + i as GLenum);
                (gl.glBindTexture)(GL_TEXTURE_2D, p.images[i]);
                bind_image(GL_TEXTURE_2D, image);
            }
            let error = (gl.glGetError)();
            if error != GL_NO_ERROR {
                return Err(format!("GL error {error:#x} binding the 10-bit picture's EGL images"));
            }
            run_p010(
                gl,
                o.vao,
                p,
                if picture.v.is_some() { &p.images } else { &p.images[..2] },
                (picture.matrix, picture.offset, picture.scale),
                size,
            )?;
            Ok((p.target, resized))
        }
    }

    /// [`Self::draw_p010_sdr`] for [`Self::draw_p010_images`]' pictures.
    pub fn draw_p010_images_sdr(
        &mut self,
        picture: &Nv12Images,
        source_peak_nits: Option<f32>,
    ) -> Result<(GLuint, bool), String> {
        let (hdr, _) = self.draw_p010_images(picture)?;
        // SAFETY: as in `draw_p010_sdr`.
        unsafe {
            let gl = &self.gl;
            let saved = SavedState::save(gl);
            let result = self.tone_map_saved(hdr, (picture.width, picture.height), source_peak_nits);
            saved.restore(&self.gl);
            result
        }
    }
}

/// (Re)allocates the 10-bit target for a `size` picture; whether it did.
unsafe fn resize_p010_target(gl: &Gl, p: &mut P010Objects, size: (u32, u32)) -> Result<bool, String> {
    if p.size == size {
        return Ok(false);
    }
    // SAFETY: the context is current; the pass's own objects.
    unsafe {
        allocate_target(
            gl,
            p.fbo,
            p.target,
            GL_RGB10_A2,
            GL_RGBA,
            GL_UNSIGNED_INT_2_10_10_10_REV,
            size,
        )?;
    }
    p.size = size;
    Ok(true)
}

/// Draws `textures` (luma, chroma; or luma, U, V) with the P010 program into the 10-bit
/// target; `conversion` is the matrix, offset and sampling scale.
unsafe fn run_p010(
    gl: &Gl,
    vao: GLuint,
    p: &P010Objects,
    textures: &[GLuint],
    (matrix, offset, scale): ([f32; 9], [f32; 3], [f32; 2]),
    size: (u32, u32),
) -> Result<(), String> {
    // SAFETY: the context is current; the pass's own objects.
    unsafe {
        for (i, &texture) in textures.iter().enumerate() {
            (gl.glActiveTexture)(GL_TEXTURE0 + i as GLenum);
            if let Some(bind_sampler) = gl.glBindSampler {
                bind_sampler(i as GLuint, 0);
            }
            (gl.glBindTexture)(GL_TEXTURE_2D, texture);
        }
        (gl.glBindFramebuffer)(GL_FRAMEBUFFER, p.fbo);
        (gl.glViewport)(0, 0, size.0 as GLsizei, size.1 as GLsizei);
        for cap in DISABLED_CAPS {
            (gl.glDisable)(cap);
        }
        (gl.glColorMask)(GL_TRUE, GL_TRUE, GL_TRUE, GL_TRUE);
        (gl.glUseProgram)(p.program);
        (gl.glUniformMatrix3fv)(p.u_matrix, 1, GL_FALSE, matrix.as_ptr());
        let [y, u, v] = offset;
        (gl.glUniform3f)(p.u_offset, y, u, v);
        let [sx, sy] = scale;
        (gl.glUniform2f)(p.u_scale, sx, sy);
        // Without a V texture, its sampler stays on the chroma one: never on
        // a unit holding the toolkit's texture.
        let split = textures.len() == 3;
        (gl.glUniform1i)(p.u_split, GLint::from(split));
        (gl.glUniform1i)(p.u_v, if split { 2 } else { 1 });
        (gl.glBindVertexArray)(vao);
        (gl.glDrawArrays)(GL_TRIANGLE_STRIP, 0, 4);
        match (gl.glGetError)() {
            GL_NO_ERROR => Ok(()),
            e => Err(format!("GL error {e:#x} drawing the 10-bit video")),
        }
    }
}

impl YuvPass {
    /// Loads the entry points and checks the context; the context must be
    /// current.
    pub fn new(get_proc_address: &dyn Fn(&CStr) -> *const c_void) -> Result<Self, String> {
        let mut gl = Gl::load(get_proc_address)?;
        // SAFETY: a context is current; the string is static.
        let version = unsafe {
            let s = (gl.glGetString)(GL_VERSION);
            if s.is_null() {
                return Err("no current OpenGL context".into());
            }
            CStr::from_ptr(s.cast()).to_string_lossy().into_owned()
        };
        let header = shader_header(&version)?;
        if !has_samplers(&version) {
            gl.glBindSampler = None;
        }
        // SAFETY: the context is current.
        if gl.glEGLImageTargetTexture2DOES.is_some() && !unsafe { has_gl_extension(&gl, "GL_OES_EGL_image") } {
            gl.glEGLImageTargetTexture2DOES = None;
        }
        let norm16 = match parse_version(&version) {
            Some((false, ..)) => true,
            // SAFETY: the context is current.
            _ => unsafe { has_gl_extension(&gl, "GL_EXT_texture_norm16") },
        };
        Ok(Self {
            gl,
            header,
            version,
            objects: None,
            norm16,
        })
    }

    /// Converts `planes` into the RGBA target texture. Returns the texture
    /// and whether it was (re)allocated (a borrowed image of it must be
    /// recreated). The context must be current.
    pub fn draw(&mut self, planes: &Planes<'_>) -> Result<(GLuint, bool), String> {
        let (w, h) = (planes.width as usize, planes.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if w == 0 || h == 0 || planes.y.len() < w * h || planes.u.len() < cw * ch || planes.v.len() < cw * ch {
            return Err(format!("short planes for a {w}x{h} picture"));
        }
        // SAFETY: the context is current; every pointer passed below is
        // either null or into the slices checked above.
        unsafe {
            let gl = &self.gl;
            // Earlier errors are the toolkit's business, not this pass's.
            for _ in 0..16 {
                if (gl.glGetError)() == GL_NO_ERROR {
                    break;
                }
            }
            let saved = SavedState::save(gl);
            let result = self.draw_saved(planes);
            saved.restore(&self.gl);
            result
        }
    }

    unsafe fn draw_saved(&mut self, planes: &Planes<'_>) -> Result<(GLuint, bool), String> {
        unsafe {
            if self.objects.is_none() {
                self.objects = Some(create_objects(&self.gl, self.header)?);
            }
            let (gl, Some(o)) = (&self.gl, self.objects.as_mut()) else {
                return Err("no GL objects".into());
            };
            let (w, h) = (planes.width as GLsizei, planes.height as GLsizei);
            let (cw, ch) = (
                planes.width.div_ceil(2) as GLsizei,
                planes.height.div_ceil(2) as GLsizei,
            );
            let uploads = [
                Upload::single(planes.y, 0, w, h),
                Upload::single(planes.u, 0, cw, ch),
                Upload::single(planes.v, 0, cw, ch),
            ];
            let resized = upload_planes(gl, o, Layout::Planar, (planes.width, planes.height), &uploads)?;
            draw_quad(
                gl,
                o,
                (planes.width, planes.height),
                &Conversion {
                    program: o.program,
                    u_matrix: o.u_matrix,
                    u_offset: o.u_offset,
                    u_scale: None,
                    scale: [1.0, 1.0],
                    matrix: planes.matrix,
                    offset: planes.offset,
                },
            );
            match (gl.glGetError)() {
                GL_NO_ERROR => Ok((o.target, resized)),
                e => Err(format!("GL error {e:#x} drawing the video")),
            }
        }
    }

    /// Converts `planes` where they lie — rows wider than the picture, and
    /// chroma either in two planes or interleaved in one — into the RGBA
    /// target texture, without a copy into packed storage. Returns the
    /// texture and whether it was (re)allocated, like [`Self::draw`]. The
    /// context must be current, and the bytes must still be there when the
    /// driver runs the upload, which may be after this returns.
    pub fn draw_strided(&mut self, planes: &StridedPlanes<'_>) -> Result<(GLuint, bool), String> {
        planes.uploads()?;
        // SAFETY: the context is current; the pointers come from the slices
        // whose lengths and strides were checked just above, and the caller
        // keeps those bytes alive until the GPU is done with them.
        unsafe {
            let gl = &self.gl;
            for _ in 0..16 {
                if (gl.glGetError)() == GL_NO_ERROR {
                    break;
                }
            }
            let saved = SavedState::save(gl);
            let result = self.draw_strided_saved(planes);
            saved.restore(&self.gl);
            result
        }
    }

    unsafe fn draw_strided_saved(&mut self, planes: &StridedPlanes<'_>) -> Result<(GLuint, bool), String> {
        unsafe {
            if self.objects.is_none() {
                self.objects = Some(create_objects(&self.gl, self.header)?);
            }
            let (gl, Some(o)) = (&self.gl, self.objects.as_mut()) else {
                return Err("no GL objects".into());
            };
            let (uploads, layout) = planes.uploads()?;
            // The program before the upload: making the interleaved one binds
            // its own textures to the units, and when the quad is drawn the
            // units have to hold this picture's planes.
            let (program, u_matrix, u_offset, u_scale) = if layout == Layout::Planar {
                (o.program, o.u_matrix, o.u_offset, None)
            } else {
                if o.nv12.is_none() {
                    o.nv12 = Some(create_nv12_objects(gl, self.header)?);
                }
                let Some(n) = o.nv12.as_ref() else {
                    return Err("no NV12 objects".into());
                };
                // The previous EGL image may have used a separate V plane.
                // The uploaded NV12 layout always has interleaved chroma.
                (gl.glUseProgram)(n.program);
                (gl.glUniform1i)(n.u_split, 0);
                (gl.glUniform1i)(n.u_v, 1);
                (n.program, n.u_matrix, n.u_offset, Some(n.u_scale))
            };
            let resized = upload_planes(gl, o, layout, (planes.width, planes.height), uploads.used())?;
            draw_quad(
                gl,
                o,
                (planes.width, planes.height),
                &Conversion {
                    program,
                    u_matrix,
                    u_offset,
                    u_scale,
                    scale: [1.0, 1.0],
                    matrix: planes.matrix,
                    offset: planes.offset,
                },
            );
            match (gl.glGetError)() {
                GL_NO_ERROR => Ok((o.target, resized)),
                e => Err(format!("GL error {e:#x} drawing the video planes")),
            }
        }
    }

    /// Uploads an Android image reader's picture straight from the buffer the
    /// codec wrote it into. The context must be current, and the picture must
    /// stay alive until the GPU is done reading it.
    #[cfg(target_os = "android")]
    pub fn draw_reader_picture(
        &mut self,
        picture: &hestia_media::gpu_video::ReaderPicture,
    ) -> Result<(GLuint, bool), String> {
        let layout = picture.layout();
        let (y, y_row, _) = picture.plane(0)?;
        let (u, u_row, _) = picture.plane(1)?;
        let (v, v_row, _) = picture.plane(2)?;
        let (matrix, offset) = picture.colorimetry.gpu_conversion();
        self.draw_strided(&StridedPlanes {
            y,
            u,
            v,
            chroma_interleaved: layout.chroma_interleaved(),
            row_length: [y_row, u_row, v_row],
            width: picture.width(),
            height: picture.height(),
            matrix,
            offset,
        })
    }

    /// Converts an NV12 picture held in EGL images into the RGBA target
    /// texture; returns like [`Self::draw`]. The images stay bound to the
    /// pass's textures until the next NV12 picture. The context must be
    /// current.
    pub fn draw_nv12(&mut self, picture: &Nv12Images) -> Result<(GLuint, bool), String> {
        if picture.width == 0 || picture.height == 0 || picture.images.into_iter().chain(picture.v).any(|i| i.is_null())
        {
            return Err("an empty NV12 picture".into());
        }
        let Some(bind_image) = self.gl.glEGLImageTargetTexture2DOES else {
            return Err("the context cannot make textures from EGL images (GL_OES_EGL_image)".into());
        };
        // SAFETY: the context is current; the images are live EGL images of
        // its display (the caller keeps them until this returns).
        unsafe {
            let gl = &self.gl;
            for _ in 0..16 {
                if (gl.glGetError)() == GL_NO_ERROR {
                    break;
                }
            }
            let saved = SavedState::save(gl);
            let result = self.draw_nv12_saved(picture, bind_image);
            saved.restore(&self.gl);
            result
        }
    }

    unsafe fn draw_nv12_saved(
        &mut self,
        picture: &Nv12Images,
        bind_image: unsafe extern "system" fn(GLenum, *mut c_void),
    ) -> Result<(GLuint, bool), String> {
        unsafe {
            if self.objects.is_none() {
                self.objects = Some(create_objects(&self.gl, self.header)?);
            }
            let (gl, Some(o)) = (&self.gl, self.objects.as_mut()) else {
                return Err("no GL objects".into());
            };
            if o.nv12.is_none() {
                o.nv12 = Some(create_nv12_objects(gl, self.header)?);
            }
            let size = (picture.width, picture.height);
            let resized = resize_target(gl, o, size)?;
            let Some(n) = o.nv12.as_ref() else {
                return Err("no NV12 objects".into());
            };
            for (i, image) in picture.images.into_iter().chain(picture.v).enumerate() {
                (gl.glActiveTexture)(GL_TEXTURE0 + i as GLenum);
                if let Some(bind_sampler) = gl.glBindSampler {
                    bind_sampler(i as GLuint, 0);
                }
                (gl.glBindTexture)(GL_TEXTURE_2D, n.textures[i]);
                bind_image(GL_TEXTURE_2D, image);
            }
            let error = (gl.glGetError)();
            if error != GL_NO_ERROR {
                return Err(format!("GL error {error:#x} binding the picture's EGL images"));
            }
            (gl.glBindFramebuffer)(GL_FRAMEBUFFER, o.fbo);
            (gl.glViewport)(0, 0, size.0 as GLsizei, size.1 as GLsizei);
            for cap in DISABLED_CAPS {
                (gl.glDisable)(cap);
            }
            (gl.glColorMask)(GL_TRUE, GL_TRUE, GL_TRUE, GL_TRUE);
            (gl.glUseProgram)(n.program);
            (gl.glUniformMatrix3fv)(n.u_matrix, 1, GL_FALSE, picture.matrix.as_ptr());
            let [y, u, v] = picture.offset;
            (gl.glUniform3f)(n.u_offset, y, u, v);
            let [sx, sy] = picture.scale;
            (gl.glUniform2f)(n.u_scale, sx, sy);
            // Without a V image, its sampler stays on the chroma one: never
            // on a unit holding the toolkit's texture.
            let split = picture.v.is_some();
            (gl.glUniform1i)(n.u_split, GLint::from(split));
            (gl.glUniform1i)(n.u_v, if split { 2 } else { 1 });
            (gl.glBindVertexArray)(o.vao);
            (gl.glDrawArrays)(GL_TRIANGLE_STRIP, 0, 4);
            match (gl.glGetError)() {
                GL_NO_ERROR => Ok((o.target, resized)),
                e => Err(format!("GL error {e:#x} drawing the NV12 video")),
            }
        }
    }

    /// Waits for submitted GL work (after a failure, before giving up).
    pub fn finish(&self) {
        // SAFETY: the context is current.
        unsafe { (self.gl.glFinish)() }
    }

    /// The framebuffer holding the converted picture (for tests reading
    /// it back).
    pub fn framebuffer(&self) -> Option<GLuint> {
        self.objects.as_ref().map(|o| o.fbo)
    }

    /// Frees the GL objects; the context must be current.
    pub fn delete(&mut self) {
        let Some(o) = self.objects.take() else { return };
        let gl = &self.gl;
        // SAFETY: names created in this context.
        unsafe {
            (gl.glDeleteProgram)(o.program);
            (gl.glDeleteBuffers)(1, &o.vbo);
            (gl.glDeleteVertexArrays)(1, &o.vao);
            (gl.glDeleteTextures)(3, o.planes.as_ptr());
            (gl.glDeleteTextures)(1, &o.target);
            (gl.glDeleteFramebuffers)(1, &o.fbo);
            if o.unpack != 0 {
                (gl.glDeleteBuffers)(1, &o.unpack);
            }
            if let Some(p) = &o.p010 {
                delete_p010_objects(gl, p);
            }
            if let Some(t) = &o.tone_map {
                (gl.glDeleteProgram)(t.program);
            }
            if let Some(n) = o.nv12 {
                (gl.glDeleteProgram)(n.program);
                (gl.glDeleteTextures)(3, n.textures.as_ptr());
            }
        }
    }
}

/// Copies the planes into the pass's pixel buffer (`unpack`, made on first
/// use) and leaves it bound to `GL_PIXEL_UNPACK_BUFFER`; each plane's offset
/// in it. `None` (nothing bound, or the buffer unbound by the caller) when
/// the context can't map buffers or mapping failed (`failed` is then set
/// for good): the caller uploads from client memory.
unsafe fn upload_buffer(gl: &Gl, unpack: &mut GLuint, failed: &mut bool, data: &[&[u8]]) -> Option<Vec<usize>> {
    let (Some(map), Some(unmap)) = (gl.glMapBufferRange, gl.glUnmapBuffer) else {
        return None;
    };
    if *failed {
        return None;
    }
    let offsets: Vec<usize> = data
        .iter()
        .scan(0, |at, plane| {
            let offset = *at;
            *at += plane.len();
            Some(offset)
        })
        .collect();
    let total: usize = data.iter().map(|plane| plane.len()).sum();
    unsafe {
        if *unpack == 0 {
            (gl.glGenBuffers)(1, unpack);
        }
        (gl.glBindBuffer)(GL_PIXEL_UNPACK_BUFFER, *unpack);
        // New storage each picture: the driver keeps the old one until the
        // GPU has copied out of it, so the copy below never waits for that.
        (gl.glBufferData)(GL_PIXEL_UNPACK_BUFFER, total as GLsizeiptr, ptr::null(), GL_STREAM_DRAW);
        let mapped = map(
            GL_PIXEL_UNPACK_BUFFER,
            0,
            total as GLsizeiptr,
            GL_MAP_WRITE_BIT | GL_MAP_INVALIDATE_BUFFER_BIT,
        );
        if mapped.is_null() {
            *failed = true;
            // A failed mapping leaves a GL error behind, which the checks
            // after the upload would take for a failed picture.
            for _ in 0..16 {
                if (gl.glGetError)() == GL_NO_ERROR {
                    break;
                }
            }
            log::warn!("could not map a pixel buffer for the video planes: uploading from client memory");
            return None;
        }
        // SAFETY: the mapping is `total` writable bytes, the planes' sum.
        let dst = std::slice::from_raw_parts_mut(mapped.cast::<u8>(), total);
        for (plane, &offset) in data.iter().zip(&offsets) {
            dst[offset..offset + plane.len()].copy_from_slice(plane);
        }
        if unmap(GL_PIXEL_UNPACK_BUFFER) == GL_FALSE {
            // The storage was lost while mapped (rare: a mode switch). Client
            // memory for this picture; the next one tries again.
            return None;
        }
    }
    Some(offsets)
}

/// (Re)allocates the RGBA target for `size`; whether it was. The caller's
/// saved state puts the bindings back.
unsafe fn resize_target(gl: &Gl, o: &mut Objects, size: (u32, u32)) -> Result<bool, String> {
    if o.size == size {
        return Ok(false);
    }
    unsafe { allocate_target(gl, o.fbo, o.target, GL_RGBA8, GL_RGBA, GL_UNSIGNED_BYTE, size)? };
    o.size = size;
    Ok(true)
}

/// Gives `target` storage of `size` in `internal` format and attaches it to
/// `fbo`. The caller's saved state puts the bindings back.
unsafe fn allocate_target(
    gl: &Gl,
    fbo: GLuint,
    target: GLuint,
    internal: GLint,
    format: GLenum,
    kind: GLenum,
    size: (u32, u32),
) -> Result<(), String> {
    unsafe {
        (gl.glActiveTexture)(GL_TEXTURE0);
        (gl.glBindTexture)(GL_TEXTURE_2D, target);
        (gl.glTexImage2D)(
            GL_TEXTURE_2D,
            0,
            internal,
            size.0 as GLsizei,
            size.1 as GLsizei,
            0,
            format,
            kind,
            ptr::null(),
        );
        (gl.glBindFramebuffer)(GL_FRAMEBUFFER, fbo);
        (gl.glFramebufferTexture2D)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, target, 0);
        let status = (gl.glCheckFramebufferStatus)(GL_FRAMEBUFFER);
        if status != GL_FRAMEBUFFER_COMPLETE {
            return Err(format!("video framebuffer incomplete ({status:#x})"));
        }
    }
    Ok(())
}

const DISABLED_CAPS: [GLenum; 5] = [GL_BLEND, GL_SCISSOR_TEST, GL_DEPTH_TEST, GL_STENCIL_TEST, GL_CULL_FACE];

unsafe fn compile(gl: &Gl, kind: GLenum, header: &str, body: &str) -> Result<GLuint, String> {
    unsafe {
        let shader = (gl.glCreateShader)(kind);
        let sources = [header.as_ptr().cast::<c_char>(), body.as_ptr().cast()];
        let lengths = [header.len() as GLint, body.len() as GLint];
        (gl.glShaderSource)(shader, 2, sources.as_ptr(), lengths.as_ptr());
        (gl.glCompileShader)(shader);
        let mut ok = 0;
        (gl.glGetShaderiv)(shader, GL_COMPILE_STATUS, &mut ok);
        if ok == 0 {
            let mut log = [0 as c_char; 512];
            (gl.glGetShaderInfoLog)(shader, log.len() as GLsizei, ptr::null_mut(), log.as_mut_ptr());
            (gl.glDeleteShader)(shader);
            return Err(format!(
                "video shader: {}",
                CStr::from_ptr(log.as_ptr()).to_string_lossy()
            ));
        }
        Ok(shader)
    }
}

/// Compiles and links the quad's vertex shader with `fragment`.
unsafe fn link(gl: &Gl, header: &str, fragment: &str) -> Result<GLuint, String> {
    unsafe {
        let vs = compile(gl, GL_VERTEX_SHADER, header, VERTEX_BODY)?;
        let fs = match compile(gl, GL_FRAGMENT_SHADER, header, fragment) {
            Ok(fs) => fs,
            Err(e) => {
                (gl.glDeleteShader)(vs);
                return Err(e);
            }
        };
        let program = (gl.glCreateProgram)();
        (gl.glAttachShader)(program, vs);
        (gl.glAttachShader)(program, fs);
        (gl.glBindAttribLocation)(program, 0, c"a_pos".as_ptr());
        (gl.glLinkProgram)(program);
        (gl.glDeleteShader)(vs);
        (gl.glDeleteShader)(fs);
        let mut ok = 0;
        (gl.glGetProgramiv)(program, GL_LINK_STATUS, &mut ok);
        if ok == 0 {
            let mut log = [0 as c_char; 512];
            (gl.glGetProgramInfoLog)(program, log.len() as GLsizei, ptr::null_mut(), log.as_mut_ptr());
            (gl.glDeleteProgram)(program);
            return Err(format!(
                "video program: {}",
                CStr::from_ptr(log.as_ptr()).to_string_lossy()
            ));
        }
        Ok(program)
    }
}

/// Sets linear filtering and edge clamping on the bound 2D texture.
unsafe fn set_texture_parameters(gl: &Gl) {
    for (name, value) in [
        (GL_TEXTURE_MIN_FILTER, GL_LINEAR),
        (GL_TEXTURE_MAG_FILTER, GL_LINEAR),
        (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE),
        (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
    ] {
        // SAFETY: the context is current.
        unsafe { (gl.glTexParameteri)(GL_TEXTURE_2D, name, value) };
    }
}

/// The NV12 program and its textures.
unsafe fn create_nv12_objects(gl: &Gl, header: &str) -> Result<Nv12Objects, String> {
    unsafe {
        let program = link(gl, header, NV12_FRAGMENT_BODY)?;
        let mut n = Nv12Objects {
            program,
            u_matrix: (gl.glGetUniformLocation)(program, c"u_matrix".as_ptr()),
            u_offset: (gl.glGetUniformLocation)(program, c"u_offset".as_ptr()),
            u_scale: (gl.glGetUniformLocation)(program, c"u_scale".as_ptr()),
            u_v: (gl.glGetUniformLocation)(program, c"u_v".as_ptr()),
            u_split: (gl.glGetUniformLocation)(program, c"u_split".as_ptr()),
            ..Nv12Objects::default()
        };
        (gl.glUseProgram)(program);
        for (unit, name) in [c"u_y", c"u_uv"].into_iter().enumerate() {
            (gl.glUniform1i)((gl.glGetUniformLocation)(program, name.as_ptr()), unit as GLint);
        }
        (gl.glGenTextures)(3, n.textures.as_mut_ptr());
        (gl.glActiveTexture)(GL_TEXTURE0);
        for texture in n.textures {
            (gl.glBindTexture)(GL_TEXTURE_2D, texture);
            set_texture_parameters(gl);
        }
        match (gl.glGetError)() {
            GL_NO_ERROR => Ok(n),
            e => {
                (gl.glDeleteProgram)(program);
                (gl.glDeleteTextures)(3, n.textures.as_ptr());
                Err(format!("GL error {e:#x} setting up the NV12 video pass"))
            }
        }
    }
}

/// The 10-bit program, its plane textures, target and framebuffer; the
/// bindings it changes are restored by the caller's saved state.
unsafe fn create_p010_objects(gl: &Gl, header: &str) -> Result<P010Objects, String> {
    unsafe {
        let program = link(gl, header, P010_FRAGMENT_BODY)?;
        let mut p = P010Objects {
            program,
            u_matrix: (gl.glGetUniformLocation)(program, c"u_matrix".as_ptr()),
            u_offset: (gl.glGetUniformLocation)(program, c"u_offset".as_ptr()),
            u_scale: (gl.glGetUniformLocation)(program, c"u_scale".as_ptr()),
            u_v: (gl.glGetUniformLocation)(program, c"u_v".as_ptr()),
            u_split: (gl.glGetUniformLocation)(program, c"u_split".as_ptr()),
            ..P010Objects::default()
        };
        (gl.glUseProgram)(program);
        for (unit, name) in [c"u_y", c"u_uv"].into_iter().enumerate() {
            (gl.glUniform1i)((gl.glGetUniformLocation)(program, name.as_ptr()), unit as GLint);
        }
        let sample_scale = (gl.glGetUniformLocation)(program, c"u_sample_scale".as_ptr());
        (gl.glUniform1f)(sample_scale, 65535.0 / 65472.0);
        (gl.glGenTextures)(2, p.planes.as_mut_ptr());
        (gl.glGenTextures)(3, p.images.as_mut_ptr());
        (gl.glGenTextures)(1, &mut p.target);
        (gl.glActiveTexture)(GL_TEXTURE0);
        for texture in p.planes.into_iter().chain(p.images).chain([p.target]) {
            (gl.glBindTexture)(GL_TEXTURE_2D, texture);
            set_texture_parameters(gl);
        }
        (gl.glGenFramebuffers)(1, &mut p.fbo);
        match (gl.glGetError)() {
            GL_NO_ERROR => Ok(p),
            e => {
                delete_p010_objects(gl, &p);
                Err(format!("GL error {e:#x} setting up the 10-bit video pass"))
            }
        }
    }
}

/// The PQ-to-SDR program; it samples texture unit 0.
unsafe fn create_tone_map_objects(gl: &Gl, header: &str) -> Result<ToneMapObjects, String> {
    unsafe {
        let program = link(gl, header, TONE_MAP_FRAGMENT_BODY)?;
        let t = ToneMapObjects {
            program,
            u_source_pq: (gl.glGetUniformLocation)(program, c"u_source_pq".as_ptr()),
            u_white: (gl.glGetUniformLocation)(program, c"u_white".as_ptr()),
            u_white_pq: (gl.glGetUniformLocation)(program, c"u_white_pq".as_ptr()),
            u_pq: (gl.glGetUniformLocation)(program, c"u_pq".as_ptr()),
        };
        (gl.glUseProgram)(program);
        (gl.glUniform1i)((gl.glGetUniformLocation)(program, c"u_hdr".as_ptr()), 0);
        match (gl.glGetError)() {
            GL_NO_ERROR => Ok(t),
            e => {
                (gl.glDeleteProgram)(program);
                Err(format!("GL error {e:#x} setting up the HDR-to-SDR pass"))
            }
        }
    }
}

unsafe fn delete_p010_objects(gl: &Gl, p: &P010Objects) {
    unsafe {
        (gl.glDeleteProgram)(p.program);
        (gl.glDeleteTextures)(2, p.planes.as_ptr());
        (gl.glDeleteTextures)(3, p.images.as_ptr());
        (gl.glDeleteTextures)(1, &p.target);
        (gl.glDeleteFramebuffers)(1, &p.fbo);
    }
}

/// Program, quad and textures; the bindings it changes are restored by the
/// caller's saved state.
unsafe fn create_objects(gl: &Gl, header: &str) -> Result<Objects, String> {
    unsafe {
        let program = link(gl, header, FRAGMENT_BODY)?;
        let mut o = Objects {
            program,
            u_matrix: (gl.glGetUniformLocation)(program, c"u_matrix".as_ptr()),
            u_offset: (gl.glGetUniformLocation)(program, c"u_offset".as_ptr()),
            ..Objects::default()
        };
        // Sampler uniforms are program state: set once.
        (gl.glUseProgram)(program);
        for (unit, name) in [c"u_y", c"u_u", c"u_v"].into_iter().enumerate() {
            (gl.glUniform1i)((gl.glGetUniformLocation)(program, name.as_ptr()), unit as GLint);
        }
        // A full-screen quad, in its own vertex array.
        (gl.glGenVertexArrays)(1, &mut o.vao);
        (gl.glBindVertexArray)(o.vao);
        (gl.glGenBuffers)(1, &mut o.vbo);
        (gl.glBindBuffer)(GL_ARRAY_BUFFER, o.vbo);
        let quad: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
        (gl.glBufferData)(
            GL_ARRAY_BUFFER,
            std::mem::size_of_val(&quad) as GLsizeiptr,
            quad.as_ptr().cast(),
            GL_STATIC_DRAW,
        );
        (gl.glVertexAttribPointer)(0, 2, GL_FLOAT, GL_FALSE, 0, ptr::null());
        (gl.glEnableVertexAttribArray)(0);

        (gl.glGenTextures)(3, o.planes.as_mut_ptr());
        (gl.glGenTextures)(1, &mut o.target);
        (gl.glActiveTexture)(GL_TEXTURE0);
        for texture in o.planes.into_iter().chain([o.target]) {
            (gl.glBindTexture)(GL_TEXTURE_2D, texture);
            set_texture_parameters(gl);
        }
        (gl.glGenFramebuffers)(1, &mut o.fbo);
        match (gl.glGetError)() {
            GL_NO_ERROR => Ok(o),
            e => Err(format!("GL error {e:#x} setting up the video pass")),
        }
    }
}

/// The GL state the pass changes, as the toolkit left it.
struct SavedState {
    draw_framebuffer: GLint,
    read_framebuffer: GLint,
    viewport: [GLint; 4],
    program: GLint,
    active_texture: GLint,
    /// Texture and sampler bindings of units 0..3.
    textures: [GLint; 3],
    samplers: [GLint; 3],
    array_buffer: GLint,
    unpack_buffer: GLint,
    vertex_array: GLint,
    unpack: [(GLenum, GLint); 4],
    enabled: [(GLenum, GLboolean); 5],
    color_mask: [GLboolean; 4],
}

impl SavedState {
    unsafe fn save(gl: &Gl) -> Self {
        unsafe {
            let get = |name| {
                let mut v = 0;
                (gl.glGetIntegerv)(name, &mut v);
                v
            };
            let active_texture = get(GL_ACTIVE_TEXTURE);
            let mut textures = [0; 3];
            let mut samplers = [0; 3];
            for unit in 0..3 {
                (gl.glActiveTexture)(GL_TEXTURE0 + unit as GLenum);
                textures[unit] = get(GL_TEXTURE_BINDING_2D);
                if gl.glBindSampler.is_some() {
                    samplers[unit] = get(GL_SAMPLER_BINDING);
                }
            }
            let mut viewport = [0; 4];
            (gl.glGetIntegerv)(GL_VIEWPORT, viewport.as_mut_ptr());
            let mut color_mask = [GL_TRUE; 4];
            (gl.glGetBooleanv)(GL_COLOR_WRITEMASK, color_mask.as_mut_ptr());
            Self {
                draw_framebuffer: get(GL_DRAW_FRAMEBUFFER_BINDING),
                read_framebuffer: get(GL_READ_FRAMEBUFFER_BINDING),
                viewport,
                program: get(GL_CURRENT_PROGRAM),
                active_texture,
                textures,
                samplers,
                array_buffer: get(GL_ARRAY_BUFFER_BINDING),
                unpack_buffer: get(GL_PIXEL_UNPACK_BUFFER_BINDING),
                vertex_array: get(GL_VERTEX_ARRAY_BINDING),
                unpack: [
                    GL_UNPACK_ALIGNMENT,
                    GL_UNPACK_ROW_LENGTH,
                    GL_UNPACK_SKIP_ROWS,
                    GL_UNPACK_SKIP_PIXELS,
                ]
                .map(|name| (name, get(name))),
                enabled: DISABLED_CAPS.map(|cap| (cap, (gl.glIsEnabled)(cap))),
                color_mask,
            }
        }
    }

    unsafe fn restore(&self, gl: &Gl) {
        unsafe {
            for unit in 0..3 {
                (gl.glActiveTexture)(GL_TEXTURE0 + unit as GLenum);
                (gl.glBindTexture)(GL_TEXTURE_2D, self.textures[unit] as GLuint);
                if let Some(bind_sampler) = gl.glBindSampler {
                    bind_sampler(unit as GLuint, self.samplers[unit] as GLuint);
                }
            }
            (gl.glActiveTexture)(self.active_texture as GLenum);
            (gl.glBindFramebuffer)(GL_DRAW_FRAMEBUFFER, self.draw_framebuffer as GLuint);
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, self.read_framebuffer as GLuint);
            let [x, y, w, h] = self.viewport;
            (gl.glViewport)(x, y, w, h);
            (gl.glUseProgram)(self.program as GLuint);
            (gl.glBindVertexArray)(self.vertex_array as GLuint);
            (gl.glBindBuffer)(GL_ARRAY_BUFFER, self.array_buffer as GLuint);
            (gl.glBindBuffer)(GL_PIXEL_UNPACK_BUFFER, self.unpack_buffer as GLuint);
            for (name, value) in self.unpack {
                (gl.glPixelStorei)(name, value);
            }
            for (cap, on) in self.enabled {
                if on == GL_FALSE {
                    (gl.glDisable)(cap);
                } else {
                    (gl.glEnable)(cap);
                }
            }
            let [r, g, b, a] = self.color_mask;
            (gl.glColorMask)(r, g, b, a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{has_samplers, shader_header};

    #[test]
    fn picks_a_glsl_dialect_per_context() {
        assert!(shader_header("OpenGL ES 3.2 Mesa 25.2.8").unwrap().contains("300 es"));
        assert!(shader_header("OpenGL ES 3.0 V@0502.0").unwrap().contains("300 es"));
        assert!(shader_header("4.6 (Core Profile) Mesa 25.2.8").unwrap().contains("150"));
        assert!(shader_header("4.6.0 NVIDIA 580.95.05").unwrap().contains("150"));
        assert!(shader_header("3.1 Mesa 21.0").unwrap().contains("140"));
        assert!(shader_header("3.0 Mesa 10.0").unwrap().contains("130"));
        assert!(shader_header("OpenGL ES 2.0 Mesa").is_err());
        assert!(shader_header("2.1 Mesa 20.0").is_err());
        assert!(shader_header("").is_err());
    }

    #[test]
    fn uses_sampler_objects_only_where_they_are_core() {
        assert!(has_samplers("OpenGL ES 3.0 V@0502.0"));
        assert!(has_samplers("3.3 (Core Profile) Mesa 25.2.8"));
        assert!(has_samplers("4.6.0 NVIDIA 580.95.05"));
        assert!(!has_samplers("3.1 Mesa 21.0"));
        assert!(!has_samplers("3.0 Mesa 10.0"));
    }
}

/// Runs the pass in a headless Mesa context (EGL, surfaceless platform),
/// loaded at run time so the build needs no EGL development files. Skips
/// when the machine has no EGL or no usable context.
#[cfg(all(test, target_os = "linux"))]
mod gl_tests {
    use std::ffi::{CStr, c_void};
    use std::ptr;

    use super::*;

    type Display = *mut c_void;
    type GetProcAddress = unsafe extern "C" fn(*const c_char) -> *const c_void;
    type GetPlatformDisplay = unsafe extern "C" fn(GLenum, *mut c_void, *const isize) -> Display;
    type Initialize = unsafe extern "C" fn(Display, *mut i32, *mut i32) -> u32;
    type BindApi = unsafe extern "C" fn(u32) -> u32;
    type ChooseConfig = unsafe extern "C" fn(Display, *const i32, *mut *mut c_void, i32, *mut i32) -> u32;
    type CreateContext = unsafe extern "C" fn(Display, *mut c_void, *mut c_void, *const i32) -> *mut c_void;
    type MakeCurrent = unsafe extern "C" fn(Display, *mut c_void, *mut c_void, *mut c_void) -> u32;
    type DestroyContext = unsafe extern "C" fn(Display, *mut c_void) -> u32;
    type ReadPixels = unsafe extern "system" fn(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *mut c_void);
    type QueryString = unsafe extern "C" fn(Display, i32) -> *const c_char;
    type CreateImage = unsafe extern "C" fn(Display, *mut c_void, u32, *mut c_void, *const i32) -> *mut c_void;
    type DestroyImage = unsafe extern "C" fn(Display, *mut c_void) -> u32;

    const EGL_PLATFORM_SURFACELESS_MESA: GLenum = 0x31DD;
    const EGL_OPENGL_ES_API: u32 = 0x30A0;
    const EGL_OPENGL_API: u32 = 0x30A2;

    struct Egl {
        get_proc_address: GetProcAddress,
        query_string: QueryString,
        display: Display,
        make_current: MakeCurrent,
        destroy_context: DestroyContext,
        create_context: CreateContext,
        bind_api: BindApi,
        choose_config: ChooseConfig,
    }

    unsafe fn symbol<T: Copy>(lib: *mut c_void, name: &CStr) -> Option<T> {
        let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
        (!p.is_null()).then(|| unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
    }

    fn egl() -> Option<Egl> {
        egl_on(EGL_PLATFORM_SURFACELESS_MESA, ptr::null_mut())
    }

    /// One display per GPU EGL knows and this user may open.
    fn egl_per_gpu() -> Vec<Egl> {
        type QueryDevices = unsafe extern "C" fn(i32, *mut *mut c_void, *mut i32) -> u32;
        const EGL_PLATFORM_DEVICE_EXT: GLenum = 0x313F;
        let mut devices = [ptr::null_mut(); 16];
        let mut count = 0;
        // SAFETY: the signature EGL_EXT_device_enumeration gives.
        unsafe {
            let lib = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return Vec::new();
            }
            let Some(get) = symbol::<GetProcAddress>(lib, c"eglGetProcAddress") else {
                return Vec::new();
            };
            let query = get(c"eglQueryDevicesEXT".as_ptr());
            if query.is_null() {
                return Vec::new();
            }
            let query: QueryDevices = std::mem::transmute(query);
            if query(devices.len() as i32, devices.as_mut_ptr(), &mut count) == 0 {
                return Vec::new();
            }
        }
        devices[..count as usize]
            .iter()
            .filter_map(|&device| egl_on(EGL_PLATFORM_DEVICE_EXT, device))
            .collect()
    }

    fn egl_on(platform: GLenum, native: *mut c_void) -> Option<Egl> {
        unsafe {
            let lib = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            let get_proc_address: GetProcAddress = symbol(lib, c"eglGetProcAddress")?;
            let platform_display = get_proc_address(c"eglGetPlatformDisplayEXT".as_ptr());
            if platform_display.is_null() {
                return None;
            }
            let platform_display: GetPlatformDisplay = std::mem::transmute(platform_display);
            let display = platform_display(platform, native, ptr::null());
            let initialize: Initialize = symbol(lib, c"eglInitialize")?;
            let (mut major, mut minor) = (0, 0);
            if display.is_null() || initialize(display, &mut major, &mut minor) == 0 {
                return None;
            }
            Some(Egl {
                get_proc_address,
                query_string: symbol(lib, c"eglQueryString")?,
                display,
                make_current: symbol(lib, c"eglMakeCurrent")?,
                destroy_context: symbol(lib, c"eglDestroyContext")?,
                create_context: symbol(lib, c"eglCreateContext")?,
                bind_api: symbol(lib, c"eglBindAPI")?,
                choose_config: symbol(lib, c"eglChooseConfig")?,
            })
        }
    }

    /// Makes a context current: (api, renderable type bit, context attributes).
    fn context(egl: &Egl, api: u32, renderable: i32, attributes: &[i32]) -> Option<*mut c_void> {
        unsafe {
            if (egl.bind_api)(api) == 0 {
                return None;
            }
            // Renderable type, pbuffer surfaces (none is created: surfaceless).
            let config_attributes = [0x3040, renderable, 0x3033, 0x1, 0x3038];
            let (mut config, mut count) = (ptr::null_mut(), 0);
            if (egl.choose_config)(egl.display, config_attributes.as_ptr(), &mut config, 1, &mut count) == 0
                || count != 1
            {
                return None;
            }
            let context = (egl.create_context)(egl.display, config, ptr::null_mut(), attributes.as_ptr());
            if context.is_null() || (egl.make_current)(egl.display, ptr::null_mut(), ptr::null_mut(), context) == 0 {
                return None;
            }
            Some(context)
        }
    }

    /// Converts a picture whose chroma is constant per run (so bilinear
    /// chroma upsampling cannot blur it) and compares with the matrix.
    fn check_context(egl: &Egl, label: &str) {
        let get = |name: &CStr| unsafe { (egl.get_proc_address)(name.as_ptr()) };
        let mut pass = YuvPass::new(&get).unwrap_or_else(|e| panic!("{label}: {e}"));
        let read: ReadPixels = unsafe { std::mem::transmute(get(c"glReadPixels")) };
        let gl = Gl::load(&get).unwrap();
        // Bindings and settings the toolkit would have.
        let mut texture = 0;
        unsafe {
            (gl.glGenTextures)(1, &mut texture);
            (gl.glActiveTexture)(GL_TEXTURE0 + 1);
            (gl.glBindTexture)(GL_TEXTURE_2D, texture);
            (gl.glActiveTexture)(GL_TEXTURE0);
            (gl.glEnable)(GL_BLEND);
            (gl.glViewport)(3, 4, 50, 60);
            (gl.glPixelStorei)(GL_UNPACK_ALIGNMENT, 4);
        }
        let state = || unsafe {
            let get = |name| {
                let mut v = [0; 4];
                (gl.glGetIntegerv)(name, v.as_mut_ptr());
                v
            };
            (gl.glActiveTexture)(GL_TEXTURE0 + 1);
            let unit1 = get(GL_TEXTURE_BINDING_2D);
            (gl.glActiveTexture)(GL_TEXTURE0);
            (
                unit1,
                get(GL_VIEWPORT),
                get(GL_UNPACK_ALIGNMENT),
                (gl.glIsEnabled)(GL_BLEND),
                get(GL_DRAW_FRAMEBUFFER_BINDING),
                get(GL_CURRENT_PROGRAM),
            )
        };
        let before = state();

        let (w, h) = (63usize, 35usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let y: Vec<u8> = (0..w * h).map(|i| (16 + (i * 37) % 220) as u8).collect();
        // BT.601 limited range, as the CPU path's default.
        let (kr, kb, kg) = (0.299f32, 0.114f32, 0.587f32);
        let (ys, cs) = (255.0 / 219.0, 255.0 / 224.0);
        let (rv, bu) = (2.0 * (1.0 - kr), 2.0 * (1.0 - kb));
        let matrix = [
            ys,
            ys,
            ys,
            0.0,
            -bu * kb / kg * cs,
            bu * cs,
            rv * cs,
            -rv * kr / kg * cs,
            0.0,
        ];
        let offset = [16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0];
        let mut out = vec![0u8; w * h * 4];
        let mut first = true;
        for (cu, cv) in [(128u8, 128u8), (16, 240), (240, 16), (54, 34)] {
            let (u, v) = (vec![cu; cw * ch], vec![cv; cw * ch]);
            let planes = Planes {
                y: &y,
                u: &u,
                v: &v,
                width: w as u32,
                height: h as u32,
                matrix,
                offset,
            };
            let (target, resized) = pass.draw(&planes).unwrap_or_else(|e| panic!("{label}: {e}"));
            assert!(target != 0);
            assert_eq!(resized, first, "{label}: textures are allocated once per size");
            first = false;
            assert_eq!(state(), before, "{label}: GL state restored");
            unsafe {
                (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, pass.framebuffer().unwrap());
                read(
                    0,
                    0,
                    w as GLsizei,
                    h as GLsizei,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    out.as_mut_ptr().cast(),
                );
                (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
            }
            for (i, px) in out.chunks_exact(4).enumerate() {
                let yuv = [
                    f32::from(y[i]) / 255.0 - offset[0],
                    f32::from(cu) / 255.0 - offset[1],
                    f32::from(cv) / 255.0 - offset[2],
                ];
                for c in 0..3 {
                    let want = (matrix[c] * yuv[0] + matrix[3 + c] * yuv[1] + matrix[6 + c] * yuv[2]).clamp(0.0, 1.0);
                    let got = f32::from(px[c]);
                    assert!(
                        (want * 255.0 - got).abs() <= 1.0,
                        "{label}: pixel {i} channel {c}: {got} vs {}",
                        want * 255.0
                    );
                }
                assert_eq!(px[3], 255);
            }
        }
        // Every context the pass accepts (OpenGL 3.2+, OpenGL ES 3.0+) maps
        // buffers: the pictures above went through the pixel buffer.
        let o = pass.objects.as_ref().unwrap();
        assert!(
            o.unpack != 0 && !o.unpack_failed,
            "{label}: planes uploaded through a pixel buffer"
        );
        // Row 0 of the planes is row 0 of the target (top-left origin).
        let mut y = vec![16u8; w * h];
        y[..w].fill(235);
        let (u, v) = (vec![128u8; cw * ch], vec![128u8; cw * ch]);
        let planes = Planes {
            y: &y,
            u: &u,
            v: &v,
            width: w as u32,
            height: h as u32,
            matrix,
            offset,
        };
        pass.draw(&planes).unwrap();
        unsafe {
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, pass.framebuffer().unwrap());
            read(
                0,
                0,
                w as GLsizei,
                h as GLsizei,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                out.as_mut_ptr().cast(),
            );
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
        }
        assert!(out[0] > 250 && out[(h - 1) * w * 4] < 5, "{label}: picture upside down");
        assert!(
            pass.draw(&Planes { y: &y[..10], ..planes }).is_err(),
            "short planes are refused"
        );
        pass.delete();
        unsafe { (gl.glDeleteTextures)(1, &texture) };
    }

    /// Draws one picture three ways: in two strided chroma planes, in one
    /// interleaved chroma plane, and again in strided planes after the
    /// interleaved one. This is what a hardware decoder writes when the
    /// renderer reads its buffers back — rows padded past the picture, and
    /// usually a single interleaved chroma plane — and none of it is packed.
    fn check_strided(egl: &Egl, label: &str) {
        let get = |name: &CStr| unsafe { (egl.get_proc_address)(name.as_ptr()) };
        let mut pass = YuvPass::new(&get).unwrap_or_else(|e| panic!("{label}: {e}"));
        let read: ReadPixels = unsafe { std::mem::transmute(get(c"glReadPixels")) };
        let gl = Gl::load(&get).unwrap();
        unsafe {
            // Settings the pass has to work through, as in the packed check.
            (gl.glViewport)(7, 2, 90, 70);
            (gl.glPixelStorei)(GL_UNPACK_ALIGNMENT, 4);
        }
        let (w, h) = (63usize, 35usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        // BT.601 limited range, as the CPU path's default.
        let (kr, kb, kg) = (0.299f32, 0.114f32, 0.587f32);
        let (ys, cs) = (255.0 / 219.0, 255.0 / 224.0);
        let (rv, bu) = (2.0 * (1.0 - kr), 2.0 * (1.0 - kb));
        let matrix = [
            ys,
            ys,
            ys,
            0.0,
            -bu * kb / kg * cs,
            bu * cs,
            rv * cs,
            -rv * kr / kg * cs,
            0.0,
        ];
        let offset = [16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0];
        // One flat colour, so a misplaced row shows up as a wrong pixel
        // anywhere in the picture.
        let (luma, cu, cv) = (180u8, 54u8, 210u8);
        let want = |channel: usize| {
            let yuv = [
                f32::from(luma) / 255.0 - offset[0],
                f32::from(cu) / 255.0 - offset[1],
                f32::from(cv) / 255.0 - offset[2],
            ];
            (matrix[channel] * yuv[0] + matrix[3 + channel] * yuv[1] + matrix[6 + channel] * yuv[2]).clamp(0.0, 1.0)
                * 255.0
        };
        // `rows` rows of `stride` bytes, with the picture's samples in the
        // first `columns` of each and junk in the padding.
        let paint = |rows: usize, stride: usize, columns: usize, sample: u8| -> Vec<u8> {
            let mut data = vec![200u8; rows * stride];
            for row in 0..rows {
                data[row * stride..row * stride + columns].fill(sample);
            }
            data
        };
        let (y_stride, u_stride, v_stride) = (w + 9, cw + 5, cw + 3);
        let y = paint(h, y_stride, w, luma);
        let u = paint(ch, u_stride, cw, cu);
        let v = paint(ch, v_stride, cw, cv);
        let planes = StridedPlanes {
            y: &y,
            u: &u,
            v: &v,
            chroma_interleaved: false,
            row_length: [y_stride, u_stride, v_stride],
            width: w as u32,
            height: h as u32,
            matrix,
            offset,
        };
        let mut out = vec![0u8; w * h * 4];
        let grab = |framebuffer: GLuint, out: &mut [u8]| unsafe {
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, framebuffer);
            read(
                0,
                0,
                w as GLsizei,
                h as GLsizei,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                out.as_mut_ptr().cast(),
            );
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
            for (i, px) in out.chunks_exact(4).enumerate() {
                for channel in 0..3 {
                    let got = f32::from(px[channel]);
                    assert!(
                        (want(channel) - got).abs() <= 1.0,
                        "{label}: pixel {i} channel {channel}: {got} vs {}",
                        want(channel)
                    );
                }
                assert_eq!(px[3], 255, "{label}: pixel {i} is not opaque");
            }
        };
        // The luma plane's padding is junk, so any row that ignores the
        // stride drags that junk into the picture.
        let (target, resized) = pass.draw_strided(&planes).unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_ne!(target, 0);
        assert!(resized, "{label}: the first picture allocates the target");
        grab(pass.framebuffer().unwrap(), &mut out);
        // A decoder's chroma is usually one plane, red sample after blue.
        let pairs_stride = (cw + 4) * 2;
        let mut uv = vec![200u8; ch * pairs_stride];
        for row in 0..ch {
            for column in 0..cw {
                let at = row * pairs_stride + column * 2;
                uv[at] = cu;
                uv[at + 1] = cv;
            }
        }
        let interleaved = StridedPlanes {
            u: &uv[..],
            v: &uv[1..],
            chroma_interleaved: true,
            row_length: [y_stride, pairs_stride, 0],
            ..planes
        };
        let (_, resized) = pass
            .draw_strided(&interleaved)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert!(!resized, "{label}: the target stays as it was");
        grab(pass.framebuffer().unwrap(), &mut out);
        // A reader's blue plane stops one byte short of the last pair — that
        // byte belongs to the red plane — while both samples are in the
        // buffer. What the two slices cover together is what may be read.
        let short = StridedPlanes {
            u: &uv[..uv.len() - 1],
            v: &uv[1..],
            ..interleaved
        };
        pass.draw_strided(&short)
            .unwrap_or_else(|e| panic!("{label}: a blue plane one byte short of the last pair: {e}"));
        grab(pass.framebuffer().unwrap(), &mut out);
        // Back to two planes: the textures change shape, the picture does not.
        let (second, _) = pass.draw_strided(&planes).unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(second, target, "{label}: the same target is reused");
        grab(pass.framebuffer().unwrap(), &mut out);
        // A picture is right way up: its first row is the top of the target.
        // Neutral chroma here, so luma alone decides the colour.
        let mut top = paint(h, y_stride, w, 16);
        top[..w].fill(235);
        let (u_flat, v_flat) = (paint(ch, u_stride, cw, 128), paint(ch, v_stride, cw, 128));
        pass.draw_strided(&StridedPlanes {
            y: &top,
            u: &u_flat,
            v: &v_flat,
            ..planes
        })
        .unwrap_or_else(|e| panic!("{label}: {e}"));
        unsafe {
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, pass.framebuffer().unwrap());
            read(
                0,
                0,
                1,
                h as GLsizei,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                out.as_mut_ptr().cast(),
            );
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
        }
        assert!(out[0] > 250 && out[(h - 1) * 4] < 5, "{label}: picture upside down");
        // Shapes that cannot hold the picture are refused before the GPU sees
        // them: a plane that stops short, rows narrower than the picture, and
        // interleaved chroma that is not one plane.
        assert!(
            pass.draw_strided(&StridedPlanes {
                y: &y[..y_stride * (h - 1)],
                ..planes
            })
            .is_err(),
            "{label}: a luma plane short of the last row is drawn anyway"
        );
        assert!(
            pass.draw_strided(&StridedPlanes {
                row_length: [y_stride, cw - 1, v_stride],
                ..planes
            })
            .is_err(),
            "{label}: chroma rows narrower than the picture are drawn anyway"
        );
        assert!(
            pass.draw_strided(&StridedPlanes {
                v: &uv[3..],
                ..interleaved
            })
            .is_err(),
            "{label}: interleaved planes that are not adjacent are drawn anyway"
        );
        pass.delete();
    }

    /// Draws an NV12 picture from EGL images (made from GL textures here,
    /// as no DMA-BUF exists in the test) whose storage is larger than the
    /// picture, like a decoder's 1088-row buffers for 1080p.
    fn check_nv12(egl: &Egl, context: *mut c_void, label: &str) {
        const EGL_EXTENSIONS: i32 = 0x3055;
        const EGL_GL_TEXTURE_2D_KHR: u32 = 0x30B1;
        const GL_RG: GLenum = 0x8227;
        const GL_RG8: GLint = 0x822B;
        let get = |name: &CStr| unsafe { (egl.get_proc_address)(name.as_ptr()) };
        let extensions = unsafe { (egl.query_string)(egl.display, EGL_EXTENSIONS) };
        let has_images = !extensions.is_null()
            && unsafe { CStr::from_ptr(extensions) }
                .to_string_lossy()
                .split_whitespace()
                .any(|e| e == "EGL_KHR_gl_texture_2D_image");
        let mut pass = YuvPass::new(&get).unwrap_or_else(|e| panic!("{label}: {e}"));
        if !has_images || !pass.draws_egl_images() {
            eprintln!("{label}: no EGL images from GL textures here, NV12 pass not checked");
            return;
        }
        let create_image: CreateImage = unsafe { std::mem::transmute(get(c"eglCreateImageKHR")) };
        let destroy_image: DestroyImage = unsafe { std::mem::transmute(get(c"eglDestroyImageKHR")) };
        let read: ReadPixels = unsafe { std::mem::transmute(get(c"glReadPixels")) };
        let gl = Gl::load(&get).unwrap();

        let (cw, ch) = (70usize, 38usize);
        // An even height: like 1080 rows, its last row would sample chroma
        // past the last sample's centre.
        let (w, h) = (63usize, 34usize);
        let y: Vec<u8> = (0..cw * ch).map(|i| (16 + (i * 29) % 220) as u8).collect();
        let (cu, cv) = (54u8, 200u8);
        // The padding holds zeros, as some encoders leave it: green.
        let uv: Vec<u8> = (0..cw.div_ceil(2) * ch.div_ceil(2))
            .flat_map(|i| {
                let (x, y) = (i % cw.div_ceil(2), i / cw.div_ceil(2));
                let shown = x < w.div_ceil(2) && y < h.div_ceil(2);
                if shown { [cu, cv] } else { [0, 0] }
            })
            .collect();
        // The same size with chroma that varies, interleaved and on its own.
        let chroma = cw.div_ceil(2) * ch.div_ceil(2);
        let varied_u: Vec<u8> = (0..chroma).map(|i| (30 + (i * 13) % 190) as u8).collect();
        let varied_v: Vec<u8> = (0..chroma).map(|i| (220 - (i * 7) % 180) as u8).collect();
        let varied_uv: Vec<u8> = varied_u.iter().zip(&varied_v).flat_map(|(&u, &v)| [u, v]).collect();
        let half = (cw.div_ceil(2), ch.div_ceil(2));
        let mut textures = [0; 5];
        let images = unsafe {
            (gl.glGenTextures)(5, textures.as_mut_ptr());
            (gl.glPixelStorei)(GL_UNPACK_ALIGNMENT, 1);
            for (texture, (internal, format, (tw, th), data)) in textures.into_iter().zip([
                (GL_R8, GL_RED, (cw, ch), &y),
                (GL_RG8, GL_RG, half, &uv),
                (GL_RG8, GL_RG, half, &varied_uv),
                (GL_R8, GL_RED, half, &varied_u),
                (GL_R8, GL_RED, half, &varied_v),
            ]) {
                (gl.glBindTexture)(GL_TEXTURE_2D, texture);
                // Complete without mipmaps, as EGL images need.
                (gl.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                (gl.glTexImage2D)(
                    GL_TEXTURE_2D,
                    0,
                    internal,
                    tw as GLsizei,
                    th as GLsizei,
                    0,
                    format,
                    GL_UNSIGNED_BYTE,
                    data.as_ptr().cast(),
                );
            }
            (gl.glBindTexture)(GL_TEXTURE_2D, 0);
            textures.map(|t| {
                create_image(
                    egl.display,
                    context,
                    EGL_GL_TEXTURE_2D_KHR,
                    t as usize as *mut c_void,
                    [0x3038].as_ptr(),
                )
            })
        };
        if images.iter().any(|i| i.is_null()) {
            eprintln!("{label}: eglCreateImageKHR refused GL textures, NV12 pass not checked");
            return;
        }
        let (matrix, offset) = hestia_media::Colorimetry::Bt709Limited.gpu_conversion();
        let [luma, flat, interleaved, only_u, only_v] = images;
        let with_chroma = |chroma, v| Nv12Images {
            images: [luma, chroma],
            v,
            width: w as u32,
            height: h as u32,
            scale: [w as f32 / cw as f32, h as f32 / ch as f32],
            matrix,
            offset,
        };
        let picture = with_chroma(flat, None);
        let (target, resized) = pass.draw_nv12(&picture).unwrap_or_else(|e| panic!("{label}: {e}"));
        assert!(target != 0 && resized, "{label}: target allocated");
        let read_target = |pass: &YuvPass| unsafe {
            let mut out = vec![0u8; w * h * 4];
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, pass.framebuffer().unwrap());
            read(
                0,
                0,
                w as GLsizei,
                h as GLsizei,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                out.as_mut_ptr().cast(),
            );
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
            out
        };
        let out = read_target(&pass);
        for (i, px) in out.as_chunks::<4>().0.iter().enumerate() {
            // Pixel (x, y) of the picture is texel (x, y) of the luma image.
            let luma = y[(i / w) * cw + i % w];
            let yuv = [
                f32::from(luma) / 255.0 - offset[0],
                f32::from(cu) / 255.0 - offset[1],
                f32::from(cv) / 255.0 - offset[2],
            ];
            for c in 0..3 {
                let want = (matrix[c] * yuv[0] + matrix[3 + c] * yuv[1] + matrix[6 + c] * yuv[2]).clamp(0.0, 1.0);
                let got = f32::from(px[c]);
                assert!(
                    (want * 255.0 - got).abs() <= 1.0,
                    "{label}: NV12 pixel {i} channel {c}: {got} vs {}",
                    want * 255.0
                );
            }
        }
        // The same size again: no reallocation.
        assert!(!pass.draw_nv12(&picture).unwrap().1, "{label}: target kept");
        // Separate U and V planes (PyroWave) look the same as interleaved
        // ones, and drawing them leaves nothing behind.
        let drawn = [(interleaved, None), (only_u, Some(only_v)), (interleaved, None)].map(|(chroma, v)| {
            pass.draw_nv12(&with_chroma(chroma, v))
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            read_target(&pass)
        });
        assert!(drawn[0] != out, "{label}: the varied chroma shows");
        assert!(
            drawn[0] == drawn[1],
            "{label}: separate chroma planes differ from interleaved"
        );
        assert!(
            drawn[0] == drawn[2],
            "{label}: interleaved chroma after separate planes"
        );
        pass.delete();
        unsafe {
            for image in images {
                destroy_image(egl.display, image);
            }
            (gl.glDeleteTextures)(5, textures.as_ptr());
        }
    }

    /// Draws a 10-bit picture from EGL images (16-bit GL textures here, as no
    /// DMA-BUF exists in the test) larger than the picture, as a decoder's
    /// P010 buffers are, and checks it against the reference conversion.
    fn check_p010_images(egl: &Egl, context: *mut c_void, label: &str) {
        const EGL_EXTENSIONS: i32 = 0x3055;
        const EGL_GL_TEXTURE_2D_KHR: u32 = 0x30B1;
        const GL_RG: GLenum = 0x8227;
        let get = |name: &CStr| unsafe { (egl.get_proc_address)(name.as_ptr()) };
        let extensions = unsafe { (egl.query_string)(egl.display, EGL_EXTENSIONS) };
        let has_images = !extensions.is_null()
            && unsafe { CStr::from_ptr(extensions) }
                .to_string_lossy()
                .split_whitespace()
                .any(|e| e == "EGL_KHR_gl_texture_2D_image");
        let mut pass = YuvPass::new(&get).unwrap_or_else(|e| panic!("{label}: {e}"));
        if !has_images || !pass.draws_egl_images() || !pass.draws_ten_bit() {
            eprintln!("{label}: no 16-bit EGL images from GL textures here, 10-bit image pass not checked");
            return;
        }
        let create_image: CreateImage = unsafe { std::mem::transmute(get(c"eglCreateImageKHR")) };
        let destroy_image: DestroyImage = unsafe { std::mem::transmute(get(c"eglDestroyImageKHR")) };
        let read: ReadPixels = unsafe { std::mem::transmute(get(c"glReadPixels")) };
        let gl = Gl::load(&get).unwrap();

        // Coded 40x24 (even, as decoder buffers are), shown 37x20: an even height,
        // as in the 8-bit check.
        let (cw, ch) = (40usize, 24usize);
        let (w, h) = (37usize, 20usize);
        let codes: Vec<u16> = (0..cw * ch).map(|i| 64 + ((i * 53) % 877) as u16).collect();
        let y: Vec<u16> = codes.iter().map(|c| c << 6).collect();
        let (cu, cv) = (300u16, 700u16);
        // The padding holds zeros, as some encoders leave it: green.
        let uv: Vec<u16> = (0..(cw / 2) * (ch / 2))
            .flat_map(|i| {
                let shown = i % (cw / 2) < w.div_ceil(2) && i / (cw / 2) < h / 2;
                if shown { [cu << 6, cv << 6] } else { [0, 0] }
            })
            .collect();
        // Chroma that changes from sample to sample, interleaved and apart.
        let chroma = |seed: usize| (0..(cw / 2) * (ch / 2)).map(move |i| (64 + (i * seed) % 897) as u16);
        let varied: Vec<u16> = chroma(37).zip(chroma(91)).flat_map(|(u, v)| [u << 6, v << 6]).collect();
        let u: Vec<u16> = chroma(37).map(|c| c << 6).collect();
        let v: Vec<u16> = chroma(91).map(|c| c << 6).collect();
        let half = (cw / 2, ch / 2);
        let mut textures = [0; 5];
        let images = unsafe {
            (gl.glGenTextures)(5, textures.as_mut_ptr());
            (gl.glPixelStorei)(GL_UNPACK_ALIGNMENT, 2);
            for (texture, (internal, format, (tw, th), data)) in textures.into_iter().zip([
                (GL_R16, GL_RED, (cw, ch), &y),
                (GL_RG16, GL_RG, half, &uv),
                (GL_RG16, GL_RG, half, &varied),
                (GL_R16, GL_RED, half, &u),
                (GL_R16, GL_RED, half, &v),
            ]) {
                (gl.glBindTexture)(GL_TEXTURE_2D, texture);
                // Complete without mipmaps, as EGL images need.
                (gl.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                (gl.glTexImage2D)(
                    GL_TEXTURE_2D,
                    0,
                    internal,
                    tw as GLsizei,
                    th as GLsizei,
                    0,
                    format,
                    GL_UNSIGNED_SHORT,
                    data.as_ptr().cast(),
                );
            }
            (gl.glPixelStorei)(GL_UNPACK_ALIGNMENT, 4);
            (gl.glBindTexture)(GL_TEXTURE_2D, 0);
            textures.map(|t| {
                create_image(
                    egl.display,
                    context,
                    EGL_GL_TEXTURE_2D_KHR,
                    t as usize as *mut c_void,
                    [0x3038].as_ptr(),
                )
            })
        };
        if images.iter().any(|i| i.is_null()) {
            eprintln!("{label}: eglCreateImageKHR refused 16-bit GL textures, 10-bit image pass not checked");
            unsafe { (gl.glDeleteTextures)(5, textures.as_ptr()) };
            return;
        }
        let (matrix, offset) = hestia_media::Colorimetry::Bt2020Limited.gpu_conversion_at(10);
        let [luma, pair, varied_pair, u_image, v_image] = images;
        let picture = Nv12Images {
            images: [luma, pair],
            v: None,
            width: w as u32,
            height: h as u32,
            scale: [w as f32 / cw as f32, h as f32 / ch as f32],
            matrix,
            offset,
        };
        let (target, resized) = pass
            .draw_p010_images(&picture)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert!(target != 0 && resized, "{label}: 10-bit target allocated");
        let read_target = |pass: &YuvPass| {
            // llvmpipe can read back the target's previous picture when a
            // tone map sampled it in between and nothing was flushed since.
            pass.finish();
            let mut out = vec![0u32; w * h];
            unsafe {
                (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, pass.ten_bit_framebuffer().unwrap());
                read(
                    0,
                    0,
                    w as GLsizei,
                    h as GLsizei,
                    GL_RGBA,
                    GL_UNSIGNED_INT_2_10_10_10_REV,
                    out.as_mut_ptr().cast(),
                );
                (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
            }
            out
        };
        let out = read_target(&pass);
        for (i, px) in out.iter().enumerate() {
            // Pixel (x, y) of the picture is texel (x, y) of the luma image.
            let luma = codes[(i / w) * cw + i % w];
            let yuv = [
                f32::from(luma) / 1023.0 - offset[0],
                f32::from(cu) / 1023.0 - offset[1],
                f32::from(cv) / 1023.0 - offset[2],
            ];
            for c in 0..3 {
                let want = (matrix[c] * yuv[0] + matrix[3 + c] * yuv[1] + matrix[6 + c] * yuv[2]).clamp(0.0, 1.0);
                let got = ((px >> (10 * c)) & 0x3ff) as f32;
                assert!(
                    (want * 1023.0 - got).abs() <= 1.0,
                    "{label}: 10-bit image pixel {i} channel {c}: {got} vs {}",
                    want * 1023.0
                );
            }
        }
        // The same size again: no reallocation; and the SDR tone map of it.
        assert!(!pass.draw_p010_images(&picture).unwrap().1, "{label}: target kept");
        let (sdr, _) = pass
            .draw_p010_images_sdr(&picture, Some(1000.0))
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert!(sdr != 0, "{label}: tone-mapped target");
        // U and V in planes of their own look the same as interleaved, also
        // after switching from one to the other and back.
        let interleaved = Nv12Images {
            images: [luma, varied_pair],
            ..picture
        };
        let split = Nv12Images {
            images: [luma, u_image],
            v: Some(v_image),
            ..picture
        };
        let drawn = [&interleaved, &split, &interleaved].map(|picture| {
            pass.draw_p010_images(picture)
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            read_target(&pass)
        });
        assert!(drawn[0] != out, "{label}: the varied chroma shows");
        assert!(
            drawn[0] == drawn[1],
            "{label}: separate chroma planes differ from interleaved"
        );
        assert!(
            drawn[0] == drawn[2],
            "{label}: interleaved chroma after separate planes"
        );
        pass.delete();
        unsafe {
            for image in images {
                destroy_image(egl.display, image);
            }
            (gl.glDeleteTextures)(5, textures.as_ptr());
        }
    }

    /// Draws P010 pictures and reads the 10-bit target back.
    /// The tone map in f64, for comparing with the shader: a grey (equal
    /// R'G'B') PQ signal `e` to its 8-bit sRGB level.
    fn tone_map_reference(e: f64, source_peak: f64) -> f64 {
        const M1: f64 = 0.1593017578125;
        const M2: f64 = 78.84375;
        const C1: f64 = 0.8359375;
        const C2: f64 = 18.8515625;
        const C3: f64 = 18.6875;
        let light = |e: f64| {
            let p = e.clamp(0.0, 1.0).powf(1.0 / M2);
            10000.0 * ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1)
        };
        let pq = |nits: f64| f64::from(pq_from_nits(nits as f32));
        let white = f64::from(SDR_WHITE_NITS);
        let (source, white_pq) = (pq(source_peak), pq(white));
        let mut nits = light(e);
        if nits > 0.0 && source > white_pq {
            let e1 = (pq(nits) / source).min(1.0);
            let top = white_pq / source;
            let knee = (1.5 * top - 0.5).max(0.0);
            if e1 > knee {
                let t = (e1 - knee) / (1.0 - knee);
                let e2 = (2.0 * t.powi(3) - 3.0 * t * t + 1.0) * knee
                    + (t.powi(3) - 2.0 * t * t + t) * (1.0 - knee)
                    + (-2.0 * t.powi(3) + 3.0 * t * t) * top;
                nits = light(e2 * source);
            }
        }
        let l = (nits / white).clamp(0.0, 1.0);
        let srgb = if l <= 0.0031308 {
            l * 12.92
        } else {
            1.055 * l.powf(1.0 / 2.4) - 0.055
        };
        srgb * 255.0
    }

    #[test]
    fn pictures_are_placed_as_the_video_scale_says() {
        let fit = |p, w| place_picture(p, w, VideoScale::Fit);
        assert_eq!(fit((3840, 2160), (1920, 1080)), (0, 0, 1920, 1080));
        // 16:9 in 16:10: bars above and below.
        assert_eq!(fit((1920, 1080), (2560, 1600)), (0, 80, 2560, 1440));
        // 4:3 in 16:9: bars at the sides.
        assert_eq!(fit((1440, 1080), (1920, 1080)), (240, 0, 1440, 1080));
        assert_eq!(fit((0, 0), (800, 600)), (0, 0, 800, 600));
        let fill = |p, w| place_picture(p, w, VideoScale::Fill);
        // 16:9 in 16:10: the sides are cut off.
        assert_eq!(fill((1920, 1080), (2560, 1600)), (-142, 0, 2844, 1600));
        // 4:3 in 16:9: the top and bottom are cut off.
        assert_eq!(fill((1440, 1080), (1920, 1080)), (0, -180, 1920, 1440));
        assert_eq!(fill((3840, 2160), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(
            place_picture((1440, 1080), (1920, 1080), VideoScale::Stretch),
            (0, 0, 1920, 1080)
        );
        assert_eq!(VideoScale::from_setting(0), VideoScale::Fit);
        assert_eq!(VideoScale::from_setting(1), VideoScale::Fill);
        assert_eq!(VideoScale::from_setting(2), VideoScale::Stretch);
        assert_eq!(VideoScale::from_setting(7), VideoScale::Fit);
    }

    #[test]
    fn tone_map_reference_keeps_its_ends() {
        assert_eq!(tone_map_reference(0.0, 1000.0), 0.0);
        // The source's peak becomes SDR white; nothing goes past it.
        assert!((tone_map_reference(f64::from(pq_from_nits(1000.0)), 1000.0) - 255.0).abs() < 0.5);
        assert!((tone_map_reference(1.0, 1000.0) - 255.0).abs() < 0.5);
        // Darker than the knee is untouched: 100 cd/m² is about half SDR white.
        let hundred = tone_map_reference(f64::from(pq_from_nits(100.0)), 1000.0);
        assert!((hundred - 0.733 * 255.0).abs() < 1.5, "{hundred}");
        // Content no brighter than SDR white is not rolled off.
        let white = tone_map_reference(f64::from(pq_from_nits(203.0)), 203.0);
        assert!((white - 255.0).abs() < 0.5, "{white}");
    }

    /// A grey ramp in HDR10 through `draw_p010_sdr`, compared with
    /// [`tone_map_reference`].
    fn check_tone_map(egl: &Egl, label: &str) {
        let get = |name: &CStr| unsafe { (egl.get_proc_address)(name.as_ptr()) };
        let mut pass = YuvPass::new(&get).unwrap_or_else(|e| panic!("{label}: {e}"));
        if !pass.draws_ten_bit() {
            return;
        }
        let read: ReadPixels = unsafe { std::mem::transmute(get(c"glReadPixels")) };
        let gl = Gl::load(&get).unwrap();
        let (w, h) = (64usize, 2usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        // Limited-range luma codes 64..=940 across the row; neutral chroma.
        let codes: Vec<u16> = (0..w * h).map(|i| 64 + ((i % w) * 876 / (w - 1)) as u16).collect();
        let y: Vec<u16> = codes.iter().map(|c| c << 6).collect();
        let uv: Vec<u16> = [512u16 << 6, 512 << 6].repeat(cw * ch);
        let (matrix, offset) = hestia_media::Colorimetry::Bt2020Limited.gpu_conversion_at(10);
        let planes = P010Planes {
            y: &y,
            uv: &uv,
            width: w as u32,
            height: h as u32,
            matrix,
            offset,
        };
        for peak in [1000.0, 4000.0, 150.0] {
            let (target, _) = pass
                .draw_p010_sdr(&planes, Some(peak))
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            assert!(target != 0);
            let mut out = vec![0u8; w * h * 4];
            unsafe {
                (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, pass.framebuffer().unwrap());
                read(
                    0,
                    0,
                    w as GLsizei,
                    h as GLsizei,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    out.as_mut_ptr().cast(),
                );
                (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
            }
            for (i, px) in out.chunks_exact(4).enumerate() {
                let e = f64::from(codes[i] - 64) / 876.0;
                let want = tone_map_reference(e, f64::from(peak));
                for (c, &got) in px[..3].iter().enumerate() {
                    assert!(
                        (f64::from(got) - want).abs() <= 2.0,
                        "{label}: peak {peak}, code {} channel {c}: {got} vs {want:.1}",
                        codes[i]
                    );
                }
            }
            assert_eq!(&out[..3], &[0, 0, 0], "{label}: black stays black");
            assert_eq!(
                &out[(w - 1) * 4..(w - 1) * 4 + 3],
                &[255, 255, 255],
                "{label}: peak {peak} is white"
            );
        }
        // SDR in a 10-bit stream: its own matrix, then copied as it is.
        let (matrix, offset) = hestia_media::Colorimetry::Bt709Limited.gpu_conversion_at(10);
        let sdr = P010Planes {
            matrix,
            offset,
            ..planes
        };
        let (target, _) = pass
            .draw_p010_sdr(&sdr, None)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert!(target != 0);
        let mut out = vec![0u8; w * h * 4];
        unsafe {
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, pass.framebuffer().unwrap());
            read(
                0,
                0,
                w as GLsizei,
                h as GLsizei,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                out.as_mut_ptr().cast(),
            );
            (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
        }
        for (i, px) in out.chunks_exact(4).enumerate() {
            let want = f64::from(codes[i] - 64) / 876.0 * 255.0;
            for (c, &got) in px[..3].iter().enumerate() {
                assert!(
                    (f64::from(got) - want).abs() <= 1.5,
                    "{label}: SDR code {} channel {c}: {got} vs {want:.1}",
                    codes[i]
                );
            }
        }
        pass.delete();
    }

    fn check_p010(egl: &Egl, label: &str) {
        let get = |name: &CStr| unsafe { (egl.get_proc_address)(name.as_ptr()) };
        let mut pass = YuvPass::new(&get).unwrap_or_else(|e| panic!("{label}: {e}"));
        if !pass.draws_ten_bit() {
            assert!(
                pass.draw_p010(&P010Planes {
                    y: &[],
                    uv: &[],
                    width: 2,
                    height: 2,
                    matrix: [0.0; 9],
                    offset: [0.0; 3],
                })
                .is_err()
            );
            eprintln!("{label}: no 16-bit textures here, 10-bit pass not checked");
            return;
        }
        let read: ReadPixels = unsafe { std::mem::transmute(get(c"glReadPixels")) };
        let gl = Gl::load(&get).unwrap();
        let unpack_alignment = || unsafe {
            let mut v = 0;
            (gl.glGetIntegerv)(GL_UNPACK_ALIGNMENT, &mut v);
            v
        };
        let before = unpack_alignment();
        // Odd sizes: chroma rounds up.
        let (w, h) = (37usize, 21usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        // Luma across the whole limited range (64..=940), with the extremes.
        let codes: Vec<u16> = (0..w * h)
            .map(|i| match i {
                0 => 64,
                1 => 940,
                _ => 64 + ((i * 53) % 877) as u16,
            })
            .collect();
        let y: Vec<u16> = codes.iter().map(|c| c << 6).collect();
        let (matrix, offset) = hestia_media::Colorimetry::Bt2020Limited.gpu_conversion_at(10);
        let mut out = vec![0u32; w * h];
        let mut first = true;
        for (cu, cv) in [(512u16, 512u16), (300, 700), (960, 64)] {
            let uv: Vec<u16> = [cu << 6, cv << 6].repeat(cw * ch);
            let planes = P010Planes {
                y: &y,
                uv: &uv,
                width: w as u32,
                height: h as u32,
                matrix,
                offset,
            };
            let (target, resized) = pass.draw_p010(&planes).unwrap_or_else(|e| panic!("{label}: {e}"));
            assert!(target != 0);
            assert_eq!(resized, first, "{label}: the 10-bit target is allocated once per size");
            first = false;
            assert_eq!(unpack_alignment(), before, "{label}: unpack alignment restored");
            unsafe {
                (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, pass.ten_bit_framebuffer().unwrap());
                read(
                    0,
                    0,
                    w as GLsizei,
                    h as GLsizei,
                    GL_RGBA,
                    GL_UNSIGNED_INT_2_10_10_10_REV,
                    out.as_mut_ptr().cast(),
                );
                (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
            }
            if (cu, cv) == (512, 512) {
                // Black and white land exactly on the 10-bit ends.
                assert_eq!(out[0] & 0x3fff_ffff, 0, "{label}: code 64 is black");
                assert_eq!(out[1] & 0x3fff_ffff, 0x3fff_ffff, "{label}: code 940 is white");
            }
            for (i, px) in out.iter().enumerate() {
                let yuv = [
                    f32::from(codes[i]) / 1023.0 - offset[0],
                    f32::from(cu) / 1023.0 - offset[1],
                    f32::from(cv) / 1023.0 - offset[2],
                ];
                for c in 0..3 {
                    let want = (matrix[c] * yuv[0] + matrix[3 + c] * yuv[1] + matrix[6 + c] * yuv[2]).clamp(0.0, 1.0);
                    let got = ((px >> (10 * c)) & 0x3ff) as f32;
                    assert!(
                        (want * 1023.0 - got).abs() <= 1.0,
                        "{label}: 10-bit pixel {i} channel {c}: {got} vs {}",
                        want * 1023.0
                    );
                }
            }
        }
        assert!(
            pass.draw_p010(&P010Planes {
                y: &y[..10],
                uv: &[],
                width: w as u32,
                height: h as u32,
                matrix,
                offset
            })
            .is_err()
        );
        pass.delete();
    }

    /// A buffer mapping that fails, with the GL error that comes with it: the
    /// planes go up from client memory and the pictures stay the same.
    fn check_failed_mapping(egl: &Egl, label: &str) {
        type Map = unsafe extern "system" fn(GLenum, GLintptr, GLsizeiptr, GLbitfield) -> *mut c_void;
        thread_local!(static MAP: std::cell::Cell<Option<Map>> = const { std::cell::Cell::new(None) });
        /// Asks the driver for a mapping without access, which it refuses.
        unsafe extern "system" fn refused(target: GLenum, at: GLintptr, len: GLsizeiptr, _: GLbitfield) -> *mut c_void {
            unsafe { MAP.get().unwrap()(target, at, len, 0) }
        }

        let get = |name: &CStr| unsafe { (egl.get_proc_address)(name.as_ptr()) };
        let read: ReadPixels = unsafe { std::mem::transmute(get(c"glReadPixels")) };
        let (w, h) = (64usize, 36usize);
        let y: Vec<u8> = (0..w * h).map(|i| (16 + (i * 37) % 220) as u8).collect();
        let (u, v) = (vec![90u8; w * h / 4], vec![170u8; w * h / 4]);
        let (matrix, offset) = hestia_media::Colorimetry::Bt709Limited.gpu_conversion_at(8);
        let planes = Planes {
            y: &y,
            u: &u,
            v: &v,
            width: w as u32,
            height: h as u32,
            matrix,
            offset,
        };
        let y10: Vec<u16> = y.iter().map(|&y| u16::from(y) << 8).collect();
        let uv10 = [450u16 << 6, 600 << 6].repeat(w * h / 4);
        let (matrix, offset) = hestia_media::Colorimetry::Bt2020Limited.gpu_conversion_at(10);
        let planes10 = P010Planes {
            y: &y10,
            uv: &uv10,
            width: w as u32,
            height: h as u32,
            matrix,
            offset,
        };
        let picture = |ten_bit: bool, fail: bool| {
            let mut pass = YuvPass::new(&get).unwrap_or_else(|e| panic!("{label}: {e}"));
            if ten_bit && !pass.draws_ten_bit() {
                return None;
            }
            if fail {
                MAP.set(pass.gl.glMapBufferRange);
                pass.gl.glMapBufferRange = Some(refused);
            }
            let mut out = vec![0u8; w * h * 4];
            // The second picture no longer tries to map.
            for _ in 0..2 {
                if ten_bit {
                    pass.draw_p010_sdr(&planes10, Some(1000.0))
                } else {
                    pass.draw(&planes)
                }
                .unwrap_or_else(|e| panic!("{label}: ten_bit {ten_bit}, failed mapping {fail}: {e}"));
                out.fill(0);
                unsafe {
                    (pass.gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, pass.framebuffer().unwrap());
                    read(
                        0,
                        0,
                        w as GLsizei,
                        h as GLsizei,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        out.as_mut_ptr().cast(),
                    );
                    (pass.gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
                }
            }
            assert_eq!(pass.objects.as_ref().unwrap().unpack_failed, fail, "{label}");
            pass.delete();
            Some(out)
        };
        for ten_bit in [false, true] {
            let mapped = picture(ten_bit, false);
            assert!(
                picture(ten_bit, true) == mapped,
                "{label}: ten_bit {ten_bit}: same picture"
            );
        }
    }

    #[test]
    fn converts_on_mesa_in_every_context_kind() {
        let Some(egl) = egl() else {
            eprintln!("skipped: no EGL surfaceless platform on this machine");
            return;
        };
        const MAJOR: i32 = 0x3098;
        const MINOR: i32 = 0x30FB;
        const PROFILE: i32 = 0x30FD;
        const NONE: i32 = 0x3038;
        let mut tested = 0;
        for (label, api, renderable, attributes) in [
            // Slint's FemtoVG renderer asks for OpenGL ES 2.0 and gets 3.x.
            ("OpenGL ES 2.0 request", EGL_OPENGL_ES_API, 0x4, &[MAJOR, 2, NONE][..]),
            (
                "OpenGL ES 3.0",
                EGL_OPENGL_ES_API,
                0x40,
                &[MAJOR, 3, MINOR, 0, NONE][..],
            ),
            (
                "OpenGL 3.3 core",
                EGL_OPENGL_API,
                0x8,
                &[MAJOR, 3, MINOR, 3, PROFILE, 1, NONE][..],
            ),
            ("OpenGL compatibility", EGL_OPENGL_API, 0x8, &[NONE][..]),
        ] {
            let Some(context) = context(&egl, api, renderable, attributes) else {
                eprintln!("{label}: no such context here");
                continue;
            };
            let version = unsafe {
                let gl = Gl::load(&|name: &CStr| (egl.get_proc_address)(name.as_ptr())).unwrap();
                CStr::from_ptr((gl.glGetString)(GL_VERSION).cast())
                    .to_string_lossy()
                    .into_owned()
            };
            if shader_header(&version).is_ok() {
                // Runs on the current display; surfaceless Mesa has no
                // window configs, so either answer is fine here.
                eprintln!(
                    "{label}: 10-bit windows: {:?}",
                    crate::gl_dmabuf::ten_bit_window_configs()
                );
                check_context(&egl, label);
                check_p010(&egl, label);
                check_tone_map(&egl, label);
                check_failed_mapping(&egl, label);
                check_strided(&egl, label);
                check_nv12(&egl, context, label);
                check_p010_images(&egl, context, label);
                tested += 1;
            } else {
                eprintln!("{label}: {version} is too old for the pass");
            }
            unsafe {
                (egl.make_current)(egl.display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
                (egl.destroy_context)(egl.display, context);
            }
        }
        eprintln!("GPU colour pass checked in {tested} contexts");
    }

    /// One colourful picture, encoded with the PyroWave runtime's own encoder.
    fn encode_pyrowave(width: usize, height: usize) -> Result<Vec<u8>, String> {
        type Handle = *mut c_void;
        #[repr(C)]
        struct EncoderInfo {
            device: Handle,
            width: i32,
            height: i32,
            chroma: i32,
        }
        #[repr(C)]
        struct CpuBuffer {
            data: [*const u8; 3],
            strides: [usize; 3],
            sizes: [usize; 3],
            width: i32,
            height: i32,
            format: i32,
        }
        let (cw, ch) = (width / 2, height / 2);
        let ramp = |i: usize, n: usize, from: usize, to: usize| (from + i * (to - from) / n) as u8;
        let y: Vec<u8> = (0..width * height)
            .map(|i| ramp(i % width, width, 30, 220) ^ u8::from(i / width % 32 < 2))
            .collect();
        // U rises to the right and V falls to the bottom, so no two planes
        // could be mistaken for each other.
        let u: Vec<u8> = (0..cw * ch).map(|i| ramp(i % cw, cw, 40, 210)).collect();
        let v: Vec<u8> = (0..cw * ch).map(|i| 240 - ramp(i / cw, ch, 30, 200)).collect();
        // SAFETY: signatures and structs as in pyrowave.h 0.5; every buffer
        // outlives the synchronous call that uses it.
        unsafe {
            let lib = libc::dlopen(c"libpyrowave-shared.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return Err("no libpyrowave-shared.so.0 on LD_LIBRARY_PATH".into());
            }
            macro_rules! f {
                ($name:literal, $type:ty) => {
                    symbol::<$type>(lib, $name).ok_or("a PyroWave encoder function is missing")?
                };
            }
            let ok = |status: i32, what: &str| (status == 0).then_some(()).ok_or(format!("{what}: {status}"));
            let mut device: Handle = ptr::null_mut();
            let create_device = f!(
                c"pyrowave_create_default_device",
                unsafe extern "C" fn(*mut Handle) -> i32
            );
            ok(create_device(&mut device), "device")?;
            let info = EncoderInfo {
                device,
                width: width as i32,
                height: height as i32,
                chroma: 0,
            };
            let mut encoder: Handle = ptr::null_mut();
            let create = f!(
                c"pyrowave_encoder_create",
                unsafe extern "C" fn(*const EncoderInfo, *mut Handle) -> i32
            );
            ok(create(&info, &mut encoder), "encoder")?;
            let buffer = CpuBuffer {
                data: [y.as_ptr(), u.as_ptr(), v.as_ptr()],
                strides: [width, cw, cw],
                sizes: [y.len(), u.len(), v.len()],
                width: width as i32,
                height: height as i32,
                format: 1,
            };
            // About 200 Mbit/s at 60 Hz for 1080p.
            let limit = width * height / 5;
            let encode = f!(
                c"pyrowave_encoder_encode_cpu_synchronous",
                unsafe extern "C" fn(Handle, *const CpuBuffer, *const usize) -> i32
            );
            ok(encode(encoder, &buffer, &limit), "encode")?;
            let mut packets = 0;
            let count = f!(
                c"pyrowave_encoder_compute_num_packets",
                unsafe extern "C" fn(Handle, usize, *mut usize) -> i32
            );
            ok(count(encoder, 2 * limit, &mut packets), "packet count")?;
            assert_eq!(packets, 1, "one packet holds the picture");
            let (mut packet, mut data) = ([0usize; 2], vec![0u8; 2 * limit]);
            let packetize = f!(
                c"pyrowave_encoder_packetize",
                unsafe extern "C" fn(Handle, *mut [usize; 2], usize, *mut usize, *mut u8, usize) -> i32
            );
            let status = packetize(
                encoder,
                &mut packet,
                2 * limit,
                &mut packets,
                data.as_mut_ptr(),
                data.len(),
            );
            ok(status, "packet")?;
            f!(c"pyrowave_encoder_destroy", unsafe extern "C" fn(Handle))(encoder);
            f!(c"pyrowave_device_destroy", unsafe extern "C" fn(Handle))(device);
            let [offset, size] = packet;
            Ok(data[offset..offset + size].to_vec())
        }
    }

    /// PyroWave from packet to picture, twice: decoded into shared images
    /// that are imported here, and read back and uploaded. Both must look the
    /// same. Prints how long each way takes. Skips the GPUs where the app
    /// copies too, such as a built-in one next to a graphics card.
    #[test]
    #[ignore = "requires the PyroWave 0.5 runtime and a hardware Vulkan and EGL driver"]
    fn pyrowave_zero_copy_matches_readback() {
        /// Shows which GPU each decoder opened, and why one copies.
        struct Print;
        impl log::Log for Print {
            fn enabled(&self, metadata: &log::Metadata) -> bool {
                metadata.target().starts_with("hestia_media")
            }
            fn log(&self, record: &log::Record) {
                if self.enabled(record.metadata()) {
                    println!("   {}", record.args());
                }
            }
            fn flush(&self) {}
        }
        if log::set_logger(&Print).is_ok() {
            log::set_max_level(log::LevelFilter::Info);
        }
        let mut tested = 0;
        for egl in egl_per_gpu() {
            tested += usize::from(compare_pyrowave_paths(&egl));
        }
        assert!(tested > 0, "no GPU to test on");
    }

    /// False when this display isn't a GPU's.
    fn compare_pyrowave_paths(egl: &Egl) -> bool {
        use hestia_media::native_picture::{GpuOutput, GpuRendererStatus, NativePicture};
        use hestia_media::{DecodedFrame, FrameBuffer};
        use std::sync::Arc;
        use std::time::Instant;

        let Some(context) = context(egl, EGL_OPENGL_ES_API, 0x40, &[0x3098, 3, 0x30FB, 0, 0x3038]) else {
            return false;
        };
        let get = |name: &CStr| unsafe { (egl.get_proc_address)(name.as_ptr()) };
        let gl = Gl::load(&get).unwrap();
        let read: ReadPixels = unsafe { std::mem::transmute(get(c"glReadPixels")) };
        let close = || unsafe {
            (egl.make_current)(egl.display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            (egl.destroy_context)(egl.display, context);
        };
        let importer = crate::gl_dmabuf::DmabufImporter::new();
        let Some((importer, node)) = importer.ok().and_then(|i| i.render_node.clone().map(|node| (i, node))) else {
            close();
            return false;
        };
        let renderer = unsafe { CStr::from_ptr((gl.glGetString)(0x1F01).cast()) };
        println!("== {} on {}", renderer.to_string_lossy(), node.display());
        let mut pass = YuvPass::new(&get).unwrap();

        // The third has chroma rows of 683 samples, which drivers pad.
        for (width, height) in [(1920, 1080), (3840, 2160), (1366, 768)] {
            let data = encode_pyrowave(width, height).unwrap();
            let mut shown = Vec::new();
            for zero_copy in [true, false] {
                let status = Arc::new(GpuRendererStatus::default());
                if zero_copy {
                    status.set_dmabuf(Some(node.clone()));
                }
                status.ready();
                let output = Some(Arc::new(GpuOutput::new(status)));
                let (mut decoder, _) =
                    hestia_media::video_decoder::pyrowave_decoder(width as u32, height as u32, true, output).unwrap();
                if zero_copy && let Err(why) = decoder.require_gpu_output() {
                    println!("skipped: {why}");
                    pass.delete();
                    close();
                    return false;
                }
                let mut times = [Vec::new(), Vec::new()];
                for frame_number in 1..=120 {
                    let frame = hestia_media::EncodedFrame {
                        frame_number,
                        keyframe: true,
                        data: data.clone().into(),
                        received_at: Instant::now(),
                        idr_requested_at: None,
                        loss_detected_at: None,
                        host_latency: None,
                        host_time: None,
                    };
                    let mut out = DecodedFrame::default();
                    let started = Instant::now();
                    assert!(decoder.decode(&frame, &mut out).unwrap(), "picture {frame_number}");
                    times[0].push(started.elapsed());
                    match &out.buffer {
                        FrameBuffer::Native(NativePicture::Dmabuf(picture)) if zero_copy => {
                            let imported = importer.import(picture).unwrap();
                            let (matrix, offset) = picture.colorimetry.gpu_conversion();
                            pass.draw_nv12(&Nv12Images {
                                images: imported.images,
                                v: imported.v,
                                width: picture.width,
                                height: picture.height,
                                scale: [1.0, 1.0],
                                matrix,
                                offset,
                            })
                            .unwrap();
                        }
                        FrameBuffer::Native(NativePicture::Planar(picture)) if !zero_copy => {
                            pass.draw_picture(picture).unwrap();
                        }
                        _ => panic!("{width}x{height}: {} gave another kind of picture", decoder.name()),
                    }
                    pass.finish();
                    times[1].push(started.elapsed());
                }
                let [decoded, drawn] = times.map(|mut times| {
                    times.sort();
                    [60, 108].map(|i| times[i].as_secs_f64() * 1e3)
                });
                println!(
                    "{width}x{height} {}: decoded after {:.2} ms (p90 {:.2}), drawn after {:.2} ms (p90 {:.2})",
                    decoder.name(),
                    decoded[0],
                    decoded[1],
                    drawn[0],
                    drawn[1],
                );
                let mut pixels = vec![0u8; width * height * 4];
                unsafe {
                    (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, pass.framebuffer().unwrap());
                    read(
                        0,
                        0,
                        width as GLsizei,
                        height as GLsizei,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        pixels.as_mut_ptr().cast(),
                    );
                    (gl.glBindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
                }
                shown.push(pixels);
            }
            assert!(
                shown[0].iter().max() > shown[0].iter().min(),
                "a picture, not one colour"
            );
            let different = (0..shown[0].len()).find(|&i| shown[0][i].abs_diff(shown[1][i]) > 1);
            if let Some(i) = different {
                let (pixel, count) = (
                    i / 4,
                    shown[0]
                        .iter()
                        .zip(&shown[1])
                        .filter(|(a, b)| a.abs_diff(**b) > 1)
                        .count(),
                );
                panic!(
                    "{width}x{height}: {count} values differ, first at ({}, {}) channel {}: {} zero-copy, {} read back",
                    pixel % width,
                    pixel / width,
                    i % 4,
                    shown[0][i],
                    shown[1][i],
                );
            }
            println!("{width}x{height}: the pictures match");
        }
        pass.delete();
        close();
        true
    }
}
