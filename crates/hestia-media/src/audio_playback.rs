//! Connects Opus decoding to a platform's PCM playback callback.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
#[cfg(any(target_os = "android", test))]
use std::time::{Duration, Instant};

use hestia_stream::{AudioFormat, AudioSink};
use log::{info, warn};

use crate::audio_fifo::{Fifo, SAMPLE_RATE, fill, lock};
use crate::audio_stats::AudioStats;

/// Borrowed, interleaved 48 kHz PCM. An empty slice means no decoder output yet.
pub struct DecodedAudio<'a> {
    pub samples: &'a [f32],
    pub channels: usize,
    /// Frames of lost audio after `samples` that the decoder could not
    /// conceal: the playback buffer plays silence for them, faded in and out.
    pub gap_frames: usize,
}

pub trait AudioDecoder: Send {
    fn configure(&mut self, format: &AudioFormat) -> Result<(), String>;
    /// An empty packet signals a loss. The decoder supplies concealment, or
    /// reports the lost frames as [`DecodedAudio::gap_frames`].
    fn decode(&mut self, packet: &[u8]) -> Result<DecodedAudio<'_>, String>;
    /// Reset codec history while preserving the configured playback device.
    fn reset(&mut self, format: &AudioFormat) -> Result<(), String> {
        self.configure(format)
    }
    /// Release decoder resources so the backend can be configured again.
    fn cleanup(&mut self);
    /// Where to count decoder-specific trouble (a busy hardware decoder).
    fn attach_stats(&mut self, _stats: Arc<AudioStats>) {}
}

/// When to open a lost output again: at once, and while that fails less and
/// less often.
#[cfg(any(target_os = "android", test))]
#[derive(Default)]
pub(crate) struct Reopen {
    next: Option<Instant>,
    /// What to wait after the next failure.
    wait: Duration,
    opened: Option<Instant>,
}

#[cfg(any(target_os = "android", test))]
impl Reopen {
    const FIRST_WAIT: Duration = Duration::from_millis(100);
    const LONGEST_WAIT: Duration = Duration::from_secs(5);

    pub(crate) fn opened(&mut self, now: Instant) {
        self.next = None;
        self.opened = Some(now);
    }

    pub(crate) fn lost(&mut self, now: Instant) {
        // One that is lost right after it opened counts as another failure.
        let steady = self
            .opened
            .is_none_or(|at| now.duration_since(at) >= Self::LONGEST_WAIT);
        if steady {
            self.wait = Duration::ZERO;
        }
        self.failed(now);
    }

    /// Returns how long the next try is away.
    pub(crate) fn failed(&mut self, now: Instant) -> Duration {
        let wait = self.wait;
        self.next = Some(now + wait);
        self.wait = (wait * 2).clamp(Self::FIRST_WAIT, Self::LONGEST_WAIT);
        wait
    }

    pub(crate) fn pending(&self) -> bool {
        self.next.is_some()
    }

    pub(crate) fn due(&self, now: Instant) -> bool {
        self.next.is_some_and(|at| now >= at)
    }
}

/// How much sound the device keeps waiting behind the callback, in frames.
/// Two bursts are enough on most devices. One that runs dry gets a burst more
/// each time, up to its capacity.
#[cfg(any(target_os = "android", test))]
pub(crate) struct DeviceBuffer {
    burst: i32,
    capacity: i32,
    frames: i32,
    underruns: i32,
}

#[cfg(any(target_os = "android", test))]
impl DeviceBuffer {
    pub(crate) fn new(burst: i32, capacity: i32) -> Self {
        Self {
            burst,
            capacity,
            frames: (2 * burst).min(capacity),
            underruns: 0,
        }
    }

    pub(crate) fn frames(&self) -> i32 {
        self.frames
    }

    /// The device may choose another size than the one it was asked for.
    pub(crate) fn granted(&mut self, frames: i32) {
        self.frames = frames;
    }

    /// The size to ask for when the device has counted `underruns` in all.
    pub(crate) fn grow(&mut self, underruns: i32) -> Option<i32> {
        let ran_dry = underruns > self.underruns;
        self.underruns = underruns;
        let frames = (self.frames + self.burst).min(self.capacity);
        (ran_dry && frames > self.frames).then_some(frames)
    }
}

/// The audio callback's side of the PCM buffer.
#[derive(Clone)]
pub struct PcmReader {
    source: Source,
    channels: usize,
    stats: Arc<AudioStats>,
}

#[derive(Clone)]
enum Source {
    Stream(Arc<Mutex<Fifo>>),
    Sounds(SoundBuffer),
}

/// Short local sounds need neither the stream's jitter buffer nor its
/// underrun recovery. Silence between sounds is normal.
#[derive(Clone, Default)]
pub struct SoundBuffer(Arc<Mutex<VecDeque<f32>>>);

impl SoundBuffer {
    pub fn reader(&self) -> PcmReader {
        PcmReader {
            source: Source::Sounds(self.clone()),
            channels: 2,
            stats: Arc::default(),
        }
    }

    /// Mix mono 48 kHz PCM at the current playback position. Repeated
    /// actions overlap instead of accumulating a backlog of sounds.
    pub fn play(&self, samples: &[f32]) {
        let mut buffer = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let length = buffer.len().max(samples.len());
        buffer.resize(length, 0.0);
        for (dst, sample) in buffer.iter_mut().zip(samples) {
            *dst = (*dst + sample).clamp(-1.0, 1.0);
        }
    }
}

impl PcmReader {
    /// Number of channels negotiated with the host.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Where the output counts its own side (device, callbacks).
    pub fn stats(&self) -> &Arc<AudioStats> {
        &self.stats
    }

    /// Fill the device buffer in GameStream speaker order without waiting for decoding.
    pub fn read<T: Copy>(&self, out: &mut [T], channels: usize, convert: impl Fn(f32) -> T, silence: T) {
        self.render(out, channels, channels, convert, silence);
    }

    /// In a backend without speaker positions, only use the first two outputs.
    #[cfg(feature = "audio")]
    pub(crate) fn read_stereo<T: Copy>(&self, out: &mut [T], channels: usize, convert: impl Fn(f32) -> T, silence: T) {
        self.render(out, channels, channels.min(2), convert, silence);
    }

    fn render<T: Copy>(&self, out: &mut [T], stride: usize, channels: usize, convert: impl Fn(f32) -> T, silence: T) {
        match &self.source {
            Source::Stream(fifo) => fill(fifo, &self.stats, out, stride, channels, convert, silence),
            Source::Sounds(sounds) => {
                out.fill(silence);
                let Ok(mut samples) = sounds.0.try_lock() else { return };
                for frame in out.chunks_exact_mut(stride.max(1)) {
                    let Some(sample) = samples.pop_front() else { break };
                    frame[..channels.min(2)].fill(convert(sample));
                }
            }
        }
    }
}

pub trait PcmOutput: Send {
    fn start(&mut self, reader: PcmReader) -> Result<(), String>;
    /// Called on the producer thread, for device changes that must be handled
    /// outside the output callback.
    fn maintain(&mut self) {}
    /// Release all resources. Also called after a partially failed start.
    fn stop(&mut self);
}

/// A decoder and PCM output connected to the same bounded playback FIFO.
pub struct PlaybackSink<D: AudioDecoder, O: PcmOutput> {
    decoder: D,
    output: O,
    fifo: Option<Arc<Mutex<Fifo>>>,
    format: Option<AudioFormat>,
    stats: Arc<AudioStats>,
    /// Underruns already logged (they happen in the output callback, which
    /// must not log; this thread reports them, with their time).
    underruns_seen: u64,
    underrun_logs: u64,
}

impl<D: AudioDecoder, O: PcmOutput> PlaybackSink<D, O> {
    pub fn new(decoder: D, output: O) -> Self {
        let stats = Arc::new(AudioStats::default());
        let mut decoder = decoder;
        decoder.attach_stats(stats.clone());
        Self {
            decoder,
            output,
            fifo: None,
            format: None,
            stats,
            underruns_seen: 0,
            underrun_logs: 0,
        }
    }

    /// Logs underruns since the last packet, the first ones and then every
    /// 25th, so the log shows when the audio stopped next to what the
    /// network did.
    fn log_underruns(&mut self) {
        let underruns = self.stats.underruns.load(Ordering::Relaxed);
        if underruns <= self.underruns_seen {
            return;
        }
        self.underruns_seen = underruns;
        self.underrun_logs += 1;
        if self.underrun_logs <= 20 || self.underrun_logs.is_multiple_of(25) {
            let target_ms = self.stats.target_frames.load(Ordering::Relaxed) * 1000 / u64::from(SAMPLE_RATE);
            info!("audio buffer ran dry ({underruns} so far); now keeping {target_ms} ms ahead");
        }
    }

    /// Counters for the whole playback path, kept across streams.
    pub fn stats(&self) -> Arc<AudioStats> {
        self.stats.clone()
    }
}

impl<D: AudioDecoder, O: PcmOutput> AudioSink for PlaybackSink<D, O> {
    fn setup(&mut self, format: &AudioFormat) -> Result<(), String> {
        self.cleanup();
        if format.sample_rate != SAMPLE_RATE {
            return Err(format!("unexpected audio rate {} Hz", format.sample_rate));
        }
        if !matches!(format.channels, 2 | 6 | 8) {
            return Err(format!("unexpected audio layout: {} channels", format.channels));
        }
        if let Err(e) = self.decoder.configure(format) {
            self.decoder.cleanup();
            return Err(e);
        }
        let channels = usize::from(format.channels);
        let fifo = Arc::new(Mutex::new(Fifo::new(channels, self.stats.clone())));
        let reader = PcmReader {
            source: Source::Stream(fifo.clone()),
            channels,
            stats: self.stats.clone(),
        };
        if let Err(e) = self.output.start(reader) {
            self.cleanup();
            return Err(e);
        }
        self.fifo = Some(fifo);
        self.format = Some(*format);
        Ok(())
    }

    fn submit(&mut self, packet: &[u8]) {
        let Some(fifo) = &self.fifo else {
            return;
        };
        self.output.maintain();
        let counter = if packet.is_empty() {
            &self.stats.concealed
        } else {
            &self.stats.decoded
        };
        counter.fetch_add(1, Ordering::Relaxed);
        let decoded = match self.decoder.decode(packet) {
            Ok(decoded) if !decoded.samples.is_empty() || decoded.gap_frames > 0 => decoded,
            Ok(_) => return,
            Err(e) => {
                let errors = self.stats.decode_errors.fetch_add(1, Ordering::Relaxed) + 1;
                if errors <= 5 || errors.is_multiple_of(500) {
                    warn!("opus decode ({errors} errors): {e}");
                }
                return;
            }
        };
        let mut fifo = lock(fifo);
        if !decoded.samples.is_empty() {
            fifo.push(decoded.samples, decoded.channels);
        }
        if decoded.gap_frames > 0 {
            fifo.push_gap(decoded.gap_frames, decoded.channels);
        }
        drop(fifo);
        self.log_underruns();
    }

    fn reset_decoder(&mut self) -> Result<(), String> {
        let format = self.format.as_ref().ok_or("audio decoder is not configured")?;
        self.decoder.reset(format)
    }

    fn cleanup(&mut self) {
        // The packets have stopped and the output is closing. Whatever is left
        // in the buffer still plays, and the silence after it is the end of the
        // stream rather than a dropout: a closing output keeps asking for frames
        // for a moment, and counting those made every stream look like it lost
        // audio.
        if let Some(fifo) = &self.fifo {
            lock(fifo).end();
        }
        self.format = None;
        self.fifo = None;
        self.output.stop();
        self.decoder.cleanup();
    }
}

impl<D: AudioDecoder, O: PcmOutput> Drop for PlaybackSink<D, O> {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_fifo::TARGET_LATENCY_MS;

    #[test]
    fn a_lost_output_is_opened_again_until_that_works() {
        let start = Instant::now();
        let ms = |ms| start + Duration::from_millis(ms);
        let mut reopen = Reopen::default();
        reopen.opened(ms(0));
        assert!(!reopen.pending());
        // It played for a minute: at once.
        reopen.lost(ms(60_000));
        assert!(reopen.due(ms(60_000)));
        let waits: Vec<_> = (0..8).map(|_| reopen.failed(ms(60_000)).as_millis()).collect();
        assert_eq!(waits, [100, 200, 400, 800, 1600, 3200, 5000, 5000]);
        assert!(!reopen.due(ms(64_999)));
        assert!(reopen.due(ms(65_000)));
        reopen.opened(ms(65_000));
        assert!(!reopen.pending());
        // Lost right away: that is no reason to hurry.
        reopen.lost(ms(65_010));
        assert!(!reopen.due(ms(65_020)));
        assert!(reopen.due(ms(70_010)));
        reopen.opened(ms(70_010));
        reopen.lost(ms(80_000));
        assert!(reopen.due(ms(80_000)));
    }

    #[test]
    fn the_device_buffer_starts_small_and_grows_only_when_it_runs_dry() {
        let mut buffer = DeviceBuffer::new(96, 400);
        assert_eq!(buffer.frames(), 192);
        assert_eq!(buffer.grow(0), None);
        // Several at once are one reason to grow, and an old one is none.
        assert_eq!(buffer.grow(3), Some(288));
        buffer.granted(288);
        assert_eq!(buffer.grow(3), None);
        // The device rounded up: the next step starts from there.
        assert_eq!(buffer.grow(4), Some(384));
        buffer.granted(390);
        assert_eq!(buffer.grow(5), Some(400));
        buffer.granted(400);
        assert_eq!(buffer.grow(6), None);

        assert_eq!(DeviceBuffer::new(240, 240).frames(), 240);
    }

    #[test]
    fn local_sounds_start_immediately_and_overlap_without_queuing_silence() {
        let sounds = SoundBuffer::default();
        let reader = sounds.reader();
        sounds.play(&[0.25, 0.5, -0.5]);
        let mut frame = [0.0; 2];
        reader.read(&mut frame, 2, |s| s, 0.0);
        assert_eq!(frame, [0.25, 0.25]);
        sounds.play(&[0.25, -0.75]);
        let mut out = [1.0; 9];
        reader.read(&mut out, 3, |s| s, 0.0);
        assert_eq!(out, [0.75, 0.75, 0.0, -1.0, -1.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(reader.stats().underruns.load(Ordering::Relaxed), 0);
    }

    #[derive(Default)]
    struct Decoder {
        configured: bool,
        loss_seen: bool,
        packet: Vec<f32>,
    }

    impl AudioDecoder for Decoder {
        fn configure(&mut self, _: &AudioFormat) -> Result<(), String> {
            self.configured = true;
            self.packet.resize(TARGET_LATENCY_MS * SAMPLE_RATE as usize / 1000, 0.0);
            Ok(())
        }

        fn decode(&mut self, packet: &[u8]) -> Result<DecodedAudio<'_>, String> {
            assert!(self.configured);
            self.loss_seen |= packet.is_empty();
            self.packet.fill(if packet.is_empty() { 0.0 } else { 0.25 });
            Ok(DecodedAudio {
                samples: &self.packet,
                channels: 1,
                gap_frames: 0,
            })
        }

        fn cleanup(&mut self) {
            self.configured = false;
        }
    }

    #[derive(Default)]
    struct Output {
        reader: Option<PcmReader>,
        fail_start: bool,
        starts: u32,
    }

    impl PcmOutput for Output {
        fn start(&mut self, reader: PcmReader) -> Result<(), String> {
            self.starts += 1;
            self.reader = Some(reader);
            if self.fail_start {
                Err("mock output failed".into())
            } else {
                Ok(())
            }
        }

        fn stop(&mut self) {
            self.reader = None;
        }
    }

    #[test]
    fn playback_connects_the_decoder_and_output_and_resets_between_streams() {
        let mut sink = PlaybackSink::new(Decoder::default(), Output::default());
        sink.setup(&AudioFormat::stereo()).unwrap();
        sink.submit(&[1]);
        let mut out = [0.0; 4];
        sink.output.reader.as_ref().unwrap().read(&mut out, 2, |s| s, 0.0);
        assert_eq!(out, [0.25; 4], "mono output is duplicated");
        sink.submit(&[]);
        assert!(sink.decoder.loss_seen);

        sink.setup(&AudioFormat::stereo()).unwrap();
        sink.output.reader.as_ref().unwrap().read(&mut out, 2, |s| s, 0.0);
        assert_eq!(out, [0.0; 4], "no leftovers from the previous stream");
    }

    #[test]
    fn resetting_codec_history_keeps_the_output_and_queued_pcm() {
        let mut sink = PlaybackSink::new(Decoder::default(), Output::default());
        assert!(sink.reset_decoder().is_err());
        sink.setup(&AudioFormat::stereo()).unwrap();
        sink.submit(&[1]);
        let fifo = sink.fifo.as_ref().unwrap().clone();
        sink.reset_decoder().unwrap();
        assert!(sink.decoder.configured);
        assert_eq!(sink.output.starts, 1);
        assert!(Arc::ptr_eq(&fifo, sink.fifo.as_ref().unwrap()));
        let mut out = [0.0; 4];
        sink.output.reader.as_ref().unwrap().read(&mut out, 2, |s| s, 0.0);
        assert_eq!(out, [0.25; 4]);
    }

    /// A decoder that can't conceal: a lost packet is a gap.
    #[derive(Default)]
    struct Gappy {
        silence: Vec<f32>,
        packet: Vec<f32>,
    }

    impl AudioDecoder for Gappy {
        fn configure(&mut self, _: &AudioFormat) -> Result<(), String> {
            self.packet = vec![1.0; 240 * 2];
            Ok(())
        }

        fn decode(&mut self, packet: &[u8]) -> Result<DecodedAudio<'_>, String> {
            if packet == [0xff] {
                return Err("bad packet".into());
            }
            Ok(DecodedAudio {
                samples: if packet.is_empty() { &self.silence } else { &self.packet },
                channels: 2,
                gap_frames: if packet.is_empty() { 240 } else { 0 },
            })
        }

        fn cleanup(&mut self) {}
    }

    #[test]
    fn losses_become_faded_gaps_and_everything_is_counted() {
        let mut sink = PlaybackSink::new(Gappy::default(), Output::default());
        sink.setup(&AudioFormat::stereo()).unwrap();
        for packet in [&[1u8][..], &[], &[1], &[0xff]] {
            sink.submit(packet);
        }
        let stats = sink.stats();
        let get = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        assert_eq!(
            (get(&stats.decoded), get(&stats.concealed), get(&stats.decode_errors)),
            (3, 1, 1)
        );
        let fifo = lock(sink.fifo.as_ref().unwrap());
        assert_eq!(fifo.queued_frames(), 720, "packet, gap, packet");
    }

    #[test]
    fn a_failed_output_start_releases_both_backends() {
        let output = Output {
            fail_start: true,
            ..Output::default()
        };
        let mut sink = PlaybackSink::new(Decoder::default(), output);
        assert_eq!(sink.setup(&AudioFormat::stereo()), Err("mock output failed".into()));
        assert!(!sink.decoder.configured);
        assert!(sink.output.reader.is_none());
        sink.submit(&[]);
        assert!(!sink.decoder.loss_seen);
    }
}
