//! Inspect decoded PCM without playing or saving it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hestia_core::stream::AudioFormat;

#[derive(Default)]
pub(super) struct OpusMetrics {
    packets: AtomicU64,
    pcm_frames: AtomicU64,
    nonquiet_packets: AtomicU64,
    errors: AtomicU64,
}

impl OpusMetrics {
    pub(super) fn print(&self, prefix: &str) {
        println!("{prefix}_decoded_packets={}", self.packets.load(Ordering::Relaxed));
        println!("{prefix}_pcm_frames={}", self.pcm_frames.load(Ordering::Relaxed));
        println!(
            "{prefix}_nonquiet_packets={}",
            self.nonquiet_packets.load(Ordering::Relaxed)
        );
        println!("{prefix}_decode_errors={}", self.errors.load(Ordering::Relaxed));
    }
}

#[cfg(feature = "software-decode")]
struct OpusDecoder {
    codec: opus::MSDecoder,
    channels: usize,
    pcm: Vec<f32>,
}

#[derive(Default)]
pub(super) struct OpusProbe {
    metrics: Option<Arc<OpusMetrics>>,
    #[cfg(feature = "software-decode")]
    decoder: Option<OpusDecoder>,
}

impl OpusProbe {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            metrics: (enabled && cfg!(feature = "software-decode")).then(Arc::default),
            ..Self::default()
        }
    }

    pub(super) fn metrics(&self) -> Option<Arc<OpusMetrics>> {
        self.metrics.clone()
    }

    pub(super) fn setup(&mut self, _format: &AudioFormat) -> Result<(), String> {
        #[cfg(feature = "software-decode")]
        if self.metrics.is_some() {
            let channels = usize::from(_format.channels);
            let mapping = _format.mapping.get(..channels).ok_or("invalid Opus channel count")?;
            let codec = opus::MSDecoder::new(_format.sample_rate, _format.streams, _format.coupled_streams, mapping)
                .map_err(|error| error.to_string())?;
            // An Opus packet carries up to 120 ms at the configured output rate.
            let max_frames = _format.sample_rate as usize * 120 / 1_000;
            self.decoder = Some(OpusDecoder {
                codec,
                channels,
                pcm: vec![0.0; max_frames * channels],
            });
        }
        Ok(())
    }

    pub(super) fn reset(&mut self) {
        #[cfg(feature = "software-decode")]
        if let (Some(metrics), Some(decoder)) = (&self.metrics, &mut self.decoder)
            && decoder.codec.reset_state().is_err()
        {
            metrics.errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn record(&mut self, _packet: &[u8]) {
        #[cfg(feature = "software-decode")]
        if let (Some(metrics), Some(decoder)) = (&self.metrics, &mut self.decoder)
            && !_packet.is_empty()
        {
            match decoder.codec.decode_float(_packet, &mut decoder.pcm, false) {
                Ok(frames) => {
                    metrics.packets.fetch_add(1, Ordering::Relaxed);
                    metrics.pcm_frames.fetch_add(frames as u64, Ordering::Relaxed);
                    // The fixture uses a tone above -80 dBFS. A quiet packet
                    // still counts as decoded PCM.
                    if decoder.pcm[..frames * decoder.channels]
                        .iter()
                        .any(|sample| sample.abs() >= 0.0001)
                    {
                        metrics.nonquiet_packets.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(_) => {
                    metrics.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

#[cfg(all(test, feature = "software-decode"))]
mod tests {
    use super::*;

    #[test]
    fn counts_quiet_and_nonquiet_pcm_independently_of_decode_errors() {
        let mut probe = OpusProbe::new(true);
        probe.setup(&AudioFormat::stereo()).unwrap();

        let mut encoder = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
        let mut encoded = [0; 1500];
        let quiet = [0.0; 480];
        let count = encoder.encode_float(&quiet, &mut encoded).unwrap();
        probe.record(&encoded[..count]);
        let metrics = probe.metrics().unwrap();
        assert_eq!(metrics.packets.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.nonquiet_packets.load(Ordering::Relaxed), 0);

        let tone: [f32; 480] = std::array::from_fn(|i| ((i / 2) as f32 * 0.1).sin() * 0.2);
        let count = encoder.encode_float(&tone, &mut encoded).unwrap();
        probe.record(&encoded[..count]);
        probe.record(&[]);
        probe.record(&[0xff]);

        assert_eq!(metrics.packets.load(Ordering::Relaxed), 2);
        assert_eq!(metrics.pcm_frames.load(Ordering::Relaxed), 480);
        assert_eq!(metrics.nonquiet_packets.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.errors.load(Ordering::Relaxed), 1);
    }
}
