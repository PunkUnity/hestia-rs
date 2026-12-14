//! Opt-in Linux Vulkan Video decoding with native NV12 DMA-BUF output.

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::benchmark::vulkan_probe_units;
use crate::decode::FrameTiming;
use crate::native_picture::{DmabufPicture, DmabufPlane, GpuOutput, NativePicture};
use crate::video_decoder::DecoderChoice;
use crate::{Colorimetry, DecodedFrame, EncodedFrame, FrameBuffer, FrameDecoder, VideoCodec, VideoFormat};

#[repr(C)]
#[derive(Clone, Copy)]
struct Plane {
    fd: c_int,
    offset: u32,
    pitch: u32,
    modifier: u64,
}

#[repr(C)]
struct Picture {
    lease: *mut c_void,
    pts: i64,
    width: u32,
    height: u32,
    coded_width: u32,
    coded_height: u32,
    num_planes: u32,
    planes: [Plane; 4],
}

unsafe extern "C" {
    fn hestia_vk_open(
        decoder: *mut *mut c_void,
        render_node: *const c_char,
        codec: c_int,
        width: u32,
        height: u32,
    ) -> c_int;
    fn hestia_vk_close(decoder: *mut c_void);
    fn hestia_vk_send(decoder: *mut c_void, data: *const u8, size: usize, pts: i64, keyframe: c_int) -> c_int;
    fn hestia_vk_receive(decoder: *mut c_void, picture: *mut Picture) -> c_int;
    fn hestia_vk_reset(decoder: *mut c_void);
    fn hestia_vk_release(lease: *mut c_void);
    fn av_strerror(code: c_int, message: *mut c_char, length: usize) -> c_int;
}

fn ffmpeg_error(code: c_int) -> String {
    let mut message = [0; 128];
    // SAFETY: the buffer has space for the string and its terminator.
    unsafe { av_strerror(code, message.as_mut_ptr(), message.len()) };
    // SAFETY: zero-initialized storage; FFmpeg writes a NUL-terminated message.
    unsafe { CStr::from_ptr(message.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

struct NativeDecoder {
    decoder: NonNull<c_void>,
    gate: Arc<Mutex<()>>,
}

// SAFETY: ownership is exclusive. Native decode and frame unmap calls on
// this context are serialized by gate, including when the renderer releases a frame.
unsafe impl Send for NativeDecoder {}

impl NativeDecoder {
    fn open(node: &CStr, codec: VideoCodec, width: u32, height: u32) -> Result<Self, String> {
        let codec = match codec {
            VideoCodec::H264 => 0,
            VideoCodec::Hevc => 1,
            VideoCodec::Av1 => 2,
            VideoCodec::PyroWave => return Err("PyroWave uses its own decoder".into()),
        };
        let mut decoder = ptr::null_mut();
        // SAFETY: the output pointer is writable and node is NUL-terminated.
        let result = unsafe { hestia_vk_open(&mut decoder, node.as_ptr(), codec, width, height) };
        if result < 0 {
            return Err(ffmpeg_error(result));
        }
        let decoder = NonNull::new(decoder).ok_or("Vulkan Video returned no decoder")?;
        Ok(Self {
            decoder,
            gate: Arc::new(Mutex::new(())),
        })
    }

    fn try_send(&mut self, bytes: &[u8], pts: i64, keyframe: bool) -> Result<bool, String> {
        let _guard = self.gate.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: decoder is live and the call copies the packet bytes before returning.
        let result = unsafe {
            hestia_vk_send(
                self.decoder.as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
                pts,
                i32::from(keyframe),
            )
        };
        if result < 0 {
            Err(ffmpeg_error(result))
        } else {
            Ok(result > 0)
        }
    }

    fn receive(&mut self) -> Result<Option<(Picture, Lease)>, String> {
        let _guard = self.gate.lock().unwrap_or_else(|error| error.into_inner());
        let mut picture = MaybeUninit::uninit();
        // SAFETY: the native decoder writes the complete output on success.
        let result = unsafe { hestia_vk_receive(self.decoder.as_ptr(), picture.as_mut_ptr()) };
        if result < 0 {
            return Err(ffmpeg_error(result));
        }
        if result == 0 {
            return Ok(None);
        }
        // SAFETY: result > 0 guarantees initialization and transfer of the lease.
        let picture = unsafe { picture.assume_init() };
        let lease = NonNull::new(picture.lease).ok_or("Vulkan Video returned no frame lease")?;
        Ok(Some((
            picture,
            Lease {
                lease,
                gate: self.gate.clone(),
            },
        )))
    }

    fn reset(&mut self) {
        let _guard = self.gate.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: the native decoder is exclusively accessed under gate.
        unsafe { hestia_vk_reset(self.decoder.as_ptr()) };
    }
}

impl Drop for NativeDecoder {
    fn drop(&mut self) {
        let _guard = self.gate.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: this is the only owner of decoder.
        unsafe { hestia_vk_close(self.decoder.as_ptr()) };
    }
}

struct Lease {
    lease: NonNull<c_void>,
    gate: Arc<Mutex<()>>,
}

// SAFETY: the lease owns a reference to the native picture, whose only
// operation is release under gate. It keeps the Vulkan frames context alive.
unsafe impl Send for Lease {}
unsafe impl Sync for Lease {}

impl Drop for Lease {
    fn drop(&mut self) {
        let _guard = self.gate.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: the lease was transferred to Rust by hestia_vk_receive.
        unsafe { hestia_vk_release(self.lease.as_ptr()) };
    }
}

struct Decoder {
    node: CString,
    formats: Vec<VideoFormat>,
    output: Arc<GpuOutput>,
    colorimetry: Colorimetry,
    native: Option<NativeDecoder>,
    timings: VecDeque<FrameTiming>,
    failure: Option<String>,
}

impl Decoder {
    fn receive(&mut self, out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
        let native = self.native.as_mut().ok_or("Vulkan Video was not configured")?;
        let Some((picture, lease)) = native.receive()? else {
            return Ok(None);
        };
        let position = self
            .timings
            .iter()
            .position(|item| i64::from(item.frame_number) == picture.pts)
            .ok_or("Vulkan Video returned a picture with an unknown packet timestamp")?;
        let mut timing = self.timings.remove(position).expect("timestamp came from this queue");
        timing.codec_output_at = Instant::now();
        let planes = picture.planes[..picture.num_planes as usize]
            .iter()
            .map(|plane| DmabufPlane {
                fd: plane.fd,
                offset: plane.offset,
                pitch: plane.pitch,
                modifier: plane.modifier,
            })
            .collect();
        out.width = picture.width;
        out.height = picture.height;
        out.buffer = FrameBuffer::Native(NativePicture::Dmabuf(DmabufPicture::new(
            Arc::new(lease),
            planes,
            (picture.coded_width, picture.coded_height),
            (picture.width, picture.height),
            self.colorimetry,
            0,
        )));
        Ok(Some(timing))
    }
}

impl FrameDecoder for Decoder {
    fn name(&self) -> &'static str {
        "Vulkan Video (Linux DMA-BUF)"
    }

    fn supports(&self, format: VideoFormat) -> bool {
        self.formats.contains(&format)
    }

    fn configure(&mut self, format: VideoFormat, width: u32, height: u32, _: u32) -> Result<(), String> {
        if !self.supports(format) {
            return Err("Vulkan Video output supports only the probed NV12 formats".into());
        }
        self.native = Some(NativeDecoder::open(&self.node, format.codec, width, height)?);
        self.timings.clear();
        self.failure = None;
        Ok(())
    }

    fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
        let now = Instant::now();
        self.decode_timed(frame, out, FrameTiming::new(frame, now, now))
            .map(|timing| timing.is_some())
    }

    fn decode_timed(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        mut timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        if !self.output.dmabuf() {
            let error = "Vulkan Video lost DMA-BUF presentation. Reconnect using the regular decoder.".to_owned();
            self.failure = Some(error.clone());
            return Err(error);
        }
        if self.timings.len() >= 32 {
            return Err("Vulkan Video stopped returning queued pictures".into());
        }
        let mut ready = None;
        loop {
            let native = self.native.as_mut().ok_or("Vulkan Video was not configured")?;
            timing.codec_input_at = Instant::now();
            if native.try_send(&frame.data, i64::from(frame.frame_number), frame.keyframe)? {
                break;
            }

            // FFmpeg needs us to read pending output before accepting this
            // access unit. Keep the newest decoded picture for presentation.
            ready = Some(
                self.receive(out)?
                    .ok_or("Vulkan Video returned no output while its input was full")?,
            );
        }
        self.timings.push_back(timing);
        match ready {
            Some(timing) => Ok(Some(timing)),
            None => self.receive(out),
        }
    }

    fn output_poll_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(2))
    }

    fn drain_output(&mut self, out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
        self.receive(out)
    }

    fn terminal_error(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    fn reset(&mut self) -> Result<(), String> {
        if let Some(native) = &mut self.native {
            native.reset();
        }
        self.timings.clear();
        Ok(())
    }
}

/// Probes actual decoded output on the renderer's DRM GPU before
/// advertising each format. A failed probe leaves the regular decoder available.
pub fn probe(colorimetry: Colorimetry, output: Arc<GpuOutput>, width: u32, height: u32) -> Option<DecoderChoice> {
    if !output.dmabuf() {
        return None;
    }
    let Some((render_node, modifiers)) = output.vulkan_dmabuf_renderer() else {
        log::debug!("Vulkan Video needs the EGL render node and modifier support for separate NV12 plane textures");
        return None;
    };
    let node = CString::new(render_node.as_os_str().as_bytes()).ok()?;
    let mut formats = Vec::new();
    for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
        let Some(units) = vulkan_probe_units(codec, width, height) else {
            continue;
        };
        let result = (|| {
            let mut decoder = NativeDecoder::open(&node, codec, width, height)?;
            for (index, packet) in units.into_iter().enumerate() {
                let accepted = decoder.try_send(packet, index as i64, index == 0)?;
                if let Some((picture, _lease)) = decoder.receive()? {
                    let [luma, chroma, ..] = picture.planes;
                    if modifiers.supports(luma.modifier, chroma.modifier) {
                        return Ok(());
                    }
                    return Err(format!(
                        "EGL cannot sample the exported NV12 plane modifiers {:#x} and {:#x}",
                        luma.modifier, chroma.modifier
                    ));
                }
                if !accepted {
                    return Err("Vulkan Video returned no output while its input was full".into());
                }
            }
            Err("decoder produced no exportable frames".to_owned())
        })();
        match result {
            Ok(()) => formats.push(VideoFormat {
                codec,
                ten_bit: false,
                yuv444: false,
            }),
            Err(error) => log::debug!("Vulkan Video {codec:?} probe failed: {error}"),
        }
    }
    if formats.is_empty() {
        return None;
    }

    let decoder = Decoder {
        node,
        formats: formats.clone(),
        output,
        colorimetry,
        native: None,
        timings: VecDeque::new(),
        failure: None,
    };
    Some((Box::new(decoder), formats))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_render_node_cannot_open_a_decoder() {
        let missing = c"/dev/dri/hestia-test-missing-render-node";
        assert!(NativeDecoder::open(missing, VideoCodec::H264, 1920, 1080).is_err());
    }
}
