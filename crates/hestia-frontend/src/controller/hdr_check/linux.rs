//! What Linux needs for an HDR stream, asked the way a launch asks: the
//! compositor, the window's renderer and the decoders under this host's
//! settings. Nothing is launched and no surface is made.

use std::sync::Arc;

use hestia_core::nvhttp::{ServerInfo, codecs};
use hestia_core::{CodecPreference, StreamSettings, VideoRange};
use hestia_media::native_picture::GpuOutput;
use hestia_media::wayland_colour::{ColourManagement, HdrOutput, HdrShown};
use hestia_media::{FrameDecoder, VideoCodec, VideoFormat};

use crate::presentation::GpuWindow;
use crate::video_backend::StreamVideo;

/// A decoder by name and the codecs it decodes in 10 bits, or why it can't.
type Device = (String, Result<Vec<VideoCodec>, String>);

pub(super) struct Client {
    output: HdrOutput,
    compositor: Result<ColourManagement, String>,
    /// What the window has for a 10-bit surface, or why it can't have one.
    window: Option<Result<String, String>>,
    devices: Vec<Device>,
    /// The 10-bit formats a launch with HDR on would offer the host.
    pub(super) formats: Vec<VideoFormat>,
    /// The decoder that launch would take, or why it would not start.
    decoder: Result<String, String>,
    /// The formats that failed their trial, and without any that passed, what
    /// else is missing apart from the screens.
    missing: Vec<String>,
}

fn name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "H.264",
        VideoCodec::Hevc => "HEVC",
        VideoCodec::Av1 => "AV1",
        VideoCodec::PyroWave => "PyroWave",
    }
}

fn names(codecs: impl IntoIterator<Item = VideoCodec>) -> String {
    codecs.into_iter().map(name).collect::<Vec<_>>().join(", ")
}

impl Client {
    /// Opens decoders and asks the compositor: not on the UI thread.
    pub(super) fn probe(settings: &StreamSettings, window: &GpuWindow) -> Self {
        let mut hdr = settings.clone();
        hdr.video_range = VideoRange::Hdr;
        // What this device can do: PyroWave is only tried in 10 bits for a
        // host that has it.
        let host = ServerInfo {
            pyrowave_hdr10: true,
            ..Default::default()
        };
        let mut client = Self {
            output: HdrOutput::current(),
            compositor: ColourManagement::query(),
            window: window.status.ten_bit_window(),
            devices: devices(settings, window),
            formats: Vec::new(),
            decoder: Err(String::new()),
            missing: Vec::new(),
        };
        client.decoder = StreamVideo::for_launch(&mut hdr, window, &host).map(|video| {
            let (mut decoder, mut formats) = video.decoder;
            formats.retain(|format| format.ten_bit);
            (client.formats, client.missing) = tried(decoder.as_mut(), formats, settings);
            decoder.name().to_owned()
        });
        // Nothing was offered, so nothing was tried. Would it decode?
        let untried = client.formats.is_empty() && client.missing.is_empty();
        if settings.hardware_decoding && settings.codec == CodecPreference::PyroWave {
            let works = if untried {
                hestia_media::video_decoder::check_pyrowave_ten_bit(
                    settings.width,
                    settings.height,
                    gpu_output(settings, window),
                    settings.strict_gpu_only,
                )
            } else {
                Ok(())
            };
            client
                .devices
                .push(("PyroWave runtime".into(), works.map(|()| vec![VideoCodec::PyroWave])));
        } else if settings.hardware_decoding && untried {
            client.missing = failures(settings, window, &client.devices);
        }
        if client.formats.is_empty() {
            let renderer = GpuOutput::new(window.status.clone());
            client.missing.extend(missing(settings, &renderer, &client.devices));
        }
        client
    }

    fn shown(&self) -> Result<HdrShown, String> {
        self.output
            .shows(self.compositor.as_ref().map_err(String::as_str))?
            .in_window(self.window.as_ref())
    }

    pub(super) fn lines(&self, settings: &StreamSettings) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(if settings.video_range.is_hdr() {
            "HDR in this host's settings: on.".into()
        } else {
            "HDR in this host's settings: off, so its streams are SDR. To change that, turn on HDR (beta) under \
             Settings → High Definition Media, or in the host's stream profile if it has one. The rest of this check \
             is for HDR turned on."
                .to_owned()
        });
        if let Some(note) = self.output.note() {
            lines.push(format!("Test override: {note}."));
        }
        lines.extend(screens(&self.compositor, HdrSwitch::here()));
        if let Some(window) = &self.window {
            lines.push(match window {
                Ok(found) => format!("10-bit surface for the window: {found}."),
                Err(why) => format!("10-bit surface for the window: not possible ({why})."),
            });
        }
        for (device, ten_bit) in &self.devices {
            lines.push(match ten_bit {
                Ok(codecs) if codecs.is_empty() => format!("10-bit decoding, {device}: none."),
                Ok(codecs) => {
                    let codecs = names(codecs.iter().copied());
                    // Neither this trial nor a stream's asks for the size.
                    let untested = if device.starts_with(VULKAN) {
                        ", says its driver. Only a stream can tell whether that works at this resolution"
                    } else {
                        ""
                    };
                    format!("10-bit decoding, {device}: {codecs}{untested}.")
                }
                Err(why) => format!("10-bit decoding, {device}: not available ({why})."),
            });
        }
        lines.push(match &self.decoder {
            Err(why) => format!("This device: a stream with these settings does not start. {why}"),
            Ok(decoder) if !self.formats.is_empty() => format!(
                "This device: HDR10 via {}, decoded by {decoder}.",
                names(self.formats.iter().map(|format| format.codec))
            ),
            Ok(_) => {
                let mut missing = self.missing.clone();
                missing.extend(self.shown().err());
                if missing.is_empty() {
                    missing.push("no decoder offers it, and the log says why".into());
                }
                format!("This device: no HDR10 now. Missing: {}.", missing.join("; "))
            }
        });
        if !self.formats.is_empty() && !self.missing.is_empty() {
            lines.push(format!("Not usable: {}.", self.missing.join("; ")));
        }
        lines.push("This device supports HDR10+: no. Hestia shows HDR10 on Linux, not HDR10+.".into());
        lines
    }

    /// What a stream to `host` would be now.
    pub(super) fn verdict(&self, settings: &StreamSettings, host: &ServerInfo) -> Vec<String> {
        let pyrowave = settings.codec == CodecPreference::PyroWave;
        let hdr = settings.video_range.is_hdr();
        // The video goes on an HDR surface, as far as can be told here.
        let mut surface = false;
        let stream = if pyrowave && host.codec_mode_support & codecs::SCM_PYROWAVE == 0 {
            "does not start, because PyroWave is chosen and the host doesn't offer it"
        } else if self.decoder.is_err() {
            // Not in SDR either.
            "does not start, for the reason above"
        } else if !hdr {
            "SDR, because HDR is off in this host's settings"
        } else if pyrowave && !host.pyrowave_hdr10 {
            "SDR, because this host has no HDR for PyroWave"
        } else if self.formats.is_empty() {
            "SDR, because this device has no HDR10 now, for the reasons above"
        } else if !hestia_core::stream::sdp::can_negotiate_hdr(
            &self.formats,
            host.codec_mode_support,
            host.pyrowave_hdr10,
        ) {
            "SDR, because the host offers no 10-bit codec that works on this device"
        } else {
            match self.shown() {
                Ok(HdrShown::Hdr) => {
                    surface = true;
                    "HDR10, shown as HDR"
                }
                Ok(HdrShown::ToneMapped) => "HDR10, tone-mapped to SDR in the window",
                // The screens changed while this ran.
                Err(_) => "SDR, because the screens changed during this check",
            }
        };
        let mut lines = vec![format!("A stream now: {stream}.")];
        if stream.starts_with("HDR10") {
            let rest = if surface {
                ", which codec it settles on, and whether the desktop accepts Hestia's HDR surface (if not, the video \
                 is tone-mapped to SDR)"
            } else {
                " and which codec it settles on"
            };
            lines.push(format!(
                "Only a stream can tell the rest: whether the host's own screen is in HDR mode (if not, it sends \
                 SDR){rest}. The stream report says what happened."
            ));
        }
        lines
    }
}

const VULKAN: &str = "Vulkan Video";

fn gpu_output(settings: &StreamSettings, window: &GpuWindow) -> Option<Arc<GpuOutput>> {
    settings
        .gpu_video
        .then(|| Arc::new(GpuOutput::new(window.status.clone())))
}

/// The trial of each format that a stream makes before its first picture:
/// those that pass, and why the others don't.
fn tried(
    decoder: &mut dyn FrameDecoder,
    formats: Vec<VideoFormat>,
    settings: &StreamSettings,
) -> (Vec<VideoFormat>, Vec<String>) {
    let mut failed = Vec::new();
    let mut works = formats;
    works.retain(
        |&format| match decoder.configure(format, settings.width, settings.height, settings.fps) {
            Ok(()) => true,
            Err(why) => {
                failed.push(format!("{} in 10 bits fails at this mode ({why})", name(format.codec)));
                false
            }
        },
    );
    (works, failed)
}

/// The same trial when HDR can't be shown now, of the decoder that an HDR
/// stream would take: Vulkan Video if it has 10 bits, else VA-API.
fn failures(settings: &StreamSettings, window: &GpuWindow, devices: &[Device]) -> Vec<String> {
    let output = gpu_output(settings, window);
    let vulkan = devices
        .iter()
        .any(|(device, codecs)| device.starts_with(VULKAN) && codecs.as_ref().is_ok_and(|c| !c.is_empty()));
    let choice: Option<hestia_media::DecoderChoice> = if vulkan {
        #[cfg(feature = "vulkan-video")]
        let choice = output.and_then(|output| hestia_media::vulkan_video::probe_for_check(Default::default(), output));
        #[cfg(not(feature = "vulkan-video"))]
        let choice = None;
        choice
    } else {
        #[cfg(feature = "vaapi")]
        let choice = hestia_media::vaapi::probe(Default::default(), output);
        #[cfg(not(feature = "vaapi"))]
        let choice = {
            let _ = output;
            None
        };
        choice
    };
    let Some((mut decoder, _)) = choice else {
        return Vec::new();
    };
    if settings.strict_gpu_only
        && let Err(why) = decoder.require_gpu_output()
    {
        return vec![why];
    }
    let mut formats = [VideoCodec::Hevc, VideoCodec::Av1]
        .into_iter()
        .map(|codec| VideoFormat {
            codec,
            ten_bit: true,
            yuv444: false,
        })
        .collect::<Vec<_>>();
    formats.retain(|&format| decoder.supports(format));
    tried(decoder.as_mut(), formats, settings).1
}

/// The decoders a stream with `settings` asks, whether or not HDR can be
/// shown. PyroWave has no such list: opening its decoder is the check.
fn devices(settings: &StreamSettings, window: &GpuWindow) -> Vec<Device> {
    let mut devices = Vec::new();
    if !settings.hardware_decoding || settings.codec == CodecPreference::PyroWave {
        return devices;
    }
    let output = gpu_output(settings, window);
    if settings.tries_vulkan_decode() {
        #[cfg(feature = "vulkan-video")]
        let found = match &output {
            Some(output) if !output.ten_bit_dmabuf() => {
                Err("the window's GPU renderer doesn't import 10-bit DMA-BUFs".to_owned())
            }
            Some(output) => hestia_media::vulkan_video::ten_bit_device(output),
            None => Err("GPU video is off in the settings".to_owned()),
        };
        #[cfg(not(feature = "vulkan-video"))]
        let found: Result<(String, Vec<VideoCodec>), String> = Err("not in this build".into());
        devices.push(match found {
            Ok((device, codecs)) => (device, Ok(codecs)),
            Err(why) => (VULKAN.into(), Err(why)),
        });
    }
    #[cfg(feature = "vaapi")]
    devices.push(match hestia_media::vaapi::ten_bit_device(output.as_deref()) {
        Some((device, codecs)) => (device, Ok(codecs)),
        None => ("VA-API".into(), Err("no device works, and the log says why".into())),
    });
    #[cfg(not(feature = "vaapi"))]
    {
        let _ = output;
        devices.push(("VA-API".into(), Err("not in this build".into())));
    }
    devices
}

/// Why a launch offers no 10-bit format, apart from the screens.
fn missing(settings: &StreamSettings, renderer: &GpuOutput, devices: &[Device]) -> Vec<String> {
    let mut missing = Vec::new();
    if !settings.hardware_decoding {
        missing.push("hardware decoding is off in the settings".into());
    } else if devices
        .iter()
        .all(|(_, codecs)| codecs.as_ref().map_or(true, Vec::is_empty))
    {
        missing.push("a decoder for 10-bit video that works here".into());
    }
    if !settings.gpu_video {
        missing.push("GPU video is off in the settings".into());
    } else if !renderer.ten_bit() {
        missing.push("the window's GPU renderer doesn't draw 10-bit pictures".into());
    } else if settings.codec != CodecPreference::PyroWave // Its own check covers this.
        && settings.strict_gpu_only
        && !renderer.ten_bit_dmabuf()
    {
        missing.push("Strict GPU-only is on, and 10-bit pictures would be copied through CPU memory".into());
    }
    missing
}

/// Where a desktop has the switch for a screen's HDR mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::controller) enum HdrSwitch {
    DisplaySettings,
    /// `cm` of the monitor in its config. Hyprland's own switch to HDR
    /// (`render.cm_auto_hdr`) waits for an app that shows HDR, which Hestia
    /// only does on a screen in HDR mode.
    Hyprland,
    /// `output <name> hdr on`, in its config or through swaymsg.
    Sway,
}

impl HdrSwitch {
    /// On the desktop Hestia runs on.
    pub(in crate::controller) fn here() -> Self {
        if cfg!(test) {
            // The same on every desktop.
            return Self::DisplaySettings;
        }
        match std::env::var("XDG_CURRENT_DESKTOP") {
            Ok(desktop) if !desktop.is_empty() => Self::of(&desktop),
            // Sway started without a login screen doesn't set it.
            _ if std::env::var_os("SWAYSOCK").is_some() => Self::Sway,
            _ => Self::DisplaySettings,
        }
    }

    /// `desktop`: `XDG_CURRENT_DESKTOP`, names separated by colons.
    fn of(desktop: &str) -> Self {
        let is = |name: &str| desktop.split(':').any(|d| d.eq_ignore_ascii_case(name));
        if is("Hyprland") {
            Self::Hyprland
        } else if is("sway") {
            Self::Sway
        } else {
            Self::DisplaySettings
        }
    }

    /// For the notice of a launch.
    pub(in crate::controller) fn notice(self) -> &'static str {
        match self {
            Self::DisplaySettings => {
                "No screen of this device is in HDR mode. Turn on HDR in its display settings. Streaming in SDR."
            }
            Self::Hyprland => {
                "No screen of this device is in HDR mode. In Hyprland's config, set cm to hdr for the monitor. \
                 Streaming in SDR."
            }
            Self::Sway => {
                "No screen of this device is in HDR mode. In Sway, turn it on with: output <name> hdr on. \
                 Streaming in SDR."
            }
        }
    }

    /// For the compatibility check.
    fn how(self) -> &'static str {
        match self {
            Self::DisplaySettings => {
                "To use HDR, turn it on for the screen in the display settings (KDE Plasma 6: System Settings → \
                 Display → Enable HDR; GNOME: Settings → Displays → HDR). A screen without that switch has no HDR here."
            }
            Self::Hyprland => {
                "To use HDR, set cm to hdr for the monitor in Hyprland's config (hyprland.lua: cm = \"hdr\" in \
                 hl.monitor; hyprland.conf: cm, hdr at the end of the monitor line). Hyprland's automatic HDR doesn't \
                 start for Hestia, which waits for a screen in HDR mode."
            }
            Self::Sway => {
                "To use HDR, turn it on for the screen in Sway: output <name> hdr on, in its config or after swaymsg. \
                 The screen and Sway's renderer must support it."
            }
        }
    }
}

/// The screens and what the compositor does with HDR video.
fn screens(compositor: &Result<ColourManagement, String>, switch: HdrSwitch) -> Vec<String> {
    let colour = match compositor {
        Ok(colour) => colour,
        Err(why) => {
            return vec![format!(
                "Screens: unknown ({why}). HDR needs a Wayland desktop with HDR support."
            )];
        }
    };
    if colour.version.is_none() {
        return vec![
            "Screens: this desktop has no colour management for apps (wp_color_manager_v1), so it can't show HDR \
             video. A desktop with HDR support, such as KDE Plasma 6 or a recent GNOME, is needed."
                .into(),
        ];
    }
    let list = |hdr: bool| {
        let screens = colour.outputs.iter().filter(|o| o.failed.is_none() && o.hdr() == hdr);
        screens.map(|o| o.name.as_str()).collect::<Vec<_>>().join(", ")
    };
    let (hdr, sdr) = (list(true), list(false));
    let mut lines = Vec::new();
    if !hdr.is_empty() {
        lines.push(format!("Screens in HDR mode: {hdr}."));
    }
    if !sdr.is_empty() {
        lines.push(format!("Screens not in HDR mode: {sdr}."));
    }
    for (screen, why) in colour
        .outputs
        .iter()
        .filter_map(|o| Some((&o.name, o.failed.as_ref()?)))
    {
        lines.push(format!("Screen {screen}: its mode is unknown ({why})."));
    }
    if !colour.takes_hdr_video() {
        lines.push(
            "This desktop doesn't take HDR (PQ BT.2020) video from apps. A newer version of it, or another desktop, \
             may."
                .into(),
        );
    } else if hdr.is_empty() {
        lines.push(switch.how().into());
    } else {
        lines.push(match colour.video_peak() {
            Some(peak) => format!("HDR video may get up to {peak} cd/m² bright on the dimmest screen in HDR mode."),
            None => "How bright HDR video may get: unknown, the desktop and the monitor don't say.".into(),
        });
    }
    lines.push(format!("Compositor: {}.", colour.summary()));
    lines
}

#[cfg(test)]
mod tests {
    use hestia_core::nvhttp::codecs::{SCM_AV1_MAIN10, SCM_HEVC_MAIN10, SCM_PYROWAVE};
    use hestia_media::wayland_colour::OutputColour;
    use hestia_media::{DecodedFrame, EncodedFrame};
    use wayland_protocols::wp::color_management::v1::client::wp_color_manager_v1::{
        Feature, Primaries, RenderIntent, TransferFunction,
    };

    use super::super::HdrCheck;
    use super::*;

    fn screen(name: &str, transfer_function: TransferFunction) -> OutputColour {
        OutputColour {
            name: name.into(),
            transfer_function: Some(transfer_function),
            luminances: Some((50, 10_000, 203)),
            target_luminance: Some((5, 1000)),
            ..Default::default()
        }
    }

    fn desktop(outputs: Vec<OutputColour>) -> Result<ColourManagement, String> {
        Ok(ColourManagement {
            version: Some(1),
            features: vec![Feature::Parametric],
            transfer_functions: vec![TransferFunction::St2084Pq],
            primaries: vec![Primaries::Bt2020],
            intents: vec![RenderIntent::Perceptual],
            outputs,
        })
    }

    fn sdr_desktop() -> Result<ColourManagement, String> {
        desktop(vec![screen("DP-1", TransferFunction::Gamma22)])
    }

    fn hdr_desktop() -> Result<ColourManagement, String> {
        desktop(vec![
            screen("DP-1", TransferFunction::St2084Pq),
            screen("HDMI-A-1", TransferFunction::Gamma22),
        ])
    }

    const HEVC: VideoFormat = VideoFormat {
        codec: VideoCodec::Hevc,
        ten_bit: true,
        yuv444: false,
    };

    /// A device that decodes 10-bit HEVC and, as a launch does, offers it
    /// when it can be shown.
    fn client(compositor: Result<ColourManagement, String>, output: HdrOutput) -> Client {
        let mut client = Client {
            output,
            compositor,
            window: Some(Ok("found".into())),
            devices: vec![("VA-API on test".into(), Ok(vec![VideoCodec::Hevc]))],
            formats: Vec::new(),
            decoder: Ok("VA-API (hardware)".into()),
            missing: Vec::new(),
        };
        if client.shown().is_ok() {
            client.formats.push(HEVC);
        }
        client
    }

    fn settings(video_range: VideoRange) -> StreamSettings {
        StreamSettings {
            video_range,
            ..Default::default()
        }
    }

    fn host(codec_mode_support: u32) -> ServerInfo {
        ServerInfo {
            codec_mode_support,
            ..Default::default()
        }
    }

    /// The whole text for a host with HEVC Main10.
    fn text(check: HdrCheck, client: Client, range: VideoRange) -> String {
        check
            .report(&settings(range), Ok(&host(SCM_HEVC_MAIN10)), client)
            .join("\n")
    }

    fn has(text: &str, parts: &[&str]) {
        for part in parts {
            assert!(text.contains(part), "no {part:?} in:\n{text}");
        }
    }

    #[test]
    fn without_colour_management() {
        let client = client(Ok(ColourManagement::default()), HdrOutput::Auto);
        has(
            &text(HdrCheck::Auto, client, VideoRange::Hdr),
            &[
                "this desktop has no colour management",
                "10-bit decoding, VA-API on test: HEVC.",
                "This device: no HDR10 now. Missing: HDR needs colour management",
                "Best shared format: no shared HDR format",
                "A stream now: SDR, because this device has no HDR10 now",
            ],
        );
        let x11 = self::client(Err("no Wayland session (none)".into()), HdrOutput::Auto);
        has(
            &text(HdrCheck::Auto, x11, VideoRange::Hdr),
            &[
                "Screens: unknown (no Wayland session (none))",
                "A stream now: SDR, because",
            ],
        );
    }

    #[test]
    fn with_only_sdr_screens() {
        has(
            &text(HdrCheck::Auto, client(sdr_desktop(), HdrOutput::Auto), VideoRange::Hdr),
            &[
                "Screens not in HDR mode: DP-1.",
                "turn it on for the screen in the display settings",
                "Missing: no screen is in HDR mode",
                "A stream now: SDR, because this device has no HDR10 now",
            ],
        );
    }

    #[test]
    fn the_advice_fits_the_desktop() {
        for (desktop, switch, part) in [
            ("", HdrSwitch::DisplaySettings, "display settings"),
            ("KDE", HdrSwitch::DisplaySettings, "display settings"),
            ("ubuntu:GNOME", HdrSwitch::DisplaySettings, "display settings"),
            ("Hyprland", HdrSwitch::Hyprland, "set cm to hdr"),
            ("sway:wlroots", HdrSwitch::Sway, "output <name> hdr on"),
        ] {
            assert_eq!(HdrSwitch::of(desktop), switch, "{desktop}");
            assert!(switch.notice().contains(part) && switch.notice().ends_with("Streaming in SDR."));
            assert!(screens(&sdr_desktop(), switch).iter().any(|line| line.contains(part)));
            let hdr = screens(&hdr_desktop(), switch);
            assert!(!hdr.iter().any(|line| line.contains(part)), "{hdr:?}");
        }
    }

    #[test]
    fn with_an_hdr_screen() {
        let hdr = |check, range| text(check, client(hdr_desktop(), HdrOutput::Auto), range);
        let on = hdr(HdrCheck::Auto, VideoRange::Hdr);
        has(
            &on,
            &[
                "HDR in this host's settings: on.",
                "Screens in HDR mode: DP-1.",
                "Screens not in HDR mode: HDMI-A-1.",
                "up to 1000 cd/m²",
                "This device: HDR10 via HEVC, decoded by VA-API (hardware).",
                "Best shared format: HDR10 candidate.",
                "A stream now: HDR10, shown as HDR.",
                "Only a stream can tell",
            ],
        );
        assert!(!on.contains("override"), "{on}");
        // Off in the settings: the same device, but an SDR stream.
        has(
            &hdr(HdrCheck::Hdr10, VideoRange::Sdr),
            &[
                "HDR in this host's settings: off",
                "Best shared format: HDR10 candidate.",
                "A stream now: SDR, because HDR is off",
            ],
        );
        // HDR10+ is HDR10 here, whatever the host has.
        let plus = ServerInfo {
            hevc_hdr10plus_status: Some("available".into()),
            ..host(SCM_HEVC_MAIN10)
        };
        let client = client(hdr_desktop(), HdrOutput::Auto);
        let plus = HdrCheck::Hdr10Plus.report(&settings(VideoRange::Hdr10Plus), Ok(&plus), client);
        has(
            &plus.join("\n"),
            &[
                "This device supports HDR10+: no.",
                "Best shared format: HDR10 candidate.",
                "A stream now: HDR10, shown as HDR.",
            ],
        );
    }

    #[test]
    fn without_a_ten_bit_decoder() {
        let status = std::sync::Arc::new(hestia_media::native_picture::GpuRendererStatus::default());
        let renderer = GpuOutput::new(status.clone());
        let on = settings(VideoRange::Hdr);
        let none: Vec<Device> = vec![("VA-API on test".into(), Ok(Vec::new()))];
        let hevc: Vec<Device> = vec![("VA-API on test".into(), Ok(vec![VideoCodec::Hevc]))];
        assert_eq!(missing(&on, &renderer, &none).len(), 2, "no decoder and no renderer");
        status.ready();
        status.set_ten_bit(true);
        assert!(missing(&on, &renderer, &hevc).is_empty());
        let strict = StreamSettings {
            strict_gpu_only: true,
            ..on.clone()
        };
        has(&missing(&strict, &renderer, &hevc).join("; "), &["Strict GPU-only"]);
        let software = StreamSettings {
            hardware_decoding: false,
            ..on.clone()
        };
        has(
            &missing(&software, &renderer, &[]).join("; "),
            &["hardware decoding is off"],
        );

        let client = Client {
            missing: missing(&on, &renderer, &none),
            devices: none,
            formats: Vec::new(),
            ..client(hdr_desktop(), HdrOutput::Auto)
        };
        has(
            &text(HdrCheck::Auto, client, VideoRange::Hdr),
            &[
                "10-bit decoding, VA-API on test: none.",
                "This device: no HDR10 now. Missing: a decoder for 10-bit video that works here.",
                "A stream now: SDR, because this device has no HDR10 now",
            ],
        );
    }

    #[test]
    fn overrides_are_named_and_followed() {
        let forced = |desktop, output| text(HdrCheck::Auto, client(desktop, output), VideoRange::Hdr);
        has(
            &forced(sdr_desktop(), HdrOutput::Hdr),
            &[
                "Test override: HESTIA_HDR_OUTPUT=hdr",
                "Screens not in HDR mode: DP-1.",
                "A stream now: HDR10, shown as HDR.",
            ],
        );
        let tone_mapped = forced(Ok(ColourManagement::default()), HdrOutput::ToneMap);
        has(
            &tone_mapped,
            &[
                "Test override: HESTIA_HDR_OUTPUT=tonemap",
                "A stream now: HDR10, tone-mapped to SDR in the window.",
                "Only a stream can tell",
            ],
        );
        // It makes none.
        assert!(!tone_mapped.contains("HDR surface"), "{tone_mapped}");
    }

    #[test]
    fn without_an_hdr_surface() {
        let client = Client {
            window: Some(Err("the window is not a Wayland window".into())),
            formats: Vec::new(),
            ..client(hdr_desktop(), HdrOutput::Auto)
        };
        let text = text(HdrCheck::Auto, client, VideoRange::Hdr);
        has(
            &text,
            &[
                "10-bit surface for the window: not possible (the window is not a Wayland window).",
                "This device: no HDR10 now. Missing: the window can't have an HDR surface (the window is not a \
                 Wayland window).",
                "A stream now: SDR, because this device has no HDR10 now",
            ],
        );
        assert!(!text.contains("shown as HDR"), "{text}");
        assert!(!text.contains("whether the desktop accepts"), "{text}");
    }

    /// Lists two codecs, of which only HEVC works.
    struct NoAv1;

    impl FrameDecoder for NoAv1 {
        fn name(&self) -> &'static str {
            "test"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn configure(&mut self, format: VideoFormat, width: u32, height: u32, _: u32) -> Result<(), String> {
            match format.codec {
                VideoCodec::Av1 => Err(format!("no {width}x{height} surface")),
                _ => Ok(()),
            }
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            unreachable!("the trial decodes nothing here")
        }
    }

    #[test]
    fn a_codec_that_fails_its_trial_is_named() {
        let on = settings(VideoRange::Hdr);
        let av1 = VideoFormat {
            codec: VideoCodec::Av1,
            ..HEVC
        };
        let (formats, missing) = tried(&mut NoAv1, vec![HEVC, av1], &on);
        assert_eq!(formats, [HEVC]);
        let client = Client {
            devices: vec![("VA-API on test".into(), Ok(vec![VideoCodec::Hevc, VideoCodec::Av1]))],
            formats,
            missing,
            ..client(hdr_desktop(), HdrOutput::Auto)
        };
        let text = HdrCheck::Auto.report(&on, Ok(&host(SCM_AV1_MAIN10)), client).join("\n");
        has(
            &text,
            &[
                "This device: HDR10 via HEVC, decoded by",
                "Not usable: AV1 in 10 bits fails at this mode (no 1920x1080 surface).",
                "Best shared format: no shared HDR codec.",
                "A stream now: SDR, because the host offers no 10-bit codec that works on this device.",
            ],
        );
    }

    #[test]
    fn what_was_not_tried_is_said() {
        let client = Client {
            devices: vec![
                ("Vulkan Video on test".into(), Ok(vec![VideoCodec::Hevc])),
                ("PyroWave runtime".into(), Err("no such size".into())),
            ],
            ..client(sdr_desktop(), HdrOutput::Auto)
        };
        has(
            &text(HdrCheck::Auto, client, VideoRange::Hdr),
            &[
                "10-bit decoding, Vulkan Video on test: HEVC, says its driver. Only a stream can tell",
                "10-bit decoding, PyroWave runtime: not available (no such size).",
            ],
        );
    }

    #[test]
    fn the_verdict_follows_the_host_and_codec() {
        let client = client(hdr_desktop(), HdrOutput::Auto);
        let hdr = settings(VideoRange::Hdr);
        let first = |settings: &StreamSettings, host: &ServerInfo| client.verdict(settings, host)[0].clone();
        for modes in [SCM_AV1_MAIN10, 0] {
            has(
                &first(&hdr, &host(modes)),
                &["SDR, because the host offers no 10-bit codec"],
            );
        }
        let pyrowave = StreamSettings {
            codec: CodecPreference::PyroWave,
            ..hdr
        };
        has(&first(&pyrowave, &host(SCM_HEVC_MAIN10)), &["doesn't offer it"]);
        has(
            &first(&pyrowave, &host(SCM_PYROWAVE)),
            &["SDR, because this host has no HDR for PyroWave"],
        );
    }
}
