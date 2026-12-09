//! Getting back to HDR after a launch fell back to SDR only because the
//! host did not offer a 10-bit codec this device decodes. A host can list
//! fewer codecs for a short while (right after it restarts, before its
//! encoders are probed), so the stream asks again a few times and offers
//! to restart in HDR once the host lists one.

use std::time::{Duration, Instant};

use hestia_core::VideoRange;
use hestia_core::nvhttp::codecs;
use hestia_media::VideoFormat;
use log::info;

use super::report::{self, SharedReport};
use super::{Controller, Shared, spawn};

/// When to ask the host again, counted from when the stream started.
pub(super) const RECHECK_AT: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
];
/// How long the offer stays on the stream.
pub(super) const OFFER_VISIBLE: Duration = Duration::from_secs(30);

/// Whether a launch should ask the host again: HDR10 or HDR10+ was asked
/// for, the launch fell back to SDR, and this device has an HDR decoder
/// and display for at least one 10-bit codec, so the host's codec list is
/// what stood in the way.
pub(super) fn eligible(requested: VideoRange, fell_back: bool, device_hdr: &[VideoFormat]) -> bool {
    matches!(requested, VideoRange::Hdr | VideoRange::Hdr10Plus) && fell_back && device_hdr.iter().any(|f| f.ten_bit)
}

/// The wait from `elapsed` (since the stream started) until re-check
/// number `done` (counting from 0) is due; `None` once all have run.
pub(super) fn next_recheck(done: usize, elapsed: Duration) -> Option<Duration> {
    RECHECK_AT.get(done).map(|at| at.saturating_sub(elapsed))
}

/// What one re-check found.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Recheck {
    /// The host now offers these 10-bit codecs this device decodes.
    Available(Vec<String>),
    /// Still no shared 10-bit codec; what the host offers.
    Unavailable(Vec<&'static str>),
    /// The host did not answer; the stream goes on as it is.
    Failed(String),
}

impl Recheck {
    pub(super) fn is_available(&self) -> bool {
        matches!(self, Self::Available(_))
    }

    /// For the stream report.
    pub(super) fn describe(&self) -> String {
        match self {
            Self::Available(shared) => format!("HDR available ({})", shared.join(", ")),
            Self::Unavailable(host) if host.is_empty() => "no shared 10-bit codec (host codecs unknown)".into(),
            Self::Unavailable(host) => format!("no shared 10-bit codec (host offers {})", host.join(", ")),
            Self::Failed(error) => format!("host query failed: {error}"),
        }
    }
}

/// Compares the host's codec modes (or why they could not be read) with
/// the 10-bit formats this device can show in HDR.
pub(super) fn assess(device_hdr: &[VideoFormat], host_modes: Result<u32, String>) -> Recheck {
    let modes = match host_modes {
        Ok(modes) => modes,
        Err(error) => return Recheck::Failed(error),
    };
    let shared: Vec<String> = device_hdr
        .iter()
        .filter(|f| f.ten_bit && hestia_core::stream::sdp::can_negotiate_hdr(&[**f], modes))
        .map(|f| format!("{:?} 10-bit", f.codec))
        .collect();
    if shared.is_empty() {
        Recheck::Unavailable(codecs::describe(modes))
    } else {
        Recheck::Available(shared)
    }
}

/// A stream's re-checks, from the fallback to the user's answer.
pub(super) struct HdrUpgrade {
    /// The 10-bit formats this device can show in HDR at this mode.
    pub device_hdr: Vec<VideoFormat>,
    /// When the picture was revealed; the schedule counts from here.
    pub started: Option<Instant>,
    /// Re-checks run so far.
    pub done: usize,
    /// The host offered a shared 10-bit codec and the user was asked.
    pub offered: bool,
    /// The offer is on the stream now.
    pub offer_open: bool,
    pub switched: bool,
}

impl HdrUpgrade {
    pub fn new(device_hdr: Vec<VideoFormat>) -> Self {
        Self {
            device_hdr,
            started: None,
            done: 0,
            offered: false,
            offer_open: false,
            switched: false,
        }
    }

    /// The wait until the next re-check, if one is still due.
    pub fn next(&self, now: Instant) -> Option<Duration> {
        if self.offered {
            return None;
        }
        let started = self.started?;
        next_recheck(self.done, now.saturating_duration_since(started))
    }

    /// The report's summary at the end of the stream.
    pub fn summary(&self) -> [(&'static str, String); 3] {
        let yes_no = |on: bool| if on { "yes" } else { "no" }.to_owned();
        [
            ("re-checks run", format!("{} of {}", self.done, RECHECK_AT.len())),
            ("offered to switch", yes_no(self.offered)),
            ("switched to HDR", yes_no(self.switched)),
        ]
    }
}

/// The stream a re-check belongs to.
pub(super) struct UpgradeStream {
    pub generation: u64,
    pub host_id: String,
    pub app_id: u32,
    pub report: SharedReport,
}

impl Controller {
    /// The picture is on screen: the re-check schedule starts now.
    pub(super) fn start_hdr_rechecks(self: &Shared, generation: u64) {
        self.with_hdr_upgrade(Some(generation), |upgrade, _| upgrade.started = Some(Instant::now()));
        self.schedule_hdr_recheck(generation);
    }

    fn schedule_hdr_recheck(self: &Shared, generation: u64) {
        let Some(Some(delay)) = self.with_hdr_upgrade(Some(generation), |upgrade, _| upgrade.next(Instant::now()))
        else {
            return;
        };
        let c = self.clone();
        self.ui_after(delay, move |_| c.run_hdr_recheck(generation));
    }

    /// Asks the host for its codecs on a worker thread. Whatever happens,
    /// the stream itself goes on untouched.
    fn run_hdr_recheck(self: &Shared, generation: u64) {
        let Some(Some((device_hdr, stream))) = self.with_hdr_upgrade(Some(generation), |upgrade, stream| {
            (!upgrade.offered).then(|| (upgrade.device_hdr.clone(), stream))
        }) else {
            return;
        };
        let c = self.clone();
        spawn("hestia-hdr-recheck", move || {
            let Some(core) = c.core() else { return };
            let host_modes = core
                .query_server_info(&stream.host_id)
                .map(|info| info.codec_mode_support)
                .map_err(|e| e.to_string());
            let found = assess(&device_hdr, host_modes);
            let available = found.is_available();
            // Nothing to record once the stream has ended.
            let Some((attempt, secs)) = c.with_hdr_upgrade(Some(generation), |upgrade, _| {
                upgrade.done += 1;
                upgrade.offered = available;
                upgrade.offer_open = available;
                let secs = upgrade.started.map_or(0, |started| started.elapsed().as_secs());
                (upgrade.done, secs)
            }) else {
                return;
            };
            let result = found.describe();
            info!("HDR re-check {attempt}, {secs} s into the stream: {result}");
            {
                let mut r = report::lock(&stream.report);
                r.field(
                    "HDR re-check",
                    &format!("re-check {attempt}"),
                    format!("{secs} s after the stream started: {result}"),
                );
                r.event(format!("HDR re-check {attempt}: {result}"));
            }
            if available {
                c.offer_hdr(generation);
            } else {
                c.schedule_hdr_recheck(generation);
            }
        });
    }

    /// Asks whether to restart the stream in HDR, for a while.
    fn offer_hdr(self: &Shared, generation: u64) {
        let c = self.clone();
        self.ui(move |ui| {
            if c.stream_is(generation) {
                ui.set_stream_hdr_offer(true);
            }
        });
        let c = self.clone();
        self.ui_after(OFFER_VISIBLE, move |ui| {
            if c.close_hdr_offer(Some(generation), "the HDR offer expired") {
                ui.set_stream_hdr_offer(false);
            }
        });
    }

    /// Takes the offer off the stream's state; true if it was open.
    fn close_hdr_offer(&self, generation: Option<u64>, event: &str) -> bool {
        let Some(Some(stream)) = self.with_hdr_upgrade(generation, |upgrade, stream| {
            std::mem::take(&mut upgrade.offer_open).then_some(stream)
        }) else {
            return false;
        };
        report::lock(&stream.report).event(event);
        true
    }

    /// The offer's "Not now".
    pub fn stream_dismiss_hdr_offer(self: &Shared) {
        if self.close_hdr_offer(None, "the user dismissed the HDR offer") {
            info!("HDR offer dismissed");
        }
        self.ui(|ui| ui.set_stream_hdr_offer(false));
    }

    /// The offer's "Switch to HDR": ends this stream and starts the same
    /// app on the same host again; the new launch reads the host's codecs
    /// afresh and picks HDR.
    pub fn stream_switch_to_hdr(self: &Shared) {
        let Some(Some(stream)) = self.with_hdr_upgrade(None, |upgrade, stream| {
            if !upgrade.offered || upgrade.switched {
                return None;
            }
            upgrade.switched = true;
            upgrade.offer_open = false;
            Some(stream)
        }) else {
            return;
        };
        info!("restarting the stream to switch to HDR");
        report::lock(&stream.report).event("the user chose to restart the stream in HDR");
        self.ui(|ui| ui.set_stream_hdr_offer(false));
        self.end_stream_with(Some(stream.generation), None, false, Some(stream.app_id));
    }

    /// After a "Switch to HDR" stream has stopped (UI thread): launch the
    /// app again with the host's settings, as a tap on it would.
    pub(super) fn relaunch_in_hdr(self: &Shared, app_id: u32, host_id: &str) {
        if self.state().current_host.as_deref() != Some(host_id) {
            self.toast("Start the app again to stream in HDR.");
            return;
        }
        self.state().hdr_relaunch = true;
        self.launch_after_checks(app_id, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hestia_core::nvhttp::codecs::{SCM_AV1_MAIN10, SCM_H264, SCM_HEVC, SCM_HEVC_MAIN10};
    use hestia_media::VideoCodec;

    const HEVC10: VideoFormat = VideoFormat {
        codec: VideoCodec::Hevc,
        ten_bit: true,
        yuv444: false,
    };
    const H264: VideoFormat = VideoFormat {
        codec: VideoCodec::H264,
        ten_bit: false,
        yuv444: false,
    };

    #[test]
    fn only_a_host_codec_fallback_on_an_hdr_device_is_rechecked() {
        assert!(eligible(VideoRange::Hdr, true, &[H264, HEVC10]));
        assert!(eligible(VideoRange::Hdr10Plus, true, &[HEVC10]));
        // The user chose SDR, or the launch got HDR.
        assert!(!eligible(VideoRange::Sdr, true, &[HEVC10]));
        assert!(!eligible(VideoRange::Hdr, false, &[HEVC10]));
        // No HDR decoder or display on this device at this mode.
        assert!(!eligible(VideoRange::Hdr, true, &[H264]));
        assert!(!eligible(VideoRange::Hdr, true, &[]));
        // Only HDR10 and HDR10+ are offered again.
        assert!(!eligible(VideoRange::DolbyVision, true, &[HEVC10]));
    }

    #[test]
    fn three_rechecks_within_a_minute_of_the_stream_starting() {
        assert_eq!(next_recheck(0, Duration::ZERO), Some(Duration::from_secs(10)));
        assert_eq!(next_recheck(0, Duration::from_secs(4)), Some(Duration::from_secs(6)));
        // A late timer runs the check at once.
        assert_eq!(next_recheck(0, Duration::from_secs(12)), Some(Duration::ZERO));
        assert_eq!(next_recheck(1, Duration::from_secs(10)), Some(Duration::from_secs(20)));
        assert_eq!(next_recheck(2, Duration::from_secs(31)), Some(Duration::from_secs(29)));
        assert_eq!(next_recheck(3, Duration::from_secs(60)), None);
        assert!(RECHECK_AT.iter().all(|at| *at <= Duration::from_secs(60)));
    }

    #[test]
    fn a_recheck_needs_a_ten_bit_mode_both_sides_offer() {
        let found = assess(&[H264, HEVC10], Ok(SCM_H264 | SCM_HEVC | SCM_HEVC_MAIN10));
        assert_eq!(found, Recheck::Available(vec!["Hevc 10-bit".into()]));
        assert!(found.is_available());
        assert_eq!(found.describe(), "HDR available (Hevc 10-bit)");

        let found = assess(&[HEVC10], Ok(SCM_H264));
        assert_eq!(found, Recheck::Unavailable(vec!["H.264"]));
        assert_eq!(found.describe(), "no shared 10-bit codec (host offers H.264)");

        // AV1 10-bit on the host does not help an HEVC-only device.
        assert!(!assess(&[HEVC10], Ok(SCM_H264 | SCM_AV1_MAIN10)).is_available());
        assert_eq!(
            assess(&[HEVC10], Ok(0)).describe(),
            "no shared 10-bit codec (host codecs unknown)"
        );

        let failed = assess(&[HEVC10], Err("timed out".into()));
        assert!(!failed.is_available());
        assert_eq!(failed.describe(), "host query failed: timed out");
    }

    #[test]
    fn the_schedule_starts_with_the_picture_and_stops_at_the_offer() {
        let mut upgrade = HdrUpgrade::new(vec![HEVC10]);
        let now = Instant::now();
        assert_eq!(upgrade.next(now), None);
        upgrade.started = Some(now);
        assert_eq!(upgrade.next(now), Some(Duration::from_secs(10)));
        upgrade.done = 1;
        assert_eq!(
            upgrade.next(now + Duration::from_secs(10)),
            Some(Duration::from_secs(20))
        );
        upgrade.offered = true;
        assert_eq!(upgrade.next(now + Duration::from_secs(10)), None);
        upgrade.offered = false;
        upgrade.done = RECHECK_AT.len();
        assert_eq!(upgrade.next(now + Duration::from_secs(60)), None);
        assert_eq!(
            upgrade.summary(),
            [
                ("re-checks run", "3 of 3".to_owned()),
                ("offered to switch", "no".to_owned()),
                ("switched to HDR", "no".to_owned()),
            ]
        );
    }
}
