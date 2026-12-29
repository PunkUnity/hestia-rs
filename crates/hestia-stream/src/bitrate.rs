//! Adaptive bitrate policy and controller.
//!
//! When the stream settings ask for the adaptive bitrate (bitrate_kbps == 0),
//! the session starts at a format-appropriate rate and steers it from the
//! link signals the client already measures: the control round trip and the
//! post-FEC frame loss tally. The host applies a recommendation by rebuilding
//! the encoder (a keyframe follows); see the PT_BITRATE control message.
//!
//! The policy is deliberately conservative, and the 2.4 GHz Wi-Fi run of
//! 2026-12-21 is why:
//!
//! - Bursty loss is absorbed by FEC and keyframe recovery, so a lost frame on
//!   its own never changes the rate. Only loss that persists for many seconds
//!   straight, or loss that arrives with a rising round trip, counts. A second
//!   in which packets arrive but no frame can be shown is a second of loss; a
//!   second without any packet is not judged at all.
//! - A single round-trip spike is noise; the rate moves only when the delay
//!   stays above the session's own baseline for consecutive ticks. The
//!   baseline falls to a clearly lower round trip at once, so a session that
//!   starts on a congested link does not take the congestion for normal.
//! - Going down is fast (×0.7), going up is slow (×1.1 per clean window) with
//!   a cooldown after every change, so a contested link is not sawed up and
//!   down.
//! - Every change costs a keyframe and an encoder restart on the host, so a
//!   rate that failed is not tried again right away. The rate climbs to one
//!   step below it and waits there, 30 seconds at first and twice as long each
//!   time the next try fails too, up to four minutes. If the step below fails
//!   as well, the rate goes one step lower and the wait stays as long as it
//!   was. A link that got better is still used in the end, and a one-off dip
//!   costs only the short wait.
//!
//! PyroWave has no band here yet: it is intra-only, its bit costs are nothing
//! like the inter-frame codecs', and guessing a ceiling for it would be worse
//! than not adapting. An adaptive session that negotiates PyroWave stays on
//! the host's own default rate (the client requests 0, which the host reads as
//! "use your configured bitrate") and does not steer.

use crate::sink::{VideoCodec, VideoFormat};

/// Bits per pixel per frame band for game streaming: high-motion content that
/// refreshes whole screens, which needs more than video-conference numbers.
/// `start` is where an adaptive session begins, `ceiling` the most the codec
/// can meaningfully use, `floor` the least that stays watchable.
struct BppBand {
    start: f64,
    ceiling: f64,
    floor: f64,
}

fn band(codec: VideoCodec) -> Option<BppBand> {
    Some(match codec {
        VideoCodec::H264 => BppBand {
            start: 0.11,
            ceiling: 0.12,
            floor: 0.05,
        },
        VideoCodec::Hevc => BppBand {
            start: 0.07,
            ceiling: 0.08,
            floor: 0.03,
        },
        VideoCodec::Av1 => BppBand {
            start: 0.06,
            ceiling: 0.07,
            floor: 0.025,
        },
        // Intra-only; no measured band yet (see the module docs).
        VideoCodec::PyroWave => return None,
    })
}

/// The adaptive rate range for one negotiated format, in kbps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoBand {
    pub start_kbps: u32,
    pub ceiling_kbps: u32,
    pub floor_kbps: u32,
}

/// 10-bit content carries more noise and detail to hold together; 4:4:4 keeps
/// full chroma resolution. Both earn a modest bump of the start and ceiling;
/// the floor stays put, because a degraded link degrades all the way down.
const TEN_BIT_BUMP: f64 = 1.15;
const YUV444_BUMP: f64 = 1.10;

fn round_to_kbps(value: f64) -> u32 {
    // Nearest 100 kbps: the rate is a steering target, not a precision number.
    ((value / 100.0).round() * 100.0) as u32
}

/// The adaptive range for `format` at `width`×`height`@`fps`, or `None` for a
/// codec without a band (PyroWave) or geometry that cannot produce one.
pub fn auto_band(format: &VideoFormat, width: u32, height: u32, fps: u32) -> Option<AutoBand> {
    let band = band(format.codec)?;
    let pixels_per_second = f64::from(width) * f64::from(height) * f64::from(fps);
    if pixels_per_second <= 0.0 {
        return None;
    }
    let bump = if format.ten_bit { TEN_BIT_BUMP } else { 1.0 } * if format.yuv444 { YUV444_BUMP } else { 1.0 };

    let kbps = |bpp: f64| round_to_kbps(pixels_per_second * bpp * bump / 1000.0);
    Some(AutoBand {
        start_kbps: kbps(band.start),
        ceiling_kbps: kbps(band.ceiling),
        // The floor is not bumped: degradation should degrade all the way.
        floor_kbps: round_to_kbps(pixels_per_second * band.floor / 1000.0),
    })
}

/// The rate an adaptive session asks the host for at launch. Zero means
/// "host default": the host reads a zero configured bitrate as its own
/// setting, which is the right answer for a codec without a band.
pub fn auto_start(format: &VideoFormat, width: u32, height: u32, fps: u32) -> u32 {
    auto_band(format, width, height, fps).map_or(0, |band| band.start_kbps)
}

/// [`auto_start`] with the metered-network cap applied: the band's start,
/// pulled down to the cap (zero means no cap) but never below the band's
/// floor — a capped session still starts watchable. The controller's
/// starting rate must come from here too, so the first recommendation
/// continues from what the host was asked for.
pub fn auto_start_capped(format: &VideoFormat, width: u32, height: u32, fps: u32, metered_cap_kbps: u32) -> u32 {
    let band = match auto_band(format, width, height, fps) {
        Some(band) => band,
        None => return 0,
    };
    if metered_cap_kbps == 0 {
        return band.start_kbps;
    }
    metered_cap_kbps.min(band.start_kbps).max(band.floor_kbps)
}

/// One per-second measurement handed to the controller.
#[derive(Debug, Clone, Copy, Default)]
pub struct BitrateSample {
    /// Control-stream round trip in milliseconds.
    pub rtt_ms: u32,
    /// Its variance, in milliseconds. Carried for the report; the v1
    /// triggers lean on the round trip level and its persistence.
    pub rtt_variance_ms: u32,
    /// Frames lost during assembly since the last tick.
    pub lost_frames_delta: u64,
    /// FEC-recovered packets since the last tick.
    pub recovered_packets_delta: u64,
}

impl BitrateSample {
    /// Judges the second this sample is from by what arrived in it, given how
    /// many frames could be shown and how many video packets came in.
    ///
    /// Without a single packet the second says nothing about the link: the
    /// host paused, has no new picture, restarts its encoder, or the network
    /// is gone. The controller must not see it, so this returns `None`. When
    /// packets came in but no frame could be shown, the picture is frozen,
    /// and that counts as loss even if no frame was given up on yet.
    pub fn for_second(mut self, frames_delta: u64, packets_delta: u64) -> Option<Self> {
        if frames_delta == 0 {
            if packets_delta == 0 {
                return None;
            }
            self.lost_frames_delta = self.lost_frames_delta.max(1);
        }
        Some(self)
    }
}

/// Why the rate moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdaptationTrigger {
    /// The round trip stayed above the session baseline for two ticks.
    RttSustained,
    /// The round trip was elevated while frames were also being lost.
    RttWithLoss,
    /// Frames were lost for eight consecutive ticks with no delay relief.
    LossSustained,
    /// Five clean ticks: the link can carry more.
    CleanWindow,
}

impl AdaptationTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RttSustained => "rtt sustained",
            Self::RttWithLoss => "rtt with loss",
            Self::LossSustained => "loss sustained",
            Self::CleanWindow => "clean window",
        }
    }
}

/// A rate change the controller decided on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Adaptation {
    pub from_kbps: u32,
    pub to_kbps: u32,
    pub trigger: AdaptationTrigger,
    /// The round trip that justified it, for the report.
    pub rtt_ms: u32,
}

/// Down is fast, up is slow: a contested link should not be sawed.
const DOWN_FACTOR: f64 = 0.7;
const UP_FACTOR: f64 = 1.10;
/// Consecutive clean ticks before the rate may grow.
const CLEAN_TICKS: u64 = 5;
/// Minimum ticks between any two changes, in either direction.
const MIN_CHANGE_TICKS: u64 = 5;
/// Consecutive elevated-round-trip ticks before the rate may shrink.
const RTT_TICKS: u64 = 2;
/// Consecutive loss ticks that, together with one elevated tick, suffice.
const LOSS_WITH_RTT_TICKS: u64 = 3;
/// Consecutive loss ticks that suffice on their own. Eight seconds of
/// continuous frame loss is no longer a burst FEC and keyframes absorb.
const LOSS_SUSTAINED_TICKS: u64 = 8;
/// Round trip above this fraction of the baseline (and this many ms above it)
/// counts as elevated. The absolute term keeps a 1 ms LAN baseline from
/// tripping on jitter; the multiplier follows a cellular baseline up.
const RTT_BASELINE_FACTOR: f64 = 2.5;
const RTT_BASELINE_MARGIN_MS: f64 = 15.0;
/// The baseline only tracks samples at or below this multiple of itself, so a
/// sustained mild worsening cannot drag "normal" up toward itself and hide
/// the congestion that follows.
const BASELINE_TRACK_FACTOR: f64 = 1.25;
/// Ticks the rate stays below one that failed. Trying it again too early
/// doubles the wait, up to the maximum.
const HOLD_TICKS: u64 = 30;
const MAX_HOLD_TICKS: u64 = 240;
/// A rate that lasted this many ticks without loss was not too high for the
/// link. When frames are lost later while the round trip stays normal,
/// something else happened, such as interference.
const STEADY_TICKS: u64 = 10;
/// Ticks at the lowest rate with a high round trip and no loss, after which
/// the round trip counts as normal, up to a limit: above it, a full queue
/// somewhere is far more likely than a longer path.
const FLOOR_TICKS: u64 = 10;
const LONGEST_PATH_RTT_MS: f64 = 200.0;

/// Steers the adaptive bitrate from per-second link measurements.
///
/// `new` returns `None` for a format without a band (PyroWave) or impossible
/// geometry; the session then leaves the rate alone entirely.
pub struct BitrateController {
    current_kbps: u32,
    floor_kbps: u32,
    ceiling_kbps: u32,
    /// Exponential moving average of the round trip over clean ticks. It is
    /// the session's own notion of "normal", so a cellular baseline of 60 ms
    /// is not congestion and a 5 ms LAN baseline trippling is.
    baseline_rtt: f64,
    /// The rate the link last failed to carry. Until `retry_tick` the rate
    /// only climbs to one step below it.
    failed_kbps: u32,
    retry_tick: u64,
    /// How long the current or last wait is.
    hold_ticks: u64,
    rtt_streak: u64,
    loss_streak: u64,
    clean_streak: u64,
    /// Ticks at the floor with a high round trip and no loss, and the lowest
    /// round trip in them.
    floor_streak: u64,
    floor_rtt: f64,
    last_change_tick: u64,
    tick: u64,
}

impl BitrateController {
    pub fn new(format: &VideoFormat, width: u32, height: u32, fps: u32, metered_cap_kbps: u32) -> Option<Self> {
        let band = auto_band(format, width, height, fps)?;
        // The metered cap (zero = no cap) pulls the start and the ceiling down
        // together, so a capped session never steers above what the network
        // policy allows. The floor always wins: an inverted range would panic
        // the clamps in tick(), and a degraded link degrades all the way down.
        let ceiling_kbps = if metered_cap_kbps > 0 {
            metered_cap_kbps.min(band.ceiling_kbps).max(band.floor_kbps)
        } else {
            band.ceiling_kbps
        };
        Some(Self {
            current_kbps: auto_start_capped(format, width, height, fps, metered_cap_kbps),
            floor_kbps: band.floor_kbps,
            ceiling_kbps,
            baseline_rtt: 0.0,
            failed_kbps: 0,
            retry_tick: 0,
            hold_ticks: 0,
            rtt_streak: 0,
            loss_streak: 0,
            clean_streak: 0,
            floor_streak: 0,
            floor_rtt: 0.0,
            last_change_tick: 0,
            tick: 0,
        })
    }

    pub fn current_kbps(&self) -> u32 {
        self.current_kbps
    }

    /// The highest rate a step below the one that failed.
    fn below_failed_kbps(&self) -> u32 {
        round_to_kbps(f64::from(self.failed_kbps) / UP_FACTOR)
    }

    /// Remembers that the link did not carry the current rate.
    fn note_failure(&mut self) {
        let recent = self.tick < self.retry_tick + self.hold_ticks;
        let limit_kbps = self.below_failed_kbps();
        // A rate above the limit is a second try of the one that failed, and
        // it failed again. When the limit itself fails, it was still a step
        // too high, and the wait stays as long as it was. Anything else is
        // news about the link and starts over with a short wait.
        self.hold_ticks = if recent && self.current_kbps > limit_kbps {
            (self.hold_ticks * 2).min(MAX_HOLD_TICKS)
        } else if recent && self.current_kbps == limit_kbps {
            self.hold_ticks
        } else {
            HOLD_TICKS
        };
        // Interference that comes and goes must not lower the limit a step
        // each time. It shows as loss only: a round trip that rises late is
        // a queue that filled slowly, because the rate is a little too high.
        let steady = self.loss_streak >= LOSS_SUSTAINED_TICKS
            && self.tick - self.last_change_tick >= STEADY_TICKS + self.loss_streak;
        self.failed_kbps = if recent && steady {
            self.failed_kbps.max(self.current_kbps)
        } else {
            self.current_kbps
        };
        self.retry_tick = self.tick + self.hold_ticks;
    }

    /// Feed one second of measurements. Returns the change to apply, if any.
    pub fn tick(&mut self, sample: &BitrateSample) -> Option<Adaptation> {
        self.tick += 1;

        // The first tick only seeds the baseline: there is nothing to compare
        // a round trip against yet.
        if self.baseline_rtt == 0.0 {
            self.baseline_rtt = f64::from(sample.rtt_ms);
            return None;
        }

        let baseline = self.baseline_rtt;
        let threshold = (baseline * RTT_BASELINE_FACTOR).max(baseline + RTT_BASELINE_MARGIN_MS);
        let rtt_elevated = f64::from(sample.rtt_ms) > threshold;

        self.rtt_streak = if rtt_elevated { self.rtt_streak + 1 } else { 0 };
        self.loss_streak = if sample.lost_frames_delta > 0 {
            self.loss_streak + 1
        } else {
            0
        };

        // The baseline follows only samples at or below the tracking multiple
        // of itself, and slowly, so a long congestion episode does not drag
        // "normal" up toward itself. A clearly lower sample is taken over at
        // once: the link was never as slow as the baseline said, so the
        // session must have started on a congested link.
        let rtt = f64::from(sample.rtt_ms);
        if rtt * BASELINE_TRACK_FACTOR < baseline {
            self.baseline_rtt = rtt;
        } else if rtt < baseline * BASELINE_TRACK_FACTOR {
            self.baseline_rtt = 0.9 * baseline + 0.1 * rtt;
        }

        // At the lowest rate a queue of our own has long drained. A round trip
        // that stays high without loss then belongs to the path: the device
        // moved to another access point, or a VPN came up. Without this the
        // rate would stay at the floor for the rest of the stream.
        if rtt_elevated && self.loss_streak == 0 && self.current_kbps <= self.floor_kbps {
            self.floor_streak += 1;
            self.floor_rtt = if self.floor_streak == 1 {
                rtt
            } else {
                self.floor_rtt.min(rtt)
            };
            if self.floor_streak >= FLOOR_TICKS && self.floor_rtt <= LONGEST_PATH_RTT_MS {
                self.baseline_rtt = self.floor_rtt;
                // The rates given up on the way down didn't fail either.
                self.retry_tick = 0;
                self.hold_ticks = 0;
                self.rtt_streak = 0;
                self.clean_streak = 0;
                self.floor_streak = 0;
                return None;
            }
        } else {
            self.floor_streak = 0;
        }

        // No prior change yet: the first adaptation is never in cooldown.
        let cooldown_ok = self.last_change_tick == 0 || self.tick - self.last_change_tick >= MIN_CHANGE_TICKS;
        let adaptation = if self.rtt_streak >= RTT_TICKS
            || (self.rtt_streak >= 1 && self.loss_streak >= LOSS_WITH_RTT_TICKS)
            || self.loss_streak >= LOSS_SUSTAINED_TICKS
        {
            self.clean_streak = 0;
            if !cooldown_ok {
                return None;
            }
            let target = (f64::from(self.current_kbps) * DOWN_FACTOR).max(f64::from(self.floor_kbps));
            let to_kbps = round_to_kbps(target).clamp(self.floor_kbps, self.ceiling_kbps);
            if to_kbps >= self.current_kbps {
                // Already at the floor; congestion continues but nothing can move.
                return None;
            }
            self.note_failure();
            let trigger = if self.rtt_streak >= 1 && self.loss_streak >= LOSS_WITH_RTT_TICKS {
                AdaptationTrigger::RttWithLoss
            } else if self.loss_streak >= LOSS_SUSTAINED_TICKS && self.rtt_streak == 0 {
                AdaptationTrigger::LossSustained
            } else {
                AdaptationTrigger::RttSustained
            };
            Some(Adaptation {
                from_kbps: self.current_kbps,
                to_kbps,
                trigger,
                rtt_ms: sample.rtt_ms,
            })
        } else if !rtt_elevated && self.loss_streak == 0 {
            self.clean_streak += 1;
            if self.clean_streak < CLEAN_TICKS || !cooldown_ok || self.current_kbps >= self.ceiling_kbps {
                return None;
            }
            let limit_kbps = if self.tick < self.retry_tick {
                self.below_failed_kbps().clamp(self.floor_kbps, self.ceiling_kbps)
            } else {
                self.ceiling_kbps
            };
            let target = f64::from(self.current_kbps) * UP_FACTOR;
            let to_kbps = round_to_kbps(target).clamp(self.floor_kbps, limit_kbps);
            if to_kbps <= self.current_kbps {
                return None;
            }
            Some(Adaptation {
                from_kbps: self.current_kbps,
                to_kbps,
                trigger: AdaptationTrigger::CleanWindow,
                rtt_ms: sample.rtt_ms,
            })
        } else {
            self.clean_streak = 0;
            None
        };

        if let Some(change) = &adaptation {
            self.current_kbps = change.to_kbps;
            self.last_change_tick = self.tick;
            self.rtt_streak = 0;
            self.loss_streak = 0;
            self.clean_streak = 0;
        }
        adaptation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(codec: VideoCodec) -> VideoFormat {
        VideoFormat {
            codec,
            ten_bit: false,
            yuv444: false,
        }
    }

    fn controller(codec: VideoCodec, width: u32, height: u32, fps: u32) -> BitrateController {
        BitrateController::new(&format(codec), width, height, fps, 0).expect("band exists")
    }

    fn controller_capped(codec: VideoCodec, width: u32, height: u32, fps: u32, cap_kbps: u32) -> BitrateController {
        BitrateController::new(&format(codec), width, height, fps, cap_kbps).expect("band exists")
    }

    fn clean(rtt_ms: u32) -> BitrateSample {
        BitrateSample {
            rtt_ms,
            ..Default::default()
        }
    }

    #[test]
    fn bands_scale_with_the_format() {
        // 2560×1440@60 HEVC: 221.2 Mpx/s × 0.07 bpp ≈ 15.5 Mbps. The 2.4 GHz
        // run streamed 1440p60 HEVC at 14.6 Mbps to a satisfied client, which
        // is 0.066 bpp — right under this band.
        let band = auto_band(&format(VideoCodec::Hevc), 2560, 1440, 60).unwrap();
        assert_eq!(band.start_kbps, 15_500);
        assert_eq!(band.ceiling_kbps, 17_700);
        assert_eq!(band.floor_kbps, 6_600);

        // 4K60 HEVC starts near 35 Mbps; 1080p60 H.264 near 13.7.
        assert_eq!(
            auto_band(&format(VideoCodec::Hevc), 3840, 2160, 60).unwrap().start_kbps,
            34_800
        );
        assert_eq!(
            auto_band(&format(VideoCodec::H264), 1920, 1080, 60).unwrap().start_kbps,
            13_700
        );
        assert_eq!(
            auto_band(&format(VideoCodec::Av1), 1920, 1080, 60).unwrap().start_kbps,
            7_500
        );
    }

    #[test]
    fn ten_bit_and_444_bump_the_start_and_ceiling() {
        let sdr = auto_band(&format(VideoCodec::Hevc), 2560, 1440, 60).unwrap();
        let hdr = auto_band(
            &VideoFormat {
                codec: VideoCodec::Hevc,
                ten_bit: true,
                yuv444: false,
            },
            2560,
            1440,
            60,
        )
        .unwrap();
        assert!(hdr.start_kbps > sdr.start_kbps);
        assert!(hdr.ceiling_kbps > sdr.ceiling_kbps);
        // The floor degrades all the way down: no bump.
        assert_eq!(hdr.floor_kbps, sdr.floor_kbps);

        let both = auto_band(
            &VideoFormat {
                codec: VideoCodec::Hevc,
                ten_bit: true,
                yuv444: true,
            },
            2560,
            1440,
            60,
        )
        .unwrap();
        assert!(both.start_kbps > hdr.start_kbps);
    }

    #[test]
    fn pyrowave_has_no_band_and_no_adaptation() {
        assert!(auto_band(&format(VideoCodec::PyroWave), 2560, 1440, 60).is_none());
        // Zero asks the host for its own default rate — capped or not.
        assert_eq!(auto_start(&format(VideoCodec::PyroWave), 2560, 1440, 60), 0);
        assert_eq!(
            auto_start_capped(&format(VideoCodec::PyroWave), 2560, 1440, 60, 8_000),
            0
        );
        assert!(BitrateController::new(&format(VideoCodec::PyroWave), 2560, 1440, 60, 0).is_none());
    }

    #[test]
    fn impossible_geometry_has_no_band() {
        assert!(auto_band(&format(VideoCodec::Hevc), 0, 1440, 60).is_none());
        assert!(auto_band(&format(VideoCodec::Hevc), 2560, 1440, 0).is_none());
    }

    #[test]
    fn clean_link_climbs_to_the_ceiling_and_holds() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        let band = auto_band(&format(VideoCodec::Hevc), 2560, 1440, 60).unwrap();
        // A clean link probes upward: the start is a recommendation, the
        // ceiling is what the codec can meaningfully use.
        let mut climbs = 0;
        for _ in 0..20 {
            if let Some(change) = ctl.tick(&clean(3)) {
                assert_eq!(change.trigger, AdaptationTrigger::CleanWindow);
                assert!(change.to_kbps > change.from_kbps);
                climbs += 1;
            }
        }
        assert!(climbs >= 1);
        assert_eq!(ctl.current_kbps(), band.ceiling_kbps);
        // At the ceiling, clean ticks change nothing more.
        for _ in 0..20 {
            assert!(ctl.tick(&clean(3)).is_none());
        }
        assert_eq!(ctl.current_kbps(), band.ceiling_kbps);
    }

    #[test]
    fn metered_cap_pulls_the_start_and_ceiling_down() {
        // 1440p60 HEVC band: start 15500, ceiling 17700, floor 6600.
        let mut ctl = controller_capped(VideoCodec::Hevc, 2560, 1440, 60, 12_000);
        assert_eq!(ctl.current_kbps(), 12_000);
        // The announce start must match the controller's starting rate, so
        // the first recommendation continues from what the host was asked for.
        assert_eq!(
            auto_start_capped(&format(VideoCodec::Hevc), 2560, 1440, 60, 12_000),
            12_000
        );
        // At the cap, clean ticks change nothing — the cap is the ceiling now.
        for _ in 0..10 {
            assert!(ctl.tick(&clean(3)).is_none());
        }
        assert_eq!(ctl.current_kbps(), 12_000);
        // Congestion still drops it below the cap; clean ticks climb back
        // toward it but never past.
        let mut dropped = false;
        for _ in 0..4 {
            if let Some(change) = ctl.tick(&BitrateSample {
                rtt_ms: 60,
                ..Default::default()
            }) {
                assert!(change.to_kbps < 12_000);
                dropped = true;
            }
        }
        assert!(dropped);
        let mut climbs = 0;
        for _ in 0..30 {
            if let Some(change) = ctl.tick(&clean(3)) {
                assert!(change.to_kbps <= 12_000);
                climbs += 1;
            }
        }
        assert!(climbs >= 1);
        assert_eq!(ctl.current_kbps(), 12_000);
    }

    #[test]
    fn metered_cap_below_the_floor_keeps_the_floor() {
        // The floor wins over the cap: an inverted range would panic the
        // clamps, and a capped session still starts watchable.
        let mut ctl = controller_capped(VideoCodec::Hevc, 2560, 1440, 60, 3_000);
        let band = auto_band(&format(VideoCodec::Hevc), 2560, 1440, 60).unwrap();
        assert_eq!(ctl.current_kbps(), band.floor_kbps);
        assert_eq!(
            auto_start_capped(&format(VideoCodec::Hevc), 2560, 1440, 60, 3_000),
            band.floor_kbps
        );
        // Nothing can move: up hits the (equal) ceiling, down hits the floor.
        for _ in 0..10 {
            assert!(ctl.tick(&clean(3)).is_none());
            assert!(
                ctl.tick(&BitrateSample {
                    rtt_ms: 200,
                    lost_frames_delta: 20,
                    ..Default::default()
                })
                .is_none()
            );
        }
        assert_eq!(ctl.current_kbps(), band.floor_kbps);
    }

    #[test]
    fn metered_cap_zero_or_above_the_ceiling_is_no_cap() {
        let plain = controller(VideoCodec::Hevc, 2560, 1440, 60);
        let uncapped = controller_capped(VideoCodec::Hevc, 2560, 1440, 60, 0);
        assert_eq!(plain.current_kbps(), uncapped.current_kbps());
        let above = controller_capped(VideoCodec::Hevc, 2560, 1440, 60, 30_000);
        assert_eq!(plain.current_kbps(), above.current_kbps());
        assert_eq!(
            auto_start_capped(&format(VideoCodec::Hevc), 2560, 1440, 60, 0),
            plain.current_kbps()
        );
    }

    #[test]
    fn a_single_spike_does_not_adapt() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        ctl.tick(&clean(3)); // seed the baseline
        // The 2.4 GHz run's worst control round trip: one 552 ms sample.
        assert!(
            ctl.tick(&BitrateSample {
                rtt_ms: 552,
                ..Default::default()
            })
            .is_none()
        );
        assert!(ctl.tick(&clean(3)).is_none());
        assert!(ctl.tick(&clean(4)).is_none());
        assert_eq!(ctl.current_kbps(), 15_500);
    }

    #[test]
    fn sustained_rtt_drops_the_rate() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        ctl.tick(&clean(3)); // baseline ≈ 3, threshold max(7.5, 18) = 18 ms
        assert!(ctl.tick(&clean(25)).is_none()); // one elevated tick: not yet
        let change = ctl.tick(&clean(30)).expect("two elevated ticks adapt");
        assert_eq!(change.trigger, AdaptationTrigger::RttSustained);
        assert_eq!(change.from_kbps, 15_500);
        // ×0.7, rounded to 100 kbps, floored at the band floor.
        assert_eq!(change.to_kbps, 10_900);
        assert_eq!(ctl.current_kbps(), 10_900);
    }

    #[test]
    fn a_longer_path_is_not_congestion_forever() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        ctl.tick(&clean(3));
        // Onto another access point: 22 to 25 ms from now on, without loss.
        // The rate goes down first, as nothing tells this from congestion.
        let mut rates = Vec::new();
        for second in 0..120 {
            ctl.tick(&clean(22 + second % 4));
            rates.push(ctl.current_kbps());
        }
        assert_eq!(rates.iter().min(), Some(&6_600));
        assert!(rates[..30].contains(&6_600), "{rates:?}");
        assert_eq!(rates.last(), Some(&17_700), "{rates:?}");
        // The new normal is still watched.
        assert!(ctl.tick(&clean(80)).is_none());
        assert_eq!(
            ctl.tick(&clean(80)).expect("congestion").trigger,
            AdaptationTrigger::RttSustained
        );
    }

    #[test]
    fn a_link_that_loses_frames_at_the_floor_stays_there() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        ctl.tick(&clean(3));
        for second in 0..120 {
            ctl.tick(&BitrateSample {
                rtt_ms: 60,
                lost_frames_delta: u64::from(second % 5 == 0),
                ..Default::default()
            });
        }
        assert_eq!(ctl.current_kbps(), 6_600);
    }

    #[test]
    fn loss_alone_does_not_adapt_until_it_is_sustained() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        ctl.tick(&clean(3));
        // The 2.4 GHz run lost frames in bursts and FEC plus keyframes absorbed
        // every one of them; seven lossy seconds on a clean round trip change
        // nothing…
        for _ in 0..7 {
            assert!(
                ctl.tick(&BitrateSample {
                    rtt_ms: 3,
                    lost_frames_delta: 2,
                    ..Default::default()
                })
                .is_none()
            );
        }
        // …but eight consecutive seconds of loss is no longer a burst.
        let change = ctl
            .tick(&BitrateSample {
                rtt_ms: 3,
                lost_frames_delta: 2,
                ..Default::default()
            })
            .expect("sustained loss adapts");
        assert_eq!(change.trigger, AdaptationTrigger::LossSustained);
        assert!(change.to_kbps < change.from_kbps);
    }

    #[test]
    fn loss_with_an_elevated_round_trip_adapts_early() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        ctl.tick(&clean(3));
        for _ in 0..2 {
            assert!(
                ctl.tick(&BitrateSample {
                    rtt_ms: 3,
                    lost_frames_delta: 1,
                    ..Default::default()
                })
                .is_none()
            );
        }
        // Three lossy ticks plus one elevated round trip: congestion, sooner.
        let change = ctl
            .tick(&BitrateSample {
                rtt_ms: 25,
                lost_frames_delta: 1,
                ..Default::default()
            })
            .expect("rtt plus loss adapts");
        assert_eq!(change.trigger, AdaptationTrigger::RttWithLoss);
    }

    #[test]
    fn recovery_climbs_slowly_and_respects_the_cooldown() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        ctl.tick(&clean(3));
        ctl.tick(&clean(25));
        let down = ctl.tick(&clean(30)).expect("drops");
        assert_eq!(down.to_kbps, 10_900);

        // Four clean ticks are not yet a window…
        for _ in 0..4 {
            assert!(ctl.tick(&clean(3)).is_none());
        }
        // …and the cooldown (five ticks since the change) has not expired:
        // the change happened on tick 3, so the next clean window completing
        // five ticks later is the first eligible climb.
        let mut up = None;
        for _ in 0..20 {
            if let Some(change) = ctl.tick(&clean(3)) {
                up = Some(change);
                break;
            }
        }
        let up = up.expect("clean window climbs");
        assert_eq!(up.trigger, AdaptationTrigger::CleanWindow);
        assert_eq!(up.from_kbps, 10_900);
        // ×1.10, rounded, capped at the ceiling.
        assert_eq!(up.to_kbps, 12_000);
    }

    #[test]
    fn the_rate_never_leaves_the_band() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        let band = auto_band(&format(VideoCodec::Hevc), 2560, 1440, 60).unwrap();
        ctl.tick(&clean(3));
        // Slam the floor: congestion every eligible tick.
        for _ in 0..40 {
            let _ = ctl.tick(&clean(500));
        }
        assert_eq!(ctl.current_kbps(), band.floor_kbps);
        // Then recover: the ceiling caps the climb.
        for _ in 0..200 {
            let _ = ctl.tick(&clean(3));
        }
        assert_eq!(ctl.current_kbps(), band.ceiling_kbps);
    }

    #[test]
    fn the_baseline_follows_a_cellular_link() {
        // A cellular session idles near 60 ms: that is not congestion. The
        // climb to the ceiling happens first, then the rate holds.
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        let ceiling = auto_band(&format(VideoCodec::Hevc), 2560, 1440, 60)
            .unwrap()
            .ceiling_kbps;
        for _ in 0..20 {
            let _ = ctl.tick(&clean(60));
        }
        assert_eq!(ctl.current_kbps(), ceiling);

        // 120 ms is double the 60 ms baseline, but the threshold is
        // max(2.5×60, 60+15) = 150 ms, and the baseline will not track a
        // sample 2× above itself: the reference stays stable.
        for _ in 0..10 {
            assert!(ctl.tick(&clean(120)).is_none());
        }
        assert!(
            (ctl.baseline_rtt - 60.0).abs() < 0.01,
            "baseline drifted to {}",
            ctl.baseline_rtt
        );

        // 200 ms sustained: congestion, against the stable 60 ms baseline.
        for _ in 0..100 {
            if let Some(change) = ctl.tick(&clean(200)) {
                assert_eq!(change.trigger, AdaptationTrigger::RttSustained);
                assert_eq!(change.from_kbps, ceiling);
                assert!(change.to_kbps < change.from_kbps);
                return;
            }
        }
        panic!("sustained congestion never adapted");
    }

    #[test]
    fn the_first_tick_only_seeds_the_baseline() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        // Even an extreme first sample cannot trip anything: there is no
        // baseline to compare it with yet.
        assert!(
            ctl.tick(&BitrateSample {
                rtt_ms: 552,
                lost_frames_delta: 10,
                ..Default::default()
            })
            .is_none()
        );
        assert_eq!(ctl.baseline_rtt, 552.0);
    }

    /// A small model of a session: a host that encodes at the asked rate, one
    /// bottleneck with a drop-tail queue, and a client that needs a key frame
    /// after every lost frame. One step is one frame time and nothing is
    /// random from run to run, so the numbers can be compared.
    struct Link<'a> {
        /// Line rate in kbps at a given second.
        kbps: &'a dyn Fn(u32) -> u32,
        /// Round trip of the empty link.
        rtt_ms: f64,
        /// How much longer a single round trip can take, in ms.
        jitter_ms: u64,
        /// How much delay the queue holds before it drops, in ms.
        queue_ms: f64,
        /// Whether the radio loses everything it sends in this frame time.
        burst: fn(u64) -> bool,
        /// Whether the host has a picture to send in this frame time.
        picture: fn(u64) -> bool,
    }

    const FAST: Link = Link {
        kbps: &|_| 200_000,
        rtt_ms: 3.0,
        jitter_ms: 1,
        queue_ms: 100.0,
        burst: |_| false,
        picture: |_| true,
    };

    #[derive(Debug)]
    struct Run {
        changes: u32,
        drops: u32,
        /// Seconds of pictures the client did not get to show: lost, held
        /// back until a key frame, or never made while the encoder restarted.
        frozen_s: f64,
        mean_kbps: u32,
        /// The rate at the end of every second.
        rates: Vec<u32>,
    }

    const SIM_FPS: u64 = 60;
    const PACKET_BITS: f64 = 1392.0 * 8.0;
    /// A key frame in units of an ordinary frame.
    const KEY_FRAME_COST: f64 = 5.0;
    /// The part of a frame's packets that parity can replace.
    const PARITY: f64 = 0.2;
    /// Frame times without a picture while the host restarts its encoder.
    const RESTART_FRAMES: u64 = 18;

    /// Scatters without being random.
    fn hash(value: u64) -> u64 {
        value.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40
    }

    fn simulate(link: &Link, seconds: u32) -> Run {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        let mut run = Run {
            changes: 0,
            drops: 0,
            frozen_s: 0.0,
            mean_kbps: 0,
            rates: Vec::new(),
        };
        let mut queue_bits = 0.0f64;
        let mut control_rtt = link.rtt_ms;
        let mut waiting_for_key = false;
        let mut key_frame_at = Some(0u64);
        let mut encoder_back_at = 0u64;
        let mut frozen_frames = 0u64;
        for second in 0..seconds {
            let line = f64::from((link.kbps)(second));
            let (mut shown, mut packets, mut lost) = (0u64, 0u64, 0u64);
            for step in 0..SIM_FPS {
                let now = u64::from(second) * SIM_FPS + step;
                queue_bits = (queue_bits - line * 1000.0 / SIM_FPS as f64).max(0.0);
                // The control stream measures ten times a second and smooths
                // like ENet, by an eighth of the difference.
                if step % 6 == 0 {
                    let jitter = (hash(now) % link.jitter_ms) as f64;
                    control_rtt += (link.rtt_ms + jitter + queue_bits / line - control_rtt) / 8.0;
                }
                if now < encoder_back_at {
                    frozen_frames += 1;
                    continue;
                }
                let key = key_frame_at.is_some_and(|at| now >= at);
                if !key && !(link.picture)(now) {
                    continue;
                }
                let cost = if key { KEY_FRAME_COST } else { 1.0 };
                let bits = f64::from(ctl.current_kbps()) * 1000.0 / SIM_FPS as f64 * cost;
                let sent = (bits / PACKET_BITS).ceil() as u64;
                let mut arrived = 0;
                for _ in 0..sent {
                    if queue_bits + PACKET_BITS > line * link.queue_ms {
                        continue;
                    }
                    queue_bits += PACKET_BITS;
                    arrived += u64::from(!(link.burst)(now));
                }
                packets += arrived;
                if key {
                    key_frame_at = None;
                }
                let complete = (sent - arrived) as f64 <= sent as f64 * PARITY;
                if !complete {
                    lost += 1;
                    waiting_for_key = true;
                } else if key {
                    waiting_for_key = false;
                }
                if waiting_for_key {
                    frozen_frames += 1;
                    // The request and the key frame take a round trip.
                    let round_trip = link.rtt_ms + queue_bits / line;
                    key_frame_at.get_or_insert(now + 1 + (round_trip * SIM_FPS as f64 / 1000.0) as u64);
                } else {
                    shown += 1;
                }
            }
            let sample = BitrateSample {
                rtt_ms: control_rtt.round() as u32,
                lost_frames_delta: lost,
                ..Default::default()
            };
            if let Some(change) = sample.for_second(shown, packets).and_then(|sample| ctl.tick(&sample)) {
                run.changes += 1;
                run.drops += u32::from(change.to_kbps < change.from_kbps);
                encoder_back_at = u64::from(second + 1) * SIM_FPS + RESTART_FRAMES;
                key_frame_at = Some(encoder_back_at);
            }
            run.rates.push(ctl.current_kbps());
        }
        run.frozen_s = frozen_frames as f64 / SIM_FPS as f64;
        run.mean_kbps = (run.rates.iter().map(|&rate| u64::from(rate)).sum::<u64>() / u64::from(seconds)) as u32;
        run
    }

    #[test]
    fn sim_a_fast_link_climbs_to_the_ceiling_and_stays() {
        // Also with a cellular round trip that varies a lot.
        let cellular = Link {
            kbps: &|_| 25_000,
            rtt_ms: 60.0,
            jitter_ms: 80,
            queue_ms: 300.0,
            ..FAST
        };
        for link in [FAST, cellular] {
            let run = simulate(&link, 120);
            assert_eq!((run.changes, run.drops), (2, 0), "{run:?}");
            assert_eq!(run.rates[15], 17_700, "{run:?}");
            assert_eq!(run.rates[119], 17_700, "{run:?}");
        }
    }

    #[test]
    fn sim_a_slow_link_gets_a_rate_it_can_carry_and_is_left_alone() {
        for (kbps, rtt_ms, queue_ms) in [
            (12_000, 3.0, 100.0),
            (16_500, 3.0, 100.0),
            // Cellular.
            (14_000, 60.0, 300.0),
        ] {
            let link = Link {
                kbps: &|_| kbps,
                rtt_ms,
                queue_ms,
                ..FAST
            };
            let run = simulate(&link, 600);
            // It used to be frozen all the time, or changed 11 times a minute.
            assert!(run.frozen_s < 20.0, "{run:?}");
            assert!(run.changes <= 30, "{run:?}");
            assert!(f64::from(run.mean_kbps) > f64::from(kbps) * 0.85, "{run:?}");
        }
    }

    #[test]
    fn sim_no_slow_link_changes_the_rate_all_the_time() {
        // With a long queue a rate only a little too high takes many seconds
        // to fail, and some link rates sit right between two steps.
        for (rtt_ms, queue_ms) in [(60.0, 300.0), (100.0, 400.0)] {
            for kbps in (9_050..17_700).step_by(100) {
                let link = Link {
                    kbps: &|_| kbps,
                    rtt_ms,
                    queue_ms,
                    ..FAST
                };
                let run = simulate(&link, 600);
                assert!(run.changes <= 50, "{kbps} kbps, {rtt_ms} ms: {} changes", run.changes);
                assert!(
                    run.frozen_s < 35.0,
                    "{kbps} kbps, {rtt_ms} ms: {} s frozen",
                    run.frozen_s
                );
            }
        }
    }

    #[test]
    fn sim_a_late_dip_does_not_cost_the_long_wait() {
        // The wait has grown to minutes when the link gets bad for 15 seconds.
        let link = Link {
            kbps: &|s| if (1200..1215).contains(&s) { 8_000 } else { 14_000 },
            ..FAST
        };
        let run = simulate(&link, 1300);
        assert!(run.rates[1214] < 9_000, "{run:?}");
        assert!(run.rates[1290] > 11_000, "{run:?}");
    }

    #[test]
    fn sim_a_link_that_drops_and_recovers_is_used_again() {
        // 40 seconds, and a one-off dip that must cost less.
        let links: [(&dyn Fn(u32) -> u32, usize); 2] = [
            (&|s| if (60..100).contains(&s) { 10_000 } else { 60_000 }, 160),
            (&|s| if (60..65).contains(&s) { 10_000 } else { 60_000 }, 105),
        ];
        for (kbps, back_by) in links {
            let run = simulate(&Link { kbps, ..FAST }, 180);
            assert!(run.frozen_s < 15.0, "{run:?}");
            assert!(run.changes <= 20, "{run:?}");
            assert_eq!(run.rates[59], 17_700, "{run:?}");
            assert_eq!(run.rates[back_by], 17_700, "{run:?}");
        }
    }

    #[test]
    fn sim_bursty_wifi_does_not_wear_the_rate_down() {
        // Short bursts all the time: absorbed, as before.
        let bursts = Link {
            kbps: &|_| 60_000,
            burst: |now| {
                let start = hash(now / 90) % 80;
                (start..start + 3).contains(&(now % 90))
            },
            ..FAST
        };
        let run = simulate(&bursts, 600);
        assert_eq!(run.drops, 0, "{run:?}");

        // Ten bad seconds in every 40 do lower the rate, but the limit must
        // not go down another step each time.
        let interference = Link {
            burst: |now| now % 2400 < 600 && now % 45 < 3,
            ..bursts
        };
        let run = simulate(&interference, 600);
        assert!(run.mean_kbps > 12_500, "{run:?}");
    }

    #[test]
    fn sim_a_still_desktop_is_not_congestion() {
        // A small change now and then, and ten seconds without any picture.
        let link = Link {
            picture: |now| now / 600 % 3 != 1 && now % 100 == 0,
            ..FAST
        };
        let run = simulate(&link, 600);
        assert_eq!(run.drops, 0, "{run:?}");
    }

    #[test]
    fn a_second_is_judged_by_what_arrived() {
        let sample = clean(3);
        // Nothing arrived: nothing to learn about the link.
        assert!(sample.for_second(0, 0).is_none());
        assert_eq!(sample.for_second(60, 900).unwrap().lost_frames_delta, 0);
        // Packets but no picture: loss, even if no frame was given up on.
        assert_eq!(sample.for_second(0, 900).unwrap().lost_frames_delta, 1);
    }

    #[test]
    fn a_congested_start_does_not_hide_later_congestion() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        ctl.tick(&clean(552));
        for _ in 0..3 {
            assert!(ctl.tick(&clean(5)).is_none());
        }
        assert!(ctl.tick(&clean(80)).is_none());
        let change = ctl.tick(&clean(80)).expect("80 ms is far above 5 ms");
        assert_eq!(change.trigger, AdaptationTrigger::RttSustained);
    }

    #[test]
    fn a_rate_that_fails_again_waits_longer() {
        let mut ctl = controller(VideoCodec::Hevc, 2560, 1440, 60);
        ctl.tick(&clean(3));
        // The link carries less than the 15.5 Mbit/s the session starts at.
        let fail = |ctl: &mut BitrateController| {
            while ctl.tick(&clean(100)).is_none() {}
            ctl.tick
        };
        let mut failed_at = fail(&mut ctl);
        let mut waits = Vec::new();
        for _ in 0..5 {
            while ctl.current_kbps() < 15_500 {
                ctl.tick(&clean(3));
            }
            waits.push(ctl.tick - failed_at);
            failed_at = fail(&mut ctl);
        }
        assert_eq!(waits, [30, 60, 120, 240, 240]);
        // The rate then holds for longer than it had to wait: the next
        // failure is a new one.
        while ctl.tick < failed_at + 2 * MAX_HOLD_TICKS {
            ctl.tick(&clean(3));
        }
        assert_eq!(ctl.current_kbps(), 17_700);
        fail(&mut ctl);
        assert_eq!(ctl.hold_ticks, HOLD_TICKS);
    }
}
