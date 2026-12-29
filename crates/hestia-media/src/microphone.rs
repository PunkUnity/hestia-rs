//! This device's microphone for the host: captured, encoded as Opus and
//! handed to the stream, a frame at a time, until it is dropped. Dropping it
//! closes the device, so the system's "microphone in use" sign goes away.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hestia_stream::MicrophoneSender;
use log::{info, warn};

#[cfg(target_os = "android")]
use crate::android_microphone as platform;

/// Plenty for a voice, and little next to the video.
#[cfg(any(feature = "audio", target_os = "android"))]
pub(crate) const BITRATE: i32 = 64_000;

/// A device that fails is opened again this often...
const RETRY_WAIT: Duration = Duration::from_millis(500);
/// ...this many times in a row, unless it worked for a while in between.
const RETRIES: u32 = 6;
const STEADY: Duration = Duration::from_secs(10);

pub struct Microphone {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Microphone {
    /// Opens the default microphone and sends it to the host. `heard` is
    /// called with the first sound. `failed` gets the reason if it cannot be
    /// opened, or stops working later.
    pub fn start(
        sender: Arc<MicrophoneSender>,
        heard: impl FnOnce() + Send + 'static,
        failed: impl FnOnce(String) + Send + 'static,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("hestia-microphone".into())
            .spawn(move || {
                let mut sent = 0_u64;
                let mut heard = Some(heard);
                let result = keep_open(&stopped, RETRY_WAIT, |opened| {
                    platform::run(&stopped, opened, |packet| {
                        sent += 1;
                        if let Some(heard) = heard.take() {
                            heard();
                        }
                        // Like any lost packet: the host conceals it.
                        if let Err(e) = sender.send(packet)
                            && sent % 500 == 1
                        {
                            warn!("could not send the microphone: {e}");
                        }
                    })
                });
                info!("microphone closed after {sent} packets");
                if let Err(e) = result {
                    warn!("microphone: {e}");
                    failed(e);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // `failed` runs on the thread itself and may drop the microphone.
        if let Some(thread) = self
            .thread
            .take()
            .filter(|t| t.thread().id() != std::thread::current().id())
        {
            let _ = thread.join();
        }
    }
}

/// Runs `capture`, and again when a device that worked fails: plugging a
/// headset in or out ends the capture on Android, and the next one gets the
/// new device. A device that never opened is an error at once. `capture`
/// sets its flag once the device is open.
fn keep_open(
    stop: &AtomicBool,
    wait: Duration,
    mut capture: impl FnMut(&AtomicBool) -> Result<(), String>,
) -> Result<(), String> {
    let opened = AtomicBool::new(false);
    let mut failures = 0;
    loop {
        let started = Instant::now();
        let result = capture(&opened);
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Err(e) = result else { return Ok(()) };
        failures = if started.elapsed() >= STEADY { 1 } else { failures + 1 };
        if !opened.load(Ordering::Relaxed) || failures > RETRIES {
            return Err(e);
        }
        info!("microphone interrupted ({e}); opening it again");
        std::thread::sleep(wait);
    }
}

#[cfg(all(not(target_os = "android"), not(feature = "audio")))]
mod platform {
    use super::AtomicBool;

    pub fn run(_: &AtomicBool, _: &AtomicBool, _: impl FnMut(&[u8])) -> Result<(), String> {
        Err("this build has no audio support".into())
    }
}

#[cfg(all(not(target_os = "android"), feature = "audio"))]
mod platform {
    use std::sync::OnceLock;
    use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use hestia_stream::microphone::{FRAME_SAMPLES, SAMPLE_RATE};

    use super::{Arc, AtomicBool, BITRATE, Duration, Ordering, info};

    /// Frames waiting for the encoder. More only happens when it is starved
    /// of CPU, and then old sound is worth less than new.
    const QUEUE: usize = 4;
    /// 40 ms, read in quarters.
    const DEVICE_BUFFER_FRAMES: u32 = 1920;

    pub fn run(stop: &AtomicBool, opened: &AtomicBool, mut send: impl FnMut(&[u8])) -> Result<(), String> {
        let mut encoder = encoder()?;
        let (frames, captured) = mpsc::sync_channel(QUEUE);
        let error = Arc::new(OnceLock::new());
        // Some devices only take a buffer of their own choice.
        let _stream = open(cpal::BufferSize::Fixed(DEVICE_BUFFER_FRAMES), &frames, &error)
            .or_else(|_| open(cpal::BufferSize::Default, &frames, &error))?;
        drop(frames);
        opened.store(true, Ordering::Relaxed);

        let mut packet = [0; 1275];
        while !stop.load(Ordering::Relaxed) {
            if let Some(e) = error.get() {
                return Err(String::clone(e));
            }
            let frame: Vec<f32> = match captured.recv_timeout(Duration::from_millis(100)) {
                Ok(frame) => frame,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err("the microphone stopped".into()),
            };
            let length = encoder.encode_float(&frame, &mut packet).map_err(|e| e.to_string())?;
            send(&packet[..length]);
        }
        Ok(())
    }

    fn encoder() -> Result<opus::Encoder, String> {
        let configure = || {
            let mut encoder = opus::Encoder::new(SAMPLE_RATE, opus::Channels::Mono, opus::Application::Voip)?;
            encoder.set_bitrate(opus::Bitrate::Bits(BITRATE))?;
            // Each packet carries the one before it again, smaller, which the
            // host plays when that one was lost.
            encoder.set_inband_fec(true)?;
            encoder.set_packet_loss_perc(10)?;
            Ok(encoder)
        };
        configure().map_err(|e: opus::Error| format!("Opus encoder: {e}"))
    }

    fn open(
        buffer_size: cpal::BufferSize,
        frames: &SyncSender<Vec<f32>>,
        error: &Arc<OnceLock<String>>,
    ) -> Result<cpal::Stream, String> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or("no microphone found")?;
        let wanted = cpal::SampleRate(SAMPLE_RATE);
        let config = device
            .supported_input_configs()
            .map_err(|e| format!("cannot query the microphone: {e}"))?
            .filter(|c| {
                c.min_sample_rate() <= wanted
                    && c.max_sample_rate() >= wanted
                    && matches!(c.sample_format(), cpal::SampleFormat::F32 | cpal::SampleFormat::I16)
            })
            .min_by_key(|c| (c.channels(), c.sample_format() != cpal::SampleFormat::F32))
            .ok_or("the microphone does not support 48 kHz")?
            .with_sample_rate(wanted);
        let format = config.sample_format();
        let mut config: cpal::StreamConfig = config.into();
        config.buffer_size = buffer_size;

        let mut framer = Framer::new(config.channels.into(), frames.clone());
        let report = error.clone();
        let on_error = move |e: cpal::StreamError| {
            let _ = report.set(e.to_string());
        };
        let stream = match format {
            cpal::SampleFormat::I16 => device.build_input_stream(
                &config,
                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                    framer.push(data.iter().map(|&s| f32::from(s) / 32768.0));
                },
                on_error,
                None,
            ),
            _ => device.build_input_stream(
                &config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| framer.push(data.iter().copied()),
                on_error,
                None,
            ),
        }
        .map_err(|e| format!("cannot open the microphone: {e}"))?;
        stream.play().map_err(|e| format!("cannot start the microphone: {e}"))?;
        info!(
            "microphone: {} ({} ch, {format:?}, buffer {:?})",
            device.name().unwrap_or_else(|_| "default".into()),
            config.channels,
            config.buffer_size
        );
        Ok(stream)
    }

    /// Mixes the device's channels down and cuts the sound into Opus frames.
    struct Framer {
        channels: usize,
        frames: SyncSender<Vec<f32>>,
        frame: Vec<f32>,
        sum: f32,
        summed: usize,
    }

    impl Framer {
        fn new(channels: usize, frames: SyncSender<Vec<f32>>) -> Self {
            Self {
                channels: channels.max(1),
                frames,
                frame: Vec::with_capacity(FRAME_SAMPLES),
                sum: 0.0,
                summed: 0,
            }
        }

        fn push(&mut self, samples: impl Iterator<Item = f32>) {
            for sample in samples {
                self.sum += sample;
                self.summed += 1;
                if self.summed < self.channels {
                    continue;
                }
                self.frame.push(self.sum / self.channels as f32);
                (self.sum, self.summed) = (0.0, 0);
                if self.frame.len() == FRAME_SAMPLES {
                    let frame = std::mem::replace(&mut self.frame, Vec::with_capacity(FRAME_SAMPLES));
                    if let Err(TrySendError::Full(_)) = self.frames.try_send(frame) {
                        log::debug!("microphone frame dropped: the encoder is behind");
                    }
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn frames_are_mono_and_whole_whatever_the_device_delivers() {
            let (tx, rx) = mpsc::sync_channel(8);
            let mut framer = Framer::new(2, tx);
            // Left 0.5, right -0.1, in blocks that split frames and even pairs.
            let stereo: Vec<f32> = (0..FRAME_SAMPLES * 2).flat_map(|_| [0.5, -0.1]).collect();
            for block in stereo.chunks(333) {
                framer.push(block.iter().copied());
            }
            let frames: Vec<_> = rx.try_iter().collect();
            assert_eq!(frames.len(), 2);
            for frame in frames {
                assert_eq!(frame.len(), FRAME_SAMPLES);
                assert!(frame.iter().all(|s| (s - 0.2).abs() < 1e-6));
            }
        }

        #[test]
        fn a_full_queue_drops_frames_instead_of_blocking_the_device() {
            let (tx, rx) = mpsc::sync_channel(1);
            let mut framer = Framer::new(1, tx);
            framer.push(std::iter::repeat_n(0.0, FRAME_SAMPLES * 5));
            assert_eq!(rx.try_iter().count(), 1);
        }

        #[test]
        fn packets_decode_to_the_voice_that_went_in() {
            let mut encoder = encoder().unwrap();
            let mut decoder = opus::Decoder::new(SAMPLE_RATE, opus::Channels::Mono).unwrap();
            let (mut packet, mut pcm) = ([0; 1275], vec![0.0; FRAME_SAMPLES]);
            let mut energy = 0.0;
            for n in 0..10 {
                let voice: Vec<f32> = (0..FRAME_SAMPLES)
                    .map(|i| ((n * FRAME_SAMPLES + i) as f32 * 0.04).sin() * 0.5)
                    .collect();
                let length = encoder.encode_float(&voice, &mut packet).unwrap();
                // The host takes up to 2048 bytes of ciphertext.
                assert!(length < 1000, "{length}");
                assert_eq!(
                    decoder.decode_float(&packet[..length], &mut pcm, false).unwrap(),
                    FRAME_SAMPLES
                );
                energy = pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len() as f32;
            }
            assert!((energy.sqrt() - 0.35).abs() < 0.05, "{}", energy.sqrt());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(results: &[(bool, Result<(), &str>)]) -> (usize, Result<(), String>) {
        let stop = AtomicBool::new(false);
        let mut calls = 0;
        let result = keep_open(&stop, Duration::ZERO, |opened| {
            let (opens, result) = results[calls.min(results.len() - 1)];
            calls += 1;
            if opens {
                opened.store(true, Ordering::Relaxed);
            }
            result.map_err(String::from)
        });
        (calls, result)
    }

    #[test]
    fn a_microphone_that_never_opens_is_reported_at_once() {
        assert_eq!(run(&[(false, Err("none"))]), (1, Err("none".into())));
    }

    #[test]
    fn a_microphone_that_worked_is_opened_again_but_not_forever() {
        assert_eq!(run(&[(true, Err("unplugged")), (true, Ok(()))]), (2, Ok(())));
        // Gone for good: the new device never opens.
        let gone = [(true, Err("unplugged")), (false, Err("none"))];
        assert_eq!(run(&gone), (1 + RETRIES as usize, Err("none".into())));
    }

    #[test]
    fn closing_it_is_not_a_failure() {
        let stop = AtomicBool::new(false);
        let result = keep_open(&stop, Duration::ZERO, |opened| {
            opened.store(true, Ordering::Relaxed);
            stop.store(true, Ordering::Relaxed);
            Err("closed while it was read".into())
        });
        assert_eq!(result, Ok(()));
    }
}
