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
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use hestia_stream::{EncodedFrame, VideoCodec, VideoFormat};
use libloading::Library;
use log::{debug, info, warn};

use crate::decode::{DecodedFrame, FrameDecoder, FrameTiming};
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
    /// The last access unit gave no picture, so the pipeline can't be trusted.
    failed: bool,
    /// The pipeline was kept for the keyframe that comes next.
    kept: bool,
    fps: u32,
    output: PlanarOutput,
}

impl GstDecoder {
    fn new(api: &'static Api, backend: Backend, colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Self {
        Self {
            api,
            backend,
            pipeline: None,
            failed: false,
            kept: false,
            fps: 60,
            output: PlanarOutput::new(colorimetry, output),
        }
    }
}

impl GstDecoder {
    fn decode_once(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        mut timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        let pipeline = match &mut self.pipeline {
            Some(pipeline) => pipeline,
            None => self.pipeline.insert(Pipeline::open(self.api, self.backend, self.fps)?),
        };
        self.failed = true;
        let picture = pipeline.decode(&frame.data)?;
        self.failed = false;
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
        self.pipeline = None;
        self.pipeline = Some(Pipeline::open(self.api, self.backend, self.fps)?);
        Ok(())
    }

    fn reset(&mut self) -> Result<(), String> {
        self.pipeline = None;
        self.pipeline = Some(Pipeline::open(self.api, self.backend, self.fps)?);
        self.failed = false;
        Ok(())
    }

    /// Opening a pipeline can take longer than ten frames, which would leave a
    /// decoder that is only late further behind. Each picture comes out before
    /// the next access unit goes in, so nothing old is left inside, and an IDR
    /// needs nothing from before it.
    fn restart(&mut self) -> Result<bool, String> {
        if self.pipeline.is_some() && !self.failed {
            self.kept = true;
            return Ok(false);
        }
        self.reset().map(|()| true)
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
        let kept = std::mem::take(&mut self.kept);
        match self.decode_once(frame, out, timing) {
            // A failing keyframe ends hardware decoding, and a new pipeline
            // allows more time for its first picture: try that before.
            Err(e) if kept && frame.keyframe => {
                warn!("{}: {e}. Opening it again", self.name());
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
        };
        let mut out = DecodedFrame::default();
        assert!(decoder.decode(&frame, &mut out).unwrap());
        assert_eq!((out.width, out.height), (1280, 720));
    }

    #[test]
    #[ignore = "needs libhestia-gst and GStreamer's FFmpeg plugin"]
    fn gstreamer_keeps_its_pipeline_unless_it_failed() {
        let api = Api::get().expect("HESTIA_GST_LIBRARY");
        let units = benchmark::reference_access_units(VideoCodec::H264, 1280, 720).unwrap();
        let frame = |n: usize, data: Vec<u8>| EncodedFrame {
            frame_number: n as u32,
            keyframe: n == 0,
            data: data.into(),
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
        };
        let mut decoder = GstDecoder::new(api, Backend::Software, Colorimetry::default(), None);
        decoder.configure(OpenH264Decoder::formats()[0], 1280, 720, 60).unwrap();
        let decode = |decoder: &mut GstDecoder, n: usize| {
            let mut out = DecodedFrame::default();
            assert!(decoder.decode(&frame(n, units[n].to_vec()), &mut out).unwrap());
            out.rgba().unwrap().to_vec()
        };
        let first = decode(&mut decoder, 0);
        decode(&mut decoder, 1);
        decode(&mut decoder, 2);
        // Late: the same pipeline goes on, and the keyframe looks the same.
        let handle = decoder.pipeline.as_ref().unwrap().handle;
        assert_eq!(decoder.restart(), Ok(false));
        assert_eq!(decoder.pipeline.as_ref().unwrap().handle, handle);
        assert!(decode(&mut decoder, 0) == first);
        decode(&mut decoder, 1);
        // An access unit without a picture: another pipeline.
        let mut damaged = vec![0, 0, 0, 1, 0x41];
        damaged.extend([0xff; 64]);
        assert!(
            decoder
                .decode(&frame(2, damaged), &mut DecodedFrame::default())
                .is_err()
        );
        assert_eq!(decoder.restart(), Ok(true));
        assert!(decode(&mut decoder, 0) == first);

        // A kept pipeline that gives no picture for the keyframe in time: a
        // new one gets it. Any other frame, or keyframe, reports the error.
        unsafe extern "C" fn no_picture(_: *mut c_void, _: *const u8, _: usize, _: *mut Picture) -> c_int {
            0
        }
        let stuck: &'static Api = Box::leak(Box::new(Api {
            decode: no_picture,
            ..Api::load().unwrap()
        }));
        assert_eq!(decoder.restart(), Ok(false));
        decoder.pipeline.as_mut().unwrap().api = stuck;
        assert!(decode(&mut decoder, 0) == first);
        decoder.pipeline.as_mut().unwrap().api = stuck;
        let mut out = DecodedFrame::default();
        assert!(decoder.decode(&frame(0, units[0].to_vec()), &mut out).is_err());
    }
}
