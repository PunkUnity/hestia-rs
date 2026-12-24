//! Turns a second of stream statistics into a plain-language verdict: is
//! the stream healthy, and if not, is it the network, the decoder, the
//! presentation or the host? A session tracks consecutive throughput deficits
//! and quiet windows and checks the assembler's recovery state before scoring
//! competing causes. A healthy stream can still get fewer frames than it asked
//! for: that is stated as a fact about the host, not as a fault.

use std::collections::VecDeque;

/// A window needs this many frames before it is judged.
const MIN_FRAMES_TO_JUDGE: f64 = 10.0;
/// Drop percentage above which loss is a real problem.
const DROP_PERCENT_THRESHOLD: f64 = 2.0;
/// Share of decoded pictures the client may discard before it is the headline,
/// and how many per second that has to be: nearly every flagged second in the
/// reports of issue #216 had one picture (2%) discarded, while its start-up
/// trouble discarded 3 to 6 of 60.
const DISCARD_PERCENT_THRESHOLD: f64 = 5.0;
const MIN_DISCARDED_FPS: f64 = 2.5;
/// The host's frame rate is judged on the average of this many seconds in a
/// row with the picture in motion and nothing lost, most of them short: one
/// deep dip, such as a game giving way to a still picture, is not enough.
const HOST_RATE_SECONDS: usize = 5;
const HOST_RATE_SHORT_SECONDS: usize = 3;
/// Below this share of the requested rate the host sends fewer frames than
/// asked for; 59.x of 60 and fractional refresh rates stay well above.
const HOST_RATE_FRACTION: f64 = 0.9;
/// Bitrate that tells a game from a still picture, which Hermes repeats at a
/// fifth of the frame rate: 11-12 fps under 1.7 Mbps in the same reports,
/// menus up to about 10 Mbps, the game 35-68 Mbps. Slow streams use a quarter
/// of their target instead, but never less than the lower limit.
const MOVING_MBPS: std::ops::RangeInclusive<f64> = 2.0..=8.0;
const HIGH_RTT_MS: u32 = 250;
const SLOW_ARRIVAL_FRACTION: f64 = 0.8;
/// Host processing latency considered high.
const HOST_LATENCY_HIGH_MS: f64 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Bottleneck {
    #[default]
    None,
    Network,
    WaitingForIdr,
    NoVideo,
    Decode,
    Render,
    Host,
    /// The host sent fewer frames than asked for; not necessarily a fault.
    HostRate,
}

impl Bottleneck {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "ok",
            Self::WaitingForIdr => "waiting for IDR",
            Self::NoVideo => "no video arriving",
            Self::Network => "network",
            Self::Decode => "decode",
            Self::Render => "client frame drops",
            Self::Host => "host",
            Self::HostRate => "fewer frames from the host",
        }
    }
}

/// One second of measurements, as rates and per-frame averages.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Window {
    pub target_fps: u32,
    /// Complete frames forwarded to the decoder.
    pub received_fps: f64,
    pub decoded_fps: f64,
    /// Direct video lacked a stable Android surface during this window.
    pub decoder_paused: bool,
    pub skipped_waiting_idr_fps: f64,
    /// Average decode (+ conversion) time per decoded frame.
    pub decode_ms: f64,
    /// Frames lost on the network, as a share of all frames.
    pub network_drop_pct: f64,
    pub rtt_ms: u32,
    /// Decoded frames superseded by a newer one before release or draw.
    pub display_drop_pct: f64,
    /// Average host processing latency, when the host reports it.
    pub host_ms: Option<f64>,
    /// Video bitrate received; None when the codec spends as much on a still
    /// picture as on a moving one (PyroWave).
    pub mbps: Option<f64>,
    /// The rate the stream steers toward, when known.
    pub target_kbps: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Diagnosis {
    pub bottleneck: Bottleneck,
    /// One sentence for the user; empty while there is too little data.
    pub summary: &'static str,
    /// The number behind the verdict, e.g. "3.1% network drops".
    pub key_metric: String,
}

#[derive(Default)]
pub struct DiagnosisTracker {
    previous_deficit: bool,
    has_decoded_video: bool,
    previous_silence: bool,
    /// Assembled fps of the latest seconds the host's rate can be judged on.
    moving_fps: VecDeque<f64>,
}

impl DiagnosisTracker {
    pub fn sample(&mut self, w: &Window) -> Diagnosis {
        let deficit =
            !w.decoder_paused && w.received_fps >= MIN_FRAMES_TO_JUDGE && w.decoded_fps < w.received_fps * 0.95;
        let sustained = self.previous_deficit && deficit;
        self.previous_deficit = deficit;
        // Wait for playback and two quiet windows before flagging a freeze.
        let silent = !w.decoder_paused
            && self.has_decoded_video
            && w.received_fps == 0.0
            && w.skipped_waiting_idr_fps == 0.0
            && w.decoded_fps == 0.0;
        let sustained_silence = self.previous_silence && silent;
        self.previous_silence = silent;
        let host_rate = self.host_rate(w);
        self.has_decoded_video |= w.decoded_fps > 0.0;
        let verdict = classify(w, sustained, sustained_silence);
        // A real problem always goes first.
        match host_rate {
            Some(fps) if verdict.bottleneck == Bottleneck::None => Diagnosis {
                bottleneck: Bottleneck::HostRate,
                summary: "The host sent fewer frames than asked for. That is the game's own frame rate, or its capture or encoder.",
                key_metric: format!("{fps:.0} of {} fps", w.target_fps),
            },
            _ => verdict,
        }
    }

    /// The host's average frame rate, when it has been short of the requested
    /// one for a while and neither loss nor a still picture explains it.
    fn host_rate(&mut self, w: &Window) -> Option<f64> {
        let moving_mbps = w.target_kbps.map_or(*MOVING_MBPS.end(), |kbps| {
            (f64::from(kbps) / 4000.0).clamp(*MOVING_MBPS.start(), *MOVING_MBPS.end())
        });
        if !self.has_decoded_video
            || w.mbps.is_none_or(|mbps| mbps < moving_mbps)
            || w.network_drop_pct > 0.0
            || w.skipped_waiting_idr_fps > 0.0
            || w.rtt_ms >= HIGH_RTT_MS
        {
            self.moving_fps.clear();
            return None;
        }
        if self.moving_fps.len() == HOST_RATE_SECONDS {
            self.moving_fps.pop_front();
        }
        self.moving_fps.push_back(w.received_fps);
        let average = self.moving_fps.iter().sum::<f64>() / self.moving_fps.len() as f64;
        let short = f64::from(w.target_fps) * HOST_RATE_FRACTION;
        let short_seconds = self.moving_fps.iter().filter(|fps| **fps < short).count();
        (self.moving_fps.len() == HOST_RATE_SECONDS
            && short_seconds >= HOST_RATE_SHORT_SECONDS
            && average < short
            && w.received_fps < short)
            .then_some(average)
    }
}

pub fn diagnose(w: &Window) -> Diagnosis {
    DiagnosisTracker::default().sample(w)
}

fn classify(w: &Window, sustained_deficit: bool, sustained_silence: bool) -> Diagnosis {
    if w.skipped_waiting_idr_fps > 0.0 && w.received_fps < MIN_FRAMES_TO_JUDGE {
        return waiting_for_idr(w);
    }
    // Frames arrive but none come out: the decoder is failing, not slow.
    if !w.decoder_paused && w.decoded_fps < 0.5 && w.received_fps >= MIN_FRAMES_TO_JUDGE {
        return Diagnosis {
            bottleneck: Bottleneck::Decode,
            summary: "The video decoder isn't producing pictures. If this lasts, turn off Hardware decoding in the settings.",
            key_metric: format!("0 of {:.0} fps decoded", w.received_fps),
        };
    }
    let assembled_fps = w.received_fps + w.skipped_waiting_idr_fps;
    if w.rtt_ms >= HIGH_RTT_MS
        && w.network_drop_pct < DROP_PERCENT_THRESHOLD
        && assembled_fps < f64::from(w.target_fps) * SLOW_ARRIVAL_FRACTION
        && w.host_ms.unwrap_or(0.0) < HOST_LATENCY_HIGH_MS
    {
        return Diagnosis {
            bottleneck: Bottleneck::Network,
            summary: "Network latency is high while video arrivals have slowed.",
            key_metric: format!(
                "RTT {} ms, {assembled_fps:.0} of {} fps assembled",
                w.rtt_ms, w.target_fps
            ),
        };
    }
    if w.decoded_fps < MIN_FRAMES_TO_JUDGE
        && !sustained_deficit
        && !sustained_silence
        && w.network_drop_pct < DROP_PERCENT_THRESHOLD
    {
        return Diagnosis::default();
    }
    let budget_ms = 1000.0 / f64::from(if w.target_fps > 0 { w.target_fps } else { 60 });

    let network = w.network_drop_pct / DROP_PERCENT_THRESHOLD;
    let mut decode = 0.0_f64;
    // Decoded throughput short of what arrived is a strong decode signal.
    if sustained_deficit {
        decode = (w.decode_ms / budget_ms).max(1.5);
    }
    let render = if w.display_drop_pct * w.decoded_fps / 100.0 >= MIN_DISCARDED_FPS {
        w.display_drop_pct / DISCARD_PERCENT_THRESHOLD
    } else {
        0.0
    };
    let host = w.host_ms.unwrap_or(0.0) / HOST_LATENCY_HIGH_MS;

    let mut dominant = if sustained_silence {
        Bottleneck::NoVideo
    } else {
        Bottleneck::None
    };
    let mut best = 1.0;
    if network >= best {
        best = network;
        dominant = Bottleneck::Network;
    }
    for (score, cause) in [
        (
            (w.skipped_waiting_idr_fps * 100.0 / (w.received_fps + w.skipped_waiting_idr_fps).max(1.0))
                / DROP_PERCENT_THRESHOLD,
            Bottleneck::WaitingForIdr,
        ),
        (decode, Bottleneck::Decode),
        (render, Bottleneck::Render),
        (host, Bottleneck::Host),
    ] {
        if score > best {
            best = score;
            dominant = cause;
        }
    }

    match dominant {
        // HostRate is only decided once nothing else is wrong.
        Bottleneck::None | Bottleneck::HostRate => Diagnosis {
            bottleneck: dominant,
            summary: "Stream is healthy.",
            key_metric: String::new(),
        },
        Bottleneck::WaitingForIdr => waiting_for_idr(w),
        Bottleneck::NoVideo => Diagnosis {
            bottleneck: dominant,
            summary: "No video frames are arriving.",
            key_metric: "0 fps assembled or decoded".into(),
        },
        Bottleneck::Network => Diagnosis {
            bottleneck: dominant,
            summary: "The network is dropping frames. Lower the bitrate, or move closer to the access point / use a wired connection.",
            key_metric: format!("{:.1}% network drops", w.network_drop_pct),
        },
        Bottleneck::Decode => Diagnosis {
            bottleneck: dominant,
            summary: "The decoder is falling behind. Lower the resolution or frame rate.",
            key_metric: format!("decoding {:.0} of {:.0} fps", w.decoded_fps, w.received_fps),
        },
        Bottleneck::Render => Diagnosis {
            bottleneck: dominant,
            summary: "The client replaced decoded frames before presentation.",
            key_metric: format!("{:.1}% decoded frames replaced", w.display_drop_pct),
        },
        Bottleneck::Host => Diagnosis {
            bottleneck: dominant,
            summary: "The host is slow to produce frames. This is a server-side bottleneck, not this device.",
            key_metric: format!("host {:.1} ms/frame", w.host_ms.unwrap_or(0.0)),
        },
    }
}

fn waiting_for_idr(w: &Window) -> Diagnosis {
    Diagnosis {
        bottleneck: Bottleneck::WaitingForIdr,
        summary: "Video is waiting for a keyframe to resume.",
        key_metric: format!("{:.1} complete frames/s skipped", w.skipped_waiting_idr_fps),
    }
}

/// The last ~5 minutes of per-second verdicts.
#[derive(Debug, Clone)]
pub struct SpikeHistory {
    samples: VecDeque<Bottleneck>,
    capacity: usize,
}

impl Default for SpikeHistory {
    fn default() -> Self {
        Self::new(300)
    }
}

impl SpikeHistory {
    pub fn new(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity: capacity.max(1),
        }
    }

    /// A lower frame rate from the host is a state (a 30 fps game), not a
    /// spike.
    pub fn record(&mut self, b: Bottleneck) {
        let b = if b == Bottleneck::HostRate { Bottleneck::None } else { b };
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(b);
    }

    pub fn spikes(&self) -> usize {
        self.samples.iter().filter(|b| **b != Bottleneck::None).count()
    }

    /// "3 spikes in the last ~5 min (mostly network)", or None when clean.
    pub fn summarize(&self) -> Option<String> {
        let spikes = self.spikes();
        if spikes == 0 {
            return None;
        }
        let causes = [
            Bottleneck::WaitingForIdr,
            Bottleneck::Network,
            Bottleneck::NoVideo,
            Bottleneck::Decode,
            Bottleneck::Render,
            Bottleneck::Host,
        ];
        let count = |c: Bottleneck| self.samples.iter().filter(|b| **b == c).count();
        let top = causes
            .iter()
            .copied()
            .max_by_key(|c| count(*c))
            .unwrap_or(Bottleneck::Network);
        let minutes = self.samples.len().div_ceil(60);
        Some(format!(
            "{spikes} spike{} in the last ~{minutes} min (mostly {})",
            if spikes == 1 { "" } else { "s" },
            top.label()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy() -> Window {
        Window {
            target_fps: 60,
            received_fps: 60.0,
            decoded_fps: 60.0,
            decoder_paused: false,
            decode_ms: 3.0,
            skipped_waiting_idr_fps: 0.0,
            network_drop_pct: 0.0,
            rtt_ms: 0,
            display_drop_pct: 0.0,
            host_ms: Some(4.0),
            mbps: Some(50.0),
            target_kbps: Some(75_000),
        }
    }

    #[test]
    fn healthy_and_too_little_data() {
        assert_eq!(diagnose(&healthy()).bottleneck, Bottleneck::None);
        assert_eq!(diagnose(&healthy()).summary, "Stream is healthy.");
        let starting = Window {
            decoded_fps: 4.0,
            ..healthy()
        };
        assert_eq!(diagnose(&starting), Diagnosis::default());
        let nothing_arrives = Window {
            received_fps: 0.0,
            decoded_fps: 0.0,
            ..healthy()
        };
        assert_eq!(diagnose(&nothing_arrives), Diagnosis::default());
    }

    #[test]
    fn flags_silence_only_after_playback_and_consecutive_quiet_windows() {
        let quiet = Window {
            target_fps: 60,
            rtt_ms: 21,
            ..Window::default()
        };
        let mut tracker = DiagnosisTracker::default();
        assert_eq!(tracker.sample(&quiet), Diagnosis::default());
        assert_eq!(tracker.sample(&quiet), Diagnosis::default());
        assert_eq!(tracker.sample(&healthy()).bottleneck, Bottleneck::None);
        assert_eq!(tracker.sample(&quiet), Diagnosis::default());
        assert_eq!(tracker.sample(&quiet).bottleneck, Bottleneck::NoVideo);
        assert_eq!(tracker.sample(&healthy()).bottleneck, Bottleneck::None);
        assert_eq!(tracker.sample(&quiet), Diagnosis::default());
    }

    #[test]
    fn network_and_keyframe_evidence_take_precedence_over_silence() {
        let quiet = Window {
            target_fps: 60,
            ..Window::default()
        };
        let mut tracker = DiagnosisTracker::default();
        tracker.sample(&healthy());
        tracker.sample(&quiet);
        for network in [
            Window { rtt_ms: 350, ..quiet },
            Window {
                network_drop_pct: 100.0,
                ..quiet
            },
        ] {
            assert_eq!(tracker.sample(&network).bottleneck, Bottleneck::Network);
        }
        let waiting = Window {
            skipped_waiting_idr_fps: 5.0,
            ..quiet
        };
        assert_eq!(tracker.sample(&waiting).bottleneck, Bottleneck::WaitingForIdr);
        assert_eq!(tracker.sample(&quiet), Diagnosis::default());
    }

    #[test]
    fn a_decoder_making_no_pictures_is_called_out() {
        let d = diagnose(&Window {
            received_fps: 38.0,
            decoded_fps: 0.0,
            decode_ms: 0.0,
            ..healthy()
        });
        assert_eq!(d.bottleneck, Bottleneck::Decode);
        assert_eq!(d.key_metric, "0 of 38 fps decoded");
        assert!(d.summary.contains("Hardware decoding"));
    }

    #[test]
    fn surface_loss_skips_decoder_verdicts_but_preserves_transport_evidence() {
        let paused = Window {
            received_fps: 11.0,
            decoded_fps: 0.0,
            decoder_paused: true,
            ..healthy()
        };
        let mut tracker = DiagnosisTracker::default();
        tracker.sample(&healthy());
        assert_eq!(tracker.sample(&paused), Diagnosis::default());
        assert_eq!(tracker.sample(&paused), Diagnosis::default());
        let quiet = Window {
            received_fps: 0.0,
            ..paused
        };
        assert_eq!(tracker.sample(&quiet), Diagnosis::default());
        assert_eq!(tracker.sample(&quiet), Diagnosis::default());
        let lost = Window {
            network_drop_pct: 8.0,
            ..paused
        };
        assert_eq!(tracker.sample(&lost).bottleneck, Bottleneck::Network);
        let waiting = Window {
            skipped_waiting_idr_fps: 12.0,
            ..quiet
        };
        assert_eq!(tracker.sample(&waiting).bottleneck, Bottleneck::WaitingForIdr);
        let active = Window {
            decoder_paused: false,
            ..paused
        };
        assert_eq!(tracker.sample(&active).bottleneck, Bottleneck::Decode);
    }

    #[test]
    fn classifies_each_cause() {
        let net = diagnose(&Window {
            network_drop_pct: 5.0,
            ..healthy()
        });
        assert_eq!(net.bottleneck, Bottleneck::Network);
        assert_eq!(net.key_metric, "5.0% network drops");

        let mut tracker = DiagnosisTracker::default();
        let steady = Window {
            decode_ms: 14.0,
            ..healthy()
        };
        assert_eq!(tracker.sample(&steady).bottleneck, Bottleneck::None);
        let behind = Window {
            decoded_fps: 45.0,
            ..steady
        };
        assert_eq!(tracker.sample(&behind).bottleneck, Bottleneck::None);
        assert_eq!(tracker.sample(&behind).bottleneck, Bottleneck::Decode);
        assert_eq!(tracker.sample(&steady).bottleneck, Bottleneck::None);
        let stalled = Window {
            received_fps: 0.0,
            decoded_fps: 0.0,
            skipped_waiting_idr_fps: 60.0,
            ..steady
        };
        assert_eq!(tracker.sample(&stalled).bottleneck, Bottleneck::WaitingForIdr);

        let display = diagnose(&Window {
            display_drop_pct: 8.0,
            ..healthy()
        });
        assert_eq!(display.bottleneck, Bottleneck::Render);

        let host = diagnose(&Window {
            host_ms: Some(45.0),
            ..healthy()
        });
        assert_eq!(host.bottleneck, Bottleneck::Host);
        assert_eq!(host.key_metric, "host 45.0 ms/frame");
    }

    #[test]
    fn worst_cause_wins() {
        let both = diagnose(&Window {
            network_drop_pct: 3.0, // 1.5
            display_drop_pct: 9.0, // 4.5
            ..healthy()
        });
        assert_eq!(both.bottleneck, Bottleneck::Render);
    }

    #[test]
    fn high_rtt_and_slow_arrivals_are_reported_even_with_client_drops() {
        let run = Window {
            target_fps: 30,
            received_fps: 9.0,
            decoded_fps: 9.0,
            rtt_ms: 1859,
            display_drop_pct: 11.0,
            ..healthy()
        };
        let verdict = diagnose(&run);
        assert_eq!(verdict.bottleneck, Bottleneck::Network);
        assert_eq!(verdict.key_metric, "RTT 1859 ms, 9 of 30 fps assembled");

        let full_rate = Window {
            received_fps: 30.0,
            decoded_fps: 30.0,
            ..run
        };
        assert_eq!(diagnose(&full_rate).bottleneck, Bottleneck::Render);
        let waiting = Window {
            received_fps: 0.0,
            decoded_fps: 0.0,
            skipped_waiting_idr_fps: 9.0,
            ..run
        };
        assert_eq!(diagnose(&waiting).bottleneck, Bottleneck::WaitingForIdr);
    }

    #[test]
    fn one_discarded_picture_is_not_a_verdict_but_many_are_at_once() {
        for (fps, discarded, verdict) in [
            (60.0, 1.0, Bottleneck::None),
            (44.0, 1.0, Bottleneck::None),
            (11.0, 1.0, Bottleneck::None),
            (30.0, 2.0, Bottleneck::None),
            (120.0, 5.0, Bottleneck::None),
            (30.0, 3.0, Bottleneck::Render),
            (60.0, 4.0, Bottleneck::Render),
            (120.0, 12.0, Bottleneck::Render),
        ] {
            let w = Window {
                received_fps: fps,
                decoded_fps: fps,
                display_drop_pct: discarded * 100.0 / fps,
                ..healthy()
            };
            assert_eq!(diagnose(&w).bottleneck, verdict, "{discarded} of {fps}");
        }
    }

    /// The verdicts of `seconds` equal seconds after one with full playback.
    fn repeat(w: Window, seconds: usize) -> Vec<Bottleneck> {
        let mut tracker = DiagnosisTracker::default();
        tracker.sample(&healthy());
        (0..seconds).map(|_| tracker.sample(&w).bottleneck).collect()
    }

    #[test]
    fn a_host_sending_fewer_frames_is_stated_after_some_seconds() {
        let at = |target_fps, fps| Window {
            target_fps,
            received_fps: fps,
            decoded_fps: fps,
            ..healthy()
        };
        let mut tracker = DiagnosisTracker::default();
        let verdicts: Vec<_> = (0..7).map(|_| tracker.sample(&at(60, 48.0))).collect();
        assert!(verdicts[..5].iter().all(|v| v.bottleneck == Bottleneck::None));
        assert_eq!(verdicts[5].bottleneck, Bottleneck::HostRate);
        assert_eq!(verdicts[5].key_metric, "48 of 60 fps");
        // One second back at full rate isn't blamed.
        assert_eq!(tracker.sample(&at(60, 60.0)).bottleneck, Bottleneck::None);

        for short in [at(60, 30.0), at(120, 90.0), at(120, 60.0), at(144, 100.0)] {
            assert_eq!(repeat(short, 9)[8], Bottleneck::HostRate, "{short:?}");
        }
        for fine in [at(60, 59.9), at(60, 58.0), at(120, 119.88), at(120, 116.0), at(0, 60.0)] {
            assert_eq!(repeat(fine, 9), [Bottleneck::None; 9], "{fine:?}");
        }

        // One or two deep dips after full rate aren't a lower frame rate.
        for (target, dip) in [(60, 29.0), (60, 12.0), (120, 58.0)] {
            let mut tracker = DiagnosisTracker::default();
            for _ in 0..10 {
                tracker.sample(&at(target, f64::from(target)));
            }
            for expected in [Bottleneck::None, Bottleneck::None, Bottleneck::HostRate] {
                assert_eq!(
                    tracker.sample(&at(target, dip)).bottleneck,
                    expected,
                    "{dip} of {target}"
                );
            }
        }
    }

    #[test]
    fn still_pictures_and_loss_say_nothing_about_the_host_rate() {
        let short = Window {
            received_fps: 40.0,
            decoded_fps: 40.0,
            ..healthy()
        };
        let still = Window {
            received_fps: 12.0,
            decoded_fps: 12.0,
            mbps: Some(1.5),
            ..healthy()
        };
        let still_on_a_slow_stream = Window {
            target_kbps: Some(5_000),
            ..still
        };
        let still_at_120 = Window {
            target_fps: 120,
            received_fps: 24.0,
            decoded_fps: 24.0,
            mbps: Some(3.0),
            ..still
        };
        let unknown_motion = Window { mbps: None, ..short };
        let small_loss = Window {
            network_drop_pct: 1.0,
            ..short
        };
        for w in [still, still_on_a_slow_stream, still_at_120, unknown_motion, small_loss] {
            assert_eq!(repeat(w, 9), [Bottleneck::None; 9], "{w:?}");
        }
        let waiting = Window {
            skipped_waiting_idr_fps: 20.0,
            ..short
        };
        assert!(!repeat(waiting, 9).contains(&Bottleneck::HostRate));
        // A game on a slow stream still counts.
        let slow_stream = Window {
            mbps: Some(4.0),
            target_kbps: Some(5_000),
            ..short
        };
        assert_eq!(repeat(slow_stream, 9)[8], Bottleneck::HostRate);
        // Client trouble keeps the headline.
        let dropping = Window {
            display_drop_pct: 10.0,
            ..short
        };
        assert_eq!(repeat(dropping, 9), [Bottleneck::Render; 9]);
    }

    /// Seconds of each verdict for a per-second table taken from a report.
    fn replay(table: &str) -> Vec<(u32, Bottleneck)> {
        let mut tracker = DiagnosisTracker::default();
        table
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| {
                let v: Vec<f64> = line.split_whitespace().map(|v| v.parse().unwrap()).collect();
                let [at, forwarded, assembled, mbps, rtt, decoded, decode_ms, discarded, host] = v[..] else {
                    panic!("{line}")
                };
                let window = Window {
                    target_fps: 60,
                    received_fps: forwarded,
                    decoded_fps: decoded,
                    decoder_paused: false,
                    skipped_waiting_idr_fps: assembled - forwarded,
                    decode_ms,
                    network_drop_pct: 0.0,
                    rtt_ms: rtt as u32,
                    display_drop_pct: if decoded > 0.0 {
                        discarded * 100.0 / decoded
                    } else {
                        0.0
                    },
                    host_ms: (host > 0.0).then_some(host),
                    mbps: Some(mbps),
                    target_kbps: Some(75_000),
                };
                (at as u32, tracker.sample(&window).bottleneck)
            })
            .collect()
    }

    #[test]
    fn issue_216_reports_point_at_the_host() {
        let seconds = |rows: &[(u32, Bottleneck)], b| -> Vec<u32> {
            rows.iter().filter(|(_, v)| *v == b).map(|(at, _)| *at).collect()
        };
        // 12 of these seconds were called client frame drops, and nothing
        // was said of the host's 42 to 56 fps.
        let first = replay(include_str!("../testdata/issue-216-a.txt"));
        assert!(seconds(&first, Bottleneck::Render).is_empty());
        let host = seconds(&first, Bottleneck::HostRate);
        assert_eq!(host.len(), 91);
        // Not the menus and still pictures before and after the game.
        assert!(host.iter().all(|at| (153..=277).contains(at)), "{host:?}");

        // The client did discard pictures at first: 3 to 6 a second.
        let second = replay(include_str!("../testdata/issue-216-b.txt"));
        assert_eq!(seconds(&second, Bottleneck::Render), [17, 36, 37, 38, 39, 47, 48]);
        let host = seconds(&second, Bottleneck::HostRate);
        assert_eq!(host.len(), 52);
        assert!(host.iter().all(|at| (41..=106).contains(at)), "{host:?}");
    }

    #[test]
    fn spike_history() {
        let mut h = SpikeHistory::new(5);
        assert_eq!(h.summarize(), None);
        for b in [
            Bottleneck::None,
            Bottleneck::Network,
            Bottleneck::Network,
            Bottleneck::Decode,
        ] {
            h.record(b);
        }
        assert_eq!(
            h.summarize().as_deref(),
            Some("3 spikes in the last ~1 min (mostly network)")
        );
        for _ in 0..5 {
            h.record(Bottleneck::None);
        }
        assert_eq!(h.summarize(), None, "old spikes roll out of the window");
        h.record(Bottleneck::NoVideo);
        assert_eq!(
            h.summarize().as_deref(),
            Some("1 spike in the last ~1 min (mostly no video arriving)")
        );
        h.record(Bottleneck::HostRate);
        assert_eq!(h.spikes(), 1);
    }
}
