//! Opus decoding via Android MediaCodec.
//!
//! MediaCodec has no packet-loss concealment for Opus: a lost packet is a
//! gap the playback buffer fades around. Its input buffers fill up when a
//! burst of packets arrives after a stall, so finished output is collected
//! before feeding, and a packet waits a little for room instead of being
//! dropped at once.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use hestia_stream::AudioFormat;
use log::{info, warn};
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;

use crate::audio_fifo::SAMPLE_RATE;
use crate::audio_playback::{AudioDecoder, DecodedAudio};
use crate::audio_stats::AudioStats;

/// How long a packet waits for a free decoder input buffer, per try...
const INPUT_WAIT: Duration = Duration::from_millis(5);
/// ...and how many tries it gets, collecting finished output in between
/// (which frees the decoder to take more), before it is played as a gap.
const INPUT_TRIES: u32 = 4;

/// `OpusHead` (RFC 7845 §5.1), which Android's decoder takes as `csd-0`.
/// Family 0 for plain stereo, family 1 with the stream layout otherwise.
pub fn opus_head(format: &AudioFormat) -> Vec<u8> {
    let channels = format.channels.max(1);
    let mut head = b"OpusHead".to_vec();
    head.push(1); // version
    head.push(channels);
    head.extend_from_slice(&0u16.to_le_bytes()); // pre-skip: none in GameStream
    head.extend_from_slice(&format.sample_rate.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    if channels <= 2 && format.streams <= 1 {
        head.push(0);
    } else {
        head.push(1);
        head.push(format.streams);
        head.push(format.coupled_streams);
        head.extend_from_slice(&format.mapping[..usize::from(channels).min(8)]);
    }
    head
}

/// The decoder, which the ndk crate doesn't mark `Send`; only the network
/// thread uses it after setup.
struct Decoder {
    codec: MediaCodec,
    channels: usize,
    /// When the codec started. The first PCM's arrival is logged against it:
    /// at the start of a stream it matters whether the silence is the decoder
    /// warming up or the playback buffer running dry.
    started: Instant,
    pcm_seen: bool,
}

// SAFETY: AMediaCodec may be used from any thread, one at a time.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.codec.stop();
    }
}

impl Decoder {
    fn new(format: &AudioFormat) -> Result<Self, String> {
        let codec = MediaCodec::from_decoder_type("audio/opus").ok_or("this device has no Opus decoder")?;
        let mut media = MediaFormat::new();
        media.set_str("mime", "audio/opus");
        media.set_i32("sample-rate", format.sample_rate as i32);
        media.set_i32("channel-count", i32::from(format.channels));
        media.set_buffer("csd-0", &opus_head(format));
        media.set_buffer("csd-1", &0u64.to_le_bytes()); // pre-skip, ns
        media.set_buffer("csd-2", &80_000_000u64.to_le_bytes()); // seek pre-roll, ns
        codec
            .configure(&media, None, MediaCodecDirection::Decoder)
            .map_err(|e| format!("Opus decoder: {e:?}"))?;
        codec.start().map_err(|e| format!("Opus decoder start: {e:?}"))?;
        Ok(Self {
            codec,
            channels: usize::from(format.channels.max(1)),
            started: Instant::now(),
            pcm_seen: false,
        })
    }

    /// Queues `packet`; `Ok(false)` if the decoder had no room for it even
    /// after waiting. Output finished meanwhile goes to `out`.
    fn feed(&mut self, packet: &[u8], pts_us: u64, out: &mut Vec<f32>, stats: &AudioStats) -> Result<bool, String> {
        for attempt in 0..INPUT_TRIES {
            let mut input = match self.codec.dequeue_input_buffer(INPUT_WAIT) {
                Ok(DequeuedInputBufferResult::Buffer(b)) => b,
                Ok(DequeuedInputBufferResult::TryAgainLater) => {
                    if attempt == 0 {
                        stats.decoder_busy_waits.fetch_add(1, Ordering::Relaxed);
                    }
                    self.drain(out)?;
                    continue;
                }
                Err(e) => return Err(format!("input buffer: {e:?}")),
            };
            let buffer = input.buffer_mut();
            let n = packet.len().min(buffer.len());
            for (dst, &src) in buffer.iter_mut().zip(&packet[..n]) {
                dst.write(src);
            }
            self.codec
                .queue_input_buffer(input, 0, n, pts_us, 0)
                .map_err(|e| format!("queue input: {e:?}"))?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Moves every finished block of PCM (16-bit) into `out` as floats.
    fn drain(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
        loop {
            match self.codec.dequeue_output_buffer(Duration::ZERO) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                    let info = *buffer.info();
                    let start = info.offset().max(0) as usize;
                    let len = info.size().max(0) as usize;
                    if let Some(bytes) = buffer.buffer().get(start..start + len) {
                        if !self.pcm_seen && len > 0 {
                            self.pcm_seen = true;
                            info!(
                                "Opus decoder's first PCM after {} ms of packets",
                                self.started.elapsed().as_millis()
                            );
                        }
                        out.extend(
                            bytes
                                .chunks_exact(2)
                                .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0),
                        );
                    }
                    self.codec
                        .release_output_buffer(buffer, false)
                        .map_err(|e| format!("release output: {e:?}"))?;
                }
                Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                    let format = self.codec.output_format();
                    if let Some(channels) = format.i32("channel-count").filter(|&c| c > 0) {
                        let channels = channels as usize;
                        if self.channels != channels {
                            out.clear();
                            self.channels = channels;
                        }
                    }
                    info!(
                        "Opus decoder output: {} ch, {} Hz",
                        self.channels,
                        format.i32("sample-rate").unwrap_or(0)
                    );
                }
                Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => return Ok(()),
                Err(e) => return Err(format!("output buffer: {e:?}")),
            }
        }
    }
}

/// Packets in a row the codec failed on, after which it is taken for dead
/// (the system's codec process ended, or it is in its error state), and the
/// least time between two new ones.
const DEAD_AFTER_ERRORS: u32 = 10;
const REBUILD_INTERVAL: Duration = Duration::from_secs(2);

pub struct MediaCodecOpusDecoder {
    decoder: Option<Decoder>,
    format: Option<AudioFormat>,
    errors_in_a_row: u32,
    rebuilt_at: Option<Instant>,
    pcm: Vec<f32>,
    frame_samples: usize,
    pts_us: u64,
    frame_us: u64,
    errors: u32,
    stats: Arc<AudioStats>,
}

impl Default for MediaCodecOpusDecoder {
    fn default() -> Self {
        Self {
            decoder: None,
            format: None,
            errors_in_a_row: 0,
            rebuilt_at: None,
            pcm: Vec::with_capacity(5760 * 8),
            frame_samples: 240,
            pts_us: 0,
            frame_us: 5_000,
            errors: 0,
            stats: Arc::default(),
        }
    }
}

impl MediaCodecOpusDecoder {
    /// A codec that only fails doesn't recover by itself.
    fn replace_dead_decoder(&mut self) {
        let Some(format) = &self.format else { return };
        if self.errors_in_a_row < DEAD_AFTER_ERRORS || self.rebuilt_at.is_some_and(|at| at.elapsed() < REBUILD_INTERVAL)
        {
            return;
        }
        self.rebuilt_at = Some(Instant::now());
        match Decoder::new(format) {
            Ok(decoder) => {
                warn!("the Opus decoder kept failing: started a new one");
                self.decoder = Some(decoder);
                self.errors_in_a_row = 0;
            }
            Err(e) => warn!("the Opus decoder keeps failing, and a new one too: {e}"),
        }
    }
}

impl AudioDecoder for MediaCodecOpusDecoder {
    fn configure(&mut self, format: &AudioFormat) -> Result<(), String> {
        self.cleanup();
        self.decoder = Some(Decoder::new(format)?);
        self.format = Some(*format);
        self.frame_samples = (format.samples_per_frame as usize).clamp(120, 5760);
        self.frame_us = self.frame_samples as u64 * 1_000_000 / u64::from(SAMPLE_RATE);
        info!(
            "Opus via MediaCodec: {} ch ({} streams), {} samples per packet",
            format.channels, format.streams, self.frame_samples
        );
        Ok(())
    }

    fn decode(&mut self, packet: &[u8]) -> Result<DecodedAudio<'_>, String> {
        self.replace_dead_decoder();
        let decoder = self.decoder.as_mut().ok_or("Opus decoder is not configured")?;
        self.pts_us += self.frame_us;
        self.pcm.clear();
        // Lost packet, or one the decoder had no room for: a packet's worth
        // of gap keeps the timing.
        let mut gap_frames = 0;
        let result = if packet.is_empty() {
            gap_frames = self.frame_samples;
            decoder.drain(&mut self.pcm)
        } else {
            decoder.drain(&mut self.pcm).and_then(|()| {
                if !decoder.feed(packet, self.pts_us, &mut self.pcm, &self.stats)? {
                    let drops = self.stats.decoder_busy_drops.fetch_add(1, Ordering::Relaxed) + 1;
                    if drops <= 5 || drops.is_multiple_of(500) {
                        warn!("audio decoder busy for 20 ms ({drops} packets played as gaps)");
                    }
                    gap_frames = self.frame_samples;
                }
                decoder.drain(&mut self.pcm)
            })
        };
        if result.is_ok() {
            self.errors_in_a_row = 0;
        }
        if let Err(e) = result {
            self.errors += 1;
            self.errors_in_a_row += 1;
            self.stats.decode_errors.fetch_add(1, Ordering::Relaxed);
            if self.errors <= 5 || self.errors.is_multiple_of(500) {
                warn!("audio decode ({} errors): {e}", self.errors);
            }
        }
        Ok(DecodedAudio {
            samples: &self.pcm,
            channels: decoder.channels,
            gap_frames,
        })
    }

    fn cleanup(&mut self) {
        self.decoder = None;
        self.format = None;
        self.errors_in_a_row = 0;
        self.rebuilt_at = None;
        self.pts_us = 0;
        self.errors = 0;
    }

    fn attach_stats(&mut self, stats: Arc<AudioStats>) {
        self.stats = stats;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_head_for_stereo_and_surround() {
        let stereo = opus_head(&AudioFormat::stereo());
        assert_eq!(&stereo[..8], b"OpusHead");
        assert_eq!(stereo.len(), 19);
        assert_eq!(stereo[9], 2);
        assert_eq!(&stereo[12..16], &48_000u32.to_le_bytes());
        assert_eq!(stereo[18], 0, "mapping family 0");

        let surround = AudioFormat {
            sample_rate: 48_000,
            channels: 6,
            streams: 4,
            coupled_streams: 2,
            samples_per_frame: 240,
            mapping: [0, 4, 1, 5, 2, 3, 0, 0],
        };
        let head = opus_head(&surround);
        assert_eq!(head[18], 1, "mapping family 1");
        assert_eq!(&head[19..21], &[4, 2]);
        assert_eq!(&head[21..], &[0, 4, 1, 5, 2, 3]);
    }
}
