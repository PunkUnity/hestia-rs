//! Mapping between core types and the port's view models (`crate::ui`).

use hestia_core::nvhttp::{AppInfo, codecs};
use hestia_core::{
    AudioLayout, CodecPreference, HostRecord, HostSnapshot, LaunchMode, MediaEncryptionPolicy, Preset, StreamSettings,
    StreamingProtocol, VideoRange, VideoScale,
};

use crate::ui::{AppCard, HostCard, SettingsForm, View};

pub const RESOLUTIONS: [(u32, u32); 4] = [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)];
pub const FRAME_RATES: [u32; 5] = [30, 60, 90, 120, 144];
pub const VIDEO_SCALES: [VideoScale; 3] = [VideoScale::Fit, VideoScale::Fill, VideoScale::Stretch];
const MIN_BITRATE_KBPS: u32 = 500;
const MAX_BITRATE_KBPS: u32 = 3_000_000;

/// Resolution and frame-rate choices: the common ones, this display's
/// native mode and whatever is currently set (a preset may pick an
/// uncommon size), narrowest first.
pub fn mode_options(native: Option<(u32, u32, u32)>, s: &StreamSettings) -> (Vec<(u32, u32)>, Vec<u32>) {
    let mut sizes: Vec<(u32, u32)> = RESOLUTIONS.to_vec();
    let mut rates: Vec<u32> = FRAME_RATES.to_vec();
    if let Some((w, h, hz)) = native {
        sizes.push((w, h));
        rates.push(hz);
        rates.extend(variable_refresh_rate(hz));
    }
    sizes.push((s.width, s.height));
    rates.push(s.fps);
    sizes.sort_unstable();
    sizes.dedup();
    rates.sort_unstable();
    rates.dedup();
    (sizes, rates)
}

/// The frame rate for variable refresh on a desktop screen of up to `hz`: a
/// little slower, so that no picture has to queue for the screen.
fn variable_refresh_rate(hz: u32) -> Option<u32> {
    (cfg!(target_os = "linux") && (100..=600).contains(&hz)).then(|| hz - (hz * hz).div_ceil(3_600))
}

fn frame_rate_label(fps: u32, native: Option<(u32, u32, u32)>) -> String {
    if native.is_some_and(|(_, _, hz)| variable_refresh_rate(hz) == Some(fps)) {
        format!("{fps} fps (for variable refresh)")
    } else {
        format!("{fps} fps")
    }
}

pub fn resolution_label((w, h): (u32, u32), native: Option<(u32, u32, u32)>) -> String {
    if native.is_some_and(|(nw, nh, _)| (nw, nh) == (w, h)) {
        format!("{w} × {h} (native)")
    } else {
        format!("{w} × {h}")
    }
}

/// The numbers in a label, e.g. "2400 × 1080 (native)" → [2400, 1080].
fn numbers(label: &str) -> Vec<u32> {
    label
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok())
        .collect()
}

/// "2560x1080" (also with ×, *, spaces) → an encoder-friendly size: both
/// sides even and within what hosts accept.
pub fn parse_resolution(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split(['x', 'X', '×', '*']).map(|p| p.trim().parse::<u32>().ok());
    let (Some(Some(w)), Some(Some(h)), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    ((320..=7680).contains(&w) && (200..=4320).contains(&h)).then_some((w & !1, h & !1))
}

/// Kbps from the form's Mbps.
pub fn bitrate_from_mbps(mbps: f32) -> u32 {
    ((mbps * 1_000.0).round() as u32).clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS)
}

pub fn preset_hint(native: Option<(u32, u32, u32)>) -> String {
    match native {
        Some((w, h, hz)) => format!("This display: {w} × {h} at {hz} Hz"),
        None => "This display's mode is unknown; presets assume 1920 × 1080 at 60 Hz".to_owned(),
    }
}
pub const AUDIO_LAYOUTS: [AudioLayout; 3] = [AudioLayout::Stereo, AudioLayout::Surround51, AudioLayout::Surround71];

/// The host page's line under the name: the address in use and, once the
/// host has answered, its version.
pub fn host_detail(snapshot: &HostSnapshot) -> String {
    match &snapshot.info {
        Some(info) => format!("{} · {}", snapshot.record.address, info.app_version),
        None => snapshot.record.address.clone(),
    }
}

pub fn host_card(record: &HostRecord, snapshot: Option<&HostSnapshot>, checking: bool) -> HostCard {
    let online = snapshot.is_some_and(|s| s.online);
    let paired = snapshot.map_or(
        record.is_paired(),
        |s| if s.online { s.paired } else { record.is_paired() },
    );
    let caps = snapshot.and_then(|s| s.capabilities.as_ref());
    // Hermes preflight: only meaningful for a paired, reachable host.
    let (health, health_text) = match snapshot {
        Some(s) if s.online && s.paired => crate::hostinfo::health(s.diagnostics.as_ref()),
        _ => (0, None),
    };
    let status = match snapshot {
        None if checking => "Contacting host…".to_owned(),
        None => String::new(),
        Some(s) if !s.online => s.error.clone().unwrap_or_else(|| "Offline".into()),
        Some(s) => {
            let busy = s.info.as_ref().is_some_and(|i| i.is_busy());
            if !s.paired && record.is_paired() {
                "The host no longer recognises this device. Tap to pair again.".into()
            } else if !s.paired {
                "Tap to pair".into()
            } else if let Some(e) = s.info.as_ref().and_then(|i| i.secure_error.as_ref()) {
                format!("Paired, but the host's secure port isn't answering (busy starting an app?): {e}")
            } else if busy {
                "An app is running".into()
            } else {
                health_text.unwrap_or_else(|| "Ready".into())
            }
        }
    };
    HostCard {
        id: record.id.clone(),
        name: record.display_name().to_owned(),
        address: record.active_address().to_string(),
        online,
        checking: checking && snapshot.is_none(),
        paired,
        hermes: caps.is_some(),
        version: caps.map(|c| c.server_version.clone()).unwrap_or_default(),
        status,
        health,
    }
}

/// Short capability labels shown under the host name on the apps page.
pub fn host_chips(snapshot: &HostSnapshot) -> Vec<String> {
    let mut chips: Vec<String> = Vec::new();
    match &snapshot.capabilities {
        Some(caps) => {
            let f = &caps.features;
            chips.push(if caps.server_version.is_empty() {
                "Hermes".into()
            } else {
                format!("Hermes {}", caps.server_version)
            });
            if f.virtual_display {
                let backends = f.virtual_display_backend.join("/").replace("hermes_kms", "Hermes-KMS");
                chips.push(if backends.is_empty() {
                    "Virtual display".into()
                } else {
                    format!("Virtual display · {backends}")
                });
            }
            if f.hdr_mode_control {
                chips.push("HDR".into());
            }
            if f.gamescope_session {
                chips.push("Gamescope".into());
            }
            if f.clipboard_sync {
                chips.push("Clipboard".into());
            }
            if caps.limits.max_width > 0 {
                chips.push(format!(
                    "Up to {}×{} @ {}",
                    caps.limits.max_width, caps.limits.max_height, caps.limits.max_fps
                ));
            }
        }
        None => chips.push("GameStream host".into()),
    }
    if let Some(info) = &snapshot.info {
        chips.extend(codecs::describe(info.codec_mode_support).into_iter().map(str::to_owned));
    }
    chips
}

pub fn app_card(app: &AppInfo, running_app: u32) -> AppCard {
    AppCard {
        id: app.id as i32,
        title: app.title.clone(),
        art: None,
        running: running_app != 0 && running_app == app.id,
        hdr: app.hdr_supported,
    }
}

/// Decodes box art off the UI thread into raw RGBA.
pub fn decode_art(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let image = image::load_from_memory(bytes).ok()?;
    let rgba = image.thumbnail(360, 480).to_rgba8();
    let (w, h) = rgba.dimensions();
    Some((rgba.into_raw(), w, h))
}

// Every build lists every codec. Whether PyroWave is actually usable on this
// device is a runtime question (`pyrowave_supported` below): an unsupported
// device keeps the entry, greyed out and marked, rather than losing it.
fn client_codecs() -> impl Iterator<Item = CodecPreference> {
    CodecPreference::ALL.into_iter()
}

/// The codec a persisted or imported preference resolves to on this device.
/// Only PyroWave can be unavailable: the runtime probe answers that, and an
/// unusable preference lands on the default (Auto).
pub(crate) fn client_codec(codec: CodecPreference) -> CodecPreference {
    if codec == CodecPreference::PyroWave && !hestia_media::video_decoder::pyrowave_device_supported() {
        return CodecPreference::default();
    }
    codec
}

/// The settings form for `s` on a display whose native mode is `native`.
pub fn settings_form(s: &StreamSettings, native: Option<(u32, u32, u32)>) -> SettingsForm {
    settings_form_with(s, native, hestia_media::video_decoder::pyrowave_device_supported())
}

/// Like [`settings_form`], with the PyroWave device probe result supplied by
/// the caller so tests do not depend on this machine's GPU.
fn settings_form_with(s: &StreamSettings, native: Option<(u32, u32, u32)>, pyrowave_supported: bool) -> SettingsForm {
    let (sizes, rates) = mode_options(native, s);
    let index = |found: Option<usize>| found.unwrap_or(0) as i32;
    SettingsForm {
        resolution_options: sizes.iter().map(|&m| resolution_label(m, native)).collect(),
        fps_options: rates.iter().map(|&fps| frame_rate_label(fps, native)).collect(),
        preset: index(Preset::ALL.iter().position(|&p| p == s.preset)),
        preset_hint: preset_hint(native),
        video_scale: s.video_scale.index(),
        resolution: index(sizes.iter().position(|&m| m == (s.width, s.height))),
        fps: index(rates.iter().position(|&f| f == s.fps)),
        bitrate_mbps: s.bitrate_kbps as f32 / 1000.0,
        metered_bitrate_mbps: s.metered_bitrate_kbps as f32 / 1000.0,
        codec_options: client_codecs()
            .map(|codec| match codec {
                CodecPreference::PyroWave if !pyrowave_supported => "PyroWave (unsupported)".into(),
                CodecPreference::PyroWave => "PyroWave (SDR)".into(),
                _ => codec.label().into(),
            })
            .collect(),
        // A stale PyroWave selection on a device that cannot use it shows as
        // Auto; the entry stays in the list, greyed out, for future devices.
        codec: index(match s.codec {
            CodecPreference::PyroWave if !pyrowave_supported => None,
            other => client_codecs().position(|c| c == other),
        }),
        // Always the index into codec_options now; the UI blocks Auto for
        // that codec and greys the entry out when unsupported.
        pyrowave_index: client_codecs()
            .position(|c| c == CodecPreference::PyroWave)
            .map(|i| i as i32),
        pyrowave_supported,
        audio: index(AUDIO_LAYOUTS.iter().position(|&a| a == s.audio)),
        video_range: index(VideoRange::ALL.iter().position(|&mode| mode == s.video_range)),
        hdr_game_mapping: s.hdr_game_mapping,
        virtual_display: s.virtual_display,
        prefer_vulkan_video: s.prefer_vulkan_video,
        host_audio: s.play_audio_on_host,
        microphone: s.microphone,
        media_encryption: index(
            MediaEncryptionPolicy::ALL
                .iter()
                .position(|&policy| policy == s.media_encryption),
        ),
        streaming_protocol: index(
            StreamingProtocol::ALL
                .iter()
                .position(|&protocol| protocol == s.streaming_protocol),
        ),
        gamescope: s.launch_mode == LaunchMode::Gamescope,
        optimize: s.optimize_game_settings,
        clipboard: s.clipboard_sync,
        show_stats_overlay: s.show_stats_overlay,
        stats_layout: s.stats_layout as i32,
        stats_position: s.stats_position as i32,
        gamepad_source: s.gamepad_source.index(),
        show_report: s.show_stream_report,
        show_menu_button: s.show_menu_button,
        hardware_decoding: s.hardware_decoding,
        gpu_video: s.gpu_video,
        direct_video: s.direct_video,
        allow_tearing: s.allow_tearing,
        follow_host_rhythm: s.follow_host_rhythm,
        system_keys: s.system_keys,
        controller_model: s.controller_model.map_or(0, |model| model as i32),
        controller_rumble: s.controller_rumble,
        device_motion: s.device_motion,
        frame_pacing: index(hestia_core::FramePacing::ALL.iter().position(|&p| p == s.frame_pacing)),
        show_video_through_loss: s.show_video_through_loss,
        strict_gpu_only: s.strict_gpu_only,
        vulkan_decode: s.vulkan_decode,
        draw_host_cursor: s.draw_host_cursor,
        orientation: index(
            hestia_core::StreamOrientation::ALL
                .iter()
                .position(|&o| o == s.orientation),
        ),
    }
}

/// The provisional fixed rate for a PyroWave session that would otherwise be
/// adaptive. PyroWave has no measured bpp band (intra-only), so the settings
/// UI blocks Auto for it; switching to it while adaptive lands here instead.
/// One bit per pixel per second of geometry — sized for at least a gigabit or
/// WiFi 6 link, PyroWave's assumed home (the codec's author works at 100+
/// Mbit/s with ~1.5 bpp as "hard to tell artifacts"): ~31 Mbps at 1080p60,
/// ~55 at 1440p60, ~124 at 4K60. Replace with a measured band once one
/// exists; the metered cap still applies downstream in fixed mode.
fn pyrowave_fallback_kbps(width: u32, height: u32, fps: u32) -> u32 {
    const PYROWAVE_FALLBACK_BPP: f64 = 1.0;
    let kbps = f64::from(width) * f64::from(height) * f64::from(fps) * PYROWAVE_FALLBACK_BPP / 1000.0;
    ((kbps / 100.0).round() * 100.0) as u32
}

/// The settings `form` describes, over `base` (fields the form lacks).
pub fn settings_from_form(form: &SettingsForm, base: &StreamSettings) -> StreamSettings {
    let pick = |i: i32, len: usize| (i.max(0) as usize).min(len - 1);
    let chosen = |options: &[String], index: i32| {
        options
            .get(index.max(0) as usize)
            .map(|label| numbers(label))
            .unwrap_or_default()
    };
    let (width, height) = match chosen(&form.resolution_options, form.resolution)[..] {
        [w, h, ..] if w > 0 && h > 0 => (w, h),
        _ => (base.width, base.height),
    };
    let fps = match chosen(&form.fps_options, form.fps)[..] {
        [f, ..] if f > 0 => f,
        _ => base.fps,
    };
    // An unsupported device never reaches a PyroWave stream, even from a
    // stale form or an imported profile: the probe result on the form gates
    // the choice.
    let codec = match client_codecs().nth(form.codec.max(0) as usize) {
        Some(CodecPreference::PyroWave) if !form.pyrowave_supported => CodecPreference::default(),
        other => other.unwrap_or_default(),
    };
    let mut bitrate_kbps = if form.bitrate_mbps > 0.0 {
        bitrate_from_mbps(form.bitrate_mbps)
    } else {
        0
    };
    // PyroWave has no adaptive band, and the UI blocks Auto for it: a session
    // reaching here with the adaptive marker lands on a provisional rate.
    if codec == CodecPreference::PyroWave && bitrate_kbps == 0 {
        bitrate_kbps = pyrowave_fallback_kbps(width, height, fps).max(MIN_BITRATE_KBPS);
    }
    StreamSettings {
        width,
        height,
        fps,
        // Zero is the adaptive marker: the form's "0.0 Mbps" (the slider's
        // left end, or the editor's Adaptive button) must survive the clamp.
        bitrate_kbps,
        metered_bitrate_kbps: if form.metered_bitrate_mbps > 0.0 {
            bitrate_from_mbps(form.metered_bitrate_mbps)
        } else {
            0
        },
        preset: Preset::ALL[pick(form.preset, Preset::ALL.len())],
        video_scale: VIDEO_SCALES[pick(form.video_scale, VIDEO_SCALES.len())],
        codec,
        audio: AUDIO_LAYOUTS[pick(form.audio, AUDIO_LAYOUTS.len())],
        video_range: VideoRange::ALL
            .get(form.video_range as usize)
            .copied()
            .unwrap_or(base.video_range),
        hdr_game_mapping: form.hdr_game_mapping,
        virtual_display: form.virtual_display,
        prefer_vulkan_video: form.prefer_vulkan_video,
        play_audio_on_host: form.host_audio,
        microphone: form.microphone,
        media_encryption: MediaEncryptionPolicy::ALL
            .get(form.media_encryption as usize)
            .copied()
            .unwrap_or(base.media_encryption),
        streaming_protocol: StreamingProtocol::ALL
            .get(form.streaming_protocol as usize)
            .copied()
            .unwrap_or(base.streaming_protocol),
        launch_mode: if form.gamescope {
            LaunchMode::Gamescope
        } else {
            LaunchMode::Normal
        },
        optimize_game_settings: form.optimize,
        clipboard_sync: form.clipboard,
        show_stats_overlay: form.show_stats_overlay,
        stats_layout: hestia_core::StatsLayout::ALL
            .get(form.stats_layout as usize)
            .copied()
            .unwrap_or(base.stats_layout),
        stats_position: hestia_core::StatsPosition::ALL
            .get(form.stats_position as usize)
            .copied()
            .unwrap_or(base.stats_position),
        gamepad_source: hestia_core::settings::GamepadSource::ALL
            .get(form.gamepad_source as usize)
            .copied()
            .unwrap_or(base.gamepad_source),
        show_stream_report: form.show_report,
        show_menu_button: form.show_menu_button,
        hardware_decoding: form.hardware_decoding,
        gpu_video: form.gpu_video,
        direct_video: form.direct_video,
        allow_tearing: form.allow_tearing,
        follow_host_rhythm: form.follow_host_rhythm,
        system_keys: form.system_keys,
        controller_model: hestia_core::stream::input::ControllerModel::ALL
            .into_iter()
            .find(|m| *m as i32 == form.controller_model),
        controller_rumble: form.controller_rumble,
        device_motion: form.device_motion,
        frame_pacing: hestia_core::FramePacing::ALL
            .get(form.frame_pacing as usize)
            .copied()
            .unwrap_or_default(),
        show_video_through_loss: form.show_video_through_loss,
        strict_gpu_only: form.strict_gpu_only,
        vulkan_decode: form.vulkan_decode,
        draw_host_cursor: form.draw_host_cursor,
        orientation: hestia_core::StreamOrientation::ALL
            [pick(form.orientation, hestia_core::StreamOrientation::ALL.len())],
        ..base.clone()
    }
}

/// Shows `s` in the settings form and updates the picture scale.
/// A preset shows what it means on this display, whatever screen it was saved on.
pub fn load_settings_into(ui: &dyn View, s: &StreamSettings, native: Option<(u32, u32, u32)>) {
    let mut s = s.clone();
    if let Some(native) = native {
        hestia_core::presets::fit(&mut s, native, crate::platform::native_rate_known());
    }
    ui.show_settings(settings_form(&s, native));
    ui.set_stream_video_scale(s.video_scale.index());
}

/// The settings as the form shows them now, over `base`.
pub fn read_settings_from(ui: &dyn View, base: &StreamSettings) -> StreamSettings {
    settings_from_form(&ui.settings_form(), base)
}

/// "Hestia 0.1.0 (abc1234)"; CI sets HESTIA_BUILD_ID to the commit.
pub fn version_text() -> String {
    let build = option_env!("HESTIA_BUILD_ID")
        .filter(|id| !id.is_empty())
        .map_or_else(|| "local build".to_owned(), |id| id.chars().take(7).collect());
    format!("Hestia {} ({build})", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod mode_tests {
    use super::*;

    #[test]
    fn options_include_native_and_current_modes_once() {
        let mut s = StreamSettings::default();
        (s.width, s.height, s.fps) = (2146, 964, 60);
        let (sizes, rates) = mode_options(Some((2400, 1080, 120)), &s);
        assert_eq!(
            sizes,
            vec![
                (1280, 720),
                (1920, 1080),
                (2146, 964),
                (2400, 1080),
                (2560, 1440),
                (3840, 2160)
            ]
        );
        assert_eq!(rates, vec![30, 60, 90, 116, 120, 144]);
        for (hz, fps) in [(60, None), (120, Some(116)), (144, Some(138)), (240, Some(224))] {
            assert_eq!(variable_refresh_rate(hz), fps);
        }
        let label = frame_rate_label(116, Some((2400, 1080, 120)));
        assert_eq!(label, "116 fps (for variable refresh)");
        assert_eq!(numbers(&label), vec![116]);
        assert_eq!(frame_rate_label(120, Some((2400, 1080, 120))), "120 fps");
        assert_eq!(
            resolution_label((2400, 1080), Some((2400, 1080, 120))),
            "2400 × 1080 (native)"
        );
        assert_eq!(numbers("2400 × 1080 (native)"), vec![2400, 1080]);
        assert_eq!(numbers("120 fps"), vec![120]);
    }

    #[test]
    fn custom_resolutions() {
        assert_eq!(parse_resolution("2560x1080"), Some((2560, 1080)));
        assert_eq!(parse_resolution(" 1366 × 768 "), Some((1366, 768)));
        assert_eq!(parse_resolution("1365*767"), Some((1364, 766)), "made even");
        assert_eq!(parse_resolution("8000x1000"), None);
        assert_eq!(parse_resolution("1920"), None);
        assert_eq!(parse_resolution("1920x1080x3"), None);
        assert_eq!(parse_resolution("wide"), None);
    }

    #[test]
    fn another_screen_keeps_what_the_form_was_edited_to() {
        let laptop = Some((1920, 1200, 60));
        let mut edited = StreamSettings::default();
        (edited.width, edited.height, edited.fps, edited.bitrate_kbps) = (1920, 1200, 60, 33_000);
        edited.microphone = true;
        let form = settings_form_with(&edited, laptop, true);
        let read = settings_from_form(&form, &StreamSettings::default());
        let form = settings_form_with(&read, Some((3840, 2160, 165)), true);
        assert_eq!(settings_from_form(&form, &StreamSettings::default()), edited);
        assert_eq!(form.preset_hint, "This display: 3840 × 2160 at 165 Hz");
        assert_eq!(form.resolution_options[form.resolution as usize], "1920 × 1200");
        assert!(form.resolution_options.iter().any(|o| o == "3840 × 2160 (native)"));
        assert!(form.fps_options.iter().any(|o| o == "165 fps"));
    }

    #[test]
    fn the_settings_form_round_trips() {
        let native = Some((2400, 1080, 120));
        let mut s = StreamSettings::default();
        (s.width, s.height, s.fps, s.bitrate_kbps) = (2400, 1080, 120, 3_000_000);
        s.metered_bitrate_kbps = 1_024_123;
        s.video_range = VideoRange::Hdr10Plus;
        s.hdr_game_mapping = false;
        s.gpu_video = false;
        s.direct_video = false;
        s.allow_tearing = true;
        s.follow_host_rhythm = true;
        s.system_keys = false;
        s.frame_pacing = hestia_core::FramePacing::Balanced;
        s.controller_model = Some(hestia_core::stream::input::ControllerModel::DualShock4);
        s.controller_rumble = false;
        s.device_motion = true;
        s.show_video_through_loss = true;
        s.strict_gpu_only = true;
        s.vulkan_decode = true;
        s.show_stats_overlay = false;
        s.stats_layout = hestia_core::StatsLayout::Vertical;
        s.stats_position = hestia_core::StatsPosition::BottomCenter;
        s.orientation = hestia_core::StreamOrientation::Portrait;
        s.launch_mode = LaunchMode::Gamescope;
        s.gamepad_source = hestia_core::settings::GamepadSource::All;
        s.media_encryption = MediaEncryptionPolicy::Require;
        s.streaming_protocol = StreamingProtocol::WebTransport;
        let form = settings_form_with(&s, native, true);
        assert_eq!(
            form.resolution_options[form.resolution as usize],
            "2400 × 1080 (native)"
        );
        assert_eq!(form.fps_options[form.fps as usize], "120 fps");
        assert_eq!(settings_from_form(&form, &StreamSettings::default()), s);
        // Out-of-range choices keep the base's mode.
        let broken = SettingsForm {
            resolution: 99,
            fps: -1,
            media_encryption: -1,
            streaming_protocol: -1,
            gamepad_source: -1,
            ..form
        };
        let back = settings_from_form(&broken, &s);
        assert_eq!((back.width, back.height), (s.width, s.height));
        assert_eq!(back.fps, 30, "a negative index picks the first rate");
        assert_eq!(back.media_encryption, MediaEncryptionPolicy::Require);
        assert_eq!(back.streaming_protocol, StreamingProtocol::WebTransport);
        assert_eq!(back.gamepad_source, s.gamepad_source);
    }

    #[test]
    fn bitrate_keeps_kilobit_precision() {
        assert_eq!(bitrate_from_mbps(46.25), 46_250);
        assert_eq!(bitrate_from_mbps(3.5), 3_500);
        assert_eq!(bitrate_from_mbps(23.611), 23_611);
        assert_eq!(bitrate_from_mbps(0.0), 500);
        assert_eq!(bitrate_from_mbps(3_000.0), 3_000_000);
        assert_eq!(bitrate_from_mbps(3_000.5), 3_000_000);
    }

    #[test]
    fn pyrowave_selection_lands_adaptive_on_a_fallback_rate() {
        // PyroWave has no adaptive band: the adaptive marker (0 kbps) cannot
        // survive a form that selects it, and lands on the provisional
        // format-aware rate instead.
        let base = StreamSettings::default();
        let mut form = settings_form_with(&base, None, true);
        let pyrowave_index = form.pyrowave_index.expect("the entry is always listed");
        form.codec = pyrowave_index;
        form.bitrate_mbps = 0.0; // the adaptive marker
        let s = settings_from_form(&form, &base);
        assert_eq!(s.codec, CodecPreference::PyroWave);
        assert_eq!(
            s.bitrate_kbps,
            pyrowave_fallback_kbps(base.width, base.height, base.fps)
        );
        assert_ne!(s.bitrate_kbps, 0, "the marker must not survive a PyroWave selection");
        // A fixed rate is untouched, and other codecs keep the marker.
        form.bitrate_mbps = 15.0;
        assert_eq!(settings_from_form(&form, &base).bitrate_kbps, 15_000);
        form.codec = 0; // Auto
        form.bitrate_mbps = 0.0;
        assert_eq!(settings_from_form(&form, &base).bitrate_kbps, 0);
    }

    #[test]
    fn unsupported_pyrowave_stays_listed_but_cannot_be_chosen() {
        // The runtime probe result gates usability, not visibility: the entry
        // remains in the list, marked, and every path that could still name
        // PyroWave (a stale form, an imported profile) lands on Auto.
        let base = StreamSettings::default();
        let mut stale = base.clone();
        stale.codec = CodecPreference::PyroWave;
        let form = settings_form_with(&stale, None, false);
        let pyrowave_index = form.pyrowave_index.expect("the entry is always listed");
        assert_eq!(form.codec_options[pyrowave_index as usize], "PyroWave (unsupported)");
        assert_eq!(form.codec, 0, "a stale selection shows as Auto");
        let mut forced = form.clone();
        forced.codec = pyrowave_index;
        forced.bitrate_mbps = 15.0;
        let s = settings_from_form(&forced, &base);
        assert_eq!(s.codec, CodecPreference::Auto);
        // The supported path keeps the normal label and choice.
        let ok = settings_form_with(&base, None, true);
        assert_eq!(ok.codec_options[pyrowave_index as usize], "PyroWave (SDR)");
        assert!(ok.pyrowave_supported);
        assert!(!form.pyrowave_supported);
    }
}
