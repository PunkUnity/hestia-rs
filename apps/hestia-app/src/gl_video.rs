//! Desktop GPU video: draws OpenH264's YUV planes, or a hardware decoder's
//! DMA-BUF pictures, into the texture the stream view shows, converting to
//! RGB on the GPU (`hestia_frontend::gl_yuv` and `gl_dmabuf` do the GL and
//! EGL work; this is the Slint glue).
//!
//! Runs inside Slint's rendering notifier, with its OpenGL context current
//! (the default FemtoVG renderer on winit; Skia on OpenGL works too). Each
//! new picture is uploaded into persistent textures and drawn into one RGBA
//! texture that the stream view keeps showing through a borrowed-texture
//! image, so a frame costs neither a CPU colour conversion nor an RGBA copy
//! and texture allocation in Slint. DMA-BUF pictures (VA-API, Linux) are
//! imported as EGL images instead of uploaded: no copy at all.
//!
//! When the renderer is not OpenGL (the software renderer, Qt) or anything
//! here fails, the status says so and the decoder goes back to RGBA output
//! on the CPU; the stream carries on. Without EGL DMA-BUF import (X11/GLX,
//! or an import failing), only that part goes: hardware-decoded pictures
//! are copied into planes instead.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Instant;

#[cfg(target_os = "linux")]
use hestia_core::stream::sink::HdrStaticMetadata;
#[cfg(target_os = "linux")]
use hestia_frontend::gl_dmabuf::{DmabufImporter, DmabufReadFence};
#[cfg(target_os = "linux")]
use hestia_frontend::gl_hdr::TenBitPicture;
use hestia_frontend::gl_yuv::YuvPass;
#[cfg(target_os = "linux")]
use hestia_frontend::gl_yuv::{Nv12Images, P010Planes, VideoScale};
use hestia_frontend::presentation::GpuWindow;
#[cfg(target_os = "linux")]
use hestia_frontend::presentation::{Presentation, TenBitShown};
#[cfg(target_os = "linux")]
use hestia_media::native_picture::DmabufPicture;
use hestia_media::native_picture::NativePicture;
#[cfg(target_os = "linux")]
use hestia_media::wayland_colour::{HdrOutput, HdrShown};
use hestia_media::{DecodedFrame, FrameBuffer};
use log::{info, warn};
use slint::{ComponentHandle, GraphicsAPI, RenderingState};

use crate::AppWindow;
#[cfg(target_os = "linux")]
use crate::hdr_layer::HdrLayer;
#[cfg(target_os = "linux")]
use crate::wl_surface::WindowSurface;

/// The brightest HDR10 video is assumed to get when tone-mapping it for an
/// SDR window (cd/m²) when the host doesn't say: a common mastering peak.
#[cfg(target_os = "linux")]
const HDR10_PEAK_NITS: f32 = 1000.0;

/// How bright HDR10 video gets (cd/m²) for the SDR tone map: the host's
/// MaxCLL or mastering peak, else [`HDR10_PEAK_NITS`]. Never below SDR white,
/// so the tone map doesn't brighten dim content.
#[cfg(target_os = "linux")]
fn peak_nits(metadata: Option<HdrStaticMetadata>) -> f32 {
    metadata.and_then(|m| m.peak_nits()).map_or(HDR10_PEAK_NITS, |nits| {
        f32::from(nits).clamp(hestia_frontend::gl_yuv::SDR_WHITE_NITS, 10_000.0)
    })
}

/// The tone map's source peak for a 10-bit picture: `None` (no tone map) for
/// SDR the host sent in a 10-bit stream.
#[cfg(target_os = "linux")]
fn tone_map_peak(sdr: bool, metadata: Option<HdrStaticMetadata>) -> Option<f32> {
    (!sdr).then(|| peak_nits(metadata))
}

/// A picture drawn into the pass's target: its size, the texture and
/// whether it was reallocated. The error says whether only DMA-BUF import
/// failed (the rest of the GPU path still works).
type Drawn = Result<((u32, u32), (u32, bool)), (String, bool)>;

/// How a drawn picture was shown, for the statistics; `None` for 8-bit ones.
#[cfg(target_os = "linux")]
fn ten_bit_shown(frame: &DecodedFrame, on_hdr_layer: bool) -> Option<TenBitShown> {
    let sdr = match &frame.buffer {
        FrameBuffer::Native(NativePicture::Dmabuf(picture)) if picture.ten_bit => picture.sdr,
        FrameBuffer::Native(NativePicture::P010(picture)) => picture.sdr,
        _ => return None,
    };
    Some(TenBitShown::new(sdr, on_hdr_layer))
}

/// The part of a decoder's buffer the picture covers, in texture
/// coordinates (1088 coded rows for 1080 shown).
#[cfg(target_os = "linux")]
fn coded_scale(picture: &DmabufPicture) -> [f32; 2] {
    [
        picture.width as f32 / picture.coded_width.max(1) as f32,
        picture.height as f32 / picture.coded_height.max(1) as f32,
    ]
}

/// The "texture" of a picture shown on the HDR layer instead of in the
/// window: there is nothing for the stream view to show.
#[cfg(target_os = "linux")]
const HDR_SHOWN: u32 = 0;

/// `AppWindow.screen` on the stream page.
#[cfg(target_os = "linux")]
const STREAM_SCREEN: i32 = 4;

struct Renderer {
    weak: slint::Weak<AppWindow>,
    gpu: Arc<GpuWindow>,
    pass: Option<YuvPass>,
    /// Imports DMA-BUF pictures, when the window renders through EGL.
    #[cfg(target_os = "linux")]
    dmabuf: Option<DmabufImporter>,
    /// Keep one decoder surface leased until its GPU read has completed.
    #[cfg(target_os = "linux")]
    dmabuf_read: Option<(DmabufReadFence, DecodedFrame)>,
    /// The stream view shows our texture (for this stream, at this size).
    image_set: Option<(u64, (u32, u32))>,
    /// The window's Wayland surface: presentation times and the tearing hint.
    #[cfg(target_os = "linux")]
    glass: Option<WindowSurface>,
    /// The picture drawn for the frame being rendered: its stream, when its
    /// first packet arrived, when it was drawn and the host's time for it.
    #[cfg(target_os = "linux")]
    drawn: Option<(Arc<Presentation>, Instant, Instant, Option<u32>)>,
    /// 10-bit pictures shown as HDR below the window (Linux).
    #[cfg(target_os = "linux")]
    hdr: HdrVideo,
    /// The read fence of a DMA-BUF picture just shown on the HDR layer (made
    /// in the layer's own context).
    #[cfg(target_os = "linux")]
    hdr_fence: Option<DmabufReadFence>,
}

/// Whether 10-bit pictures go to an HDR surface below the window or are
/// tone-mapped into it.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct HdrVideo {
    /// Shows this stream's pictures.
    layer: Option<(u64, HdrLayer)>,
    /// A layer no longer wanted. It goes in the next frame, once the window
    /// covers it: until then the desktop would show through.
    retiring: Option<HdrLayer>,
    screen: HdrScreen,
    /// The layer failed: tone-map from now on (logged once).
    failed: bool,
}

/// The compositor's answer: does a screen show HDR now? Asked off the UI
/// thread; until it comes, the last answer counts.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct HdrScreen {
    hdr: bool,
    asked: Option<Arc<std::sync::OnceLock<bool>>>,
    /// The last 10-bit picture: its stream and whether it was SDR.
    last: Option<(u64, bool)>,
}

#[cfg(target_os = "linux")]
impl HdrScreen {
    /// Whether to show a 10-bit picture as HDR. Asks (with `ask`) on a
    /// stream's first 10-bit picture, SDR or not, so the answer is there
    /// before the first HDR one, and again when a stream turns HDR.
    fn shows(&mut self, generation: u64, sdr: bool, ask: impl FnOnce(Arc<std::sync::OnceLock<bool>>)) -> bool {
        let last = self.last.replace((generation, sdr));
        let new_stream = last.is_none_or(|(g, _)| g != generation);
        let turned_hdr = last == Some((generation, true)) && !sdr;
        if let Some(hdr) = self.asked.as_ref().and_then(|a| a.get().copied()) {
            self.hdr = hdr;
            self.asked = None;
        }
        if new_stream || (turned_hdr && self.asked.is_none()) {
            let answer = Arc::new(std::sync::OnceLock::new());
            self.asked = Some(answer.clone());
            ask(answer);
        }
        self.hdr && !sdr
    }
}

#[cfg(target_os = "linux")]
impl HdrVideo {
    /// Whether a 10-bit picture of `generation` goes to the HDR layer.
    fn wanted(&mut self, generation: u64, sdr: bool) -> bool {
        !self.failed && self.screen.shows(generation, sdr, ask_for_hdr_screen)
    }
}

/// The HDR layer shows a picture: the window goes clear over it, and the text
/// that said there was none goes. False if the window was clear already.
#[cfg(target_os = "linux")]
fn uncover_hdr(ui: &AppWindow) -> bool {
    if ui.get_stream_hdr_video() {
        return false;
    }
    ui.set_stream_hdr_video(true);
    ui.set_stream_status(slint::SharedString::new());
    true
}

/// Answers whether the compositor shows HDR now, on a thread of its own.
#[cfg(target_os = "linux")]
fn ask_for_hdr_screen(answer: Arc<std::sync::OnceLock<bool>>) {
    let asked = answer.clone();
    let spawned = std::thread::Builder::new()
        .name("hestia-hdr-output".into())
        .spawn(move || {
            let output = HdrOutput::current();
            let hdr = match hestia_media::wayland_colour::ColourManagement::query() {
                Ok(colour) => {
                    let hdr = output.shows(Ok(&colour)) == Ok(HdrShown::Hdr);
                    info!(
                        "HDR video: {} ({})",
                        match (output, hdr) {
                            (HdrOutput::Auto, true) => "a screen is in HDR mode: 10-bit video is shown as HDR",
                            (HdrOutput::Auto, false) => "no screen is in HDR mode: 10-bit video is tone-mapped to SDR",
                            (_, true) => "10-bit video is shown as HDR",
                            (_, false) => "10-bit video is tone-mapped to SDR",
                        },
                        colour.summary()
                    );
                    hdr
                }
                Err(e) => {
                    info!("HDR video: 10-bit video is tone-mapped to SDR ({e})");
                    false
                }
            };
            let _ = answer.set(hdr);
        });
    if let Err(e) = spawned {
        warn!("HDR video: could not ask the compositor ({e}); 10-bit video is tone-mapped to SDR");
        let _ = asked.set(false);
    }
}

impl Renderer {
    fn setup(&mut self, api: &GraphicsAPI<'_>) {
        let GraphicsAPI::NativeOpenGL { get_proc_address } = api else {
            self.gpu
                .status
                .fail("the renderer does not use OpenGL; video colour is converted on the CPU".into());
            return;
        };
        match YuvPass::new(*get_proc_address) {
            Ok(pass) => {
                info!("GPU video colour conversion ready ({})", pass.version);
                #[cfg(target_os = "linux")]
                self.setup_dmabuf(&pass);
                #[cfg(target_os = "linux")]
                {
                    // What an HDR video surface would have. Without one, no HDR is asked for.
                    let found = self
                        .weak
                        .upgrade()
                        .ok_or_else(|| "the window is gone".to_owned())
                        .and_then(|ui| crate::hdr_layer::window_surface(ui.window()))
                        .and_then(|_| hestia_frontend::gl_dmabuf::ten_bit_window_configs());
                    let (Ok(text) | Err(text)) = &found;
                    info!("HDR video: EGL: {text}");
                    if !self.hdr.failed {
                        self.gpu.status.set_ten_bit_window(found);
                    }
                    // 10-bit (HDR10) pictures, shown tone-mapped to SDR.
                    self.gpu.status.set_ten_bit(pass.draws_ten_bit());
                    // ... and straight from decoders' DMA-BUFs, with no copy.
                    self.gpu
                        .status
                        .set_ten_bit_dmabuf(pass.draws_ten_bit() && self.dmabuf.is_some());
                    // PyroWave's have three planes, all linear R16.
                    self.gpu
                        .status
                        .set_planar_ten_bit_dmabuf(self.dmabuf.as_ref().is_some_and(|i| i.linear_r16));
                    hestia_media::wayland_colour::check_in_background();
                }
                #[cfg(target_os = "linux")]
                {
                    self.glass = self.weak.upgrade().and_then(|ui| WindowSurface::new(ui.window()));
                }
                self.pass = Some(pass);
                self.gpu.status.ready();
            }
            Err(e) => self.gpu.status.fail(e),
        }
    }

    /// Hardware-decoded pictures can be drawn without a copy when the
    /// window's EGL display imports DMA-BUFs.
    #[cfg(target_os = "linux")]
    fn setup_dmabuf(&mut self, pass: &YuvPass) {
        if !pass.draws_egl_images() {
            info!("DMA-BUF video import unavailable (no GL_OES_EGL_image): hardware-decoded pictures are copied");
            return;
        }
        match DmabufImporter::new() {
            Ok(importer) => {
                match &importer.render_node {
                    Some(node) => info!("DMA-BUF video import ready (GPU {})", node.display()),
                    None => info!("DMA-BUF video import ready"),
                }
                self.gpu.status.set_dmabuf(importer.render_node.clone());
                self.dmabuf = Some(importer);
            }
            Err(e) => info!("DMA-BUF video import unavailable ({e}): hardware-decoded pictures are copied"),
        }
    }

    /// Converts the frame's picture into the pass's target texture; `None`
    /// when it isn't one the pass draws.
    fn draw(&mut self, frame: &DecodedFrame) -> Option<Drawn> {
        self.pass.as_ref()?;
        #[cfg(target_os = "linux")]
        if let FrameBuffer::Native(NativePicture::Dmabuf(picture)) = &frame.buffer
            && picture.ten_bit
        {
            return self.draw_ten_bit_dmabuf(frame, picture);
        }
        let pass = self.pass.as_mut()?;
        match &frame.buffer {
            FrameBuffer::Native(NativePicture::Planar(picture)) => {
                let size = (picture.width, picture.height);
                let started = Instant::now();
                let drawn = pass.draw_picture(picture);
                if drawn.is_ok()
                    && let Some(presentation) = self.gpu.active()
                {
                    presentation.gpu.planar_upload.record(started.elapsed());
                }
                Some(drawn.map(|drawn| (size, drawn)).map_err(|e| (e, false)))
            }
            #[cfg(target_os = "linux")]
            FrameBuffer::Native(NativePicture::Dmabuf(picture)) => {
                let Some(importer) = self.dmabuf.as_ref() else {
                    return Some(Err(("no DMA-BUF importer".into(), true)));
                };
                let size = (picture.width, picture.height);
                let drawn = importer.import(picture).and_then(|imported| {
                    let (matrix, offset) = picture.colorimetry.gpu_conversion();
                    pass.draw_nv12(&Nv12Images {
                        images: imported.images,
                        v: imported.v,
                        width: size.0,
                        height: size.1,
                        scale: coded_scale(picture),
                        matrix,
                        offset,
                    })
                });
                match drawn {
                    Err(e) if picture.split_planes().is_some() => {
                        // Only PyroWave makes these: it copies its pictures
                        // from now on and this one is dropped. The GPU may
                        // have sampled part of it: wait before it goes.
                        pass.finish();
                        self.gpu.status.planar_dmabuf_failed(e);
                        None
                    }
                    drawn => Some(drawn.map(|drawn| (size, drawn)).map_err(|e| (e, true))),
                }
            }
            #[cfg(target_os = "linux")]
            FrameBuffer::Native(NativePicture::P010(picture)) => {
                let size = (picture.width, picture.height);
                let started = Instant::now();
                let (y, uv) = picture.planes();
                let (matrix, offset) = picture.colorimetry.gpu_conversion_at(10);
                let planes = P010Planes {
                    y: &y,
                    uv: &uv,
                    width: size.0,
                    height: size.1,
                    matrix,
                    offset,
                };
                if let Some(presentation) = self.gpu.active()
                    && self.hdr.wanted(presentation.generation, picture.sdr)
                {
                    match self.show_hdr(
                        &presentation,
                        frame,
                        TenBitPicture::Planes(&planes),
                        picture.hdr_metadata,
                        None,
                    ) {
                        // Nothing for the window to show: see `HDR_SHOWN`.
                        Ok(_) => {
                            presentation.gpu.planar_upload.record(started.elapsed());
                            return Some(Ok((size, (HDR_SHOWN, false))));
                        }
                        Err(e) => {
                            self.hdr_failed(e);
                        }
                    }
                }
                let pass = self.pass.as_mut()?;
                // The window is SDR: HDR10 is tone-mapped into it.
                let drawn = pass.draw_p010_sdr(&planes, tone_map_peak(picture.sdr, picture.hdr_metadata));
                if drawn.is_ok()
                    && let Some(presentation) = self.gpu.active()
                {
                    presentation.gpu.planar_upload.record(started.elapsed());
                }
                match drawn {
                    Ok(drawn) => Some(Ok((size, drawn))),
                    Err(e) => {
                        // Only 10-bit pictures go back to the decoder's CPU
                        // path; this one is dropped, the rest of the GPU path
                        // stays.
                        self.gpu.status.set_ten_bit(false);
                        warn!("10-bit video drawing failed, decoders convert it on the CPU instead: {e}");
                        None
                    }
                }
            }
            _ => None,
        }
    }

    /// Shows a 10-bit picture on the HDR layer below the window, making the
    /// layer for the stream first. With an `importer` (a DMA-BUF picture),
    /// returns the picture's read fence, made in the layer's context.
    #[cfg(target_os = "linux")]
    fn show_hdr(
        &mut self,
        presentation: &Arc<Presentation>,
        frame: &DecodedFrame,
        picture: TenBitPicture<'_>,
        metadata: Option<HdrStaticMetadata>,
        importer: Option<&DmabufImporter>,
    ) -> Result<Option<DmabufReadFence>, String> {
        let ui = self.weak.upgrade().ok_or("the window is gone")?;
        let window = ui.window();
        let generation = presentation.generation;
        if self.hdr.layer.as_ref().is_none_or(|(g, _)| *g != generation) {
            self.hide_hdr();
            self.hdr.layer = Some((generation, HdrLayer::new(window, metadata)?));
        }
        let (_, layer) = self.hdr.layer.as_mut().ok_or("no HDR layer")?;
        let size = window.size();
        let scale = VideoScale::from_setting(ui.get_stream_video_scale());
        let fence = layer.show(
            picture,
            metadata,
            (size.width, size.height),
            window.scale_factor(),
            scale,
            |surface| {
                if let Some(glass) = &self.glass {
                    glass.watch_next_commit(
                        surface,
                        presentation.clone(),
                        frame.received_at,
                        Instant::now(),
                        frame.host_time,
                    );
                }
                importer.map(DmabufImporter::read_fence)
            },
        )?;
        let fence = fence.transpose()?;
        if uncover_hdr(&ui) {
            // The window's old picture goes.
            self.clear_image();
            // This frame was already filled with the opaque background. On
            // another page (the launch screen) that background stays.
            if ui.get_screen() == STREAM_SCREEN
                && let Some(pass) = &self.pass
            {
                pass.clear_window();
            }
            // Slint may take the change above for part of this frame.
            window.request_redraw();
        }
        Ok(fence)
    }

    /// Draws a 10-bit picture straight from the decoder's DMA-BUF: on the
    /// HDR layer, or tone-mapped into the window. If importing it fails, 10-bit
    /// pictures laid out like it are read back from then on (others stay
    /// zero-copy) and this one is dropped.
    #[cfg(target_os = "linux")]
    fn draw_ten_bit_dmabuf(&mut self, frame: &DecodedFrame, picture: &DmabufPicture) -> Option<Drawn> {
        // Out of `self` while its images are in use.
        let Some(importer) = self.dmabuf.take() else {
            return Some(Err(("no DMA-BUF importer".into(), true)));
        };
        let drawn = self.draw_ten_bit_images(&importer, frame, picture);
        self.dmabuf = Some(importer);
        drawn
    }

    #[cfg(target_os = "linux")]
    fn draw_ten_bit_images(
        &mut self,
        importer: &DmabufImporter,
        frame: &DecodedFrame,
        picture: &DmabufPicture,
    ) -> Option<Drawn> {
        let size = (picture.width, picture.height);
        let imported = match importer.import(picture) {
            Ok(imported) => imported,
            Err(e) => {
                self.ten_bit_dmabuf_failed(picture, e);
                return None;
            }
        };
        let (matrix, offset) = picture.colorimetry.gpu_conversion_at(10);
        let images = Nv12Images {
            images: imported.images,
            v: imported.v,
            width: size.0,
            height: size.1,
            scale: coded_scale(picture),
            matrix,
            offset,
        };
        if let Some(presentation) = self.gpu.active()
            && self.hdr.wanted(presentation.generation, picture.sdr)
        {
            match self.show_hdr(
                &presentation,
                frame,
                TenBitPicture::Images(&images),
                picture.hdr_metadata,
                Some(importer),
            ) {
                Ok(fence) => {
                    drop(imported);
                    self.hdr_fence = fence;
                    return Some(Ok((size, (HDR_SHOWN, false))));
                }
                Err(e) => {
                    self.hdr_failed(e);
                }
            }
        }
        let pass = self.pass.as_mut()?;
        let drawn = pass.draw_p010_images_sdr(&images, tone_map_peak(picture.sdr, picture.hdr_metadata));
        drop(imported);
        match drawn {
            Ok(drawn) => Some(Ok((size, drawn))),
            Err(e) => {
                // The GPU may have sampled part of it: wait before it goes.
                pass.finish();
                self.ten_bit_dmabuf_failed(picture, e);
                None
            }
        }
    }

    /// The decoder of pictures like this one reads them back from now on.
    #[cfg(target_os = "linux")]
    fn ten_bit_dmabuf_failed(&self, picture: &DmabufPicture, why: String) {
        if picture.split_planes().is_some() {
            self.gpu.status.planar_ten_bit_dmabuf_failed(why);
        } else {
            self.gpu.status.ten_bit_dmabuf_failed(why);
        }
    }

    /// Takes the HDR layer away and the window back to its own pictures.
    #[cfg(target_os = "linux")]
    fn hide_hdr(&mut self) {
        let Some((_, layer)) = self.hdr.layer.take() else {
            return;
        };
        self.hdr.retiring = Some(layer);
        if let Some(ui) = self.weak.upgrade() {
            ui.set_stream_hdr_video(false);
            ui.window().request_redraw();
        }
    }

    /// Tone-maps from now on, and later streams are SDR. The HDR check and the
    /// report say why.
    #[cfg(target_os = "linux")]
    fn hdr_failed(&mut self, why: String) {
        warn!("HDR video failed, 10-bit video is tone-mapped to SDR instead: {why}");
        self.hdr.failed = true;
        self.gpu.status.set_ten_bit_window(Err(why));
        self.hide_hdr();
    }

    /// The window may have changed with no new picture to show in it.
    #[cfg(target_os = "linux")]
    fn fit_hdr_to_window(&mut self) {
        let (Some((_, layer)), Some(ui)) = (self.hdr.layer.as_mut(), self.weak.upgrade()) else {
            return;
        };
        let window = ui.window();
        let size = window.size();
        let scale = VideoScale::from_setting(ui.get_stream_video_scale());
        if let Err(e) = layer.follow_window((size.width, size.height), window.scale_factor(), scale) {
            self.hdr_failed(e);
        }
    }

    #[cfg(target_os = "linux")]
    fn finish_dmabuf_reads(&mut self) {
        if let Some(pass) = &self.pass {
            pass.finish();
        }
        // A picture on the HDR layer was read in the layer's context.
        if let Some((fence, _)) = &self.dmabuf_read
            && !matches!(fence.wait(std::time::Duration::from_secs(1)), Ok(true))
        {
            warn!("a video picture's GPU reads did not finish in time");
        }
        self.dmabuf_read = None;
        self.hdr_fence = None;
    }

    #[cfg(target_os = "linux")]
    fn disable_dmabuf(&mut self, error: String) {
        self.finish_dmabuf_reads();
        self.gpu.status.dmabuf_failed(error);
        self.dmabuf = None;
    }

    #[cfg(target_os = "linux")]
    fn retire_dmabuf_reads(&mut self) {
        let Some((fence, _)) = self.dmabuf_read.as_ref() else {
            return;
        };
        match fence.signaled() {
            Ok(true) => self.dmabuf_read = None,
            Ok(false) => {}
            Err(error) => self.disable_dmabuf(error),
        }
    }

    fn before_rendering(&mut self) {
        // The frame that covers it has been swapped.
        #[cfg(target_os = "linux")]
        drop(self.hdr.retiring.take());
        #[cfg(target_os = "linux")]
        if let Some(glass) = &mut self.glass {
            glass.dispatch();
            glass.set_tearing(self.gpu.active().is_some_and(|stream| stream.allow_tearing));
        }
        if self.pass.is_none() {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            self.retire_dmabuf_reads();
            if self.dmabuf_read.is_some() {
                if let Some(ui) = self.weak.upgrade() {
                    ui.window().request_redraw();
                }
                return;
            }
        }
        let Some(presentation) = self.gpu.active() else {
            #[cfg(target_os = "linux")]
            self.hide_hdr();
            return;
        };
        #[cfg(target_os = "linux")]
        if self
            .hdr
            .layer
            .as_ref()
            .is_some_and(|(g, _)| *g != presentation.generation)
        {
            self.hide_hdr();
        }
        let Some(frame) = presentation.take_gpu() else {
            #[cfg(target_os = "linux")]
            self.fit_hdr_to_window();
            return;
        };
        if presentation.gpu_waiting()
            && let Some(ui) = self.weak.upgrade()
        {
            // The pacing kept an earlier picture: the newer one takes the next refresh.
            ui.window().request_redraw();
        }
        let Some(result) = self.draw(&frame) else { return };
        match result {
            Ok((size, (texture, resized))) => {
                let now = Instant::now();
                let stats = &presentation.gpu;
                stats.ready_to_draw.record(now.duration_since(frame.decoded_at));
                stats.receive_to_draw.record(now.duration_since(frame.received_at));
                stats.record_draw(frame.idr_requested_at, frame.loss_detected_at, now);
                #[cfg(target_os = "linux")]
                if let Some(shown) = ten_bit_shown(&frame, texture == HDR_SHOWN) {
                    stats.ten_bit.record(shown);
                }
                #[cfg(target_os = "linux")]
                if texture == HDR_SHOWN {
                    // Shown already: the window's next commit doesn't carry
                    // it. A DMA-BUF picture is kept until its reads finish.
                    if let Some(fence) = self.hdr_fence.take() {
                        self.dmabuf_read = Some((fence, frame));
                    }
                    return;
                }
                #[cfg(target_os = "linux")]
                {
                    // An 8-bit or tone-mapped picture: the window shows it.
                    self.hide_hdr();
                    self.drawn = Some((presentation.clone(), frame.received_at, now, frame.host_time));
                }
                #[cfg(target_os = "linux")]
                if matches!(frame.buffer, FrameBuffer::Native(NativePicture::Dmabuf(_)))
                    && let Some(importer) = &self.dmabuf
                {
                    match importer.read_fence() {
                        Ok(fence) => self.dmabuf_read = Some((fence, frame)),
                        Err(error) => self.disable_dmabuf(error),
                    }
                }
                if !presentation.gpu_available() || !self.gpu.is_active(presentation.generation) {
                    return;
                }
                let key = (presentation.generation, size);
                if resized || self.image_set != Some(key) {
                    let Some(id) = NonZeroU32::new(texture) else { return };
                    // SAFETY: a live RGBA texture of this context, of that
                    // size, kept until the pass is deleted at teardown.
                    let image =
                        unsafe { slint::BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(id, size.into()) }.build();
                    if let Some(ui) = self.weak.upgrade() {
                        ui.set_stream_frame(image);
                        ui.set_stream_status(slint::SharedString::new());
                    }
                    self.image_set = Some(key);
                }
            }
            #[cfg(target_os = "linux")]
            Err((e, true)) => {
                // The GPU may already have sampled part of the imported frame.
                self.disable_dmabuf(e);
                presentation.discard_gpu();
            }
            Err((e, _)) => {
                #[cfg(target_os = "linux")]
                self.finish_dmabuf_reads();
                #[cfg(not(target_os = "linux"))]
                if let Some(pass) = &self.pass {
                    pass.finish();
                }
                self.gpu.status.fail(e);
                presentation.discard_gpu();
                self.clear_image();
                if let Some(mut pass) = self.pass.take() {
                    pass.delete();
                }
            }
        }
    }

    /// The scene is drawn and about to be swapped: ask when the frame that
    /// carries the new picture reaches the screen.
    #[cfg(target_os = "linux")]
    fn after_rendering(&mut self) {
        let drawn = self.drawn.take();
        if let (Some(glass), Some((stream, received_at, drawn_at, host_time))) = (&mut self.glass, drawn) {
            glass.watch_next_commit(&glass.surface, stream, received_at, drawn_at, host_time);
            glass.dispatch();
        }
    }

    fn clear_image(&mut self) {
        if self.image_set.take().is_some()
            && let Some(ui) = self.weak.upgrade()
        {
            ui.set_stream_frame(slint::Image::default());
        }
    }

    fn teardown(&mut self) {
        self.gpu.status.pause();
        if let Some(presentation) = self.gpu.active() {
            presentation.discard_gpu();
        }
        #[cfg(target_os = "linux")]
        {
            if self.dmabuf_read.is_some() {
                self.finish_dmabuf_reads();
            }
            self.dmabuf = None;
            self.glass = None;
            self.drawn = None;
            self.hide_hdr();
            // The window's surface goes next: no later frame to wait for.
            self.hdr.retiring = None;
        }
        self.clear_image();
        if let Some(mut pass) = self.pass.take() {
            pass.delete();
        }
    }
}

/// Hooks the GPU colour conversion into the window's rendering (desktop).
pub(crate) fn install(ui: &AppWindow, gpu: Arc<GpuWindow>) {
    // This thread draws the video: ahead of ordinary work.
    hestia_core::stream::thread_priority::raise_current(
        "hestia-ui",
        hestia_core::stream::thread_priority::Role::Interactive,
    );
    let mut renderer = Renderer {
        weak: ui.as_weak(),
        gpu,
        pass: None,
        #[cfg(target_os = "linux")]
        dmabuf: None,
        #[cfg(target_os = "linux")]
        dmabuf_read: None,
        image_set: None,
        #[cfg(target_os = "linux")]
        glass: None,
        #[cfg(target_os = "linux")]
        drawn: None,
        #[cfg(target_os = "linux")]
        hdr: HdrVideo::default(),
        #[cfg(target_os = "linux")]
        hdr_fence: None,
    };
    let result = ui.window().set_rendering_notifier(move |state, api| match state {
        RenderingState::RenderingSetup => renderer.setup(api),
        RenderingState::BeforeRendering => renderer.before_rendering(),
        #[cfg(target_os = "linux")]
        RenderingState::AfterRendering => renderer.after_rendering(),
        RenderingState::RenderingTeardown => renderer.teardown(),
        _ => {}
    });
    if let Err(e) = result {
        warn!("GPU video colour conversion unavailable: {e:?}");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::OnceLock;

    #[test]
    fn the_hdr_screen_is_asked_about_before_it_is_needed() {
        let asked: RefCell<Vec<Arc<OnceLock<bool>>>> = RefCell::default();
        let ask = |answer| asked.borrow_mut().push(answer);
        let mut screen = HdrScreen::default();
        // An SDR picture asks, once.
        assert!(!screen.shows(1, true, ask));
        assert!(!screen.shows(1, true, ask));
        assert_eq!(asked.borrow().len(), 1);
        asked.borrow()[0].set(true).unwrap();
        // The first HDR picture is shown as HDR, and asks again.
        assert!(screen.shows(1, false, ask));
        assert!(screen.shows(1, false, ask));
        assert_eq!(asked.borrow().len(), 2);
        // The screen left HDR mode meanwhile.
        asked.borrow()[1].set(false).unwrap();
        assert!(!screen.shows(1, false, ask));
        assert_eq!(asked.borrow().len(), 2);
    }

    #[test]
    fn a_new_stream_starts_from_the_last_answer() {
        let asked: RefCell<Vec<Arc<OnceLock<bool>>>> = RefCell::default();
        let ask = |answer| asked.borrow_mut().push(answer);
        let mut screen = HdrScreen::default();
        assert!(!screen.shows(1, false, ask), "nothing known yet");
        asked.borrow()[0].set(true).unwrap();
        assert!(screen.shows(1, false, ask));
        assert!(screen.shows(2, false, ask));
        assert_eq!(asked.borrow().len(), 2);
        asked.borrow()[1].set(false).unwrap();
        assert!(!screen.shows(2, false, ask));
    }

    /// Such a stream has no picture in the window that would take the text
    /// away.
    #[test]
    fn a_stream_starting_on_the_hdr_layer_takes_the_waiting_text_away() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        // An earlier stream's answer.
        let mut screen = HdrScreen {
            hdr: true,
            ..Default::default()
        };
        ui.set_stream_status("Waiting for video…".into());
        assert!(screen.shows(2, false, |_| ()));
        assert!(uncover_hdr(&ui));
        assert!(ui.get_stream_hdr_video());
        assert_eq!(ui.get_stream_status(), "");
        assert!(!uncover_hdr(&ui), "clear already");
    }
}
