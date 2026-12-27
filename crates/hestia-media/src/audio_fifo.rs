//! Bounded PCM FIFO between the network decoder and the audio device.
//! Latency is measured in frames, so it stays constant across channel layouts.
//!
//! The buffer aims to hold [`TARGET_LATENCY_MS`] before it plays. Each time
//! it runs dry while playing (a Wi-Fi stall, Bluetooth sharing the radio) it
//! aims for more, up to [`MAX_TARGET_LATENCY_MS`], and gives that back
//! slowly once the link has been steady. A gap longer than the longest
//! buffer stays a dropout either way, so nothing is added for it. It starts
//! up again after a dry run on [`REPRIME_MS`] rather than a whole new target,
//! because the packets are still arriving and the wait would be a dropout of
//! its own. The silence of a dry run leaves the packets that come late queued
//! on top of the target; once the link is steady that surplus is skipped, so
//! the sound catches up with the picture. Lost packets are faded around instead
//! of cut, and every skip crossfades.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use log::info;

use crate::audio_stats::AudioStats;

/// What the buffer aims to hold at first, and at least.
pub const TARGET_LATENCY_MS: usize = 30;
/// The most it aims for after repeated underruns.
pub const MAX_TARGET_LATENCY_MS: usize = 120;
/// Holding more than the target plus this skips ahead (a burst after a stall).
pub const HEADROOM_MS: usize = 50;
pub const SAMPLE_RATE: u32 = 48_000;
pub const MAX_CHANNELS: usize = 8;
const FRAMES_PER_MS: usize = SAMPLE_RATE as usize / 1_000;
const TARGET_FRAMES: usize = TARGET_LATENCY_MS * FRAMES_PER_MS;
const MAX_TARGET_FRAMES: usize = MAX_TARGET_LATENCY_MS * FRAMES_PER_MS;
const HEADROOM_FRAMES: usize = HEADROOM_MS * FRAMES_PER_MS;
/// Each underrun raises the target by this much...
const GROW_FRAMES: usize = 15 * FRAMES_PER_MS;
/// ...and each 10 s played without one lowers it by this much.
const SHRINK_FRAMES: usize = 5 * FRAMES_PER_MS;
/// What a buffer that ran dry mid-stream needs before it plays again.
const REPRIME_MS: usize = 10;
const REPRIME_FRAMES: usize = REPRIME_MS * FRAMES_PER_MS;
const QUIET_FRAMES: u64 = 10 * SAMPLE_RATE as u64;
/// Less than this above the target is not worth a skip after a dry run.
const MIN_SURPLUS_FRAMES: usize = 10 * FRAMES_PER_MS;
/// The longest a surplus is watched before it is skipped.
const MAX_SURPLUS_WAIT: u64 = 32 * QUIET_FRAMES;
/// How much has to have been played before a dropout is worth buying latency
/// for. The first seconds of a stream are its decoder warming up, and a dry
/// buffer then says nothing about the link the packets arrive over.
const WARMUP_FRAMES: u64 = 3 * SAMPLE_RATE as u64;
/// Fades around gaps and skips: 2 ms, short enough not to be heard as one.
const FADE_FRAMES: usize = 2 * FRAMES_PER_MS;
/// How long the output callback tries for the lock before playing silence.
const LOCK_SPINS: u32 = 2_000;

#[derive(Debug)]
pub struct Fifo {
    samples: VecDeque<f32>,
    channels: usize,
    priming: bool,
    /// Played at least once: running dry after that is an underrun.
    started: bool,
    /// The packets stopped and the output is closing: what comes after the
    /// last samples is the end of the stream, not a dropout.
    ending: bool,
    /// Frames the buffer aims to hold before playing.
    target: usize,
    /// Frames the last output callback asked for.
    callback_frames: usize,
    /// Frames of silence played since the buffer ran dry.
    dry: usize,
    /// The target before the current dry run raised it.
    grown_from: Option<usize>,
    /// Frames played since the last underrun (or target reduction).
    steady: u64,
    /// Frames the output has taken since it started.
    played: u64,
    /// A dry run may have left more queued than the target.
    late: bool,
    /// The least that was waiting when a callback came, over the last
    /// `watched` frames of play. That much was never needed.
    lowest: usize,
    watched: u64,
    /// How long to watch before skipping a surplus.
    surplus_wait: u64,
    /// Surplus skipped since the last dry run.
    skipped: usize,
    /// The next decoded audio follows a gap and fades in.
    fade_in: bool,
    stats: Arc<AudioStats>,
}

pub fn lock(fifo: &Mutex<Fifo>) -> MutexGuard<'_, Fifo> {
    fifo.lock().unwrap_or_else(|p| p.into_inner())
}

impl Fifo {
    pub fn new(channels: usize, stats: Arc<AudioStats>) -> Self {
        stats.note_target(TARGET_FRAMES);
        Self {
            samples: VecDeque::with_capacity((MAX_TARGET_FRAMES + HEADROOM_FRAMES + 5_760) * channels),
            channels,
            priming: true,
            started: false,
            ending: false,
            target: TARGET_FRAMES,
            callback_frames: 0,
            dry: 0,
            grown_from: None,
            steady: 0,
            played: 0,
            late: false,
            lowest: usize::MAX,
            watched: 0,
            surplus_wait: QUIET_FRAMES,
            skipped: 0,
            fade_in: false,
            stats,
        }
    }

    pub fn stats(&self) -> &Arc<AudioStats> {
        &self.stats
    }

    /// Frames waiting to be played.
    pub fn queued_frames(&self) -> usize {
        self.samples.len() / self.channels.max(1)
    }

    /// Buffers complete frames in GameStream order (FL FR FC LFE BL BR SL SR).
    pub fn push(&mut self, samples: &[f32], channels: usize) {
        if !self.accept(channels) {
            return;
        }
        let len = samples.len() - samples.len() % channels;
        let start = self.samples.len();
        self.samples.extend(&samples[..len]);
        if self.fade_in && len > 0 {
            self.fade_in = false;
            self.ramp(start, len / channels, true);
        }
        self.trim();
    }

    /// Stands in for `frames` of lost audio: the audio before it fades out,
    /// silence fills its place, and the audio after it fades in.
    pub fn push_gap(&mut self, frames: usize, channels: usize) {
        if !self.accept(channels) {
            return;
        }
        if !self.fade_in {
            let queued = self.queued_frames();
            let fade = FADE_FRAMES.min(queued);
            self.ramp((queued - fade) * channels, fade, false);
        }
        self.samples.extend(std::iter::repeat_n(0.0, frames * channels));
        self.fade_in = true;
        self.trim();
    }

    fn accept(&mut self, channels: usize) -> bool {
        if !matches!(channels, 1 | 2 | 6 | 8) {
            return false;
        }
        if channels != self.channels {
            self.samples.clear();
            self.channels = channels;
            self.priming = true;
            self.fade_in = false;
        }
        true
    }

    /// Scales `frames` frames from sample `start` by a linear ramp, up
    /// (fade in) or down (fade out).
    fn ramp(&mut self, start: usize, frames: usize, up: bool) {
        let frames = frames.min(FADE_FRAMES);
        let channels = self.channels;
        for frame in 0..frames {
            let step = (frame + 1) as f32 / (frames + 1) as f32;
            let gain = if up { step } else { 1.0 - step };
            for channel in 0..channels {
                if let Some(sample) = self.samples.get_mut(start + frame * channels + channel) {
                    *sample *= gain;
                }
            }
        }
    }

    /// Too far ahead of the target (a burst after a stall): skip to the
    /// target.
    fn trim(&mut self) {
        let queued = self.queued_frames();
        if queued > self.target + HEADROOM_FRAMES {
            self.skip(queued - self.target);
        }
    }

    /// Skips `skip` frames, crossfading from what would have played into what
    /// will.
    fn skip(&mut self, skip: usize) {
        let channels = self.channels;
        let fade = FADE_FRAMES.min(self.queued_frames().saturating_sub(skip));
        for frame in 0..fade {
            let mix = (frame + 1) as f32 / (fade + 1) as f32;
            for channel in 0..channels {
                let old = self.samples[frame * channels + channel];
                let new = &mut self.samples[(skip + frame) * channels + channel];
                *new = old * (1.0 - mix) + *new * mix;
            }
        }
        self.samples.drain(..skip * channels);
        self.stats.trims.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.stats
            .trimmed_frames
            .fetch_add(skip as u64, std::sync::atomic::Ordering::Relaxed);
    }

    /// Converts as many whole buffered frames as `out` can take into it, in
    /// one contiguous run, and returns how many samples it wrote.
    fn drain_into<T: Copy>(&mut self, out: &mut [T], channels: usize, convert: &impl Fn(f32) -> T) -> usize {
        let frames = (out.len() / channels).min(self.samples.len() / channels);
        let samples = frames * channels;
        let source = self.samples.make_contiguous();
        for (dst, src) in out[..samples].iter_mut().zip(source[..samples].iter()) {
            *dst = convert(*src);
        }
        self.samples.drain(..samples);
        samples
    }

    /// The buffer ran dry while playing: aim for more next time.
    fn underrun(&mut self) {
        self.stats.underruns.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.dry = 0;
        self.grown_from = None;
        // Only a dropout once the stream is running is worth extra latency for.
        // While it is starting the decoder has not produced enough to fill the
        // buffer, and paying 15 ms for the rest of the session fixes nothing.
        if self.played >= WARMUP_FRAMES {
            self.grown_from = Some(self.target);
            self.set_target(self.target + GROW_FRAMES);
        }
        self.steady = 0;
        self.late = true;
        self.lowest = usize::MAX;
        self.watched = 0;
    }

    /// `frames` more of silence in a dry run. Once the gap is longer than the
    /// longest buffer, no target prevents a dropout like it: the latency
    /// [`Self::underrun`] added goes back.
    fn stay_dry(&mut self, frames: usize) {
        self.stats
            .underrun_silence_frames
            .fetch_add(frames as u64, std::sync::atomic::Ordering::Relaxed);
        self.dry += frames;
        if let Some(before) = self.grown_from
            && before + self.dry > MAX_TARGET_FRAMES
        {
            self.grown_from = None;
            self.set_target(before.max(self.callback_frames * 2));
        }
    }

    /// A dry run is over. If the surplus skipped before it would have covered
    /// it, gaps like it come further apart than the time watched: watch for
    /// longer, so the next surplus stays if it is needed now and then.
    fn resume(&mut self) {
        self.grown_from = None;
        if self.dry > 0 {
            if self.dry <= self.skipped {
                self.surplus_wait = (self.surplus_wait * 2).min(MAX_SURPLUS_WAIT);
            }
            self.dry = 0;
            self.skipped = 0;
        }
    }

    /// An output that asks for big blocks (Bluetooth) needs at least two of
    /// them buffered, or every callback runs dry.
    fn fit_callback(&mut self, frames: usize) {
        self.callback_frames = frames;
        if self.target < frames * 2 {
            self.set_target(frames * 2);
        }
    }

    /// The packets stopped and the output is closing: play what is left
    /// without waiting for a buffer that can never fill again, and count the
    /// silence after it as the end of the stream, not as a dropout.
    pub fn end(&mut self) {
        self.ending = true;
    }

    /// Frames that must be waiting before the callback plays again. The
    /// first start waits for the whole target, so sound begins with some
    /// room around it. After the buffer ran dry mid-stream it waits for
    /// [`REPRIME_MS`] at most and one callback block at least: the packets
    /// are still arriving, the grown target fills in behind playback, and
    /// the longer wait is silence piled on the dropout that just happened.
    fn prime_floor(&self) -> usize {
        if self.started {
            REPRIME_FRAMES.max(self.callback_frames).min(self.target)
        } else {
            self.target
        }
    }

    /// Played steadily for a while: give some latency back.
    fn relax(&mut self, played: usize) {
        self.steady += played as u64;
        self.played += played as u64;
        if self.steady >= QUIET_FRAMES {
            self.steady = 0;
            let least = self.least_target();
            if self.target > least {
                self.set_target(self.target.saturating_sub(SHRINK_FRAMES).max(least));
            }
        }
        if self.late {
            self.watched += played as u64;
            if self.watched >= self.surplus_wait {
                self.skip_surplus();
            }
        }
    }

    /// What the target never goes below: two blocks of the output.
    fn least_target(&self) -> usize {
        TARGET_FRAMES.max(self.callback_frames * 2)
    }

    /// Skips what a dry run left queued above the target, as far as no
    /// callback came near needing it. Only after a dry run: any other stream
    /// plays on untouched.
    fn skip_surplus(&mut self) {
        let least = self.least_target();
        let surplus = self.lowest.saturating_sub(self.target.max(least));
        if surplus >= MIN_SURPLUS_FRAMES {
            // The first look can have seen the burst still coming in, and a
            // target that is on its way down leaves some more: look again.
            self.late = self.skipped == 0 || self.target > least;
            self.skip(surplus);
            self.skipped += surplus;
        }
        self.lowest = usize::MAX;
        self.watched = 0;
    }

    fn set_target(&mut self, frames: usize) {
        let frames = frames.clamp(TARGET_FRAMES, MAX_TARGET_FRAMES);
        if frames != self.target {
            info!(
                "audio buffer target {} ms after {} s of play",
                frames / FRAMES_PER_MS,
                self.played / SAMPLE_RATE as u64
            );
        }
        self.target = frames;
        self.stats.note_target(self.target);
    }
}

/// Takes the lock without making the output wait on the decoder side for
/// long: that side only holds it to append a packet's samples.
fn lock_briefly(fifo: &Mutex<Fifo>) -> Option<MutexGuard<'_, Fifo>> {
    for _ in 0..LOCK_SPINS {
        match fifo.try_lock() {
            Ok(fifo) => return Some(fifo),
            Err(TryLockError::Poisoned(error)) => return Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => std::hint::spin_loop(),
        }
    }
    None
}

/// Reads complete PCM frames without blocking playback on the producer.
pub fn fill<T: Copy>(
    fifo: &Mutex<Fifo>,
    stats: &AudioStats,
    out: &mut [T],
    stride: usize,
    channels: usize,
    convert: impl Fn(f32) -> T,
    silence: T,
) {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(mut fifo) = lock_briefly(fifo) else {
        stats.lock_misses.fetch_add(1, Relaxed);
        out.fill(silence);
        return;
    };
    let source = fifo.channels;
    if stride < channels || stride == 0 || !matches!(channels, 1 | 2 | 6 | 8) {
        out.fill(silence);
        return;
    }
    let wanted = out.len() / stride;
    fifo.fit_callback(wanted);
    let floor = fifo.prime_floor();
    if fifo.priming && !fifo.ending && fifo.samples.len() < floor * source {
        if fifo.started {
            fifo.stay_dry(wanted);
        }
        out.fill(silence);
        return;
    }
    fifo.priming = false;
    fifo.started = true;
    fifo.resume();
    fifo.lowest = fifo.lowest.min(fifo.queued_frames());
    // The common case: the device wants the layout the decoder produced, so
    // the callback copies one contiguous run instead of popping a sample at a
    // time. A 10 ms stereo callback is 960 pops otherwise, and a pop is a
    // VecDeque bounds check the compiler cannot get rid of.
    if stride == channels && source == channels {
        let whole = fifo.drain_into(out, channels, &convert);
        let played = whole / channels;
        if played < wanted {
            let dry = wanted - played;
            if fifo.ending {
                fifo.stats.ending_silence_frames.fetch_add(dry as u64, Relaxed);
            } else {
                if !fifo.priming {
                    fifo.priming = true;
                    fifo.underrun();
                }
                fifo.stay_dry(dry);
            }
            out[played * channels..].fill(silence);
        }
        fifo.relax(played);
        return;
    }
    let mut played = 0;
    let mut frames = out.chunks_exact_mut(stride);
    for frame in &mut frames {
        if fifo.samples.len() < source {
            if fifo.ending {
                fifo.stats.ending_silence_frames.fetch_add(1, Relaxed);
            } else {
                if !fifo.priming {
                    fifo.priming = true;
                    fifo.underrun();
                }
                fifo.stay_dry(1);
            }
            frame.fill(silence);
            continue;
        }
        played += 1;
        let (frame, unused) = frame.split_at_mut(channels);
        unused.fill(silence);
        if source == channels {
            for dst in frame {
                *dst = convert(fifo.samples.pop_front().unwrap());
            }
            continue;
        }
        let mut input = [0.0; MAX_CHANNELS];
        for sample in &mut input[..source] {
            *sample = fifo.samples.pop_front().unwrap();
        }
        mix_frame(input, source, frame, &convert, silence);
    }
    frames.into_remainder().fill(silence);
    fifo.relax(played);
}

fn mix_frame<T: Copy>(
    input: [f32; MAX_CHANNELS],
    source: usize,
    out: &mut [T],
    convert: &impl Fn(f32) -> T,
    silence: T,
) {
    const SURROUND_GAIN: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let [fl, fr, centre, lfe, bl, br, sl, sr] = input;
    out.fill(silence);
    if out.len() <= 2 {
        let (left, right) = match source {
            1 => (fl, fl),
            2 => (fl, fr),
            _ => {
                // Keep centre and surround content without clipping. Stereo
                // bass management is left to the playback system.
                let sum = 1.0 + SURROUND_GAIN * if source == 8 { 3.0 } else { 2.0 };
                (
                    (fl + SURROUND_GAIN * (centre + bl + sl)) / sum,
                    (fr + SURROUND_GAIN * (centre + br + sr)) / sum,
                )
            }
        };
        if out.len() == 1 {
            out[0] = convert((left + right) * 0.5);
        } else {
            out[0] = convert(left);
            out[1] = convert(right);
        }
    } else if source == 8 {
        // On a 5.1 route, combine the rear and side pairs.
        let left = (bl + SURROUND_GAIN * sl) / (1.0 + SURROUND_GAIN);
        let right = (br + SURROUND_GAIN * sr) / (1.0 + SURROUND_GAIN);
        for (dst, sample) in out.iter_mut().zip([fl, fr, centre, lfe, left, right]) {
            *dst = convert(sample);
        }
    } else {
        for (dst, sample) in out
            .iter_mut()
            .zip([fl, if source == 1 { fl } else { fr }, centre, lfe, bl, br])
        {
            *dst = convert(sample);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    fn fifo(channels: usize) -> (Mutex<Fifo>, Arc<AudioStats>) {
        let stats = Arc::new(AudioStats::default());
        (Mutex::new(Fifo::new(channels, stats.clone())), stats)
    }

    fn read(fifo: &Mutex<Fifo>, stats: &AudioStats, frames: usize, channels: usize) -> Vec<f32> {
        let mut out = vec![9.0; frames * channels];
        fill(fifo, stats, &mut out, channels, channels, |s| s, 0.0);
        out
    }

    #[test]
    fn fifo_primes_then_preserves_all_surround_channels() {
        for channels in [6, 8] {
            let source = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8];
            let frame = &source[..channels];
            let (fifo, stats) = fifo(channels);
            let mut out = vec![1.0; channels + 1];
            fill(&fifo, &stats, &mut out, channels, channels, |sample| sample, 0.0);
            assert!(out.iter().all(|&sample| sample == 0.0));

            lock(&fifo).push(&frame.repeat(TARGET_FRAMES), channels);
            fill(&fifo, &stats, &mut out, channels, channels, |sample| sample, 0.0);
            assert_eq!(&out[..channels], frame);
            assert_eq!(out[channels], 0.0);
            fill(&fifo, &stats, &mut out, channels, channels, |sample| sample, 0.0);
            assert_eq!(
                &out[..channels],
                frame,
                "a partial device buffer cannot shift channel positions"
            );
        }
    }

    #[test]
    fn callback_does_not_wait_for_a_busy_producer() {
        let (fifo, stats) = fifo(2);
        let _producer = lock(&fifo);
        let mut out = [1.0f32; 4];
        fill(&fifo, &stats, &mut out, 2, 2, |sample| sample, 0.0);
        assert_eq!(out, [0.0; 4]);
        assert_eq!(stats.lock_misses.load(Relaxed), 1);
    }

    #[test]
    fn push_trims_to_the_target_in_whole_frames() {
        let channels = 8;
        let (fifo, stats) = fifo(channels);
        let mut fifo = lock(&fifo);
        fifo.push(&[0.1; (TARGET_FRAMES + HEADROOM_FRAMES + 12) * 8 + 1], channels);
        assert_eq!(fifo.samples.len(), TARGET_FRAMES * channels);
        assert_eq!(stats.trims.load(Relaxed), 1);
        assert_eq!(stats.trimmed_frames.load(Relaxed), (HEADROOM_FRAMES + 12) as u64);
    }

    #[test]
    fn a_skip_crossfades_from_what_would_have_played() {
        let (fifo, _) = fifo(1);
        let mut fifo = lock(&fifo);
        // 1.0 now, -1.0 after the skip point: the first frames played after
        // the skip start near 1.0 and end at -1.0, with no jump.
        let mut samples = vec![1.0; HEADROOM_FRAMES + 1];
        samples.extend(vec![-1.0; TARGET_FRAMES]);
        fifo.push(&samples, 1);
        let head: Vec<f32> = fifo.samples.iter().take(FADE_FRAMES + 1).copied().collect();
        assert!(head[0] > 0.9, "{}", head[0]);
        assert!(head.windows(2).all(|w| w[1] <= w[0]));
        assert_eq!(head[FADE_FRAMES], -1.0);
    }

    #[test]
    fn an_underrun_raises_the_target_and_steady_play_lowers_it() {
        let (fifo, stats) = fifo(2);
        lock(&fifo).push(&vec![0.5; TARGET_FRAMES * 2], 2);
        // Past the stream's warm-up, where a dry buffer says something about
        // the link the packets come over.
        for _ in 0..(WARMUP_FRAMES as usize / 96) {
            lock(&fifo).push(&vec![0.5; 96 * 2], 2);
            assert!(read(&fifo, &stats, 96, 2).iter().all(|&s| s == 0.5));
        }
        // Then play out what is buffered.
        for _ in 0..TARGET_FRAMES / 96 {
            assert!(read(&fifo, &stats, 96, 2).iter().all(|&s| s == 0.5));
        }
        // Dry: silence, an underrun, and 15 ms more to aim for.
        let out = read(&fifo, &stats, 96, 2);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(stats.underruns.load(Relaxed), 1);
        assert_eq!(lock(&fifo).target, TARGET_FRAMES + GROW_FRAMES);
        // Playing again needs 10 ms, not the whole new target: waiting for
        // 45 ms would be a dropout piled on the one that just happened.
        lock(&fifo).push(&vec![0.5; REPRIME_FRAMES * 2], 2);
        assert!(read(&fifo, &stats, 96, 2).iter().all(|&s| s == 0.5));
        assert_eq!(stats.underruns.load(Relaxed), 1, "one underrun, however long");
        let silence = stats.underrun_silence_frames.load(Relaxed);
        assert!(silence < TARGET_FRAMES as u64, "the gap stayed short: {silence} frames");

        // Ten quiet seconds give 5 ms back, never below the start.
        for _ in 0..(QUIET_FRAMES as usize / 96) {
            lock(&fifo).push(&vec![0.5; 96 * 2], 2);
            read(&fifo, &stats, 96, 2);
        }
        assert_eq!(lock(&fifo).target, TARGET_FRAMES + GROW_FRAMES - SHRINK_FRAMES);
        assert_eq!(
            stats.max_target_frames.load(Relaxed),
            (TARGET_FRAMES + GROW_FRAMES) as u64
        );
        assert_eq!(stats.underruns.load(Relaxed), 1);
    }

    /// Plays past the warm-up, then lets the packets stop for `gap_ms` and
    /// arrive in one burst, as after a Wi-Fi stall. Returns the target.
    fn target_after_a_gap(fifo: &Mutex<Fifo>, stats: &AudioStats, gap_ms: usize) -> usize {
        let packet = 5 * FRAMES_PER_MS;
        lock(fifo).push(&vec![0.5; TARGET_FRAMES * 2], 2);
        for _ in 0..WARMUP_FRAMES as usize / packet {
            lock(fifo).push(&vec![0.5; packet * 2], 2);
            read(fifo, stats, packet, 2);
        }
        for _ in 0..gap_ms / 5 {
            read(fifo, stats, packet, 2);
        }
        for _ in 0..gap_ms / 5 {
            lock(fifo).push(&vec![0.5; packet * 2], 2);
        }
        assert!(read(fifo, stats, packet, 2).iter().all(|&s| s == 0.5));
        assert_eq!(stats.underruns.load(Relaxed), 1);
        lock(fifo).target
    }

    #[test]
    fn only_a_gap_that_a_buffer_can_cover_costs_latency() {
        for (gap_ms, target_ms) in [(40, 45), (100, 45), (MAX_TARGET_LATENCY_MS, 45), (125, 30), (240, 30)] {
            let (fifo, stats) = fifo(2);
            assert_eq!(
                target_after_a_gap(&fifo, &stats, gap_ms),
                target_ms * FRAMES_PER_MS,
                "{gap_ms} ms without packets"
            );
        }
    }

    /// Plays on for `secs` with packets of `frames` arriving in time, and
    /// returns the least that was left after a callback in the last second.
    fn play_on(fifo: &Mutex<Fifo>, stats: &AudioStats, secs: usize, frames: usize) -> usize {
        let callback = 5 * FRAMES_PER_MS;
        let mut least = usize::MAX;
        for second in 0..secs {
            for _ in 0..SAMPLE_RATE as usize / frames {
                lock(fifo).push(&vec![0.5; frames * 2], 2);
                for _ in 0..frames / callback {
                    read(fifo, stats, callback, 2);
                    if second + 1 == secs {
                        least = least.min(lock(fifo).queued_frames());
                    }
                }
            }
        }
        least
    }

    #[test]
    fn the_sound_catches_up_after_a_gap() {
        for gap_ms in [60, 70, 120, 180, 240] {
            let (fifo, stats) = fifo(2);
            target_after_a_gap(&fifo, &stats, gap_ms);
            let left = play_on(&fifo, &stats, 45, 5 * FRAMES_PER_MS);
            assert_eq!(lock(&fifo).target, TARGET_FRAMES);
            assert!(
                left < TARGET_FRAMES + MIN_SURPLUS_FRAMES,
                "{gap_ms} ms without packets left {} ms queued",
                left / FRAMES_PER_MS
            );
            assert_eq!(stats.underruns.load(Relaxed), 1, "catching up costs no dropout");
        }
    }

    #[test]
    fn a_burst_that_comes_in_two_parts_is_skipped_too() {
        let (fifo, stats) = fifo(2);
        let packet = 5 * FRAMES_PER_MS;
        lock(&fifo).push(&vec![0.5; TARGET_FRAMES * 2], 2);
        play_on(&fifo, &stats, 5, packet);
        for _ in 0..125 / 5 {
            read(&fifo, &stats, packet, 2);
        }
        // The callback between the two parts finds less than what stays.
        for part in [9, 16] {
            for _ in 0..part {
                lock(&fifo).push(&vec![0.5; packet * 2], 2);
            }
            read(&fifo, &stats, packet, 2);
        }
        let left = play_on(&fifo, &stats, 45, packet);
        assert!(
            left < TARGET_FRAMES + MIN_SURPLUS_FRAMES,
            "{} ms queued",
            left / FRAMES_PER_MS
        );
        assert_eq!(stats.underruns.load(Relaxed), 1);
    }

    #[test]
    fn catching_up_keeps_what_an_uneven_link_uses() {
        let (fifo, stats) = fifo(2);
        target_after_a_gap(&fifo, &stats, 40);
        read(&fifo, &stats, 5 * FRAMES_PER_MS, 2);
        let before = lock(&fifo).queued_frames();
        // Packets in bunches of 40 ms: up to 70 ms are queued after each, and
        // no more than the target is left before the next.
        play_on(&fifo, &stats, 60, 40 * FRAMES_PER_MS);
        assert_eq!(stats.trims.load(Relaxed), 0);
        assert_eq!(stats.underruns.load(Relaxed), 1);
        assert_eq!(lock(&fifo).queued_frames(), before);
    }

    #[test]
    fn a_stream_that_never_ran_dry_is_left_alone() {
        let (fifo, stats) = fifo(2);
        lock(&fifo).push(&vec![0.5; 2 * TARGET_FRAMES * 2], 2);
        play_on(&fifo, &stats, 60, 5 * FRAMES_PER_MS);
        assert_eq!(lock(&fifo).queued_frames(), 2 * TARGET_FRAMES);
        assert_eq!(stats.trims.load(Relaxed), 0);
    }

    #[test]
    fn a_surplus_that_was_missed_is_kept_for_longer_next_time() {
        let (fifo, stats) = fifo(2);
        // The same gap once a minute: a buffer that catches up in between
        // would run dry every time.
        let packet = 5 * FRAMES_PER_MS;
        target_after_a_gap(&fifo, &stats, 60);
        for _ in 0..30 {
            play_on(&fifo, &stats, 60, packet);
            for _ in 0..60 / 5 {
                read(&fifo, &stats, packet, 2);
            }
            lock(&fifo).push(&vec![0.5; 60 * FRAMES_PER_MS * 2], 2);
        }
        let underruns = stats.underruns.load(Relaxed);
        assert!(underruns <= 5, "{underruns} dropouts in 30 gaps");
    }

    #[test]
    fn the_target_stays_put_with_large_callbacks() {
        let (fifo, stats) = fifo(2);
        lock(&fifo).push(&vec![0.5; 1_920 * 2], 2);
        for _ in 0..60 * SAMPLE_RATE as usize / 960 {
            lock(&fifo).push(&vec![0.5; 960 * 2], 2);
            read(&fifo, &stats, 960, 2);
            assert_eq!(stats.target_frames.load(Relaxed), 1_920);
        }
        assert_eq!(stats.underruns.load(Relaxed), 0);
    }

    #[test]
    fn a_long_gap_keeps_what_short_ones_and_the_output_asked_for() {
        let (fifo, stats) = fifo(2);
        // 20 ms callbacks need 40 ms, whatever the gaps are like.
        read(&fifo, &stats, 960, 2);
        for frames in [WARMUP_FRAMES as usize, 960] {
            for _ in 0..frames / 960 {
                lock(&fifo).push(&vec![0.5; 1_920 * 2], 2);
                while lock(&fifo).queued_frames() >= 960 {
                    read(&fifo, &stats, 960, 2);
                }
            }
        }
        read(&fifo, &stats, 960, 2);
        let short = lock(&fifo).target;
        assert!(short >= 1_920 + GROW_FRAMES, "a short gap still buys latency");
        // Playing again ends the dry run, so a later long gap can't take
        // back what the short one bought.
        lock(&fifo).push(&vec![0.5; 960 * 2], 2);
        read(&fifo, &stats, 960, 2);
        for _ in 0..20 {
            read(&fifo, &stats, 960, 2);
        }
        assert_eq!(lock(&fifo).target, short);
    }

    #[test]
    fn a_dropout_while_the_stream_starts_costs_no_latency() {
        let (fifo, stats) = fifo(2);
        lock(&fifo).push(&vec![0.5; TARGET_FRAMES * 2], 2);
        for _ in 0..TARGET_FRAMES / 96 {
            assert!(read(&fifo, &stats, 96, 2).iter().all(|&s| s == 0.5));
        }
        // The buffer ran dry seconds into the stream, while the Opus decoder
        // is still warming up: counted as a dropout, but it buys no latency
        // for the rest of the session.
        assert!(read(&fifo, &stats, 96, 2).iter().all(|&s| s == 0.0));
        assert_eq!(stats.underruns.load(Relaxed), 1);
        assert_eq!(lock(&fifo).target, TARGET_FRAMES);
    }

    #[test]
    fn the_target_covers_two_large_callbacks_up_to_the_cap() {
        let (fifo, stats) = fifo(2);
        read(&fifo, &stats, 960, 2);
        assert_eq!(lock(&fifo).target, 1920, "20 ms callbacks need 40 ms buffered");
        read(&fifo, &stats, 9_600, 2);
        assert_eq!(lock(&fifo).target, MAX_TARGET_FRAMES);
        assert_eq!(stats.underruns.load(Relaxed), 0, "priming is not an underrun");
        assert_eq!(stats.underrun_silence_frames.load(Relaxed), 0);
    }

    #[test]
    fn a_big_callback_restarts_on_its_own_block() {
        let (fifo, stats) = fifo(2);
        lock(&fifo).push(&vec![0.5; 1_920 * 2], 2);
        read(&fifo, &stats, 960, 2);
        read(&fifo, &stats, 960, 2);
        assert!(read(&fifo, &stats, 960, 2).iter().all(|&s| s == 0.0));
        assert_eq!(stats.underruns.load(Relaxed), 1);
        // 10 ms is less than one block of this output, so it waits for a
        // block: a restart that runs dry again is no shorter in the end.
        lock(&fifo).push(&vec![0.5; 480 * 2], 2);
        assert!(read(&fifo, &stats, 960, 2).iter().all(|&s| s == 0.0));
        lock(&fifo).push(&vec![0.5; 480 * 2], 2);
        assert!(read(&fifo, &stats, 960, 2).iter().all(|&s| s == 0.5));
    }

    #[test]
    fn the_end_of_a_stream_is_not_an_underrun() {
        let (fifo, stats) = fifo(1);
        lock(&fifo).push(&[0.5; TARGET_FRAMES], 1);
        // Two callbacks of a sane size, so the buffer is empty by the third.
        assert!(read(&fifo, &stats, TARGET_FRAMES / 2, 1).iter().all(|&s| s == 0.5));
        assert!(read(&fifo, &stats, TARGET_FRAMES / 2, 1).iter().all(|&s| s == 0.5));
        assert!(read(&fifo, &stats, TARGET_FRAMES / 2, 1).iter().all(|&s| s == 0.0));
        assert_eq!(stats.underruns.load(Relaxed), 1, "an empty buffer mid-stream is one");
        // The packets stopped and the output is closing: a closing output
        // keeps asking for frames for a moment.
        lock(&fifo).end();
        let grown = stats.target_frames.load(Relaxed);
        assert!(read(&fifo, &stats, TARGET_FRAMES / 2, 1).iter().all(|&s| s == 0.0));
        assert_eq!(
            stats.underruns.load(Relaxed),
            1,
            "the silence at the end is not a dropout"
        );
        assert_eq!(stats.ending_silence_frames.load(Relaxed), TARGET_FRAMES as u64 / 2);
        assert_eq!(
            stats.target_frames.load(Relaxed),
            grown,
            "there is no point in keeping more ahead when nothing more arrives"
        );
        // What is left when the packets stop still plays: the closing
        // callbacks do not wait for a buffer that can never fill again.
        lock(&fifo).push(&[0.25; 100], 1);
        assert!(read(&fifo, &stats, 100, 1).iter().all(|&s| s == 0.25));
    }

    #[test]
    fn a_gap_fades_out_then_in() {
        let (fifo, _) = fifo(1);
        let mut fifo = lock(&fifo);
        fifo.push(&[1.0; 240], 1);
        fifo.push_gap(240, 1);
        fifo.push(&[1.0; 240], 1);
        let s: Vec<f32> = fifo.samples.iter().copied().collect();
        assert_eq!(s[0], 1.0);
        assert!(s[239] < 0.05, "the audio before the gap fades out: {}", s[239]);
        assert!(s[240..480].iter().all(|&x| x == 0.0));
        assert!(s[480] < 0.05, "and the audio after it fades in: {}", s[480]);
        assert_eq!(s[480 + FADE_FRAMES], 1.0);
        // Back to back gaps fade once.
        fifo.push_gap(240, 1);
        fifo.push_gap(240, 1);
        assert!(fifo.fade_in);
    }

    #[test]
    fn a_short_buffer_is_copied_then_filled_with_silence() {
        // The batched copy must account for a dry callback exactly as the
        // sample-at-a-time path did: what is buffered plays, the rest is one
        // underrun and silence.
        let (fifo, stats) = fifo(2);
        lock(&fifo).push(&vec![0.5; TARGET_FRAMES * 2], 2);
        // One small callback first, so the buffer is started and the priming
        // floor is short enough to get past with what is left.
        assert!(read(&fifo, &stats, 480, 2).iter().all(|&s| s == 0.5));
        // Then a callback bigger than what is buffered: 960 frames play, the
        // remaining 240 are silence.
        let out = read(&fifo, &stats, 1_200, 2);
        assert!(out[..1_920].iter().all(|&s| s == 0.5));
        assert!(out[1_920..].iter().all(|&s| s == 0.0));
        assert_eq!(stats.underruns.load(Relaxed), 1);
        assert_eq!(stats.underrun_silence_frames.load(Relaxed), 240);
    }

    #[test]
    fn surround_fallback_preserves_centre_and_combines_surrounds() {
        let (fifo, stats) = fifo(8);
        let source = [0.0, 0.0, 1.0, 0.5, 0.1, 0.2, 0.3, 0.4];
        lock(&fifo).push(&source.repeat(TARGET_FRAMES), 8);
        let mut surround = [0.0; 6];
        fill(&fifo, &stats, &mut surround, 6, 6, |sample| sample, 0.0);
        assert_eq!(&surround[..4], &source[..4]);
        assert!((0.1..0.3).contains(&surround[4]));
        assert!((0.2..0.4).contains(&surround[5]));
        let mut stereo = [0.0; 2];
        fill(&fifo, &stats, &mut stereo, 2, 2, |sample| sample, 0.0);
        assert!(stereo[1] > stereo[0] && stereo[0] > 0.0);
        for channels in [6, 8] {
            let mut stereo = [0.0; 2];
            let mut full_scale = [0.0; MAX_CHANNELS];
            full_scale[..channels].fill(1.0);
            mix_frame(full_scale, channels, &mut stereo, &|sample| sample, 0.0);
            assert!(stereo.iter().all(|&sample| sample <= 1.0));
        }
    }
}
