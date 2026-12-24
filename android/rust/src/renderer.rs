//! GLES2 renderer that owns its EGL context.
//!
//! Kotlin only passes in a `Surface`. All EGL and GL calls happen in Rust.

use std::{
    cell::Cell,
    ffi::c_void,
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};

use gles_yuv::Program;
use glow::HasContext;
use khronos_egl as egl_api;
use n0_error::{Result, StdResultExt};
use ndk::hardware_buffer::HardwareBuffer;
use tracing::{debug, info, warn};

use crate::{
    egl::{self, Egl, Extensions},
    status::{Draw, FULL_PICTURE, gl_outcome, letterbox_viewport, matriz_yuv, uv_crop},
};

/// `GL_TEXTURE_EXTERNAL_OES`, which glow does not define.
const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
// EGL constants for importing an `AHardwareBuffer`, from `eglext.h`.
const EGL_NATIVE_BUFFER_ANDROID: u32 = 0x3140;
const EGL_IMAGE_PRESERVED_KHR: i32 = 0x30D2;
const EGL_TRUE: i32 = 1;
const EGL_NONE: i32 = 0x3038;

// EGL YUV colour hints for an `EGLImage`, from `EGL_EXT_image_dma_buf_import`.
const EGL_YUV_COLOR_SPACE_HINT_EXT: i32 = 0x327B;
const EGL_ITU_REC601_EXT: i32 = 0x327F;
const EGL_ITU_REC709_EXT: i32 = 0x3280;
/// The extension that defines the hints above. They are sent only when the driver reports it.
const YUV_HINT_EXTENSION: &str = "EGL_EXT_image_dma_buf_import";

/// The fragment shader for `AHardwareBuffer` frames: the sampler converts the colour itself.
const OES_FRAG: &str = "\
#extension GL_OES_EGL_image_external : require
precision highp float;
varying vec2 v_uv;
uniform samplerExternalOES u_tex;
void main() {
    gl_FragColor = texture2D(u_tex, v_uv);
}";

/// The start of the fragment shader that converts NV12 to RGB, with the plane reads.
const NV12_FRAG_HEAD: &str = "\
#version 100
precision highp float;
varying vec2 v_uv;
uniform sampler2D u_y_tex;
uniform sampler2D u_uv_tex;
uniform mat3 u_matrix;
void main() {
    float y_raw = texture2D(u_y_tex, v_uv).r;
    float u_raw = texture2D(u_uv_tex, v_uv).r;
    float v_raw = texture2D(u_uv_tex, v_uv).a;
";

/// Video renderer for one Android window.
///
/// Owns the EGL context and the window surface. Draw a frame with
/// [`Self::render_hardware_buffer`] or [`Self::render_nv12`], then show it with
/// [`Self::swap_buffers`].
#[derive(derive_more::Debug)]
pub(crate) struct AndroidRenderer {
    gl: glow::Context,
    #[debug(skip)]
    egl: Egl,
    /// `None` if the driver lacks them, and then hardware buffers are not drawn.
    extensions: Option<Extensions>,
    egl_display: egl_api::Display,
    egl_context: egl_api::Context,
    egl_surface: egl_api::Surface,
    /// Whether the driver reports [`YUV_HINT_EXTENSION`], so `EGLImage`s may carry colour hints.
    yuv_hints: bool,
    /// Set once the driver rejected the hinted `EGLImage`, so later frames skip the failing attempt.
    hint_rejected: Cell<bool>,
    oes_program: Program,
    oes_texture: glow::Texture,
    nv12_program: Program,
    nv12_y_texture: glow::Texture,
    nv12_uv_texture: glow::Texture,
    nv12_matrix_loc: Option<glow::UniformLocation>,
    /// The size the NV12 textures were last specified with. A frame of the same size
    /// only replaces the pixels (`glTexSubImage2D`), which skips the texture reallocation.
    nv12_size: Cell<Option<(u32, u32)>>,
    vbo: glow::Buffer,
    /// The surface size last presented, and how many frames were presented at it.
    painted: Cell<((i32, i32), u8)>,
    /// Set once the EGL surface and context are destroyed, so a second teardown does nothing.
    torn_down: AtomicBool,
}

// SAFETY: Callers only use the EGL and GL handles from the thread where the
// context is current. The EGL instance (`libloading::Library`) is `Send`.
unsafe impl Send for AndroidRenderer {}

impl AndroidRenderer {
    /// Creates a renderer that draws to `native_window`.
    ///
    /// `native_window` comes from `ANativeWindow_fromSurface`. When this
    /// returns, the new EGL context is current on the calling thread.
    ///
    /// # Errors
    ///
    /// Fails if any EGL or GL setup step fails, such as a missing EGL library,
    /// no matching config, or a shader that does not compile.
    ///
    /// # Safety
    ///
    /// `native_window` must be a valid `ANativeWindow*`.
    pub(crate) unsafe fn new(native_window: *mut c_void) -> Result<Self> {
        // SAFETY: Loading runs the initializers of the system's libEGL, which
        // we trust.
        let egl = unsafe { Egl::load_required().std_context("load EGL")? };

        // SAFETY: `DEFAULT_DISPLAY` is always a valid native display.
        let egl_display = unsafe { egl.get_display(egl_api::DEFAULT_DISPLAY) }
            .std_context("eglGetDisplay failed")?;
        egl.initialize(egl_display).std_context("eglInitialize")?;

        let config = egl
            .choose_first_config(
                egl_display,
                &[
                    egl_api::RED_SIZE,
                    8,
                    egl_api::GREEN_SIZE,
                    8,
                    egl_api::BLUE_SIZE,
                    8,
                    egl_api::ALPHA_SIZE,
                    8,
                    egl_api::RENDERABLE_TYPE,
                    egl_api::OPENGL_ES2_BIT,
                    egl_api::SURFACE_TYPE,
                    egl_api::WINDOW_BIT,
                    egl_api::NONE,
                ],
            )
            .std_context("eglChooseConfig")?
            .std_context("no matching EGL config")?;

        egl.bind_api(egl_api::OPENGL_ES_API)
            .std_context("eglBindAPI")?;

        let egl_context = egl
            .create_context(
                egl_display,
                config,
                None,
                &[egl_api::CONTEXT_CLIENT_VERSION, 2, egl_api::NONE],
            )
            .std_context("eglCreateContext")?;

        // SAFETY: The caller guarantees `native_window`.
        let egl_surface = match unsafe {
            egl.create_window_surface(
                egl_display,
                config,
                native_window as egl_api::NativeWindowType,
                None,
            )
        } {
            Ok(surface) => surface,
            Err(err) => {
                release(&egl, egl_display, None, egl_context);
                return Err(err).std_context("eglCreateWindowSurface");
            }
        };

        // Any failure from here must free the context and the surface: the
        // renderer does not exist yet, so its `Drop` cannot do it.
        // SAFETY: The surface and context are valid and made current on this
        // thread inside `gl_setup`.
        let parts = unsafe { gl_setup(&egl, egl_display, egl_context, egl_surface) };
        let parts = match parts {
            Ok(parts) => parts,
            Err(err) => {
                release(&egl, egl_display, Some(egl_surface), egl_context);
                return Err(err);
            }
        };

        Ok(Self {
            gl: parts.gl,
            egl,
            extensions: parts.extensions,
            egl_display,
            egl_context,
            egl_surface,
            yuv_hints: parts.yuv_hints,
            hint_rejected: Cell::new(false),
            oes_program: parts.oes_program,
            oes_texture: parts.oes_texture,
            nv12_program: parts.nv12_program,
            nv12_y_texture: parts.nv12_y_texture,
            nv12_uv_texture: parts.nv12_uv_texture,
            nv12_matrix_loc: parts.nv12_matrix_loc,
            nv12_size: Cell::new(None),
            vbo: parts.vbo,
            painted: Cell::new(((0, 0), 0)),
            torn_down: AtomicBool::new(false),
        })
    }

    /// Whether the surface has not yet shown the picture at this size.
    ///
    /// Two presents, because after a resize the first buffer can still have the old size.
    pub(crate) fn needs_repaint(&self, surface_w: i32, surface_h: i32) -> bool {
        let (size, count) = self.painted.get();
        surface_w > 0 && surface_h > 0 && (size != (surface_w, surface_h) || count < 2)
    }

    /// Records that a frame was presented at this surface size.
    pub(crate) fn painted(&self, surface_w: i32, surface_h: i32) {
        let (size, count) = self.painted.get();
        let now = (surface_w, surface_h);
        let count = if size == now {
            count.saturating_add(1)
        } else {
            1
        };
        self.painted.set((now, count));
    }

    /// Draws an `AHardwareBuffer` frame, letterboxed.
    ///
    /// The buffer is imported as an `EGLImage` for this one draw, without a
    /// copy. If the import fails, this logs a warning, draws nothing and returns
    /// the failure. So it does if the driver lacks the EGL extensions, which
    /// [`Self::new`] warned about. `bt709` picks the colour space hint when the driver takes
    /// one. `origin` and `video` are the visible picture inside the buffer, which
    /// can be larger. Call [`Self::swap_buffers`] afterwards, then release the buffer.
    ///
    /// # Safety
    ///
    /// - The EGL context must be current on the calling thread.
    /// - `buffer_ptr` must be a valid `AHardwareBuffer*` with an acquired reference.
    pub(crate) unsafe fn render_hardware_buffer(
        &self,
        buffer_ptr: *mut c_void,
        surface_w: i32,
        surface_h: i32,
        origin: (u32, u32),
        video: (u32, u32),
        bt709: bool,
    ) -> Draw {
        let Some(extensions) = &self.extensions else {
            return Draw::Failed;
        };
        let Some(buffer) = NonNull::new(buffer_ptr.cast()) else {
            return Draw::Failed;
        };
        // SAFETY: The caller guarantees the buffer. The wrapper does not own it.
        let desc = unsafe { HardwareBuffer::from_ptr(buffer) }.describe();
        let crop = uv_crop((desc.width, desc.height), origin, video);
        // SAFETY: The caller guarantees the buffer and a current context, for
        // this and every EGL and GL call below.
        let Some(client_buffer) =
            (unsafe { extensions.get_native_client_buffer(buffer_ptr as *const c_void) })
        else {
            warn!("eglGetNativeClientBufferANDROID failed");
            return Draw::Failed;
        };

        // shortcut: the colour space hint is unverified on real hardware, needs an A/B check on a phone. A driver that rejects it gets the plain attributes.
        let space = if bt709 {
            EGL_ITU_REC709_EXT
        } else {
            EGL_ITU_REC601_EXT
        };
        let hinted = [
            EGL_IMAGE_PRESERVED_KHR,
            EGL_TRUE,
            EGL_YUV_COLOR_SPACE_HINT_EXT,
            space,
            EGL_NONE,
        ];
        let plain = [EGL_IMAGE_PRESERVED_KHR, EGL_TRUE, EGL_NONE];
        let create = |attrs: &[i32]| unsafe {
            extensions.create_image(
                self.egl_display.as_ptr(),
                EGL_NATIVE_BUFFER_ANDROID,
                client_buffer,
                attrs.as_ptr(),
            )
        };
        let try_hint = self.yuv_hints && !self.hint_rejected.get();
        let hinted_image = if try_hint { create(&hinted) } else { None };
        let egl_image = match hinted_image {
            Some(image) => Some(image),
            None => {
                let plain_image = create(&plain);
                // Latch only if the plain import works: otherwise the failure was not the hint's.
                if try_hint && plain_image.is_some() {
                    warn!(
                        "the driver rejected the EGL colour hint, importing without it from now on"
                    );
                    self.hint_rejected.set(true);
                }
                plain_image
            }
        };
        let Some(egl_image) = egl_image else {
            warn!("eglCreateImageKHR failed");
            return Draw::Failed;
        };

        unsafe {
            self.gl.active_texture(glow::TEXTURE0);
            self.gl
                .bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(self.oes_texture));
            // Drop errors left by earlier calls, so the check below is the import's.
            for _ in 0..8 {
                if self.gl.get_error() == glow::NO_ERROR {
                    break;
                }
            }
            extensions.image_target_texture_2d(GL_TEXTURE_EXTERNAL_OES, egl_image);
            let error = self.gl.get_error();
            if error == glow::NO_ERROR {
                self.draw(self.oes_program, None, (surface_w, surface_h), video, crop);
            } else {
                warn!(error, "binding the EGL image to a texture failed");
            }
            extensions.destroy_image(self.egl_display.as_ptr(), egl_image);
            gl_outcome(error)
        }
    }

    /// Draws an NV12 frame from CPU memory, letterboxed.
    ///
    /// The planes are uploaded as textures and converted to RGB in the shader
    /// (BT.709 when `bt709`, else BT.601), with no CPU color conversion. Strides are in bytes. A frame whose planes
    /// are shorter than the picture is skipped with a warning and returns false. Call
    /// [`Self::swap_buffers`] afterwards.
    ///
    /// # Safety
    ///
    /// The EGL context must be current on the calling thread.
    #[allow(
        clippy::too_many_arguments,
        reason = "one call carries both planes, their strides, the picture and the surface"
    )]
    pub(crate) unsafe fn render_nv12(
        &self,
        y_data: &[u8],
        y_stride: u32,
        uv_data: &[u8],
        uv_stride: u32,
        width: u32,
        height: u32,
        surface_w: i32,
        surface_h: i32,
        bt709: bool,
    ) -> bool {
        let uv_h = height.div_ceil(2);
        let uv_w = width.div_ceil(2);

        // GLES2 has no GL_UNPACK_ROW_LENGTH. Row padding must be stripped
        // before upload, or it shows up as a green stripe.
        let y_stripped;
        let y_upload: &[u8] = if y_stride == width {
            y_data
        } else {
            y_stripped = strip_stride(y_data, width as usize, y_stride as usize, height as usize);
            &y_stripped
        };

        let uv_row_bytes = uv_w * 2; // LUMINANCE_ALPHA has 2 bytes per texel.
        let uv_stripped;
        let uv_upload: &[u8] = if uv_stride == uv_row_bytes {
            uv_data
        } else {
            uv_stripped = strip_stride(
                uv_data,
                uv_row_bytes as usize,
                uv_stride as usize,
                uv_h as usize,
            );
            &uv_stripped
        };

        if y_upload.len() < (width * height) as usize
            || uv_upload.len() < (uv_row_bytes * uv_h) as usize
        {
            warn!(
                width,
                height,
                y_len = y_upload.len(),
                uv_len = uv_upload.len(),
                "NV12 planes are shorter than the picture, skipping the frame"
            );
            return false;
        }

        // A new size respecifies the textures. The same size only replaces the pixels.
        let respecify = self.nv12_size.get() != Some((width, height));
        // SAFETY: The caller guarantees a current context, for this and the
        // GL calls below. Each plane holds at least the bytes the upload reads,
        // as checked above.
        unsafe {
            self.upload_plane(
                glow::TEXTURE0,
                self.nv12_y_texture,
                glow::LUMINANCE,
                (width, height),
                y_upload,
                respecify,
            );
            self.upload_plane(
                glow::TEXTURE1,
                self.nv12_uv_texture,
                glow::LUMINANCE_ALPHA,
                (uv_w, uv_h),
                uv_upload,
                respecify,
            );
        }
        self.nv12_size.set(Some((width, height)));

        let matrix = matriz_yuv(bt709);
        unsafe {
            self.draw(
                self.nv12_program,
                self.nv12_matrix_loc.as_ref().map(|loc| (loc, &matrix)),
                (surface_w, surface_h),
                (width, height),
                FULL_PICTURE,
            );
        }
        true
    }

    /// Uploads one plane to `texture` on `unit`, allocating it first when `respecify`.
    ///
    /// # Safety
    ///
    /// The EGL context must be current on the calling thread, and `data` must
    /// hold `size.0 * size.1` texels of `format`.
    unsafe fn upload_plane(
        &self,
        unit: u32,
        texture: glow::Texture,
        format: u32,
        (w, h): (u32, u32),
        data: &[u8],
        respecify: bool,
    ) {
        // SAFETY: The caller guarantees a current context and the data size.
        unsafe {
            self.gl.active_texture(unit);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            let pixels = glow::PixelUnpackData::Slice(Some(data));
            if respecify {
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    format as i32,
                    w as i32,
                    h as i32,
                    0,
                    format,
                    glow::UNSIGNED_BYTE,
                    pixels,
                );
            } else {
                self.gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    w as i32,
                    h as i32,
                    format,
                    glow::UNSIGNED_BYTE,
                    pixels,
                );
            }
        }
    }

    /// Clears the surface and draws the bound textures with `program`, setting its `u_crop` and,
    /// if given, its `u_matrix` first.
    ///
    /// # Safety
    ///
    /// The EGL context must be current on the calling thread.
    unsafe fn draw(
        &self,
        program: Program,
        matrix: Option<(&glow::UniformLocation, &[f32; 9])>,
        (surface_w, surface_h): (i32, i32),
        (video_w, video_h): (u32, u32),
        crop: [f32; 4],
    ) {
        let (vp_x, vp_y, vp_w, vp_h) = letterbox_viewport(surface_w, surface_h, video_w, video_h);
        // SAFETY: The caller guarantees a current context.
        unsafe {
            self.gl.viewport(0, 0, surface_w, surface_h);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
            self.gl.viewport(vp_x, vp_y, vp_w, vp_h);
            self.gl.use_program(Some(program.program));
            self.gl.uniform_4_f32_slice(program.u_crop.as_ref(), &crop);
            if let Some((loc, matrix)) = matrix {
                self.gl.uniform_matrix_3_f32_slice(Some(loc), false, matrix);
            }
            gles_yuv::draw(&self.gl, self.vbo, program.a_pos);
        }
    }

    /// Presents the drawn frame by swapping the EGL buffers.
    ///
    /// # Errors
    ///
    /// Fails such as on a surface Android already destroyed, or with a lost context.
    pub(crate) fn swap_buffers(&self) -> Result<(), egl_api::Error> {
        self.egl.swap_buffers(self.egl_display, self.egl_surface)
    }

    /// Makes the EGL context current on the calling thread.
    ///
    /// Call it before drawing. A Kotlin coroutine can resume on a different
    /// thread than the one that last drew.
    ///
    /// # Errors
    ///
    /// Fails such as with a lost context, and then the draws go nowhere.
    pub(crate) fn make_current(&self) -> Result<(), egl_api::Error> {
        self.egl.make_current(
            self.egl_display,
            Some(self.egl_surface),
            Some(self.egl_surface),
            Some(self.egl_context),
        )
    }

    /// Destroys the EGL surface and context, once.
    ///
    /// The EGL display stays initialized. Later calls, including the one from
    /// `Drop`, do nothing. Call it from the thread that draws: it releases the
    /// context from the calling thread.
    pub(crate) fn teardown(&self) {
        if self.torn_down.swap(true, Ordering::AcqRel) {
            return;
        }
        release(
            &self.egl,
            self.egl_display,
            Some(self.egl_surface),
            self.egl_context,
        );
        info!("EGL teardown complete");
    }
}

impl Drop for AndroidRenderer {
    /// Frees the EGL objects of a renderer nobody tore down, such as one dropped on `disconnect`.
    fn drop(&mut self) {
        self.teardown();
    }
}

/// What [`gl_setup`] builds on a freshly bound context.
struct GlParts {
    gl: glow::Context,
    extensions: Option<Extensions>,
    yuv_hints: bool,
    oes_program: Program,
    oes_texture: glow::Texture,
    nv12_program: Program,
    nv12_y_texture: glow::Texture,
    nv12_uv_texture: glow::Texture,
    nv12_matrix_loc: Option<glow::UniformLocation>,
    vbo: glow::Buffer,
}

/// Makes the context current and builds the GL objects, programs and textures.
///
/// # Safety
///
/// `display`, `context` and `surface` must be valid and match each other.
unsafe fn gl_setup(
    egl: &Egl,
    display: egl_api::Display,
    context: egl_api::Context,
    surface: egl_api::Surface,
) -> Result<GlParts> {
    egl.make_current(display, Some(surface), Some(surface), Some(context))
        .std_context("eglMakeCurrent")?;

    // SAFETY: The context was made current on this thread just above. It
    // stays current for every GL call in the rest of this function.
    let gl = unsafe { egl::create_glow_context(egl) };
    let extensions = Extensions::load(egl);
    let yuv_hints = egl
        .query_string(Some(display), egl_api::EXTENSIONS)
        .is_ok_and(|list| {
            list.to_string_lossy()
                .split(' ')
                .any(|e| e == YUV_HINT_EXTENSION)
        });

    let nv12 = [NV12_FRAG_HEAD, gles_yuv::YUV_TO_RGB].concat();
    // SAFETY: As above, for every GL call in the rest of this function.
    let [oes_program, nv12_program] =
        unsafe { gles_yuv::programs(&gl, [OES_FRAG, nv12.as_str()])? };
    let nv12_matrix_loc = unsafe { gl.get_uniform_location(nv12_program.program, "u_matrix") };
    // The Y plane goes on texture unit 0 and the UV plane on unit 1.
    unsafe {
        gles_yuv::bind_samplers(
            &gl,
            nv12_program.program,
            &[("u_y_tex", 0), ("u_uv_tex", 1)],
        );
    }

    let oes_texture = unsafe { gles_yuv::texture(&gl, GL_TEXTURE_EXTERNAL_OES)? };
    let nv12_y_texture = unsafe { gles_yuv::texture(&gl, glow::TEXTURE_2D)? };
    let nv12_uv_texture = unsafe { gles_yuv::texture(&gl, glow::TEXTURE_2D)? };
    let vbo = unsafe { gles_yuv::triangle(&gl)? };

    unsafe {
        gl.clear_color(0.0, 0.0, 0.0, 1.0);
        // The NV12 planes are packed rows. GL's default alignment of 4
        // would read past a row whose length is not a multiple of 4.
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
    }

    info!(
        renderer = unsafe { gl.get_parameter_string(glow::RENDERER) },
        yuv_hints, "AndroidRenderer ready"
    );
    Ok(GlParts {
        gl,
        extensions,
        yuv_hints,
        oes_program,
        oes_texture,
        nv12_program,
        nv12_y_texture,
        nv12_uv_texture,
        nv12_matrix_loc,
        vbo,
    })
}

/// Releases the context from this thread, then destroys the surface (if any) and the context.
///
/// A step that fails is logged at debug, and the release goes on.
fn release(
    egl: &Egl,
    display: egl_api::Display,
    surface: Option<egl_api::Surface>,
    context: egl_api::Context,
) {
    if let Err(err) = egl.make_current(display, None, None, None) {
        debug!(error = %err, "releasing the EGL context failed");
    }
    if let Some(surface) = surface
        && let Err(err) = egl.destroy_surface(display, surface)
    {
        debug!(error = %err, "destroying the EGL surface failed");
    }
    if let Err(err) = egl.destroy_context(display, context) {
        debug!(error = %err, "destroying the EGL context failed");
    }
}

/// Copies strided pixel rows into a packed buffer without row padding.
fn strip_stride(data: &[u8], row_bytes: usize, stride: usize, rows: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(row_bytes * rows);
    for y in 0..rows {
        let start = y * stride;
        let end = (start + row_bytes).min(data.len());
        if start < data.len() {
            out.extend_from_slice(&data[start..end]);
            // Zero-fill a truncated last row.
            if end - start < row_bytes {
                out.resize(out.len() + row_bytes - (end - start), 0);
            }
        }
    }
    out
}
