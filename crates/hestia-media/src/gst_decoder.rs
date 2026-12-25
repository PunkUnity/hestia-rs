//! H.264 through GStreamer's hardware decoders, for Linux boards without
//! VA-API: V4L2 (stateless and stateful drivers: Raspberry Pi, Rockchip,
//! Allwinner, i.MX...) and Rockchip MPP.
//!
//! The GStreamer calls live in a small C library (`gst/hestia-gst.c`, built
//! by `scripts/build-gst-decoder.sh`) that the packages ship in `lib/` beside
//! the executable and that is opened at run time. GStreamer and the board's
//! plugins stay optional: without them, this decoder is not offered.
//!
//! The probe decodes the first pictures of the reference clip with each
//! decoder in turn and keeps the first that returns every picture from the
//! call that fed it (once per run: the answer doesn't change). Pictures come
//! back as NV12 or I420 planes that go to the GPU renderer or the CPU
//! conversion like OpenH264's.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use hestia_stream::{EncodedFrame, VideoCodec, VideoFormat};
use libloading::Library;
use log::{debug, info, warn};

use crate::decode::{DecodeStats, DecodedFrame, FrameDecoder, FrameTiming};
use crate::native_picture::{GpuOutput, PlanarOutput, Yuv420Planes};
use crate::video_decoder::DecoderChoice;
use crate::{Colorimetry, benchmark};

const LIBRARY: &str = "libhestia-gst.so.0";
/// `HESTIA_GST_ABI` in `hestia-gst.c`.
const ABI: u32 = 1;

/// The C library's decoder table, in its order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Backend {
    V4l2Stateless = 0,
    V4l2 = 1,
    RockchipMpp = 2,
    /// FFmpeg's software decoder, giving I420 then NV12: they test the
    /// library and are never offered.
    #[cfg_attr(not(all(test, feature = "openh264")), allow(dead_code))]
    Software = 3,
    #[cfg_attr(not(all(test, feature = "openh264")), allow(dead_code))]
    SoftwareNv12 = 4,
}

impl Backend {
    const HARDWARE: [Backend; 3] = [Backend::V4l2Stateless, Backend::V4l2, Backend::RockchipMpp];

    fn name(self) -> &'static str {
        match self {
            Backend::V4l2Stateless => "V4L2 stateless (hardware, GStreamer)",
            Backend::V4l2 => "V4L2 (hardware, GStreamer)",
            Backend::RockchipMpp => "Rockchip MPP (hardware, GStreamer)",
            Backend::Software => "avdec_h264 (software, GStreamer)",
            Backend::SoftwareNv12 => "avdec_h264 (software, GStreamer, NV12)",
        }
    }
}

#[repr(C)]
struct Picture {
    data: [*const u8; 3],
    stride: [i32; 3],
    width: u32,
    height: u32,
    nv12: u32,
}

struct Api {
    open: unsafe extern "C" fn(u32, u32) -> *mut c_void,
    decode: unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut Picture) -> c_int,
    error: unsafe extern "C" fn(*const c_void) -> *const c_char,
    close: unsafe extern "C" fn(*mut c_void),
    _library: Library,
}

impl Api {
    fn get() -> Result<&'static Api, &'static str> {
        static API: OnceLock<Result<Api, String>> = OnceLock::new();
        API.get_or_init(Api::load).as_ref().map_err(String::as_str)
    }

    fn load() -> Result<Api, String> {
        // HESTIA_GST_LIBRARY: a library built elsewhere (tests, development).
        let path = std::env::var_os("HESTIA_GST_LIBRARY").map(PathBuf::from).or_else(|| {
            let bundled = std::env::current_exe().ok()?.with_file_name("lib").join(LIBRARY);
            bundled.is_file().then_some(bundled)
        });
        // SAFETY: the library's initialisers only register GLib types. A
        // system copy is found by SONAME, like the packaged one.
        let library = match &path {
            Some(path) => unsafe { Library::new(path) },
            None => unsafe { Library::new(LIBRARY) },
        }
        .map_err(|e| e.to_string())?;
        // SAFETY: the signatures mirror hestia-gst.c at the checked ABI. The
        // library stays loaded for the process (the API is a static).
        unsafe {
            let abi = library
                .get::<unsafe extern "C" fn() -> u32>(b"hestia_gst_abi\0")
                .map_err(|e| e.to_string())?;
            if abi() != ABI {
                return Err(format!("{LIBRARY} has ABI {}, this build needs {ABI}", abi()));
            }
            Ok(Api {
                open: *library.get(b"hestia_gst_open\0").map_err(|e| e.to_string())?,
                decode: *library.get(b"hestia_gst_decode\0").map_err(|e| e.to_string())?,
                error: *library.get(b"hestia_gst_error\0").map_err(|e| e.to_string())?,
                close: *library.get(b"hestia_gst_close\0").map_err(|e| e.to_string())?,
                _library: library,
            })
        }
    }
}

/// One GStreamer pipeline, from `appsrc` to an I420 `appsink`.
struct Pipeline {
    api: &'static Api,
    handle: NonNull<c_void>,
}

// SAFETY: a pipeline handle is used by one thread at a time (it moves with
// the decoder to the decoding thread). GStreamer objects are thread-safe.
unsafe impl Send for Pipeline {}

/// One decoded picture, borrowed from the pipeline until its next call.
struct Picture420<'a> {
    planes: Yuv420Planes<'a>,
    width: usize,
    height: usize,
}

impl Pipeline {
    fn open(api: &'static Api, backend: Backend, fps: u32) -> Result<Self, String> {
        // SAFETY: the backend is an index into the library's table.
        let handle = unsafe { (api.open)(backend as u32, fps.max(1)) };
        NonNull::new(handle)
            .map(|handle| Self { api, handle })
            .ok_or_else(|| format!("{}: GStreamer or its decoder plugin is unavailable", backend.name()))
    }

    fn decode(&mut self, data: &[u8]) -> Result<Picture420<'_>, String> {
        let mut picture = Picture {
            data: [std::ptr::null(); 3],
            stride: [0; 3],
            width: 0,
            height: 0,
            nv12: 0,
        };
        // SAFETY: `data` outlives the call (the library copies it), and the
        // picture stays mapped until the next call on this pipeline, which
        // needs `&mut self` while the returned planes borrow `self`.
        match unsafe { (self.api.decode)(self.handle.as_ptr(), data.as_ptr(), data.len(), &mut picture) } {
            1 => {}
            0 => return Err("no picture came out for this access unit".into()),
            _ => {
                // SAFETY: the library keeps a NUL-terminated message.
                let error = unsafe { CStr::from_ptr((self.api.error)(self.handle.as_ptr())) };
                return Err(error.to_string_lossy().into_owned());
            }
        }
        let (width, height) = (picture.width as usize, picture.height as usize);
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        // `w`: bytes per row.
        let plane = |i: usize, w: usize, h: usize| -> Result<(&[u8], usize), String> {
            let stride = usize::try_from(picture.stride[i]).map_err(|_| "negative stride")?;
            if picture.data[i].is_null() || stride < w || h == 0 {
                return Err(format!("bad plane {i}: {w}x{h}, stride {stride}"));
            }
            // SAFETY: the mapped plane holds `h` rows of `stride` bytes; the
            // last row is only read up to the picture's width.
            Ok((
                unsafe { std::slice::from_raw_parts(picture.data[i], stride * (h - 1) + w) },
                stride,
            ))
        };
        let (y, y_stride) = plane(0, width, height)?;
        let planes = if picture.nv12 != 0 {
            let (uv, uv_stride) = plane(1, cw * 2, ch)?;
            Yuv420Planes::Nv12 {
                y,
                uv,
                y_stride,
                uv_stride,
            }
        } else {
            let (u, u_stride) = plane(1, cw, ch)?;
            let (v, v_stride) = plane(2, cw, ch)?;
            Yuv420Planes::I420 {
                y,
                u,
                v,
                y_stride,
                u_stride,
                v_stride,
            }
        };
        Ok(Picture420 { planes, width, height })
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // SAFETY: the handle came from `open` and is closed once.
        unsafe { (self.api.close)(self.handle.as_ptr()) };
    }
}

/// Whether `backend` returns the first pictures of the reference clip,
/// each from the call that fed it.
fn trial(api: &'static Api, backend: Backend) -> Result<(), String> {
    let units = benchmark::reference_access_units(VideoCodec::H264, 1280, 720)?;
    let mut pipeline = Pipeline::open(api, backend, 60)?;
    for (i, unit) in units.iter().take(4).enumerate() {
        let picture = pipeline.decode(unit).map_err(|e| format!("picture {i}: {e}"))?;
        if (picture.width, picture.height) != (1280, 720) {
            return Err(format!("picture {i} is {}x{}", picture.width, picture.height));
        }
    }
    Ok(())
}

/// The first hardware decoder GStreamer offers that passes the trial.
pub(crate) fn probe(colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Option<DecoderChoice> {
    static FOUND: OnceLock<Option<(&'static Api, Backend)>> = OnceLock::new();
    let (api, backend) = (*FOUND.get_or_init(|| {
        let api = Api::get()
            .inspect_err(|e| debug!("GStreamer decoders unavailable: {e}"))
            .ok()?;
        let backend = Backend::HARDWARE.into_iter().find(|&backend| {
            trial(api, backend)
                .inspect_err(|e| debug!("{}: {e}", backend.name()))
                .is_ok()
        })?;
        info!("video decoder available: {}", backend.name());
        Some((api, backend))
    }))?;
    let decoder = GstDecoder::new(api, backend, colorimetry, output);
    let formats = vec![VideoFormat {
        codec: VideoCodec::H264,
        ten_bit: false,
        yuv444: false,
    }];
    Some((Box::new(decoder), formats))
}

pub(crate) struct GstDecoder {
    api: &'static Api,
    backend: Backend,
    pipeline: Option<Pipeline>,
    /// The open pipeline has given a picture.
    used: bool,
    fps: u32,
    output: PlanarOutput,
    stats: Option<Arc<DecodeStats>>,
}

impl GstDecoder {
    fn new(api: &'static Api, backend: Backend, colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Self {
        Self {
            api,
            backend,
            pipeline: None,
            used: false,
            fps: 60,
            output: PlanarOutput::new(colorimetry, output),
            stats: None,
        }
    }

    fn decode_once(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        mut timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        if self.pipeline.is_none() {
            self.reset()?;
        }
        let pipeline = self.pipeline.as_mut().ok_or("the pipeline is closed")?;
        let picture = pipeline.decode(&frame.data)?;
        self.used = true;
        timing.codec_output_at = Instant::now();
        self.output.write(picture.planes, picture.width, picture.height, out)?;
        Ok(Some(timing))
    }
}

impl FrameDecoder for GstDecoder {
    fn name(&self) -> &'static str {
        self.backend.name()
    }

    fn supports(&self, format: VideoFormat) -> bool {
        format.codec == VideoCodec::H264 && !format.ten_bit && !format.yuv444
    }

    fn configure(&mut self, _format: VideoFormat, _width: u32, _height: u32, fps: u32) -> Result<(), String> {
        self.fps = fps.max(1);
        self.reset()
    }

    fn reset(&mut self) -> Result<(), String> {
        self.used = false;
        // Closed before the new one opens, which needs the same device.
        self.pipeline = None;
        self.pipeline = Some(Pipeline::open(self.api, self.backend, self.fps)?);
        Ok(())
    }

    fn attach_stats(&mut self, stats: Arc<DecodeStats>) {
        self.stats = Some(stats);
    }

    /// Reopening the pipeline (and with it a V4L2 device) takes longer than
    /// many frames. Each picture came out before the next access unit went
    /// in, and an IDR needs nothing that came before it.
    fn resumes_at_keyframe(&self) -> bool {
        self.pipeline.is_some()
    }

    fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
        let now = Instant::now();
        self.decode_timed(frame, out, FrameTiming::new(frame, now, now))
            .map(|t| t.is_some())
    }

    fn decode_timed(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        let used = self.used;
        match self.decode_once(frame, out, timing) {
            // A failing keyframe ends hardware decoding (see `LinuxDecoder`),
            // so it has to fail on a new pipeline too.
            Err(e) if frame.keyframe && used => {
                warn!("{}: {e}. Trying the keyframe again on a new pipeline", self.name());
                if let Some(stats) = &self.stats {
                    stats.resets.fetch_add(1, Ordering::Relaxed);
                }
                self.reset()?;
                self.decode_once(frame, out, timing)
            }
            result => result,
        }
    }
}

#[cfg(all(test, feature = "openh264"))]
mod tests {
    use openh264::formats::YUVSource;

    use super::*;
    use crate::software_h264::OpenH264Decoder;

    /// The picture's rows, `width` bytes each, plane by plane (Y, U, V).
    fn rows(picture: &Picture420<'_>) -> [Vec<Vec<u8>>; 3] {
        let (w, h) = (picture.width, picture.height);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let take = |plane: &[u8], stride: usize, width: usize, height: usize, step: usize| {
            (0..height)
                .map(|row| {
                    plane[row * stride..]
                        .iter()
                        .step_by(step)
                        .take(width)
                        .copied()
                        .collect()
                })
                .collect()
        };
        match picture.planes {
            Yuv420Planes::I420 {
                y,
                u,
                v,
                y_stride,
                u_stride,
                v_stride,
            } => [
                take(y, y_stride, w, h, 1),
                take(u, u_stride, cw, ch, 1),
                take(v, v_stride, cw, ch, 1),
            ],
            Yuv420Planes::Nv12 {
                y,
                uv,
                y_stride,
                uv_stride,
            } => [
                take(y, y_stride, w, h, 1),
                take(uv, uv_stride, cw, ch, 2),
                take(&uv[1..], uv_stride, cw, ch, 2),
            ],
        }
    }

    /// A stand-in for the C library's decoder, driven by the access unit's
    /// first byte. Once it has failed, only a new one works.
    struct FakePipeline {
        broken: bool,
        pixels: [u8; 6],
    }

    const GOOD: u8 = 0;
    /// Fails on a pipeline that has decoded something, and breaks it.
    const BAD_WHEN_USED: u8 = 1;
    const BAD: u8 = 2;

    static OPENED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    unsafe extern "C" fn fake_open(_: u32, _: u32) -> *mut c_void {
        OPENED.fetch_add(1, Ordering::Relaxed);
        Box::into_raw(Box::new(FakePipeline {
            broken: false,
            pixels: [0; 6],
        }))
        .cast()
    }

    unsafe extern "C" fn fake_decode(handle: *mut c_void, data: *const u8, _: usize, out: *mut Picture) -> c_int {
        // SAFETY: the handle comes from `fake_open`; the tests never send
        // empty access units.
        let (pipeline, unit, out) = unsafe { (&mut *handle.cast::<FakePipeline>(), *data, &mut *out) };
        let used = pipeline.pixels[0] != 0;
        pipeline.broken |= unit == BAD || (unit == BAD_WHEN_USED && used);
        if pipeline.broken {
            return 0;
        }
        pipeline.pixels = [128; 6];
        let y = pipeline.pixels.as_ptr();
        out.data = [y, y.wrapping_add(4), std::ptr::null()];
        out.stride = [2, 2, 0];
        (out.width, out.height, out.nv12) = (2, 2, 1);
        1
    }

    unsafe extern "C" fn fake_error(_: *const c_void) -> *const c_char {
        c"broken".as_ptr()
    }

    unsafe extern "C" fn fake_close(handle: *mut c_void) {
        // SAFETY: the handle comes from `fake_open` and is closed once.
        drop(unsafe { Box::from_raw(handle.cast::<FakePipeline>()) });
    }

    #[test]
    fn only_errors_reopen_the_pipeline() {
        let api = Box::leak(Box::new(Api {
            open: fake_open,
            decode: fake_decode,
            error: fake_error,
            close: fake_close,
            _library: libloading::os::unix::Library::this().into(),
        }));
        let opened = || OPENED.load(Ordering::Relaxed);
        let mut decoder = GstDecoder::new(api, Backend::V4l2, Colorimetry::default(), None);
        let stats = Arc::new(DecodeStats::default());
        decoder.attach_stats(stats.clone());
        assert!(!decoder.resumes_at_keyframe(), "nothing to resume yet");
        decoder.configure(OpenH264Decoder::formats()[0], 2, 2, 60).unwrap();
        let mut decode = |keyframe, unit| {
            let frame = EncodedFrame {
                frame_number: 1,
                keyframe,
                data: vec![unit].into(),
                received_at: Instant::now(),
                idr_requested_at: None,
                loss_detected_at: None,
                host_latency: None,
                host_time: None,
            };
            let result = decoder.decode(&frame, &mut DecodedFrame::default());
            assert!(decoder.resumes_at_keyframe());
            result.is_ok()
        };

        assert!(decode(true, GOOD) && decode(false, GOOD) && decode(true, GOOD));
        assert_eq!(opened(), 1);
        // A keyframe the running pipeline can't take gets a new one...
        assert!(decode(true, BAD_WHEN_USED));
        assert_eq!(opened(), 2);
        // ...and one that fails there too is an error, as is any other frame:
        // the caller resets the decoder and asks for a keyframe.
        assert!(!decode(true, BAD));
        assert_eq!(opened(), 3);
        assert!(!decode(true, GOOD), "a new pipeline is tried once");
        assert_eq!(
            stats.resets.load(Ordering::Relaxed),
            2,
            "both retries are in the report"
        );
        decoder.reset().unwrap();
        assert_eq!(opened(), 4);
    }

    /// Needs the library built with GStreamer's FFmpeg plugin installed
    /// (gstreamer1.0-libav): `scripts/build-gst-decoder.sh DIR`, then
    /// `HESTIA_GST_LIBRARY=DIR/libhestia-gst.so.0 cargo test -p hestia-media
    /// gstreamer -- --ignored`.
    #[test]
    #[ignore = "needs libhestia-gst and GStreamer's FFmpeg plugin"]
    fn gstreamer_pictures_match_openh264() {
        let api = Api::get().expect("HESTIA_GST_LIBRARY");
        for (backend, nv12) in [(Backend::Software, false), (Backend::SoftwareNv12, true)] {
            trial(api, backend).unwrap();
            // H.264 decoding is exact: both decoders must give the same planes.
            let mut pipeline = Pipeline::open(api, backend, 60).unwrap();
            let mut reference = openh264::decoder::Decoder::new().unwrap();
            let units = benchmark::reference_access_units(VideoCodec::H264, 1920, 1080).unwrap();
            for (i, unit) in units.into_iter().enumerate() {
                let picture = pipeline.decode(unit).unwrap();
                assert_eq!(matches!(picture.planes, Yuv420Planes::Nv12 { .. }), nv12, "{backend:?}");
                let expected = reference.decode(unit).unwrap().expect("OpenH264 picture");
                let (w, h) = expected.dimensions();
                assert_eq!((picture.width, picture.height), (w, h), "{backend:?} picture {i}");
                let (y_stride, u_stride, v_stride) = expected.strides();
                let want = rows(&Picture420 {
                    planes: Yuv420Planes::I420 {
                        y: expected.y(),
                        u: expected.u(),
                        v: expected.v(),
                        y_stride,
                        u_stride,
                        v_stride,
                    },
                    width: w,
                    height: h,
                });
                assert!(rows(&picture) == want, "{backend:?} picture {i} differs from OpenH264");
            }
        }

        // A keyframe after a gap restarts the same pipeline, without the
        // reset a dropped backlog would otherwise cost.
        for backend in [Backend::Software, Backend::SoftwareNv12] {
            let units = benchmark::reference_access_units(VideoCodec::H264, 1280, 720).unwrap();
            let mut pipeline = Pipeline::open(api, backend, 60).unwrap();
            let first: Vec<_> = units[..3]
                .iter()
                .map(|unit| rows(&pipeline.decode(unit).unwrap()))
                .collect();
            for (i, unit) in units[..3].iter().enumerate() {
                let again = rows(&pipeline.decode(unit).unwrap());
                assert!(again == first[i], "{backend:?} picture {i} after the gap");
            }
        }

        // Through the decoder, into RGBA (no GPU renderer here).
        let mut decoder = GstDecoder::new(api, Backend::SoftwareNv12, Colorimetry::default(), None);
        decoder.configure(OpenH264Decoder::formats()[0], 1280, 720, 60).unwrap();
        let data = benchmark::reference_access_units(VideoCodec::H264, 1280, 720).unwrap()[0].to_vec();
        let frame = EncodedFrame {
            frame_number: 1,
            keyframe: true,
            data: data.into(),
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
            host_time: None,
        };
        let mut out = DecodedFrame::default();
        assert!(decoder.decode(&frame, &mut out).unwrap());
        assert_eq!((out.width, out.height), (1280, 720));
    }
}
