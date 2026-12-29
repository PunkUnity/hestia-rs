//! Desktop PCM playback, with position-aware surround on Linux.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use log::{info, warn};

use crate::audio_fifo::SAMPLE_RATE;
use crate::audio_playback::{PcmOutput, PcmReader};

#[derive(Default)]
pub struct CpalOutput {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PcmOutput for CpalOutput {
    fn start(&mut self, reader: PcmReader) -> Result<(), String> {
        self.stop();
        self.stop.store(false, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        let stop = self.stop.clone();
        self.thread = Some(
            std::thread::Builder::new()
                .name("hestia-audio-out".into())
                .spawn(move || run_output(reader, stop, tx))
                .map_err(|e| e.to_string())?,
        );
        rx.recv().unwrap_or_else(|_| Err("audio thread exited".into()))
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

impl Drop for CpalOutput {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The device buffer asked for stereo output: 20 ms, the ALSA surround
/// output's four 5 ms periods. Left to its default, ALSA on PipeWire hands
/// out 2048-frame periods (43 ms each) and drives the whole audio graph at
/// a 1024-frame quantum, so every sound left the device 60 ms or more after
/// it was decoded, and the playback buffer, read 43 ms at a time, grew its
/// target to match.
const DEVICE_BUFFER_FRAMES: u32 = SAMPLE_RATE / 1000 * 20;

/// [`DEVICE_BUFFER_FRAMES`], within what the device takes.
fn device_buffer(supported: &cpal::SupportedBufferSize) -> cpal::BufferSize {
    match *supported {
        cpal::SupportedBufferSize::Range { min, max } if min <= max => {
            cpal::BufferSize::Fixed(DEVICE_BUFFER_FRAMES.clamp(min, max))
        }
        _ => cpal::BufferSize::Fixed(DEVICE_BUFFER_FRAMES),
    }
}

/// The playback callback runs on the audio backend's own thread, which an
/// audio server may not have raised: raise it from its first call, on a
/// helper thread so the callback itself never waits.
fn raise_callback_once() {
    thread_local! {
        static RAISED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if !RAISED.replace(true) {
        hestia_stream::thread_priority::raise_in_background(
            "audio playback callback",
            hestia_stream::thread_priority::Role::Audio,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Output {
    #[cfg(target_os = "linux")]
    Surround,
    CpalFixed,
    CpalDefault,
    #[cfg(target_os = "linux")]
    AlsaStereo,
}

impl Output {
    // Some devices accept a fixed buffer but fail as soon as playback starts.
    // If CPAL's default also fails, use ALSA's PCM recovery path on Linux.
    fn fallback(self) -> Self {
        match self {
            #[cfg(target_os = "linux")]
            Self::Surround => Self::CpalFixed,
            #[cfg(target_os = "linux")]
            Self::CpalDefault => Self::AlsaStereo,
            _ => Self::CpalDefault,
        }
    }

    fn play(self, reader: &PcmReader, stop: &AtomicBool, started: impl FnOnce()) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        if matches!(self, Self::Surround | Self::AlsaStereo) {
            let channels = if self == Self::Surround { reader.channels() } else { 2 };
            let output = crate::alsa_surround::SurroundOutput::open(channels)?;
            // It plays on this thread, where the others have a callback.
            raise_callback_once();
            started();
            return output.play(reader, stop).map_err(|e| e.to_string());
        }
        play_cpal(reader, stop, self == Self::CpalFixed, started)
    }
}

/// Which output comes after one that failed.
struct Outputs {
    /// The first one that played for a while: the right one for this device.
    /// When the sound server restarts, it comes back as soon as it can be
    /// opened, instead of whatever the fallbacks had arrived at by then.
    proven: Option<Output>,
    spare: Output,
}

impl Outputs {
    fn new(first: Output) -> Self {
        Self {
            proven: None,
            spare: first.fallback(),
        }
    }

    /// What to try next, and whether to wait before.
    fn after(&mut self, failed: Output, played_for: Duration) -> (Output, bool) {
        let steady = played_for >= MAX_RETRY;
        if steady && self.proven.is_none() {
            self.proven = Some(failed);
            self.spare = failed.fallback();
        }
        match self.proven {
            None => (failed.fallback(), true),
            Some(proven) if failed == proven && !steady => {
                let spare = self.spare;
                self.spare = spare.fallback();
                (spare, false)
            }
            Some(proven) => (proven, true),
        }
    }
}

const FIRST_RETRY: Duration = Duration::from_millis(100);
const MAX_RETRY: Duration = Duration::from_secs(5);

fn run_output(reader: PcmReader, stop: Arc<AtomicBool>, ready: mpsc::Sender<Result<(), String>>) {
    let mut output = Output::CpalFixed;
    #[cfg(target_os = "linux")]
    if reader.channels() > 2 {
        output = Output::Surround;
    }
    let mut outputs = Outputs::new(output);
    let mut ready = Some(ready);
    let mut delay = FIRST_RETRY;
    while !stop.load(Ordering::Relaxed) {
        let mut opened = None;
        let result = output.play(&reader, &stop, || {
            opened = Some(Instant::now());
            if let Some(tx) = ready.take() {
                let _ = tx.send(Ok(()));
            } else {
                reader.stats().reopened.fetch_add(1, Ordering::Relaxed);
            }
        });
        // The old stream and its callback thread are gone before any retry.
        let Err(error) = result else { return };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let mut next = output.fallback();
        if let Some(tx) = &ready {
            // Keep setup synchronous. Never make the network thread wait for retries.
            if output == Output::CpalDefault {
                let _ = tx.send(Err(format!("audio output: {error}")));
                return;
            }
            info!("audio output: {output:?} unavailable ({error}), trying {next:?}");
        } else {
            let played_for = opened.map_or(Duration::ZERO, |start| start.elapsed());
            if opened.is_some() {
                reader.stats().output_errors.fetch_add(1, Ordering::Relaxed);
            }
            if played_for >= MAX_RETRY {
                delay = FIRST_RETRY;
            }
            let wait;
            (next, wait) = outputs.after(output, played_for);
            if wait {
                warn!("audio output: {output:?} failed ({error}), retrying {next:?} in {delay:?}");
                let deadline = Instant::now() + delay;
                while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                    thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
                }
                delay = (delay * 2).min(MAX_RETRY);
            } else {
                warn!("audio output: {output:?} failed ({error}), trying {next:?}");
            }
        }
        output = next;
    }
}

// CPAL may report POLLERR continuously from its worker. Hand just the first
// failure to the stream owner, which can safely drop and join that worker.
fn error_callback(error: Arc<OnceLock<cpal::StreamError>>) -> impl FnMut(cpal::StreamError) + Send + 'static {
    let owner = thread::current();
    move |e| {
        if error.set(e).is_ok() {
            owner.unpark();
        }
    }
}

fn play_cpal(reader: &PcmReader, stop: &AtomicBool, fixed: bool, started: impl FnOnce()) -> Result<(), String> {
    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        return Err("no audio output device".into());
    };
    let wanted = cpal::SampleRate(SAMPLE_RATE);
    let config = device
        .supported_output_configs()
        .map_err(|e| format!("cannot query output formats: {e}"))?
        .filter(|c| {
            c.min_sample_rate() <= wanted
                && c.max_sample_rate() >= wanted
                && matches!(c.sample_format(), cpal::SampleFormat::F32 | cpal::SampleFormat::I16)
        })
        .min_by_key(|c| (c.channels().abs_diff(2), c.sample_format() != cpal::SampleFormat::F32))
        .map(|c| c.with_sample_rate(wanted));
    let Some(config) = config else {
        return Err("the audio device does not support 48 kHz output".into());
    };
    let format = config.sample_format();
    let buffer = if fixed {
        device_buffer(config.buffer_size())
    } else {
        cpal::BufferSize::Default
    };
    let mut stream_config: cpal::StreamConfig = config.into();
    stream_config.buffer_size = buffer;
    let channels = stream_config.channels as usize;
    let error = Arc::new(OnceLock::new());
    let on_error = error_callback(error.clone());
    let playback = reader.clone();
    let stream = match format {
        cpal::SampleFormat::I16 => device.build_output_stream(
            &stream_config,
            move |out: &mut [i16], _: &cpal::OutputCallbackInfo| {
                raise_callback_once();
                playback.stats().note_callback((out.len() / channels.max(1)) as u64);
                playback.read_stereo(out, channels, |s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16, 0)
            },
            on_error,
            None,
        ),
        _ => device.build_output_stream(
            &stream_config,
            move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
                raise_callback_once();
                playback.stats().note_callback((out.len() / channels.max(1)) as u64);
                playback.read_stereo(out, channels, |s| s, 0.0)
            },
            on_error,
            None,
        ),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    info!(
        "audio output: cpal {} (host {} ch, device {channels} ch, {format:?}, buffer {:?})",
        device.name().unwrap_or_else(|_| "default".into()),
        reader.channels(),
        stream_config.buffer_size
    );
    started();
    while !stop.load(Ordering::Relaxed) {
        if let Some(e) = error.get() {
            return Err(e.to_string());
        }
        thread::park_timeout(Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flood_of_backend_errors_keeps_only_the_first_failure_per_stream() {
        let failure = Arc::new(OnceLock::new());
        let mut report = error_callback(failure.clone());
        thread::spawn(move || {
            report(
                cpal::BackendSpecificError {
                    description: "POLLERR".into(),
                }
                .into(),
            );
            for _ in 0..10_000 {
                report(cpal::StreamError::DeviceNotAvailable);
            }
        })
        .join()
        .unwrap();
        assert!(failure.get().unwrap().to_string().contains("POLLERR"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_output_that_played_comes_back_after_a_break() {
        use Output::*;
        let (long, short, never) = (Duration::from_secs(3600), Duration::from_millis(50), Duration::ZERO);
        // The sound server restarts: surround again, not stereo for good.
        let mut outputs = Outputs::new(Surround);
        assert_eq!(outputs.after(Surround, long), (Surround, true));
        // Not back yet. The others are tried in between, without a wait.
        assert_eq!(outputs.after(Surround, never), (CpalFixed, false));
        assert_eq!(outputs.after(CpalFixed, never), (Surround, true));
        assert_eq!(outputs.after(Surround, never), (CpalDefault, false));
        // Stereo played meanwhile: surround is still the first choice.
        assert_eq!(outputs.after(CpalDefault, long), (Surround, true));
        assert_eq!(outputs.after(Surround, short), (AlsaStereo, false));

        // A fixed buffer that never worked here stays out of it.
        let mut outputs = Outputs::new(CpalFixed);
        assert_eq!(outputs.after(CpalFixed, short), (CpalDefault, true));
        assert_eq!(outputs.after(CpalDefault, long), (CpalDefault, true));
        assert_eq!(outputs.after(CpalDefault, never), (AlsaStereo, false));
        assert_eq!(outputs.after(AlsaStereo, never), (CpalDefault, true));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_retries_stereo_without_returning_to_a_failed_fixed_buffer() {
        use Output::*;
        assert_eq!(Surround.fallback(), CpalFixed);
        assert_eq!(CpalFixed.fallback(), CpalDefault);
        assert_eq!(CpalDefault.fallback(), AlsaStereo);
        assert_eq!(AlsaStereo.fallback(), CpalDefault);
    }

    #[test]
    fn the_device_buffer_is_twenty_milliseconds_within_its_range() {
        let range = |min, max| cpal::SupportedBufferSize::Range { min, max };
        assert_eq!(device_buffer(&range(64, 8192)), cpal::BufferSize::Fixed(960));
        assert_eq!(device_buffer(&range(2048, 8192)), cpal::BufferSize::Fixed(2048));
        assert_eq!(device_buffer(&range(64, 512)), cpal::BufferSize::Fixed(512));
        assert_eq!(
            device_buffer(&cpal::SupportedBufferSize::Unknown),
            cpal::BufferSize::Fixed(960)
        );
    }
}
