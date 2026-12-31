//! Plays a stream over WebTransport when the device setting asks for it. It is
//! an extra: whatever goes wrong with it, GameStream plays on.

use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use hestia_core::nvhttp::launch::MediaMirrorRequest;
use hestia_core::report::StreamReport;
use hestia_core::settings::AudioLayout;
use hestia_core::stream::media_route::Route;
use hestia_core::stream::{AudioSink, StreamStats, VideoCodec, VideoFormat, VideoSink};
use hestia_core::webtransport_media::{
    GameStreamReason, MirrorPlayback, RouteMonitor, RouteStatus, WebTransportCounters,
};
use hestia_core::{HestiaClient, LaunchedSession, StreamSettings, StreamingProtocol};
use log::info;

const SECTION: &str = "Media route";

/// What a launch asks the host for, and why that is GameStream alone although
/// WebTransport is chosen. `settings` are those the stream runs with. The video
/// format isn't known before the host has answered: one that doesn't offer the
/// chosen codec streams another.
pub(super) fn request(settings: &StreamSettings, metered: Option<bool>) -> (MediaMirrorRequest, Option<&'static str>) {
    if settings.streaming_protocol != StreamingProtocol::WebTransport {
        return (MediaMirrorRequest::Off, None);
    }
    let why = if metered == Some(true) {
        // The host sends the stream on both routes, at least at first.
        "metered network"
    } else if settings.audio != AudioLayout::Stereo {
        "no surround sound over WebTransport"
    } else {
        return (MediaMirrorRequest::Native, None);
    };
    (MediaMirrorRequest::Off, Some(why))
}

/// `gave_up` means that only another connection to the host tries WebTransport again.
fn reason(why: GameStreamReason, gave_up: bool, format: Option<&VideoFormat>) -> String {
    let what_helps = if gave_up { ": leave and resume" } else { "" };
    match why {
        GameStreamReason::NotOffered => "the host does not offer WebTransport".into(),
        GameStreamReason::NoAnswer { port } => format!("UDP port {port} did not answer"),
        GameStreamReason::UnsupportedFormat => match format {
            Some(VideoFormat { yuv444: true, .. }) => "no 4:4:4 video over WebTransport".into(),
            Some(VideoFormat {
                codec: VideoCodec::Av1, ..
            }) => "no AV1 over WebTransport".into(),
            Some(VideoFormat {
                codec: VideoCodec::PyroWave,
                ..
            }) => "no PyroWave over WebTransport".into(),
            Some(VideoFormat { ten_bit: true, .. }) => "no 10-bit video over WebTransport".into(),
            _ => "no WebTransport for this video format".into(),
        },
        GameStreamReason::NotReady => format!("WebTransport did not start{what_helps}"),
        GameStreamReason::FellBack => format!("WebTransport stopped{what_helps}"),
        GameStreamReason::TooLossy if gave_up => format!("WebTransport too lossy{what_helps}"),
        GameStreamReason::TooLossy => "WebTransport lost or delayed too much".into(),
    }
}

/// The route of one stream, for the statistics. Made only when WebTransport is
/// chosen: without it nothing here runs and nothing is shown.
pub(super) struct StreamRoute {
    /// Why WebTransport wasn't tried.
    kept: Option<String>,
    monitor: Option<RouteMonitor>,
    /// Once the stream is negotiated.
    pub format: OnceLock<VideoFormat>,
    last: Mutex<Counted>,
}

/// A stream's sinks, and what may stand in front of them.
pub(super) struct Routed {
    pub video: Box<dyn VideoSink>,
    pub audio: Box<dyn AudioSink>,
    pub route: Option<StreamRoute>,
    pub playback: Option<MirrorPlayback>,
}

#[derive(Default)]
struct Counted {
    label: String,
    before: Option<(StreamStats, RouteStatus)>,
    shown: StreamStats,
}

impl StreamRoute {
    /// The sinks for the stream, with WebTransport in front of them when the
    /// host offered it. `kept` is [`request`]'s reason not to ask, and
    /// `first_picture` runs at the first one from either route.
    pub fn start(
        core: &HestiaClient,
        launched: &LaunchedSession,
        kept: Option<&'static str>,
        video: Box<dyn VideoSink>,
        audio: Box<dyn AudioSink>,
        first_picture: impl FnOnce() + Send + 'static,
    ) -> Routed {
        let game_stream = |video, audio, route| Routed {
            video,
            audio,
            route,
            playback: None,
        };
        if launched.settings.streaming_protocol != StreamingProtocol::WebTransport {
            return game_stream(video, audio, None);
        }
        let route = |kept, monitor| {
            Some(Self {
                kept,
                monitor,
                format: OnceLock::new(),
                last: Mutex::default(),
            })
        };
        let offer = match (kept, &launched.response.webtransport_media) {
            (None, Some(offer)) => offer.clone(),
            (why, _) => {
                let why = why.map_or_else(|| reason(GameStreamReason::NotOffered, false, None), str::to_owned);
                return game_stream(video, audio, route(Some(why), None));
            }
        };
        let client = core.nvhttp(&launched.host);
        let (video, audio, playback) = MirrorPlayback::start(client, offer, video, audio, true, first_picture);
        let route = route(None, Some(playback.monitor()));
        Routed {
            video,
            audio,
            route,
            playback: Some(playback),
        }
    }

    /// Once a second: `game`'s running totals with those of the route that
    /// plays instead, the route's name, and whether that is another one.
    pub fn tick(&self, game: StreamStats) -> (StreamStats, String, bool) {
        let status = self.monitor.as_ref().and_then(RouteMonitor::status);
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        let label = self.label(status.as_ref());
        let changed = last.label != label;
        last.label.clone_from(&label);
        let stats = match status {
            Some(status) => last.count(game, status),
            None => game,
        };
        (stats, label, changed)
    }

    fn label(&self, status: Option<&RouteStatus>) -> String {
        if let Some(why) = &self.kept {
            return format!("GameStream ({why})");
        }
        match status {
            Some(RouteStatus {
                playing: Route::WebTransport,
                ..
            }) => "WebTransport".into(),
            Some(RouteStatus {
                reason: Some(why),
                gave_up,
                ..
            }) => {
                format!("GameStream ({})", reason(*why, *gave_up, self.format.get()))
            }
            _ => "GameStream (trying WebTransport)".into(),
        }
    }

    /// The end of the stream, for its report. `playback` has stopped.
    pub fn report(&self, playback: Option<&MirrorPlayback>, started: Instant, report: &mut StreamReport) {
        let status = playback.map(MirrorPlayback::status);
        report.field(SECTION, "at the end", self.label(status.as_ref()));
        let (Some(playback), Some(status)) = (playback, status) else {
            return;
        };
        playback.record(report, started);
        for line in playback.sink_inputs() {
            info!("{line}");
        }
        let counters = status.webtransport;
        report.field(
            SECTION,
            "WebTransport video received",
            format!("{:.1} MB", counters.bytes as f64 / 1e6),
        );
        report.field(SECTION, "WebTransport pictures lost", counters.lost);
        report.field(SECTION, "WebTransport keyframe requests", counters.keyframe_requests);
        if let Some(first) = counters.first_picture {
            report.field(
                SECTION,
                "first WebTransport picture",
                format!(
                    "{:.0} ms",
                    first.saturating_duration_since(started).as_secs_f64() * 1000.0
                ),
            );
            report.field(SECTION, "transport totals in this report", "the GameStream copy only");
            let shown = self.last.lock().unwrap_or_else(|p| p.into_inner()).at_the_end(status);
            report.frame_totals(shown.frames, shown.dropped_waiting_idr, shown.lost_frames);
        }
    }
}

impl Counted {
    /// Adds what the playing route did since the last time. Both send the same
    /// stream, so what the other one received or lost was not on screen.
    /// WebTransport's losses are only those that GameStream didn't show either.
    fn count(&mut self, game: StreamStats, now: RouteStatus) -> StreamStats {
        let (game_before, before) = self.before.replace((game, now)).unwrap_or((
            StreamStats::default(),
            RouteStatus {
                gamestream_pictures: 0,
                webtransport: WebTransportCounters::default(),
                ..now
            },
        ));
        let since = |field: fn(&StreamStats) -> u64| field(&game).saturating_sub(field(&game_before));
        let (web, web_before) = (now.webtransport, before.webtransport);
        let web_pictures = web.pictures.wrapping_sub(web_before.pictures);
        let web_lost = web.lost.saturating_sub(web_before.lost);
        let mut shown = self.shown;
        // Around a change to GameStream both can miss the same pictures.
        shown.lost_frames += match now.playing {
            Route::WebTransport => web_lost,
            Route::GameStream => web_lost.max(since(|s| s.lost_frames)),
        };
        match now.playing {
            Route::GameStream if web_pictures == 0 => {
                shown.frames += since(|s| s.frames);
                shown.bytes += since(|s| s.bytes);
                shown.recovered_packets += since(|s| s.recovered_packets);
                shown.dropped_waiting_idr += since(|s| s.dropped_waiting_idr);
                shown.idr_requests += since(|s| s.idr_requests);
            }
            // A second with pictures from both counts each once.
            playing => {
                let game_pictures = now.gamestream_pictures.wrapping_sub(before.gamestream_pictures);
                shown.frames += u64::from(web_pictures) + u64::from(game_pictures);
                if playing == Route::WebTransport {
                    shown.bytes += web.bytes.saturating_sub(web_before.bytes);
                    shown.recovered_packets += web.repaired.saturating_sub(web_before.repaired);
                    shown.idr_requests += web.keyframe_requests.saturating_sub(web_before.keyframe_requests);
                } else {
                    shown.bytes += since(|s| s.bytes);
                    shown.recovered_packets += since(|s| s.recovered_packets);
                    shown.idr_requests += since(|s| s.idr_requests);
                }
            }
        }
        self.shown = shown;
        StreamStats {
            frames: shown.frames,
            bytes: shown.bytes,
            lost_frames: shown.lost_frames,
            recovered_packets: shown.recovered_packets,
            dropped_waiting_idr: shown.dropped_waiting_idr,
            idr_requests: shown.idr_requests,
            ..game
        }
    }

    /// Adds the pictures since the last second. GameStream's transport totals
    /// aren't at hand any more, only what it gave the decoder.
    fn at_the_end(&mut self, now: RouteStatus) -> StreamStats {
        let (game, before) = self.before.map_or((StreamStats::default(), 0), |(game, before)| {
            (game, before.gamestream_pictures)
        });
        let web_before = self.before.map_or(0, |(_, before)| before.webtransport.pictures);
        let mut shown = self.count(game, now);
        if now.playing == Route::GameStream && now.webtransport.pictures == web_before {
            shown.frames += u64::from(now.gamestream_pictures.wrapping_sub(before));
        }
        shown
    }
}

#[cfg(test)]
mod tests {
    use hestia_core::{CodecPreference, VideoRange};

    use super::*;

    #[test]
    fn webtransport_is_asked_for_only_where_it_can_play() {
        let off = StreamSettings::default();
        assert_eq!(request(&off, Some(true)), (MediaMirrorRequest::Off, None));
        let on = StreamSettings {
            streaming_protocol: StreamingProtocol::WebTransport,
            ..off
        };
        let with = |change: fn(&mut StreamSettings)| {
            let mut settings = on.clone();
            change(&mut settings);
            settings
        };
        for (settings, metered, why) in [
            (on.clone(), Some(true), "metered network"),
            (
                with(|s| s.audio = AudioLayout::Surround51),
                None,
                "no surround sound over WebTransport",
            ),
        ] {
            assert_eq!(request(&settings, metered), (MediaMirrorRequest::Off, Some(why)));
        }
        // The host may stream another format than these.
        for settings in [
            on.clone(),
            with(|s| s.video_range = VideoRange::Hdr),
            with(|s| s.codec = CodecPreference::Av1),
            with(|s| s.codec = CodecPreference::PyroWave),
        ] {
            for metered in [None, Some(false)] {
                assert_eq!(request(&settings, metered), (MediaMirrorRequest::Native, None));
            }
        }
    }

    #[test]
    fn an_unsupported_format_is_named() {
        let format = |codec, ten_bit, yuv444| VideoFormat { codec, ten_bit, yuv444 };
        for (format, why) in [
            (format(VideoCodec::Av1, false, false), "no AV1 over WebTransport"),
            (
                format(VideoCodec::PyroWave, false, false),
                "no PyroWave over WebTransport",
            ),
            (
                format(VideoCodec::Hevc, true, false),
                "no 10-bit video over WebTransport",
            ),
            (
                format(VideoCodec::Hevc, false, true),
                "no 4:4:4 video over WebTransport",
            ),
        ] {
            assert_eq!(reason(GameStreamReason::UnsupportedFormat, true, Some(&format)), why);
        }
    }

    #[test]
    fn the_player_is_told_what_helps_once_webtransport_gave_up() {
        use GameStreamReason::*;
        for (why, retrying, gave_up) in [
            (
                FellBack,
                "WebTransport stopped",
                "WebTransport stopped: leave and resume",
            ),
            (
                TooLossy,
                "WebTransport lost or delayed too much",
                "WebTransport too lossy: leave and resume",
            ),
            (
                NotReady,
                "WebTransport did not start",
                "WebTransport did not start: leave and resume",
            ),
            // Another connection doesn't help here.
            (
                NoAnswer { port: 48_010 },
                "UDP port 48010 did not answer",
                "UDP port 48010 did not answer",
            ),
        ] {
            assert_eq!(reason(why, false, None), retrying);
            assert_eq!(reason(why, true, None), gave_up);
        }
    }

    #[test]
    fn the_totals_follow_the_route_that_plays() {
        let mut counted = Counted::default();
        // Totals of both routes, and the pictures each gave the decoder.
        let mut tick = |playing, game: [u64; 3], played: u32, web: [u64; 3]| {
            let game = StreamStats {
                frames: game[0],
                bytes: game[1],
                lost_frames: game[2],
                rtt_ms: 7,
                ..Default::default()
            };
            let status = RouteStatus {
                playing,
                reason: None,
                gave_up: false,
                gamestream_pictures: played,
                webtransport: WebTransportCounters {
                    pictures: web[0] as u32,
                    bytes: web[1],
                    lost: web[2],
                    ..Default::default()
                },
            };
            let shown = counted.count(game, status);
            assert_eq!(shown.rtt_ms, 7);
            [shown.frames, shown.bytes, shown.lost_frames]
        };
        use Route::{GameStream, WebTransport};
        assert_eq!(tick(GameStream, [60, 600, 1], 60, [0, 90, 0]), [60, 600, 1]);
        assert_eq!(tick(GameStream, [120, 1200, 1], 120, [0, 700, 0]), [120, 1200, 1]);
        // It takes over in the middle of a second.
        assert_eq!(tick(WebTransport, [180, 1800, 1], 150, [30, 1300, 0]), [180, 1800, 1]);
        // Losses on the copy that isn't shown don't count, and those shown do.
        assert_eq!(tick(WebTransport, [190, 1900, 51], 150, [88, 1900, 2]), [238, 2400, 3]);
        // GameStream paused or blocked: the pictures still come.
        assert_eq!(tick(WebTransport, [190, 1900, 51], 150, [148, 2500, 2]), [298, 3000, 3]);
        // Back on GameStream after a gap of 15 pictures, 9 of which GameStream lost too.
        assert_eq!(tick(GameStream, [240, 2400, 60], 180, [160, 2600, 17]), [340, 3500, 18]);
        assert_eq!(tick(GameStream, [300, 3000, 62], 240, [160, 2600, 17]), [400, 4100, 20]);
        // A gap that began in the second before.
        assert_eq!(
            tick(WebTransport, [300, 3000, 62], 240, [220, 3200, 17]),
            [460, 4700, 20]
        );
        assert_eq!(tick(GameStream, [345, 3450, 62], 285, [220, 3200, 32]), [505, 5150, 35]);
    }

    #[test]
    fn webtransport_counts_from_the_first_second_to_the_last_picture() {
        let status = |playing, gamestream_pictures, pictures, lost, keyframe_requests| RouteStatus {
            playing,
            reason: None,
            gave_up: false,
            gamestream_pictures,
            webtransport: WebTransportCounters {
                pictures,
                lost,
                keyframe_requests,
                ..Default::default()
            },
        };
        // GameStream's copy stops at the takeover, but had losses of its own.
        let game = StreamStats {
            frames: 1,
            lost_frames: 30,
            idr_requests: 9,
            ..Default::default()
        };
        let mut counted = Counted::default();
        let shown = counted.count(game, status(Route::WebTransport, 1, 50, 2, 1));
        assert_eq!((shown.frames, shown.lost_frames, shown.idr_requests), (51, 2, 1));
        let shown = counted.at_the_end(status(Route::WebTransport, 1, 80, 3, 1));
        assert_eq!((shown.frames, shown.lost_frames), (81, 3));

        let mut counted = Counted::default();
        counted.count(game, status(Route::GameStream, 1, 0, 0, 0));
        let shown = counted.at_the_end(status(Route::GameStream, 25, 0, 0, 0));
        assert_eq!((shown.frames, shown.lost_frames), (25, 30));
    }
}
