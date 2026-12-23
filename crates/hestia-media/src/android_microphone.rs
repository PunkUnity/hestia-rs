//! Microphone capture with AAudio and Opus encoding with MediaCodec, which
//! has an Opus encoder from Android 10 on.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::{mem, ptr};

use hestia_stream::microphone::{FRAME_SAMPLES, SAMPLE_RATE};
use log::info;
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;
use ndk_sys as aaudio;

use crate::aaudio::{check, library_symbol};
use crate::microphone::BITRATE;

/// How long a frame may take to be captured before checking for a stop.
const READ_WAIT_NS: i64 = 100_000_000;
/// The encoder takes well under a millisecond. Waiting for it here sends the
/// packet now and not with the next frame.
const ENCODE_WAIT: Duration = Duration::from_millis(5);
/// `AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG`: the Opus header, not sound.
const FLAG_CODEC_CONFIG: u32 = 2;

pub fn run(stop: &AtomicBool, opened: &AtomicBool, mut send: impl FnMut(&[u8])) -> Result<(), String> {
    let mut encoder = Encoder::new()?;
    let input = Input::open()?;
    opened.store(true, Ordering::Relaxed);
    let mut frame = [0_i16; FRAME_SAMPLES];
    let mut filled = 0;
    while !stop.load(Ordering::Relaxed) {
        filled += input.read(&mut frame[filled..])?;
        if filled == frame.len() {
            filled = 0;
            encoder.encode(&frame, &mut send)?;
        }
    }
    Ok(())
}

struct Input(*mut aaudio::AAudioStream);

impl Input {
    fn open() -> Result<Self, String> {
        type SetInputPreset = unsafe extern "C" fn(*mut aaudio::AAudioStreamBuilder, aaudio::aaudio_input_preset_t);

        let mut builder = ptr::null_mut();
        let mut stream = ptr::null_mut();
        // SAFETY: the builder lives through open and is deleted afterward;
        // the symbol's type matches the NDK's declaration.
        unsafe {
            check("create builder", aaudio::AAudio_createStreamBuilder(&mut builder))?;
            aaudio::AAudioStreamBuilder_setDirection(builder, aaudio::AAUDIO_DIRECTION_INPUT as _);
            aaudio::AAudioStreamBuilder_setFormat(builder, aaudio::AAUDIO_FORMAT_PCM_I16 as _);
            aaudio::AAudioStreamBuilder_setSampleRate(builder, SAMPLE_RATE as i32);
            aaudio::AAudioStreamBuilder_setChannelCount(builder, 1);
            aaudio::AAudioStreamBuilder_setSharingMode(builder, aaudio::AAUDIO_SHARING_MODE_SHARED as _);
            aaudio::AAudioStreamBuilder_setPerformanceMode(builder, aaudio::AAUDIO_PERFORMANCE_MODE_LOW_LATENCY as _);
            // The preset of calls has the device remove what its own speaker
            // plays, which is the game. From API 28, after Hestia's oldest.
            if let Some(set_preset) = library_symbol::<SetInputPreset>(b"AAudioStreamBuilder_setInputPreset\0") {
                set_preset(builder, aaudio::AAUDIO_INPUT_PRESET_VOICE_COMMUNICATION as _);
            }
            let status = aaudio::AAudioStreamBuilder_openStream(builder, &mut stream);
            aaudio::AAudioStreamBuilder_delete(builder);
            check("open the microphone", status)?;
            let input = Self(stream);
            let rate = aaudio::AAudioStream_getSampleRate(stream);
            let channels = aaudio::AAudioStream_getChannelCount(stream);
            let format = aaudio::AAudioStream_getFormat(stream);
            if rate != SAMPLE_RATE as i32 || channels != 1 || format != aaudio::AAUDIO_FORMAT_PCM_I16 as i32 {
                return Err(format!(
                    "the microphone opened as {rate} Hz, {channels} ch, format {format}"
                ));
            }
            check("start the microphone", aaudio::AAudioStream_requestStart(stream))?;
            info!(
                "microphone: AAudio {rate} Hz (device {}, performance mode {})",
                aaudio::AAudioStream_getDeviceId(stream),
                aaudio::AAudioStream_getPerformanceMode(stream),
            );
            Ok(input)
        }
    }

    /// Waits for samples; 0 if none came for a while.
    fn read(&self, samples: &mut [i16]) -> Result<usize, String> {
        // SAFETY: the stream is open, mono and 16-bit, so `samples` holds the
        // frames asked for.
        let read = unsafe {
            aaudio::AAudioStream_read(self.0, samples.as_mut_ptr().cast(), samples.len() as i32, READ_WAIT_NS)
        };
        usize::try_from(read).map_err(|_| format!("AAudio microphone lost ({read})"))
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        // SAFETY: the stream is open and only this thread uses it.
        unsafe {
            aaudio::AAudioStream_requestStop(self.0);
            aaudio::AAudioStream_close(self.0);
        }
    }
}

struct Encoder {
    codec: MediaCodec,
    frames: u64,
}

impl Encoder {
    fn new() -> Result<Self, String> {
        let codec = MediaCodec::from_encoder_type("audio/opus")
            .ok_or("this device cannot encode the microphone (it needs Android 10)")?;
        let mut format = MediaFormat::new();
        format.set_str("mime", "audio/opus");
        format.set_i32("sample-rate", SAMPLE_RATE as i32);
        format.set_i32("channel-count", 1);
        format.set_i32("bitrate", BITRATE);
        format.set_i32("max-input-size", mem::size_of::<[i16; FRAME_SAMPLES]>() as i32);
        codec
            .configure(&format, None, MediaCodecDirection::Encoder)
            .map_err(|e| format!("Opus encoder: {e:?}"))?;
        codec.start().map_err(|e| format!("Opus encoder: {e:?}"))?;
        Ok(Self { codec, frames: 0 })
    }

    fn encode(&mut self, frame: &[i16; FRAME_SAMPLES], send: &mut impl FnMut(&[u8])) -> Result<(), String> {
        let pts_us = self.frames * FRAME_SAMPLES as u64 * 1_000_000 / u64::from(SAMPLE_RATE);
        self.frames += 1;
        match self.codec.dequeue_input_buffer(ENCODE_WAIT) {
            Ok(DequeuedInputBufferResult::Buffer(mut input)) => {
                let bytes = frame.iter().flat_map(|s| s.to_ne_bytes());
                let buffer = input.buffer_mut();
                let length = mem::size_of_val(frame).min(buffer.len());
                for (to, from) in buffer.iter_mut().zip(bytes) {
                    to.write(from);
                }
                self.codec
                    .queue_input_buffer(input, 0, length, pts_us, 0)
                    .map_err(|e| format!("Opus encoder input: {e:?}"))?;
            }
            // Behind: this frame is lost, like a lost packet.
            Ok(DequeuedInputBufferResult::TryAgainLater) => {}
            Err(e) => return Err(format!("Opus encoder input: {e:?}")),
        }

        let mut wait = ENCODE_WAIT;
        loop {
            match self.codec.dequeue_output_buffer(wait) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                    let info = *buffer.info();
                    let start = info.offset().max(0) as usize;
                    let end = start + info.size().max(0) as usize;
                    if info.flags() & FLAG_CODEC_CONFIG == 0
                        && let Some(packet) = buffer.buffer().get(start..end).filter(|p| !p.is_empty())
                    {
                        send(packet);
                        wait = Duration::ZERO;
                    }
                    self.codec
                        .release_output_buffer(buffer, false)
                        .map_err(|e| format!("Opus encoder output: {e:?}"))?;
                }
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => return Ok(()),
                Ok(_) => {}
                Err(e) => return Err(format!("Opus encoder output: {e:?}")),
            }
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.codec.stop();
    }
}
