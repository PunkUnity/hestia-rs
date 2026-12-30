//! The stream screen: runs a [`ManagedStream`] after a launch, shows decoded
//! frames and forwards keyboard, mouse and touch input to the host.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use hestia_core::diagnosis::{self, Bottleneck, SpikeHistory};
use hestia_core::report::StatsSample;
use hestia_core::shortcuts::{GamepadAction, ShortcutAction, Shortcuts};
use hestia_core::stream::input::{GamepadInfo, GamepadState, Modifiers, MotionSensor};
use hestia_core::stream::{APP_CLOSED, InputEvent, SessionListener, StreamEvent, StreamStats};
use hestia_core::webtransport_media::MirrorPlayback;
use hestia_core::{CodecPreference, HostSnapshot, LaunchedSession, ManagedStream, StreamHost};
use hestia_core::{StatsLayout, TouchMode, VideoRange};
use hestia_media::{DecodeStats, DecodingSink, VideoCodec, VideoFormat};
use log::{info, warn};

use super::launch::{Launch, LaunchAudio, LaunchStatus, Restart, Resume};
use super::microphone::{self, StreamMicrophone};
use super::report::{self, SharedReport};
use super::route::{Routed, StreamRoute};
use super::{Controller, Shared, shortcut_labels, spawn};
use crate::controller_mouse::{self, ControllerMouse};
use crate::gamepad::{MAX_CONTROLLERS, ShortcutState};
use crate::input::{PointerPhase, RawPointer};
use crate::pad_menu::{self, PadMenu};
use crate::presentation::{HostFollower, Presentation, TenBitShown, UiPresenter};
use crate::stream_input::{self, GestureAction, Held, ImeEvent, Picture, StreamInput, VideoRect};
use crate::ui::{Screen, View};
use crate::video_backend::StreamVideo;
use crate::virtual_pad::PadState;
use crate::{hostinfo, keymap, platform, typing};

/// "yes" when no picture went through CPU memory, "no" otherwise, and "-"
/// before any picture was decoded.
fn pixel_path_verdict(gpu_pictures: u64, cpu_pictures: u64) -> &'static str {
    match (gpu_pictures, cpu_pictures) {
        (0, 0) => "-",
        (_, 0) => "yes",
        _ => "no",
    }
}

/// Whether the on-screen keyboard should type printable ASCII as key taps.
///
/// Hermes on Linux types UTF-8 text as Ctrl+Shift+U, the code point and
/// Return, which only an input method understands: the lock screen and the
/// login greeter see digits and a Return per character, so a password can't
/// be typed and each attempt counts as a failed login. The Hestia API that
/// fills `capabilities` is often unreachable from outside the home network,
/// so the Hermes-only fields of the paired `/serverinfo` count as well.
fn types_ascii_as_keys(snapshot: &HostSnapshot) -> bool {
    snapshot.capabilities.is_some()
        || snapshot
            .info
            .as_ref()
            .is_some_and(|info| info.hevc_hdr10plus_status.is_some() || info.av1_hdr10plus_status.is_some())
}

/// Ends the full screen the stream menu turned on.
pub(super) fn leave_fullscreen(ui: &dyn View) {
    if ui.stream_fullscreen() {
        ui.set_window_fullscreen(false);
        ui.set_stream_fullscreen(false);
    }
}

pub(super) struct ActiveStream {
    launch: Launch,
    /// The app streaming, to start it again after a drop.
    app_id: u32,
    revealed: Arc<AtomicBool>,
    pub(super) generation: u64,
    out: Output,
    /// Feeds the stream's decoders as well, so it stops before the session.
    pub(super) webtransport: Option<MirrorPlayback>,
    route: Arc<Option<StreamRoute>>,
    host_id: String,
    /// Type printable ASCII from the on-screen keyboard as key taps.
    ascii_as_keys: bool,
    input: StreamInput,
    controller_mouse: ControllerMouse,
    pad_shortcuts: [ShortcutState; MAX_CONTROLLERS],
    pad_menu: PadMenu,
    /// Full screen takes the desktop's own key combinations.
    system_keys: bool,
    report: SharedReport,
    codec: VideoCodec,
    pub(super) decode: Arc<DecodeStats>,
    present: Arc<Presentation>,
    /// The audio playback path's counters, for the report at the end.
    audio: Arc<hestia_media::AudioStats>,
    pub(super) microphone: StreamMicrophone,
    /// Bluetooth, Wi-Fi and the audio route while the stream runs.
    radio: Arc<Mutex<RadioWatch>>,
    /// The display's refresh rate while the stream runs.
    #[cfg(target_os = "android")]
    display: platform::DisplayWatch,
    hdr: Arc<Mutex<HdrStatus>>,
    /// The host's notices from preparing the session, shown with the
    /// stream's own notice once the picture is up.
    host_notices: Vec<String>,
    /// The stream's cursor overlay state (cursor mode), shared with the
    /// session listener: local absolute input positions the overlay from
    /// here, on the thread that handles the input.
    cursor: Arc<CursorShared>,
}

impl ActiveStream {
    /// Sends the mouse motion that waits for its packet, before something
    /// that happens where the mouse is now, or that moves it elsewhere.
    fn settle_mouse(&mut self) {
        self.out.send_all(self.input.take_motion(Instant::now()));
    }
}

#[derive(Default)]
struct HdrStatus {
    requested: VideoRange,
    ten_bit: Option<bool>,
    hdr10plus_negotiated: bool,
    host_hdr: Option<bool>,
    dynamic_metadata: bool,
    dolby_vision_negotiated: bool,
    dolby_vision_metadata: bool,
    /// How the last 10-bit picture was shown.
    shown: Option<TenBitShown>,
}

impl HdrStatus {
    fn notice(&self) -> Option<&'static str> {
        if !self.requested.is_hdr() {
            return None;
        }
        match (self.ten_bit, self.host_hdr) {
            (Some(false), _) => Some("The host and device could not negotiate a 10-bit codec. Streaming in SDR."),
            (_, Some(false)) => {
                Some("The host's display is in SDR, so this stream is SDR. For HDR, check the host's display settings.")
            }
            (_, Some(true)) if self.shown == Some(TenBitShown::ToneMapped) => {
                Some("The host sends HDR, but it is shown as SDR here. Check that this screen is in HDR mode.")
            }
            (_, Some(true)) if self.requested == VideoRange::DolbyVision => Some(match self {
                Self {
                    dolby_vision_metadata: true,
                    ..
                } => "Receiving Dolby Vision video and metadata.",
                Self {
                    dolby_vision_negotiated: true,
                    ..
                } => "Receiving HDR10. Waiting for Dolby Vision metadata.",
                Self {
                    dynamic_metadata: true, ..
                } => "Dolby Vision is unavailable for this stream. Receiving HDR10+ video.",
                _ => "Dolby Vision is unavailable for this stream. Receiving HDR10.",
            }),
            (_, Some(true)) if self.dynamic_metadata => Some("Receiving HDR10+ video and dynamic metadata."),
            (_, Some(true)) if self.requested == VideoRange::Hdr10Plus && self.hdr10plus_negotiated => {
                Some("Receiving HDR10. Waiting for HDR10+ metadata.")
            }
            (_, Some(true)) if self.requested == VideoRange::Hdr10Plus => {
                Some("HDR10+ is unavailable for this stream. Receiving HDR10.")
            }
            (_, Some(true)) => Some("Receiving HDR10 video."),
            _ => None,
        }
    }
}

const VIEW_ONLY_NOTICE: &str = "This PC is streaming to itself: picture only, without input or sound.";

/// How often Bluetooth and the Wi-Fi link are read during a stream (the
/// audio route is checked every second, and a change reads them at once).
const RADIO_POLL_SECS: u32 = 5;

/// Bluetooth, Wi-Fi and the audio route while a stream runs. Headphones
/// connected mid-stream are what a report with stalls has to show, so the
/// changes go to the log and the report's events, with their time.
#[derive(Default)]
struct RadioWatch {
    /// As the stream started; empty where the platform can't tell.
    start: Vec<(String, String)>,
    /// As last read.
    last: Vec<(String, String)>,
    /// The audio output last seen (0: not open yet).
    device: i64,
    secs: u32,
    bluetooth_on_secs: u32,
    bluetooth_audio_secs: u32,
    /// The helper's note about the shared band, the first time it came.
    note: Option<String>,
}

impl RadioWatch {
    fn begin(&mut self, radio: Vec<(String, String)>) {
        self.note = platform::radio_value(&radio, "Note").map(str::to_owned);
        self.last = radio.clone();
        self.start = radio;
    }

    /// One second of the stream, with the audio output now: what changed,
    /// for the log. `route` names an output, `read` reads the radios.
    fn tick(
        &mut self,
        device: i64,
        route: impl FnOnce(i64) -> Option<String>,
        read: impl FnOnce() -> Vec<(String, String)>,
    ) -> Vec<String> {
        if self.start.is_empty() {
            return Vec::new();
        }
        self.secs += 1;
        if platform::radio_value(&self.last, "Bluetooth") == Some("on") {
            self.bluetooth_on_secs += 1;
        }
        if platform::radio_value(&self.last, "Bluetooth audio outputs").is_some_and(|o| o != "none") {
            self.bluetooth_audio_secs += 1;
        }
        let mut changes = Vec::new();
        let moved = device > 0 && device != self.device;
        if moved {
            self.device = device;
            if let Some(name) = route(device) {
                changes.push(format!("audio output: {name}"));
            }
        }
        if moved || self.secs.is_multiple_of(RADIO_POLL_SECS) {
            let now = read();
            for (label, value) in &now {
                let before = platform::radio_value(&self.last, label);
                let changed = match label.as_str() {
                    // The signal always moves; the band is what matters.
                    "Wi-Fi" => before.map(platform::wifi_band) != Some(platform::wifi_band(value)),
                    "Note" => {
                        self.note.get_or_insert_with(|| value.clone());
                        false
                    }
                    _ => before != Some(value.as_str()),
                };
                if changed {
                    changes.push(format!("{label}: {value}"));
                }
            }
            if !now.is_empty() {
                self.last = now;
            }
        }
        changes
    }

    /// The report's summary lines for the radios over the whole stream.
    fn totals(&self) -> Vec<(&'static str, String)> {
        let mut lines = Vec::new();
        let of = |secs: u32| format!("{secs} s of {} s", self.secs);
        if self.bluetooth_on_secs > 0 {
            lines.push(("Bluetooth on for", of(self.bluetooth_on_secs)));
        }
        if self.bluetooth_audio_secs > 0 {
            lines.push(("Bluetooth audio connected for", of(self.bluetooth_audio_secs)));
        }
        if platform::radio_value(&self.start, "Note").is_none()
            && let Some(note) = &self.note
        {
            lines.push(("Note", note.clone()));
        }
        lines
    }
}

/// The session's input side: everything for the host goes through here, so
/// it knows which keys and buttons the host holds.
struct Output {
    session: ManagedStream,
    held: Mutex<Held>,
    /// Local commands, as the device settings had them when the stream
    /// started (read once, not on every key).
    shortcuts: Shortcuts,
    controller_model: Option<hestia_core::stream::input::ControllerModel>,
    /// Keys whose press ran a shortcut: their release must not reach the
    /// host either, or it would get a key-up without the key-down.
    swallowed_keys: Mutex<HashSet<u16>>,
}

/// Where a key goes once the stream's own shortcuts are taken out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyRoute {
    /// To the host.
    Host,
    /// Nowhere: the release of a key whose press ran a shortcut.
    Swallow,
    /// A Hestia command; the key stays here.
    Run(ShortcutAction),
}

impl Output {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A release the host has no press for: the menu took that one.
    fn stray(&self, key: u16, pressed: bool) -> bool {
        !pressed && !self.held().holds(key)
    }

    fn send(&self, event: &InputEvent) {
        self.held().track(event);
        self.session.send_input(event);
    }

    fn send_all(&self, events: impl IntoIterator<Item = InputEvent>) {
        for event in events {
            self.send(&event);
        }
    }

    /// A key, with the modifiers held once it went down or up.
    fn send_key(&self, key: u16, pressed: bool) {
        let modifiers = {
            let mut held = self.held();
            held.track(&InputEvent::Key {
                key,
                pressed,
                modifiers: Modifiers::default(),
            });
            held.modifiers()
        };
        self.session.send_input(&InputEvent::Key {
            key,
            pressed,
            modifiers,
        });
    }

    fn modifiers(&self) -> Modifiers {
        self.held().modifiers()
    }

    /// Routes a key past the local shortcuts. A shortcut's press and its
    /// release both stay here; everything else goes to the host.
    fn route_key(&self, key: u16, printed: Option<char>, pressed: bool, modifiers: Modifiers) -> KeyRoute {
        route_key(&self.shortcuts, &mut self.swallowed(), key, printed, pressed, modifiers)
    }

    fn swallowed(&self) -> MutexGuard<'_, HashSet<u16>> {
        self.swallowed_keys.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Lets go of every key and button the host holds.
    fn release_all(&self) {
        let released = self.held().release_all();
        for event in &released {
            self.session.send_input(event);
        }
    }
}

/// [`Output::route_key`], on its parts (for the tests).
fn route_key(
    shortcuts: &Shortcuts,
    swallowed: &mut HashSet<u16>,
    key: u16,
    printed: Option<char>,
    pressed: bool,
    modifiers: Modifiers,
) -> KeyRoute {
    if !pressed {
        return if swallowed.remove(&key) {
            KeyRoute::Swallow
        } else {
            KeyRoute::Host
        };
    }
    match shortcuts.action_for(key, printed, modifiers) {
        Some(action) => {
            swallowed.insert(key);
            KeyRoute::Run(action)
        }
        None => {
            // A press that isn't a shortcut (other modifiers now): if this
            // key's earlier release went elsewhere (focus lost), it must not
            // eat the release of this press and leave the key stuck down.
            swallowed.remove(&key);
            KeyRoute::Host
        }
    }
}

#[derive(Clone)]
struct Totals {
    at: Instant,
    stats: StreamStats,
    decoded: u64,
    decode_us: u64,
    decoder_dropped: u64,
    superseded: u64,
    direct_superseded: u64,
    direct_outputs: Option<u64>,
    direct_releases: Option<u64>,
    direct_surface_generation: Option<u64>,
}

/// The newest cursor state the host published (cursor mode), normalized
/// against the captured output so the overlay can position it against the
/// frame the app shows. `visible` already folds in position validity.
#[derive(Debug, Default, Clone, Copy)]
struct CursorSlot {
    nx: f32,
    ny: f32,
    visible: bool,
}

/// The cursor overlay's state for one stream (cursor mode), shared by the
/// session listener and the active stream. Drawn the Moonlight way: local
/// absolute input positions the overlay directly — the position never makes
/// a round trip through the host, so the arrow moves with the pointer
/// instead of chasing it over the network. The host's `CursorState` is the
/// fallback for pointers we do not drive (trackpad motion, pointer capture,
/// another device's mouse) and keeps a still cursor on screen through its
/// keepalive.
#[derive(Default)]
struct CursorShared {
    /// The newest position for the overlay, normalized against the captured
    /// output. `visible` already folds in validity.
    slot: Mutex<CursorSlot>,
    /// True while a UI callback for the cursor is in flight: a burst of
    /// positions coalesces into one redraw, and the one in flight picks up
    /// whatever arrived since, so a fast-moving pointer never queues a
    /// redraw per message.
    ui_pending: AtomicBool,
    /// When the newest position arrived, local or host. The Stats tick hides
    /// an overlay whose cursor channel went quiet (the host stopped
    /// publishing: the channel died, or the cursor went back into video), so
    /// it would otherwise sit on a position that is no longer real.
    at: Mutex<Option<Instant>>,
    /// When the last local absolute input arrived. Once the user drives the
    /// pointer locally, host states stop positioning the overlay; they only
    /// keep it alive. `None` until the first local input of the stream.
    local_at: Mutex<Option<Instant>>,
    /// True once the host published any cursor state: proof it is in cursor
    /// mode (the video carries no cursor), so the overlay may draw. Without
    /// it, a locally drawn cursor would double a burned-in one.
    mode: AtomicBool,
    /// The overlay's on-screen visibility. When it flips, the platform's own
    /// pointer hides or returns so only one cursor is ever visible.
    shown: AtomicBool,
    /// How many host cursor states arrived this stream. The report counts
    /// them: zero means the cursor channel never reached the client, the
    /// first thing to check when the overlay does not draw.
    received: AtomicU64,
    /// True once the overlay was actually shown at least once — proof the
    /// whole chain (receive, parse, UI callback, slint) worked end to end.
    ever_shown: AtomicBool,
}

impl CursorShared {
    /// Positions the overlay from a local absolute input: `point` relative to
    /// the video, `size` the video's size in the same units. No-ops until the
    /// host confirms cursor mode, so the overlay never doubles a cursor that
    /// is still burned into the video.
    fn local(self: &Arc<Self>, controller: &Shared, point: (f32, f32), size: (f32, f32)) {
        if size.0 < 1.0 || size.1 < 1.0 || !self.mode.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = CursorSlot {
            // The same clamp the absolute pointer packet gets: the overlay
            // must sit where the host puts its cursor, at the video's edge.
            nx: (point.0 / size.0).clamp(0.0, 1.0),
            ny: (point.1 / size.1).clamp(0.0, 1.0),
            visible: true,
        };
        *self.at.lock().unwrap_or_else(|p| p.into_inner()) = Some(now);
        *self.local_at.lock().unwrap_or_else(|p| p.into_inner()) = Some(now);
        self.schedule(controller);
    }

    /// The host's newest cursor state: proof of cursor mode, a position only
    /// while the user has not driven the pointer locally (once they have, the
    /// local position is authoritative and a late host state would drag the
    /// overlay backwards), and a keepalive that holds a still cursor visible.
    fn host(
        self: &Arc<Self>,
        controller: &Shared,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        visible: bool,
        position_valid: bool,
    ) {
        self.mode.store(true, Ordering::Relaxed);
        let n = self.received.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 {
            info!(
                "cursor: host state #1 (x {x}, y {y} of {width}x{height}, visible {visible}, position valid {position_valid})"
            );
        }
        let driven_locally = self.local_at.lock().unwrap_or_else(|p| p.into_inner()).is_some();
        // A degenerate dimension means nothing sane to normalize against;
        // ignore the position, keep the keepalive.
        if !driven_locally && width >= 1 && height >= 1 {
            *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = CursorSlot {
                nx: x as f32 / width as f32,
                ny: y as f32 / height as f32,
                visible: visible && position_valid,
            };
        }
        *self.at.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        self.schedule(controller);
    }

    /// Publishes the newest position to the UI. When the overlay's visibility
    /// flips, the platform's own pointer hides or returns: while the client
    /// draws the host's cursor, the system arrow would be a second cursor on
    /// top of it.
    fn schedule(self: &Arc<Self>, controller: &Shared) {
        if self.ui_pending.swap(true, Ordering::Relaxed) {
            return;
        }
        let shared = self.clone();
        controller.ui(move |ui| {
            // Clear the flag first: a position arriving between here and the
            // slot read schedules its own callback, so no update is lost.
            shared.ui_pending.store(false, Ordering::Relaxed);
            let slot = *shared.slot.lock().unwrap_or_else(|p| p.into_inner());
            if shared.shown.swap(slot.visible, Ordering::Relaxed) != slot.visible {
                platform::set_pointer_hidden(slot.visible);
                if slot.visible {
                    shared.ever_shown.store(true, Ordering::Relaxed);
                }
            }
            ui.set_stream_cursor(slot.visible, slot.nx, slot.ny);
        });
    }

    /// Hides an overlay the Stats tick found stale: the host stopped
    /// publishing states, so its position is no longer real.
    fn hide_stale(self: &Arc<Self>, controller: &Shared) {
        info!("cursor: hiding overlay — no host state for 3 s (channel quiet, or the cursor went back into video)");
        *self.at.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.shown.store(false, Ordering::Relaxed);
        platform::set_pointer_hidden(false);
        controller.ui(|ui| ui.set_stream_cursor(false, 0.0, 0.0));
    }

    /// The stream ended: give the platform's pointer back and clear the
    /// overlay, whatever its last state was.
    fn finish(self: &Arc<Self>, controller: &Shared) {
        self.mode.store(false, Ordering::Relaxed);
        self.shown.store(false, Ordering::Relaxed);
        platform::set_pointer_hidden(false);
        controller.ui(|ui| ui.set_stream_cursor(false, 0.0, 0.0));
    }
}

struct Listener {
    controller: Shared,
    /// The launch this stream belongs to, for [`SessionListener::wanted`].
    launch_seq: u64,
    generation: u64,
    decode: Arc<DecodeStats>,
    /// The picture is on screen.
    revealed: Arc<AtomicBool>,
    /// The stream started in hardware, and nothing has said since that
    /// software took over.
    in_hardware: AtomicBool,
    /// "1920×1080 H264" etc.
    label: String,
    /// Only where WebTransport is chosen.
    route: Arc<Option<StreamRoute>>,
    stats_layout: StatsLayout,
    last: Mutex<Option<Totals>>,
    diagnosis: Mutex<diagnosis::DiagnosisTracker>,
    report: SharedReport,
    present: Arc<Presentation>,
    /// How 10-bit pictures were shown a second ago.
    ten_bit_shown: Mutex<Option<TenBitShown>>,
    target_fps: u32,
    /// The size the stream asked for.
    asked_size: (u32, u32),
    /// The host's screen, once Hermes said it is not what was asked for.
    host_screen: Arc<std::sync::OnceLock<String>>,
    /// PyroWave spends as much on a still picture as on a moving one.
    intra_only: bool,
    spikes: Mutex<SpikeHistory>,
    host_id: String,
    /// Hermes host: ask it how it serves the stream once frames flow.
    hermes: bool,
    /// The stream asked Hermes to prefer its Vulkan Video encoder.
    prefers_vulkan: bool,
    /// Hermes host, also when its Hestia API is out of reach (see
    /// [`types_ascii_as_keys`]).
    ascii_as_keys: bool,
    /// "1920×1080@60 H264", known once the handshake is done.
    video: Mutex<String>,
    first_frame: AtomicBool,
    provenance_requested: AtomicBool,
    // The supervisor can terminate before connect() hands us the session.
    terminated: Mutex<Option<String>>,
    /// Seconds with frames arriving and none decoded, since one last was.
    undecoded_secs: AtomicU32,
    /// The audio playback path's counters (its output, for the radio watch).
    audio: Arc<hestia_media::AudioStats>,
    radio: Arc<Mutex<RadioWatch>>,
    #[cfg(target_os = "android")]
    display: Arc<platform::DisplayRates>,
    hdr: Arc<Mutex<HdrStatus>>,
    /// The stream's cursor overlay state (cursor mode): local absolute input
    /// positions it, host states are the fallback, and the Stats tick hides
    /// it when the channel goes quiet.
    cursor: Arc<CursorShared>,
}

impl Listener {
    fn update_hdr(&self, update: impl FnOnce(&mut HdrStatus)) {
        let notice = {
            let mut status = self.hdr.lock().unwrap_or_else(|p| p.into_inner());
            let before = status.notice();
            update(&mut status);
            status.notice().filter(|after| Some(*after) != before)
        };
        if let Some(notice) = notice {
            let controller = self.controller.clone();
            let generation = self.generation;
            self.controller.ui(move |ui| {
                if ui.screen() == Screen::Stream && controller.stream_is(generation) {
                    controller.toast(notice);
                }
            });
        }
    }

    /// Once a second: Bluetooth turned on, headphones connected, the audio
    /// moving to them, or the Wi-Fi changing band go to the log and the
    /// report's events.
    fn watch_radio(&self) {
        let device = self.audio.device_id.load(Ordering::Relaxed);
        let changes = self.radio.lock().unwrap_or_else(|p| p.into_inner()).tick(
            device,
            platform::audio_output_name,
            platform::radio_summary,
        );
        if changes.is_empty() {
            return;
        }
        let mut r = report::lock(&self.report);
        for change in changes {
            info!("during the stream: {change}");
            r.event(change);
        }
    }

    /// Once a second: says so when software has taken over from the hardware
    /// decoder.
    fn watch_decoder(&self) {
        let decoder = *self.decode.decoder.lock().unwrap_or_else(|p| p.into_inner());
        if software_took_over(&self.in_hardware, self.revealed.load(Ordering::Relaxed), decoder) {
            let notice = "The hardware decoder failed. Decoding in software.";
            warn!("{notice}");
            report::lock(&self.report).event(notice);
            self.controller.show_stream_banner(self.generation, notice.into());
        }
    }

    /// Once a second: new display refresh rates go to the report's events.
    #[cfg(target_os = "android")]
    fn watch_display(&self) {
        let changes = self.display.lock().tick(self.decode.take_display_refresh());
        if !changes.is_empty() {
            let mut r = report::lock(&self.report);
            for (at, change) in changes {
                r.event_at(at, change);
            }
        }
    }

    /// Once frames flow and the RTT has been measured, asks Hermes how it
    /// serves the stream (capture path, encoder, GPU) and shows it briefly.
    fn request_provenance(&self, rtt_ms: u32) {
        if !self.hermes || self.provenance_requested.swap(true, Ordering::Relaxed) {
            return;
        }
        let c = self.controller.clone();
        let host_id = self.host_id.clone();
        let report = self.report.clone();
        let video = self.video.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let generation = self.generation;
        let prefers_vulkan = self.prefers_vulkan;
        let asked = (self.asked_size.0, self.asked_size.1, self.target_fps);
        let host_screen = self.host_screen.clone();
        spawn("hestia-stream-info", move || {
            let Some(core) = c.core() else { return };
            let info = match core.with_api(&host_id, |api| api.stream_info()) {
                Ok(Ok(info)) => info,
                Ok(Err(e)) => return log::debug!("Hermes stream info unavailable: {e}"),
                Err(e) => return log::debug!("Hermes stream info unavailable: {e}"),
            };
            let readiness = info.readiness.as_ref();
            {
                let mut r = report::lock(&report);
                if let Some(check) = readiness {
                    r.field("Hermes stream", "capture check", if check.ok { "ok" } else { "FAILED" });
                    r.field("Hermes stream", "capture", &check.capture);
                    r.field("Hermes stream", "encoder", check.encoder_name());
                    r.field("Hermes stream", "GPU", check.gpu_name());
                    r.field("Hermes stream", "frame seen", check.frame_seen);
                    if !check.failure.is_empty() {
                        r.field("Hermes stream", "failure", &check.failure);
                    }
                }
                if let Some(screen) = info.screen {
                    r.field("Hermes stream", "host screen", screen);
                }
            }
            let screen_note = info
                .screen
                .and_then(|screen| hostinfo::host_screen_note(&screen, asked));
            if let Some(note) = &screen_note {
                let _ = host_screen.set(note.clone());
            }
            let rtt = Some(rtt_ms).filter(|&r| r > 0);
            let Some(mut text) = hostinfo::provenance(readiness, &video, screen_note.as_deref(), rtt) else {
                return log::debug!("Hermes has no capture check for this stream");
            };
            if let Some(check) = readiness.filter(|check| hostinfo::vulkan_preference_unused(check, prefers_vulkan)) {
                let notice = format!("Vulkan Video not used: the host encodes with {}", check.encoder_name());
                report::lock(&report).event(notice.clone());
                text = format!("{notice} · {text}");
            }
            info!("Hermes stream: {text}");
            c.show_stream_banner(generation, text);
        });
    }
}

impl Listener {
    /// Per-second rates from the running totals, with the bottleneck
    /// verdict for that second.
    fn sample(&self, stats: StreamStats) -> Option<(StatsSample, diagnosis::Diagnosis)> {
        #[cfg(target_os = "android")]
        let direct = self.decode.direct_video.counts();
        let now = Totals {
            at: Instant::now(),
            stats,
            decoded: self.decode.decoded.load(Ordering::Relaxed),
            decode_us: self.decode.decode_time_us.load(Ordering::Relaxed),
            decoder_dropped: self.decode.dropped.load(Ordering::Relaxed),
            superseded: self.present.superseded(),
            #[cfg(target_os = "android")]
            direct_superseded: direct.discarded,
            #[cfg(not(target_os = "android"))]
            direct_superseded: 0,
            #[cfg(target_os = "android")]
            direct_outputs: direct.visible_outputs,
            #[cfg(not(target_os = "android"))]
            direct_outputs: None,
            #[cfg(target_os = "android")]
            direct_releases: direct.visible_releases,
            #[cfg(not(target_os = "android"))]
            direct_releases: None,
            #[cfg(target_os = "android")]
            direct_surface_generation: hestia_media::direct_video::surface_generation(),
            #[cfg(not(target_os = "android"))]
            direct_surface_generation: None,
        };
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        let prev = last.replace(now.clone())?;
        let secs = prev.at.elapsed().as_secs_f64().max(0.001);
        let (window, mut sample) = measure(&prev, &now, secs, self.target_fps, self.intra_only);
        let verdict = self.diagnosis.lock().unwrap_or_else(|p| p.into_inner()).sample(&window);
        sample.verdict = match verdict.bottleneck {
            Bottleneck::None => None,
            other => Some(other.label()),
        };
        Some((sample, verdict))
    }

    /// Logs when 10-bit pictures start to be shown another way.
    fn watch_ten_bit(&self) {
        let now = self.present.gpu.ten_bit.latest();
        let before = std::mem::replace(&mut *self.ten_bit_shown.lock().unwrap_or_else(|p| p.into_inner()), now);
        if now != before {
            let shown = now.map_or("10-bit video converted on the CPU", TenBitShown::label);
            let message = format!("picture on this client: {shown}");
            info!("{message}");
            report::lock(&self.report).event(message);
            self.update_hdr(|status| status.shown = now);
        }
    }

    /// Once a second: the totals of the route that plays, and its name for the
    /// overlay. A new route or reason goes to the report's events.
    fn watch_route(&self, stats: StreamStats) -> (StreamStats, Option<String>) {
        let Some(route) = self.route.as_ref() else {
            return (stats, None);
        };
        let (stats, label, changed) = route.tick(stats);
        if changed {
            let message = format!("media route: {label}");
            info!("{message}");
            report::lock(&self.report).event(message);
        }
        (stats, Some(label))
    }

    fn stats_line(&self, route: Option<String>, s: &StatsSample, verdict: &diagnosis::Diagnosis) -> String {
        let mut line = format_stats(
            &self.label,
            self.host_screen.get().map(String::as_str),
            route,
            self.present.gpu.ten_bit.latest(),
            s,
            self.stats_layout,
        );
        let mut spikes = self.spikes.lock().unwrap_or_else(|p| p.into_inner());
        spikes.record(verdict.bottleneck);
        // The host's frame rate can be the game's own: stated without a warning.
        let mark = match verdict.bottleneck {
            Bottleneck::None => None,
            Bottleneck::HostRate => Some(""),
            _ => Some("⚠ "),
        };
        if let Some(mark) = mark {
            line += &format!("\n{mark}{} ({})", verdict.summary, verdict.key_metric);
        }
        if let Some(history) = spikes.summarize() {
            line += &format!("\n{history}");
        }
        line
    }
}

/// The rates between two running totals, `secs` apart, without a verdict.
fn measure(
    prev: &Totals,
    now: &Totals,
    secs: f64,
    target_fps: u32,
    intra_only: bool,
) -> (diagnosis::Window, StatsSample) {
    let delta = |a: u64, b: u64| a.saturating_sub(b);
    let received = delta(now.stats.frames, prev.stats.frames);
    let skipped = delta(now.stats.dropped_waiting_idr, prev.stats.dropped_waiting_idr);
    let lost = delta(now.stats.lost_frames, prev.stats.lost_frames);
    let handoffs = delta(now.decoded, prev.decoded);
    let direct_decoded = now
        .direct_outputs
        .zip(prev.direct_outputs)
        .map(|(now, prev)| delta(now, prev));
    let decoder_paused = (now.direct_outputs.is_some() || prev.direct_outputs.is_some())
        && (now.direct_surface_generation.is_none() || now.direct_surface_generation != prev.direct_surface_generation);
    let direct_superseded = delta(now.direct_superseded, prev.direct_superseded);
    let superseded = delta(now.superseded, prev.superseded) + direct_superseded;
    let host_frames = delta(now.stats.host_latency_frames, prev.stats.host_latency_frames);
    let host_ms = (host_frames > 0)
        .then(|| delta(now.stats.host_latency_us, prev.stats.host_latency_us) as f64 / host_frames as f64 / 1000.0);
    let percent = |part: u64, whole: u64| {
        if whole == 0 {
            0.0
        } else {
            part as f64 * 100.0 / whole as f64
        }
    };
    let mbps = delta(now.stats.bytes, prev.stats.bytes) as f64 * 8.0 / secs / 1e6;
    let window = diagnosis::Window {
        target_fps,
        received_fps: received as f64 / secs,
        decoded_fps: direct_decoded.unwrap_or(handoffs) as f64 / secs,
        decoder_paused,
        decode_ms: if handoffs == 0 {
            0.0
        } else {
            delta(now.decode_us, prev.decode_us) as f64 / handoffs as f64 / 1000.0
        },
        skipped_waiting_idr_fps: skipped as f64 / secs,
        network_drop_pct: percent(lost, received + skipped + lost),
        rtt_ms: now.stats.rtt_ms,
        // Direct output includes frames that were never handed off.
        display_drop_pct: percent(superseded, direct_decoded.unwrap_or(handoffs + direct_superseded)),
        host_ms,
        mbps: (!intra_only).then_some(mbps),
        target_kbps: now.stats.target_kbps,
    };
    let sample = StatsSample {
        fps: window.received_fps,
        assembled_fps: (received + skipped) as f64 / secs,
        mbps,
        rtt_ms: now.stats.rtt_ms,
        rtt_variance_ms: now.stats.rtt_variance_ms,
        fec_recovered: now.stats.recovered_packets,
        lost_frames: now.stats.lost_frames,
        dropped_waiting_idr: now.stats.dropped_waiting_idr,
        idr_requests: now.stats.idr_requests,
        decoded_fps: (!decoder_paused).then_some(window.decoded_fps),
        direct_release_fps: now
            .direct_releases
            .zip(prev.direct_releases)
            .map(|(now, prev)| delta(now, prev) as f64 / secs),
        decode_ms: (!decoder_paused).then_some(window.decode_ms),
        dropped: Some(now.decoder_dropped + now.superseded + now.direct_superseded),
        host_ms,
        input_rtt_ms: (now.stats.input_rtt_us > 0).then(|| now.stats.input_rtt_us as f64 / 1000.0),
        verdict: None,
        target_kbps: now.stats.target_kbps,
    };
    (window, sample)
}

fn format_stats(
    label: &str,
    host_screen: Option<&str>,
    route: Option<String>,
    ten_bit: Option<TenBitShown>,
    sample: &StatsSample,
    layout: StatsLayout,
) -> String {
    let rates = match sample.direct_release_fps {
        Some(fps) => format!("{:.0} in / {fps:.0} released fps", sample.fps),
        None => format!("{:.0} fps", sample.decoded_fps.unwrap_or(sample.fps)),
    };
    // The measured rate next to what the session is steering toward: an
    // adaptation's effect is visible live, not only after the fact.
    let mbps = match sample.target_kbps {
        Some(target) => format!("{:.1} Mbps (target {:.1})", sample.mbps, target as f64 / 1000.0),
        None => format!("{:.1} Mbps", sample.mbps),
    };
    let metrics = [
        Some(label.to_owned()),
        host_screen.map(str::to_owned),
        route,
        ten_bit.map(|shown| shown.label().to_owned()),
        Some(rates),
        Some(mbps),
        Some(format!("RTT {} ms", sample.rtt_ms)),
        Some(format!("decode {:.1} ms", sample.decode_ms.unwrap_or(0.0))),
        sample.host_ms.map(|ms| format!("host {ms:.1} ms")),
        sample.input_rtt_ms.map(|ms| format!("input RTT {ms:.1} ms")),
        Some(format!("FEC {}", sample.fec_recovered)),
        Some(format!("lost {}", sample.lost_frames)),
        Some(format!("IDR skips {}", sample.dropped_waiting_idr)),
        Some(format!("client drops {}", sample.dropped.unwrap_or(0))),
    ];
    let separator = match layout {
        StatsLayout::Horizontal => "  ·  ",
        StatsLayout::Vertical => "\n",
    };
    metrics.into_iter().flatten().collect::<Vec<_>>().join(separator)
}

impl SessionListener for Listener {
    fn wanted(&self) -> bool {
        self.controller.launch_current(self.launch_seq)
    }

    fn on_event(&self, event: StreamEvent) {
        match event {
            StreamEvent::Stats(stats) => {
                self.watch_radio();
                self.watch_decoder();
                #[cfg(target_os = "android")]
                self.watch_display();
                self.watch_ten_bit();
                let (stats, route) = self.watch_route(stats);
                // GameStream's first frame may never come when another route plays.
                if self.first_frame.load(Ordering::Relaxed) || (route.is_some() && stats.frames > 0) {
                    self.request_provenance(stats.rtt_ms);
                }
                if let Some((sample, verdict)) = self.sample(stats) {
                    // Frames arrive, none decode: say so on the picture even
                    // with statistics hidden (it says "Waiting for video").
                    let undecoded = sample.fps >= 10.0 && sample.decoded_fps.is_some_and(|f| f < 0.5);
                    let secs = if undecoded {
                        self.undecoded_secs.fetch_add(1, Ordering::Relaxed) + 1
                    } else if sample.decoded_fps.is_some_and(|f| f >= 0.5) {
                        if self.undecoded_secs.swap(0, Ordering::Relaxed) >= 3 {
                            self.controller.ui(|ui| ui.set_stream_status(String::new()));
                        }
                        0
                    } else {
                        // Hardly any frames came: no reason to take it back.
                        0
                    };
                    if secs == 3 {
                        warn!("frames arrive but none decode: {}", verdict.key_metric);
                        let status = format!("Video arrives but can't be decoded. {}", verdict.summary);
                        self.controller.ui(move |ui| ui.set_stream_status(status));
                    }
                    let line = self.stats_line(route, &sample, &verdict);
                    report::lock(&self.report).sample(sample);
                    self.controller.ui(move |ui| ui.set_stream_stats(line));
                }
                // A cursor overlay left on screen while the host stops
                // publishing states would sit on a stale position (the cursor
                // channel died, or the cursor went back into video). Three
                // seconds covers the host's one-second keepalive with room.
                let stale = self
                    .cursor
                    .at
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .is_some_and(|at| at.elapsed() > Duration::from_secs(3));
                if stale {
                    let controller = self.controller.clone();
                    let cursor = self.cursor.clone();
                    cursor.hide_stale(&controller);
                }
            }
            StreamEvent::FirstFrame => {
                self.first_frame.store(true, Ordering::Relaxed);
                report::lock(&self.report).first_frame();
            }
            StreamEvent::HdrMode(on) => {
                info!("host HDR mode: {on}");
                report::lock(&self.report).event(format!("host HDR mode: {on}"));
                // The metadata is looked for once per stream: what was seen
                // counts again when the host is back in HDR.
                self.update_hdr(|status| status.host_hdr = Some(on));
            }
            StreamEvent::CursorState {
                x,
                y,
                width,
                height,
                visible,
                position_valid,
            } => {
                // The overlay is positioned locally wherever the user drives
                // the pointer (see [`CursorShared::local`]); a host state only
                // positions it while nothing local has, and keeps it alive
                // through the keepalive otherwise.
                let controller = self.controller.clone();
                self.cursor
                    .host(&controller, x, y, width, height, visible, position_valid);
            }
            StreamEvent::DolbyVisionMetadata => {
                let message = "received in-band Dolby Vision Profile 8.1 metadata";
                info!("{message}");
                report::lock(&self.report).event(message);
                self.update_hdr(|status| status.dolby_vision_metadata = true);
            }
            StreamEvent::Hdr10PlusMetadata => {
                info!("received in-band HDR10+ dynamic metadata");
                report::lock(&self.report).event("received in-band HDR10+ dynamic metadata");
                self.update_hdr(|status| status.dynamic_metadata = true);
            }
            StreamEvent::StageStarting(stage) => report::lock(&self.report).event(format!("starting {stage:?}")),
            StreamEvent::BitrateAdaptation {
                from_kbps,
                to_kbps,
                trigger,
                rtt_ms,
            } => {
                // Flight recorder: every adaptive rate change lands in the
                // report's event timeline with its justification, so an
                // on-device run shows exactly what the controller did and why.
                let message = format!("adaptive bitrate: {from_kbps} -> {to_kbps} kbps ({trigger}, rtt {rtt_ms} ms)");
                info!("{message}");
                report::lock(&self.report).event(message);
            }
            StreamEvent::StageFailed(stage, e) => {
                warn!("{stage:?} failed: {e}");
                report::lock(&self.report).event(format!("{stage:?} failed: {e}"));
            }
            StreamEvent::Connected => report::lock(&self.report).event("connected"),
            StreamEvent::Rumble { gamepad, low, high } => platform::rumble(gamepad, low, high),
            StreamEvent::MotionRate { gamepad, sensor, hz } => platform::set_motion_rate(gamepad, sensor, hz),
            StreamEvent::Terminated {
                reason,
                graceful,
                dropped,
            } => {
                info!("stream ended (graceful: {graceful}): {reason}");
                *self.terminated.lock().unwrap_or_else(|p| p.into_inner()) = Some(reason.clone());
                self.controller.end_stream_as(
                    Some(self.generation),
                    Some(reason),
                    false,
                    dropped.then_some(Restart::Drop),
                );
            }
        }
    }
}

/// Why a stream ended, when its device was removed on the host.
const UNPAIRED: &str = "the host no longer accepts this device's pairing";

/// Into a stream, when to say that "Follow the game's rhythm" does nothing.
/// Long enough to go full screen first.
#[cfg(not(target_os = "android"))]
const RHYTHM_SHOWS: Duration = Duration::from_secs(12);

/// How long another screen has to stay before the stream follows it.
const SCREEN_SETTLES: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 500 });

impl Controller {
    #[cfg(target_os = "android")]
    pub fn picture_in_picture_changed(&self, in_pip: bool, dismissed: bool) {
        if let Some(stream) = self.active_stream().as_ref() {
            let mode = if dismissed {
                "dismissed"
            } else if in_pip {
                "entered"
            } else {
                "expanded"
            };
            stream.present.gpu.pip.transition(mode, !dismissed, &stream.report);
        }
    }

    pub(super) fn active_stream(&self) -> std::sync::MutexGuard<'_, Option<ActiveStream>> {
        self.stream.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Cursor mode: local absolute input positions the overlay directly (see
    /// [`CursorShared::local`]). `point` is relative to the video, `size` the
    /// video's size in the same units. Takes the stream lock only to hand out
    /// the shared state, so callers may hold it themselves.
    fn cursor_local(self: &Shared, point: (f32, f32), size: (f32, f32)) {
        let cursor = self.active_stream().as_ref().map(|a| a.cursor.clone());
        if let Some(cursor) = cursor {
            cursor.local(self, point, size);
        }
    }

    /// Stream `generation` is still the one running.
    pub(super) fn stream_is(&self, generation: u64) -> bool {
        self.active_stream()
            .as_ref()
            .is_some_and(|a| a.generation == generation)
    }

    /// The generation of the running stream, if one runs.
    pub(super) fn live_stream_generation(&self) -> Option<u64> {
        self.active_stream().as_ref().map(|a| a.generation)
    }

    /// The host of the running stream.
    pub(super) fn stream_host(&self) -> Option<String> {
        self.active_stream().as_ref().map(|a| a.host_id.clone())
    }

    /// Opens the stream for a launched app; runs on a worker thread (the RTSP
    /// handshake blocks). On success the window switches to the stream view.
    pub(super) fn start_stream(
        self: &Shared,
        host_id: String,
        launched: &LaunchedSession,
        host: StreamHost,
        video: StreamVideo,
        session_report: SharedReport,
        launch: Launch,
    ) -> Result<(), String> {
        let core = self.core().ok_or("Hestia is still starting")?;
        let (decoder, formats) = video.decoder;
        let mut config = launched.stream_config(&formats).map_err(|e| e.to_string())?;
        let view_only = hestia_core::host_is_this_pc(&config.session_url);
        let (ask_microphone, mut microphone_notice) = microphone::wanted(launched.settings.microphone && !view_only);
        config.microphone = ask_microphone;
        let requested = launched.settings.video_range;
        // They need ten bits, and would come before the 8-bit formats that a
        // stream the host has in SDR asks for first.
        if !launched.host_streams_sdr() {
            if matches!(requested, VideoRange::Hdr10Plus | VideoRange::DolbyVision) {
                config.hdr10plus_codecs = video.hdr10plus_codecs.clone();
            }
            config.hevc_dolby_vision = requested == VideoRange::DolbyVision && video.hevc_dolby_vision;
        }
        if requested == VideoRange::DolbyVision {
            report::lock(&session_report).field(
                "Launch",
                "device Dolby Vision Profile 8.1 support",
                video.hevc_dolby_vision,
            );
        }
        // Linux has no HDR10+ or Dolby Vision: those settings mean HDR10 there.
        #[cfg(any(target_os = "android", target_os = "linux"))]
        let standard_hdr = requested == VideoRange::Hdr || (cfg!(target_os = "linux") && requested.is_hdr());
        #[cfg(any(target_os = "android", target_os = "linux"))]
        if launched.request.hdr && launched.settings.hdr_game_mapping {
            let status = if standard_hdr {
                config.hdr_game_peak_nits = crate::platform::hdr_display_peak_nits();
                match config.hdr_game_peak_nits {
                    Some(peak) => format!("{peak} nits available for the host"),
                    None => "display peak unavailable".into(),
                }
            } else {
                "requires standard HDR".into()
            };
            report::lock(&session_report).field("Launch", "HDR10 game tone mapping", status);
        } else if launched.request.hdr && standard_hdr {
            report::lock(&session_report).field("Launch", "HDR10 game tone mapping", "off");
        }
        // Hermes gives its own reason when it prepares an SDR stream.
        let hdr = Arc::new(Mutex::new(HdrStatus {
            requested: if launched.host_streams_sdr() {
                VideoRange::Sdr
            } else {
                requested
            },
            ..Default::default()
        }));
        if cfg!(target_os = "android") && launched.request.hdr {
            report::lock(&session_report).field(
                "Launch",
                "device HDR10+ codecs",
                format!("{:?}", video.hdr10plus_codecs),
            );
        }
        #[cfg(target_os = "android")]
        let config = platform::configure_stream_network(config);
        {
            let mut r = report::lock(&session_report);
            hestia_core::add_stream_config_to_report(&config, decoder.name(), &mut r);
            r.requested_fps(config.fps);
        }
        let generation = self.stream_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let present = Arc::new(Presentation::new(
            generation,
            video.gpu,
            launched.settings.allow_tearing,
            launched.settings.frame_pacing,
        ));
        self.gpu_window.set_active(&present);
        let sink = DecodingSink::new(
            decoder,
            Box::new(UiPresenter {
                ui: self.handle(),
                presentation: present.clone(),
                follower: (cfg!(target_os = "linux") && launched.settings.follow_host_rhythm)
                    .then(|| HostFollower::start(self.handle(), present.clone()))
                    .flatten(),
            }),
        );
        sink.set_strict_gpu_only(launched.settings.strict_gpu_only);
        #[cfg(target_os = "android")]
        sink.set_held_debug(platform::held_debug_active());
        let decode = sink.stats();
        let (audio_sink, audio) = if view_only {
            (Box::<hestia_media::null::NullAudioSink>::default() as _, Arc::default())
        } else {
            hestia_media::default_audio_sink_with_stats()
        };
        let radio = Arc::new(Mutex::new(RadioWatch::default()));
        let stream_width = config.width;
        let size = format!("{}×{}", config.width, config.height);
        // One lock for both: a state guard taken inside the struct literal
        // below lives until the end of the statement, so a second one there
        // would wait on the first forever.
        let (hermes, ascii_as_keys) = {
            let state = self.state();
            let snapshot = state.snapshots.get(&host_id);
            (
                snapshot.is_some_and(|s| s.capabilities.is_some()),
                snapshot.is_some_and(types_ascii_as_keys),
            )
        };
        let cursor = Arc::new(CursorShared::default());
        let revealed = Arc::new(AtomicBool::new(false));
        // The counting playback sink, held silent until the reveal.
        let launch_audio = LaunchAudio {
            output: audio_sink,
            revealed: revealed.clone(),
        };
        let routed_report = session_report.clone();
        let Routed {
            video: video_sink,
            audio: audio_sink,
            route,
            playback: webtransport,
        } = StreamRoute::start(
            &core,
            launched,
            launch.no_webtransport,
            Box::new(sink),
            Box::new(launch_audio),
            move || report::lock(&routed_report).first_frame(),
        );
        let route = Arc::new(route);
        // Before direct video asks for the stream's rate, so that a switch to
        // it shows. Dropped with the stream, or here when the start fails.
        #[cfg(target_os = "android")]
        let display = platform::DisplayWatch::start(generation);
        let listener = Arc::new(Listener {
            controller: self.clone(),
            launch_seq: launch.seq,
            generation,
            decode: decode.clone(),
            revealed: revealed.clone(),
            in_hardware: AtomicBool::new(false),
            label: size.clone(),
            route: route.clone(),
            stats_layout: launched.settings.stats_layout,
            last: Mutex::new(None),
            diagnosis: Mutex::default(),
            report: session_report.clone(),
            present: present.clone(),
            target_fps: config.fps,
            asked_size: (config.width, config.height),
            host_screen: Arc::default(),
            intra_only: launched.settings.codec == hestia_core::CodecPreference::PyroWave,
            ten_bit_shown: Mutex::new(None),
            spikes: Mutex::new(SpikeHistory::default()),
            host_id: host_id.clone(),
            hermes,
            prefers_vulkan: launched.settings.prefers_vulkan_encoder(),
            ascii_as_keys,
            video: Mutex::new(size.clone()),
            first_frame: AtomicBool::new(false),
            provenance_requested: AtomicBool::new(false),
            terminated: Mutex::default(),
            undecoded_secs: AtomicU32::new(0),
            audio: audio.clone(),
            radio: radio.clone(),
            #[cfg(target_os = "android")]
            display: display.rates(),
            hdr: hdr.clone(),
            cursor: cursor.clone(),
        });
        // Android direct video: the helper adds the surface now, while the
        // RTSP handshake runs; the decoder waits a little for it.
        let direct = cfg!(target_os = "android")
            && launched.settings.direct_video
            && launched.settings.hardware_decoding
            && launched.settings.codec != hestia_core::CodecPreference::PyroWave;
        #[cfg(target_os = "android")]
        {
            hestia_media::direct_video::set_wanted(direct);
        }
        let (width, height, fps) = (config.width, config.height, config.fps);
        let scale = launched.settings.video_scale;
        let show_menu_button = launched.settings.show_menu_button;
        let show_stats_overlay = launched.settings.show_stats_overlay;
        let stats_position = launched.settings.stats_position;
        let shortcuts = launched.settings.shortcuts;
        if direct {
            // The other two pacings plan with the stream's own rate.
            #[cfg(target_os = "android")]
            let rate = match launched.settings.frame_pacing {
                hestia_core::FramePacing::MinLatency => platform::soonest_rate_for(fps),
                _ => fps,
            };
            #[cfg(not(target_os = "android"))]
            let rate = fps;
            platform::set_direct_video(true, width, height, rate, scale);
        }
        self.ui(move |ui| {
            ui.clear_video();
            // A fresh stream starts with no cursor overlay: the host's first
            // cursor state (or a local input once it confirms cursor mode)
            // brings it up.
            ui.set_stream_cursor(false, 0.0, 0.0);
            ui.set_stream_direct_video(direct);
            ui.set_stream_source_size(width, height);
            ui.set_stream_video_scale(scale.index());
            ui.set_stream_show_menu_button(show_menu_button);
            ui.set_stream_show_stats(show_stats_overlay);
            ui.set_stream_stats_position(stats_position as i32);
            ui.set_stream_status("Waiting for video…".into());
            ui.set_shortcut_labels(shortcut_labels(shortcuts));
        });
        let session = host
            .connect(config, video_sink, audio_sink, listener.clone())
            .map_err(|e| {
                present.close();
                if direct {
                    Self::stop_direct_video();
                }
                e.to_string()
            })?;
        let connected = Instant::now();
        if !self.launch_current(launch.seq) {
            present.close();
            drop(webtransport);
            session.stop();
            if direct {
                Self::stop_direct_video();
            }
            return Err("cancelled".into());
        }
        let details = session.details();
        if let Some(route) = route.as_ref() {
            let _ = route.format.set(details.video_format);
        }
        listener.update_hdr(|status| {
            status.ten_bit = Some(details.video_format.ten_bit);
            status.hdr10plus_negotiated = details.hdr10plus;
            status.dolby_vision_negotiated = details.hevc_dolby_vision;
        });
        let codec = format!("{:?}", details.video_format.codec);
        // Opening it may already have ended in software.
        let decoder_name = *decode.decoder.lock().unwrap_or_else(|p| p.into_inner());
        let codec_notice = codec_notice(
            launch.codec,
            details.video_format.codec,
            &formats,
            &format!("{size} at {} fps", launched.request.fps),
            decoder_name,
        );
        let hardware = launched.settings.hardware_decoding;
        let decoder_notice = vulkan_decode_notice(
            launched.settings.tries_vulkan_decode(),
            launched.request.hdr,
            decoder_name,
        );
        let told = [&codec_notice, &decoder_notice];
        let software_notice = software_notice(hardware, decoder_name)
            .filter(|_| !told.into_iter().flatten().any(|notice| notice.contains("software")))
            .map(str::to_owned);
        listener
            .in_hardware
            .store(hardware && !decoder_name.contains("software"), Ordering::Relaxed);
        for notice in codec_notice.iter().chain(&software_notice) {
            warn!("{notice}");
        }
        info!("streaming {size} {codec} from {}", launched.host.name);
        *listener.video.lock().unwrap_or_else(|p| p.into_inner()) = format!("{size}@{} {codec}", launched.request.fps);
        session.report_negotiation(&mut report::lock(&session_report));
        // Bluetooth shares 2.4 GHz with Wi-Fi: a report with stalls needs to
        // say whether it was on, and on which band the stream came in.
        let at_start = platform::radio_summary();
        if !at_start.is_empty() {
            let summary: Vec<String> = at_start.iter().map(|(k, v)| format!("{k}: {v}")).collect();
            info!("radio at stream start: {}", summary.join("; "));
            let mut r = report::lock(&session_report);
            for (label, value) in &at_start {
                r.field("Radio", label, value);
            }
        }
        radio.lock().unwrap_or_else(|p| p.into_inner()).begin(at_start);

        // Preserve the last video geometry while the launch page owns focus.
        let previous = self
            .active_stream()
            .as_ref()
            .map(|a| (a.input.view_size(), a.input.scale(), a.input.video()));
        let (view, scale, video) = previous.unwrap_or(((0.0, 0.0), 1.0, VideoRect::default()));
        let mut input = StreamInput::new(stream_width, view, launched.settings.onscreen_controller);
        input.resize(view.0, view.1, scale);
        input.set_video(video);
        input.focused = false; // StreamView takes focus when the first picture is revealed.
        input.capture = launch.mouse_capture && !view_only; // Starts with that focus.
        let capture = input.capture;
        input.pen_and_touch = details.pen_and_touch();
        let view = input.view_size();
        // Hermes host offering clipboard sync (the menu's actions, and the
        // setting's live sync).
        let clipboard = self
            .state()
            .snapshots
            .get(&host_id)
            .and_then(|s| s.capabilities.as_ref())
            .is_some_and(|c| c.features.clipboard_sync);
        let clipboard_host = host_id.clone();
        platform::set_stream_mode(true, launched.settings.orientation, fps);
        let mut streams = self.active_stream();
        // Closing the desktop can race with the final connection setup.
        if !self.launch_current(launch.seq) {
            drop(streams);
            present.close();
            drop(webtransport);
            session.stop();
            platform::set_stream_mode(false, hestia_core::StreamOrientation::default(), 0);
            Self::stop_direct_video();
            return Err("cancelled".into());
        }
        // The stream supplies the cursor either way — the host's burned into
        // the video, or the overlay drawing it from cursor-state messages —
        // so the Android system pointer would be a second cursor on top of
        // it. Hide it for the whole stream; end_stream's cursor.finish()
        // hands it back. Burned-in mode has no overlay whose schedule() would
        // otherwise hide it, so this is what keeps that mode to one cursor.
        // (After the guard above: a cancelled launch never reaches
        // end_stream's cursor.finish(), so hiding here would strand the
        // pointer hidden.)
        platform::set_pointer_hidden(true);
        let microphone = session.microphone();
        if ask_microphone && microphone.is_none() {
            microphone_notice = Some(microphone::NOT_TAKEN);
        }
        let previous = streams.replace(ActiveStream {
            launch,
            app_id: launched.request.app_id,
            revealed,
            generation,
            out: Output {
                session,
                held: Mutex::new(Held::default()),
                shortcuts: launched.settings.shortcuts,
                controller_model: launched.settings.controller_model,
                swallowed_keys: Mutex::new(HashSet::new()),
            },
            webtransport,
            route,
            host_id,
            ascii_as_keys: listener.ascii_as_keys,
            input,
            controller_mouse: ControllerMouse::default(),
            pad_shortcuts: Default::default(),
            pad_menu: PadMenu::default(),
            system_keys: launched.settings.system_keys && !view_only,
            report: session_report,
            codec: details.video_format.codec,
            decode,
            present,
            audio,
            microphone: StreamMicrophone::new(microphone),
            radio,
            #[cfg(target_os = "android")]
            display,
            hdr,
            host_notices: launched
                .prepared
                .as_ref()
                .map(|p| p.user_notices())
                .unwrap_or_default()
                .into_iter()
                .chain(view_only.then(|| VIEW_ONLY_NOTICE.to_owned()))
                .chain(launch.rate_notice(&launched.settings))
                .chain(codec_notice)
                .chain(decoder_notice)
                .chain(software_notice)
                .chain(microphone_notice.map(str::to_owned))
                .collect(),
            cursor,
        });
        drop(streams);
        if let Some(previous) = previous {
            previous.present.close();
            spawn("hestia-stream-stop", move || {
                drop(previous.microphone);
                drop(previous.webtransport);
                previous.out.session.stop();
            });
        }
        if let Some(reason) = listener.terminated.lock().unwrap_or_else(|p| p.into_inner()).take() {
            self.end_stream(Some(generation), Some(reason), false);
            return Ok(());
        }
        self.show_microphone(generation);
        let pad = launched.settings.onscreen_controller;
        platform::set_controller_rumble(launched.settings.controller_rumble);
        platform::set_device_motion(launched.settings.device_motion);
        if clipboard && launched.settings.clipboard_sync && !view_only {
            self.start_clipboard_sync(generation, clipboard_host);
        }
        let c = self.clone();
        self.ui(move |ui| {
            if !c.stream_is(generation) {
                return;
            }
            ui.set_stream_stats(format!("{size} {codec}"));
            ui.set_stream_pad_visible(pad);
            ui.set_stream_clipboard(clipboard);
            ui.set_stream_menu_open(false);
            ui.set_stream_zoom_mode(false);
            ui.set_stream_zoom(1.0);
            ui.set_stream_pan_x(0.0);
            ui.set_stream_pan_y(0.0);
            ui.set_stream_mouse_capture(capture);
            ui.set_stream_view_only(view_only);
            ui.set_pointer_capture(false);
            if launch.restarted.is_none() {
                ui.set_session_lines(vec!["Waiting for the first video frame…".into()]);
            }
            c.await_launch_picture(ui, generation, connected);
        });
        self.apply_stream_guard();
        if pad && view.0 > 0.0 {
            self.push_pad_view();
        }
        Ok(())
    }

    fn stop_direct_video() {
        #[cfg(target_os = "android")]
        hestia_media::direct_video::set_wanted(false);
        platform::set_direct_video(false, 0, 0, 0, hestia_core::VideoScale::Fit);
    }

    pub(super) fn stop_launch_stream(self: &Shared, seq: u64) {
        let generation = self
            .active_stream()
            .as_ref()
            .filter(|a| a.launch.seq == seq)
            .map(|a| a.generation);
        if let Some(generation) = generation {
            self.end_stream(Some(generation), None, false);
        }
    }

    fn await_launch_picture(self: &Shared, ui: &dyn View, generation: u64, connected: Instant) {
        let (launch, ready, revealed, hdr, host_notices) = {
            let guard = self.active_stream();
            let Some(active) = guard.as_ref().filter(|a| a.generation == generation) else {
                return;
            };
            let handoff = active.present.delivered.load(Ordering::Relaxed) != 0;
            // MediaCodec can drain output while its native surface is gone.
            #[cfg(target_os = "android")]
            let handoff = active
                .decode
                .direct_video
                .counts()
                .visible_releases
                .map_or(handoff, |count| count > 0);
            // Nothing draws a window that is minimised or on another workspace.
            // A stream that went on there goes on after a restart, too.
            let decoded = cfg!(not(target_os = "android"))
                && active.launch.restarted.is_some()
                && active.decode.decoded.load(Ordering::Relaxed) != 0;
            let ready = handoff || decoded || active.present.gpu.drawn.load(Ordering::Relaxed) != 0;
            (
                active.launch,
                ready,
                active.revealed.clone(),
                active.hdr.clone(),
                active.host_notices.clone(),
            )
        };
        if !self.launch_current(launch.seq) || ui.screen() != Screen::Launching {
            self.end_stream(Some(generation), None, false);
            return;
        }
        match launch.status(Instant::now(), connected, ready) {
            LaunchStatus::Wait(delay) => {
                let c = self.clone();
                self.ui_after(delay, move |ui| c.await_launch_picture(ui, generation, connected));
            }
            LaunchStatus::Reveal => {
                self.finish_launch(launch.seq);
                ui.set_session_busy(false);
                ui.set_screen(Screen::Stream);
                // Only now: the launch page has no menu to mute it. Before
                // `revealed`, or a drop could take it for muted.
                if !launch.microphone_off {
                    self.open_microphone(generation);
                }
                revealed.store(true, Ordering::Relaxed);
                // The screen may have changed since the launch asked for it.
                self.fit_stream_to_screen();
                platform::set_gamepads_streaming(true);
                let stream_notice = launch
                    .hdr_fallback
                    .or_else(|| hdr.lock().unwrap_or_else(|p| p.into_inner()).notice());
                // The host's notices (why HDR is 8-bit, for one) first, then the
                // stream's own, in one toast that stays a little longer.
                let mut lines = Vec::new();
                lines.extend(launch.restarted.map(|why| why.notice().to_owned()));
                lines.extend(host_notices);
                lines.extend(stream_notice.map(str::to_string));
                if !lines.is_empty() {
                    let shown_for = if lines.len() > 1 {
                        Duration::from_secs(7)
                    } else {
                        Duration::from_secs(4)
                    };
                    self.toast_for(lines.join("\n"), shown_for);
                }
                #[cfg(not(target_os = "android"))]
                if launch.restarted.is_none() {
                    let c = self.clone();
                    self.ui_after(RHYTHM_SHOWS, move |_| c.explain_missing_rhythm(generation));
                }
            }
            LaunchStatus::TimedOut => {
                self.end_stream(
                    Some(generation),
                    Some("Timed out waiting for the first displayable video frame".into()),
                    false,
                );
            }
        }
    }

    /// Says so when "Follow the game's rhythm" is on but did nothing so far.
    #[cfg(not(target_os = "android"))]
    fn explain_missing_rhythm(self: &Shared, generation: u64) {
        let hint = self
            .active_stream()
            .as_ref()
            .filter(|active| active.generation == generation)
            .and_then(|active| active.present.gpu.no_rhythm_hint(platform::native_rate_known()));
        if let Some(hint) = hint {
            self.toast_for(hint.to_owned(), Duration::from_secs(7));
        }
    }

    /// Stops the stream (`generation`: only if it is still that stream).
    /// The app keeps running on the host unless `quit` is set.
    /// Returns whether there was a stream to stop.
    pub(super) fn end_stream(self: &Shared, generation: Option<u64>, reason: Option<String>, quit: bool) -> bool {
        self.end_stream_as(generation, reason, quit, None)
    }

    /// Starts the stream again when its preset means another mode on the
    /// screen it is on now. For each change of the display.
    pub(super) fn fit_stream_to_screen(self: &Shared) {
        let change = self.display_changes.fetch_add(1, Ordering::Relaxed) + 1;
        let Some(unfit) = self.unfit_stream() else { return };
        let c = self.clone();
        // Plugging in a screen changes several things one after the other.
        self.ui_after(SCREEN_SETTLES, move |_| {
            let settled = c.display_changes.load(Ordering::Relaxed) == change;
            if !settled || c.unfit_stream() != Some(unfit) {
                return;
            }
            let (generation, (w, h, fps)) = unfit;
            let reason = format!("the screen changed, {w}x{h} at {fps} fps fits it");
            c.end_stream_as(Some(generation), Some(reason), false, Some(Restart::Screen));
        });
    }

    /// The stream on screen and the mode its preset means there now, if that
    /// is not the one it asked for.
    fn unfit_stream(&self) -> Option<(u64, (u32, u32, u32))> {
        let native = platform::native_display()?;
        let guard = self.active_stream();
        let active = guard.as_ref().filter(|a| a.revealed.load(Ordering::Relaxed))?;
        Some((
            active.generation,
            active.launch.other_mode_on(native, platform::native_rate_known())?,
        ))
    }

    /// [`end_stream`](Self::end_stream); with a `restart` it starts again by
    /// itself if that is [`wanted`](Resume::wanted). One that only the screen
    /// ends goes on when it can't.
    fn end_stream_as(
        self: &Shared,
        generation: Option<u64>,
        reason: Option<String>,
        quit: bool,
        restart: Option<Restart>,
    ) -> bool {
        // Register before removing the stream so shutdown sees either the
        // active session or its pending report, even on a remote disconnect.
        #[cfg(not(target_os = "android"))]
        let pending = self.track_report();
        let (mut active, mut resume) = {
            let mut guard = self.active_stream();
            let stale = matches!((guard.as_ref(), generation), (Some(a), Some(g)) if a.generation != g);
            let again = guard.as_ref().filter(|_| !stale).and_then(|active| {
                let watching = active.revealed.load(Ordering::Relaxed);
                let why = restart.filter(|_| Resume::wanted(restart, watching, &active.launch))?;
                Some((why, self.reserve_launch(&active.host_id)?))
            });
            if restart == Some(Restart::Screen) && again.is_none() {
                return false;
            }
            let active = if stale { None } else { guard.take() };
            let Some(active) = active else { return false };
            // Reserved under the stream's lock: a disconnect finds either the
            // stream or the resume that follows it, and stops that one.
            let resume = again.map(|(why, seq)| Resume {
                why,
                seq,
                host_id: active.host_id.clone(),
                app_id: active.app_id,
                mouse_capture: active.input.capture,
                dropped_at: Instant::now(),
                // What it was where this host didn't take it for a while.
                microphone_off: (active.microphone.state()).map_or(active.launch.microphone_off, |on| !on),
                hdr: active.launch.hdr,
                codec: (!active.decode.decoder_failed.load(Ordering::Relaxed)).then_some(active.codec),
                reason: reason.clone().unwrap_or_default(),
                report: None,
            });
            (active, resume)
        };
        let resume_seq = resume.as_ref().map(|r| r.seq);
        if let Some((seq, why)) = resume.as_ref().map(|r| (r.seq, r.why)) {
            // At once, while the old stream still stops: Back cancels it.
            let c = self.clone();
            self.ui(move |ui| {
                if c.launch_current(seq) {
                    ui.set_session_lines(vec![why.status().into()]);
                    ui.set_session_busy(true);
                    ui.set_screen(Screen::Launching);
                }
            });
        }
        // Cursor mode: the stream is over — clear the overlay and give the
        // platform's pointer back before the shared state goes with it.
        active.cursor.finish(self);
        active.controller_mouse.pause(|event| active.out.send(&event));
        active.present.close();
        let c = self.clone();
        spawn("hestia-stream-stop", move || {
            #[cfg(not(target_os = "android"))]
            let _pending = pending;
            let ActiveStream {
                out: Output { session, .. },
                mut webtransport,
                route,
                host_id,
                report: session_report,
                decode,
                present,
                launch,
                audio,
                microphone,
                radio,
                input,
                cursor,
                #[cfg(target_os = "android")]
                display,
                ..
            } = active;
            // The codec order may have led here: measure again next time.
            let undecoded = reason.is_some() && decode.decoded.load(Ordering::Relaxed) == 0;
            if (undecoded || decode.decoder_failed.load(Ordering::Relaxed))
                && let Some(core) = c.core()
            {
                core.forget_codec_checks();
            }
            #[cfg(target_os = "android")]
            let display = display.finish();
            drop(microphone);
            // First: what the session's end leaves missing is no fallback.
            if let Some(webtransport) = &mut webtransport {
                webtransport.stop();
            }
            let totals = session.stop_with_stats();
            let radio = std::mem::take(&mut *radio.lock().unwrap_or_else(|p| p.into_inner()));
            let radio_at_end = if radio.start.is_empty() {
                Vec::new()
            } else {
                platform::radio_summary()
            };
            let audio_device = audio.device_id.load(Ordering::Relaxed);
            let audio_route = (audio_device > 0)
                .then(|| platform::audio_output_name(audio_device))
                .flatten();
            if let Some(route) = &audio_route {
                info!("audio played on {route} (device {audio_device})");
            }
            {
                let mut r = report::lock(&session_report);
                if let Some(route) = route.as_ref() {
                    route.report(webtransport.as_ref(), launch.shown_at, &mut r);
                }
                if let Some(video) = totals.video {
                    r.video_transport(&video);
                }
                if let Some(transport) = totals.audio {
                    r.audio_transport(&transport);
                }
                for (label, value) in audio.report() {
                    r.field("Audio playback", label, value);
                }
                if let Some(route) = audio_route {
                    r.field("Audio playback", "output", route);
                }
                // What differs from the start (the Wi-Fi signal always
                // does), and how long Bluetooth was on: the changes in
                // between are in the events.
                for (label, value) in radio_at_end {
                    if label != "Note" && platform::radio_value(&radio.start, &label) != Some(value.as_str()) {
                        r.field("Radio", &format!("{label} at the end"), value);
                    }
                }
                for (label, value) in radio.totals() {
                    r.field("Radio", label, value);
                }
                // Where the picture was actually drawn, in the stream view.
                // A border outside this is the client's; a border inside the
                // reported size arrived in the stream itself. The view is in
                // logical pixels, hence the window's ratio to the real ones.
                let video = input.video();
                if video.size.0 > 0.0 && video.size.1 > 0.0 {
                    r.field(
                        "Stream",
                        "picture drawn",
                        format!(
                            "{}x{} at {},{} in the view, x{} to the window's pixels",
                            video.size.0,
                            video.size.1,
                            video.origin.0,
                            video.origin.1,
                            input.scale()
                        ),
                    );
                }
                // Cursor mode (phase 3): did the host's cursor states reach
                // this client at all, and did the overlay ever draw? Zero
                // received means the channel never arrived; received but
                // never shown means the client dropped them before the UI.
                {
                    let received = cursor.received.load(Ordering::Relaxed);
                    r.field("Cursor mode", "host states received", received);
                    r.field(
                        "Cursor mode",
                        "overlay ever shown",
                        if cursor.ever_shown.load(Ordering::Relaxed) {
                            "yes"
                        } else {
                            "no"
                        },
                    );
                    let age = cursor
                        .at
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .map(|at| at.elapsed().as_millis());
                    r.field(
                        "Cursor mode",
                        "last state age at end",
                        age.map(|ms| format!("{ms} ms")).unwrap_or_else(|| "never".into()),
                    );
                }
                r.decoder_totals(
                    decode.decoded.load(Ordering::Relaxed),
                    decode.decode_time_us.load(Ordering::Relaxed),
                    decode.dropped.load(Ordering::Relaxed),
                );
                r.field(
                    "Decoder totals",
                    "decoder",
                    *decode.decoder.lock().unwrap_or_else(|p| p.into_inner()),
                );
                #[cfg(target_os = "linux")]
                {
                    // What the HDR video path found here: 10-bit is offered
                    // only with HDR on, a 10-bit decoder and an HDR screen.
                    let section = "HDR on this client";
                    let ten_bit = &present.gpu.ten_bit;
                    if TenBitShown::ALL.iter().any(|&shown| ten_bit.count(shown) > 0) {
                        for shown in TenBitShown::ALL {
                            r.field(section, &format!("pictures: {}", shown.label()), ten_bit.count(shown));
                        }
                    }
                    r.field(
                        section,
                        "compositor",
                        hestia_media::wayland_colour::checked().unwrap_or("not checked"),
                    );
                    if let Some(note) = hestia_media::wayland_colour::HdrOutput::current().note() {
                        r.field(section, "override", note);
                    }
                    r.field(
                        section,
                        "10-bit window (EGL)",
                        c.gpu_window
                            .status
                            .ten_bit_window()
                            .map(|found| found.unwrap_or_else(|why| why))
                            .unwrap_or_else(|| "not checked".into()),
                    );
                    #[cfg(feature = "vaapi")]
                    r.field(
                        section,
                        "VA-API 10-bit decoding",
                        match hestia_media::vaapi::ten_bit_codecs() {
                            Some([]) => "none".to_owned(),
                            Some(codecs) => format!("{codecs:?}"),
                            None => "not checked".to_owned(),
                        },
                    );
                    #[cfg(feature = "vaapi")]
                    r.field(
                        section,
                        "VA-API HDR10 offer",
                        hestia_media::vaapi::ten_bit_offer().unwrap_or_else(|| "not checked".into()),
                    );
                    #[cfg(feature = "vulkan-video")]
                    r.field(
                        section,
                        "Vulkan Video HDR10 offer",
                        hestia_media::vulkan_video::ten_bit_offer().unwrap_or_else(|| "not checked".into()),
                    );
                    r.field(
                        section,
                        "PyroWave HDR10 offer",
                        hestia_media::video_decoder::pyrowave_ten_bit_offer().unwrap_or_else(|| "not checked".into()),
                    );
                }
                r.field("Decoder totals", "decoded", decode.decoded.load(Ordering::Relaxed));
                r.field("Decoder totals", "dropped", decode.dropped.load(Ordering::Relaxed));
                r.field("Decoder totals", "errors", decode.errors.load(Ordering::Relaxed));
                r.field("Decoder totals", "resets", decode.resets.load(Ordering::Relaxed));
                r.field(
                    "Decoder totals",
                    "backlog drops",
                    decode.dropped_backlog.load(Ordering::Relaxed),
                );
                r.field(
                    "Decoder totals",
                    "pictures not copied (a newer one was waiting)",
                    decode.copies_skipped.load(Ordering::Relaxed),
                );
                let (gpu_pictures, cpu_pictures) = (
                    decode.gpu_pictures.load(Ordering::Relaxed),
                    decode.cpu_pictures.load(Ordering::Relaxed),
                );
                r.field("Pixel path", "pictures kept in GPU memory", gpu_pictures);
                r.field("Pixel path", "pictures copied through CPU memory", cpu_pictures);
                r.field("Pixel path", "GPU only", pixel_path_verdict(gpu_pictures, cpu_pictures));
                r.field(
                    "Video delivery",
                    "presenter handoffs (UI or direct)",
                    present.delivered.load(Ordering::Relaxed),
                );
                r.field(
                    "Video delivery",
                    "replaced before handoff",
                    present.superseded.load(Ordering::Relaxed),
                );
                for (stage, histogram) in decode.latency_stages().into_iter().chain([
                    ("picture ready to presenter handoff", &present.handoff),
                    ("first packet to presenter handoff", &present.receive_to_ui),
                    ("IDR request to first presenter handoff", &present.recovery.latency),
                ]) {
                    if let Some(summary) = histogram.summary() {
                        r.field("Video latency", stage, summary);
                    }
                }
                #[cfg(target_os = "android")]
                {
                    for (key, value) in decode.direct_video.report(Instant::now()) {
                        r.field("Direct video", key, value);
                    }
                    for (label, counter) in [
                        ("frames collected while input idle", &decode.idle_output),
                        ("frames with codec input pressure", &decode.codec_input_busy),
                        ("codec input timeouts", &decode.codec_input_timeouts),
                        ("image reader attempts at buffer limit", &decode.codec_image_reader_full),
                        (
                            "codec outputs replaced before presentation",
                            &decode.codec_output_superseded,
                        ),
                        ("pictures queued for a later refresh", &decode.paced_later),
                        ("pictures dropped to catch up", &decode.paced_catch_up),
                        (
                            "codec outputs with no matching fed frame",
                            &decode.codec_output_unmatched,
                        ),
                    ] {
                        r.field("MediaCodec", label, counter.load(Ordering::Relaxed));
                    }
                    let refresh_ns = decode.display_refresh_ns.load(Ordering::Relaxed);
                    if refresh_ns > 0 {
                        r.field(
                            "MediaCodec",
                            "display refresh seen by pacing",
                            format!("{:.1} Hz", 1e9 / refresh_ns as f64),
                        );
                    }
                    let mut display = display.lock();
                    for (key, value) in display.report(decode.take_display_refresh()) {
                        r.field("Display refresh", key, value);
                    }
                    for (at, change) in display.take_events() {
                        r.event_at(at, change);
                    }
                }
                // Pictures the window's GPU renderer drew itself (Android
                // hardware buffers, desktop YUV planes).
                let gpu = &present.gpu;
                r.field(
                    "GPU video",
                    "redraw requests",
                    gpu.redraw_requests.load(Ordering::Relaxed),
                );
                r.field("GPU video", "draws submitted", gpu.drawn.load(Ordering::Relaxed));
                r.field(
                    "GPU video",
                    "replaced before draw",
                    gpu.superseded.load(Ordering::Relaxed),
                );
                r.field(
                    "GPU video",
                    "of these, dropped to catch up",
                    gpu.caught_up.load(Ordering::Relaxed),
                );
                // The compositor's word on when those frames reached the
                // screen, where the window has it (Wayland).
                let glass = &gpu.glass;
                let presented = glass.presented.load(Ordering::Relaxed);
                let discarded = glass.discarded.load(Ordering::Relaxed);
                if presented + discarded > 0 {
                    r.field("GPU video", "frames on screen (compositor)", presented);
                    r.field("GPU video", "frames the compositor discarded", discarded);
                    r.field(
                        "GPU video",
                        "frames on screen without a copy",
                        glass.zero_copy.load(Ordering::Relaxed),
                    );
                    r.field(
                        "GPU video",
                        "frames on screen without waiting for a refresh",
                        glass.without_vsync.load(Ordering::Relaxed),
                    );
                    let refresh_ns = glass.refresh_ns.load(Ordering::Relaxed);
                    let refresh = if refresh_ns > 0 {
                        format!("{:.2} ms ({:.1} Hz)", refresh_ns as f64 / 1e6, 1e9 / refresh_ns as f64)
                    } else {
                        "no fixed interval in the latest Wayland feedback".to_owned()
                    };
                    r.field("GPU video", "display refresh (as the compositor reports it)", refresh);
                    let [one, two, more] = glass.refreshes_between.each_ref().map(|n| n.load(Ordering::Relaxed));
                    if one + two + more > 0 {
                        r.field(
                            "GPU video",
                            "refreshes between new pictures (1 / 2 / 3+)",
                            format!("{one} / {two} / {more}"),
                        );
                    }
                    if let Some(estimated) = glass.estimated_refreshes_text() {
                        r.field(
                            "GPU video",
                            "refreshes between new pictures, estimated from timing (1 / 2 / 3+)",
                            estimated,
                        );
                    }
                }
                #[cfg(not(target_os = "android"))]
                r.field(
                    "GPU video",
                    "variable refresh (as the compositor reports it)",
                    glass.variable_refresh_text(),
                );
                #[cfg(not(target_os = "android"))]
                if let Some(followed) = gpu.host_pacing.report() {
                    r.field("GPU video", "shown in the host's rhythm", followed);
                }
                #[cfg(not(target_os = "android"))]
                let (shown, not_shown) = (&glass.rhythm, "no compositor feedback");
                // Only direct video gets render times from the system.
                #[cfg(target_os = "android")]
                let (shown, not_shown) = (&decode.direct_video.rendered, decode.direct_video.not_shown());
                for (label, value) in decode.rhythm.report(shown, not_shown) {
                    r.field("Frame rhythm", label, value);
                }
                for (stage, histogram) in [
                    ("GPU picture ready to draw submission", &gpu.ready_to_draw),
                    ("copied picture upload (render thread)", &gpu.planar_upload),
                    ("first packet to GPU draw submission", &gpu.receive_to_draw),
                    ("GPU draw submission to on screen", &glass.draw_to_glass),
                    ("first packet to on screen", &glass.receive_to_glass),
                    ("between new pictures on screen", &glass.between_pictures),
                    ("IDR request to first GPU draw submission", &gpu.recovery.latency),
                    (
                        "assembly loss to first recovered GPU draw submission",
                        &gpu.loss_to_draw.latency,
                    ),
                ] {
                    if let Some(summary) = histogram.summary() {
                        r.field("Video latency", stage, summary);
                    }
                }
                r.field(
                    "Decoder totals",
                    "mean decode",
                    format!("{:.2} ms", decode.mean_decode_ms()),
                );
            }
            // The host ends a removed pairing's stream like that of a closed app.
            let reason = reason.map(|reason| {
                let unpaired = reason == APP_CLOSED && c.core().is_some_and(|core| core.pairing_refused(&host_id));
                if unpaired { UNPAIRED.to_owned() } else { reason }
            });
            let outcome = match (&reason, quit) {
                (Some(reason), _) => reason.clone(),
                (None, true) => "quit by the user".to_owned(),
                (None, false) => "disconnected by the user".to_owned(),
            };
            let show_report = c.finish_report(session_report, &outcome, Some(host_id.clone()));
            if let Some(resume) = &mut resume {
                resume.report = c.last_report_path();
            }
            platform::set_keyboard_visible(false);
            platform::set_stream_mode(false, hestia_core::StreamOrientation::default(), 0);
            Self::stop_direct_video();
            platform::set_gamepads_streaming(false);
            let controller = c.clone();
            let startup_error = reason.clone();
            c.ui(move |ui| {
                let starting = controller.launch_current(launch.seq);
                controller.finish_launch(launch.seq);
                ui.set_stream_direct_video(false);
                // A stream that starts again keeps the full screen.
                if !resume_seq.is_some_and(|seq| controller.launch_current(seq)) {
                    leave_fullscreen(ui);
                }
                if starting && ui.screen() == Screen::Launching {
                    ui.set_session_busy(false);
                    ui.set_session_lines(startup_error.into_iter().collect());
                    ui.set_screen(if show_report { Screen::Report } else { Screen::Session });
                } else if ui.screen() == Screen::Stream {
                    ui.set_screen(if show_report { Screen::Report } else { Screen::Apps });
                }
                ui.clear_video();
                ui.set_stream_stats(String::new());
                ui.set_stream_keyboard_open(false);
                ui.set_stream_banner(String::new());
                ui.set_pointer_capture(false);
                ui.set_stream_mouse_capture(false);
                ui.set_stream_microphone(None);
            });
            c.apply_stream_guard();
            c.drop_untrue_notes();
            if let Some(resume) = resume {
                if c.launch_current(resume.seq) {
                    info!("resuming the stream after: {}", resume.reason);
                    c.launch_after_checks(resume.app_id, false, Some(resume));
                    return;
                }
                // Cancelled while the old stream was stopping.
                c.finish_launch(resume.seq);
            } else if let Some(reason) = reason {
                c.toast(reason);
            }
            if quit && c.state().current_host.as_deref() == Some(host_id.as_str()) {
                c.quit_app();
            } else {
                c.refresh_current_running();
            }
        });
        true
    }

    /// Stream menu → Disconnect: the app keeps running on the host.
    pub fn stream_disconnect(self: &Shared) {
        // The stream may have dropped and be starting again, or drop between
        // the first two of these.
        if !self.cancel_launch() && !self.end_stream(None, None, false) {
            self.cancel_launch();
        }
    }

    /// Stream menu → Quit: ends the stream and quits the app on the host.
    pub fn stream_quit(self: &Shared) {
        // Without a stream, it may have dropped and be starting again.
        if !self.end_stream(None, None, true) && self.cancel_launch() {
            self.quit_app();
        }
    }

    /// Shows or hides the on-screen keyboard that types into the host.
    pub fn set_soft_keyboard(&self, visible: bool) {
        platform::set_keyboard_visible(visible);
    }

    fn send_input(&self, event: InputEvent) {
        if let Some(active) = self.active_stream().as_mut() {
            active.settle_mouse();
            active.out.send(&event);
        }
    }

    /// A key in the stream view: `text` is the character or key name the
    /// toolkit reports (see `keymap`). Keys the platform reads by position
    /// ([`Controller::stream_physical_key`]) don't come here; on-screen
    /// keyboards and keys without a position do.
    pub fn stream_key(self: &Shared, text: &str, pressed: bool, repeat: bool, modifiers: Modifiers) {
        let Some(event) = stream_input::key(text, pressed, repeat, modifiers) else {
            return;
        };
        if let InputEvent::Key { key, .. } = &event {
            let route = self
                .active_stream()
                .as_ref()
                .filter(|active| active.input.focused)
                .map_or(KeyRoute::Host, |active| {
                    active.out.route_key(*key, None, pressed, modifiers)
                });
            match route {
                KeyRoute::Host => {}
                KeyRoute::Swallow => return,
                KeyRoute::Run(action) => return self.run_shortcut(action),
            }
            let stray = |active: &ActiveStream| active.out.stray(*key, pressed);
            if self.active_stream().as_ref().is_some_and(stray) {
                return;
            }
        }
        self.send_input(event);
    }

    /// A key of a physical keyboard, by its Linux input event code (`KEY_*`:
    /// evdev, Wayland and X11 keycodes minus 8, Android scan codes), seen by
    /// the platform before the toolkit. Returns true when the stream took it
    /// (the toolkit must not see it); false when the stream doesn't have the
    /// keyboard (menu open, no stream) or the key has no place on a host
    /// keyboard, and the toolkit should handle it as usual. `printed` is what
    /// the keyboard layout has on the key without modifiers, when the
    /// platform knows: Hestia's shortcuts go by it, the host by position.
    pub fn stream_physical_key(self: &Shared, code: u32, printed: Option<char>, pressed: bool, repeat: bool) -> bool {
        let Some(key) = keymap::physical(code) else {
            return false;
        };
        let route = {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut().filter(|a| a.input.focused) else {
                return false;
            };
            // The host repeats held keys itself.
            if repeat {
                return true;
            }
            let route = active.out.route_key(key, printed, pressed, active.out.modifiers());
            if route == KeyRoute::Host && !active.out.stray(key, pressed) {
                active.settle_mouse();
                active.out.send_key(key, pressed);
            }
            route
        };
        if let KeyRoute::Run(action) = route {
            self.run_shortcut(action);
        }
        true
    }

    /// Keep platform touch handling on the native multi-finger path for
    /// the entire session, including when the stream menu has focus.
    pub fn stream_active(&self) -> bool {
        self.active_stream().is_some()
    }

    /// Whether the stream has the keyboard now, for platform key hooks: keys
    /// it should keep from the toolkit even when they aren't for the host
    /// (the presses a window is sent for keys already held when it gets the
    /// focus back).
    pub fn stream_has_keyboard(&self) -> bool {
        self.active_stream().as_ref().is_some_and(|a| a.input.focused)
    }

    fn run_shortcut(self: &Shared, action: ShortcutAction) {
        match action {
            ShortcutAction::Disconnect => self.stream_disconnect(),
            ShortcutAction::Stats => self.ui(|ui| ui.set_stream_show_stats(!ui.stream_show_stats())),
            ShortcutAction::MouseCapture => self.toggle_mouse_capture(),
            // Escape closes it: once it is open, keys go to the menu.
            ShortcutAction::Menu => self.ui(|ui| ui.set_stream_menu_open(true)),
        }
    }

    /// The stream view got or lost the keyboard and mouse: window focus, the
    /// menu opening or closing. Losing them lets go of everything the host
    /// holds (its releases would go elsewhere) and frees a captured mouse
    /// until they come back.
    pub fn stream_input_focus(self: &Shared, focused: bool) {
        let capture = {
            let mut guard = self.active_stream();
            let Some(ActiveStream {
                input,
                out,
                controller_mouse,
                ..
            }) = guard.as_mut()
            else {
                return;
            };
            if input.focused == focused {
                if !focused {
                    out.release_all();
                }
                return;
            }
            let was = input.captured();
            let now = Instant::now();
            input.set_focused(focused, now);
            if !focused {
                // The end of a captured glide, before the buttons go up.
                out.send_all(input.take_motion(now));
                controller_mouse.pause(|event| out.send(&event));
                input.reset_touch(|event| out.send(&event));
                out.release_all();
            }
            was != input.captured()
        };
        if capture {
            self.apply_mouse_capture(false);
        }
        self.apply_stream_guard();
    }

    /// Asks the shell for what the stream needs from the desktop now: the
    /// screen on while there is one, and in full screen the desktop's own key
    /// combinations while it has the keyboard.
    fn apply_stream_guard(self: &Shared) {
        let c = self.clone();
        self.ui(move |ui| {
            // Read here: requests may wait in the UI queue.
            let (awake, system_keys) = c
                .active_stream()
                .as_ref()
                .map_or((false, false), |a| (true, a.system_keys && a.input.focused));
            ui.set_stream_guard(awake, system_keys);
        });
    }

    /// Returns Android controllers to neutral while the stream is in PiP.
    #[cfg(target_os = "android")]
    pub fn release_android_stream_gamepads(self: &Shared) {
        {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            active.input.reset_pad();
        }
        platform::release_android_gamepads();
        self.push_pad_view();
    }

    /// Menu → Capture mouse, or its shortcut: the host gets relative motion from
    /// a captured pointer (games, 3D apps) or follows where the mouse points.
    pub fn toggle_mouse_capture(self: &Shared) {
        if !platform::has_pointer_capture() {
            return;
        }
        {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            if active.out.session.view_only() {
                drop(guard);
                self.toast(VIEW_ONLY_NOTICE);
                return;
            }
            active.out.send_all(active.input.take_motion(Instant::now()));
            active.input.capture = !active.input.capture;
        }
        self.apply_mouse_capture(true);
    }

    fn apply_mouse_capture(self: &Shared, notify: bool) {
        let Some(generation) = self.live_stream_generation() else {
            return;
        };
        let c = self.clone();
        self.ui(move |ui| {
            // Focus may have changed while this request waited in the UI queue.
            let (mode, engaged, shortcut) = {
                let guard = c.active_stream();
                let Some(active) = guard.as_ref().filter(|a| a.generation == generation) else {
                    return;
                };
                (
                    active.input.capture,
                    active.input.captured(),
                    active.out.shortcuts.mouse_capture,
                )
            };
            if !ui.set_pointer_capture(engaged) && engaged {
                let mut guard = c.active_stream();
                let Some(active) = guard.as_mut().filter(|a| a.generation == generation) else {
                    return;
                };
                active.input.capture = false;
                drop(guard);
                ui.set_stream_mouse_capture(false);
                c.toast("Mouse capture unavailable. Using absolute mouse movement.");
                return;
            }
            ui.set_stream_mouse_capture(mode);
            if notify {
                c.toast(if engaged {
                    format!("Mouse captured for the host. {} frees it.", shortcut.label())
                } else if mode {
                    "Mouse capture will start when the stream has focus.".into()
                } else {
                    "Mouse free: the host's cursor goes where you point.".into()
                });
            }
        });
    }

    /// Relative mouse motion from the platform (unaccelerated where it can
    /// be), used while the pointer is captured.
    pub fn stream_mouse_motion(self: &Shared, dx: f64, dy: f64) {
        let flush = {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            if !active.input.captured() {
                return;
            }
            let now = Instant::now();
            active.out.send_all(active.input.relative_motion(dx, dy, now));
            active.input.flush_delay(now).map(|delay| (delay, active.generation))
        };
        if let Some((delay, generation)) = flush {
            self.schedule_motion_flush(delay, generation);
        }
    }

    /// Sends the end of a glide when no further move carries it.
    fn schedule_motion_flush(self: &Shared, delay: Duration, generation: u64) {
        let c = self.clone();
        self.ui_after(delay, move |_| {
            let again = {
                let mut guard = c.active_stream();
                let Some(active) = guard.as_mut().filter(|a| a.generation == generation) else {
                    return;
                };
                let now = Instant::now();
                active.out.send_all(active.input.flush_motion(now));
                active.input.flush_delay(now)
            };
            if let Some(delay) = again {
                c.schedule_motion_flush(delay, generation);
            }
        });
    }

    /// `kind`: 0 down, 1 up, 2 move, 3 cancel. `button`: 1 left, 2 middle,
    /// 3 right, 4 back, 5 forward. `(x, y)` is relative to the video, `size`
    /// its size, `screen` the point in the stream view. Touch goes to the
    /// on-screen controller when it lands on it; otherwise it follows the
    /// touch mode (trackpad, mouse or real touches). Mice position the host
    /// cursor absolutely inside the video, or only click while captured (and
    /// do neither while the captured stream waits for the focus).
    ///
    /// Where the platform hands over touches itself
    /// ([`Controller::stream_raw_pointer`]), a touch here only says that the
    /// touch landed on the stream (not on a button over it).
    pub fn stream_pointer(
        self: &Shared,
        kind: i32,
        button: i32,
        (x, y): (f32, f32),
        (width, height): (f32, f32),
        finger: i32,
        screen: (f32, f32),
    ) {
        let touch = finger != 0;
        {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            active.input.set_video(VideoRect {
                origin: (screen.0 - x, screen.1 - y),
                size: (width, height),
            });
            if touch && self.raw_touch.load(Ordering::Relaxed) {
                let first = if kind == 0 { active.input.router.claim() } else { None };
                drop(guard);
                if let Some(first) = first {
                    self.raw_stream_pointer(first);
                }
                return;
            }
            if !touch && active.input.keeps_mouse(kind, button, Instant::now()) {
                return;
            }
            if !touch && active.input.captured() {
                if let Some(event) = stream_input::captured_button(kind, button) {
                    // Where the mouse was when it clicked.
                    active.out.send_all(active.input.take_motion(Instant::now()));
                    active.out.send(&event);
                }
                return;
            }
            if !touch {
                let cursor = active.cursor.clone();
                let now = Instant::now();
                let mut events = stream_input::absolute_pointer(kind, button, (x, y), (width, height), false);
                if kind == 2 {
                    let position = events.next();
                    let due = position.and_then(|position| active.input.absolute_motion(position, now));
                    active.out.send_all(due);
                } else {
                    // Never an older position after the click's own.
                    active.out.send_all(active.input.take_motion(now));
                    active.out.send_all(events);
                }
                let flush = active.input.flush_delay(now).map(|delay| (delay, active.generation));
                drop(guard);
                if let Some((delay, generation)) = flush {
                    self.schedule_motion_flush(delay, generation);
                }
                // Cursor mode: the overlay follows the pointer here, from the
                // very coordinates the packet carries — no round trip.
                cursor.local(self, (x, y), (width, height));
                return;
            }
        }
        self.touch_pointer(kind, finger, screen, None);
    }

    /// A finger or pen read by the platform below the toolkit, every finger
    /// with its own id (see [`crate::input`]). Returns true when the toolkit
    /// must not see it (a pen hovering over the stream); touches always go
    /// on to the toolkit too, which says through [`Controller::stream_pointer`]
    /// whether they landed on the stream.
    pub fn stream_raw_pointer(self: &Shared, pointer: RawPointer) -> bool {
        if !self.raw_touch.load(Ordering::Relaxed) {
            self.raw_touch.store(true, Ordering::Relaxed);
            self.ui(|ui| ui.set_has_touch_input(true));
        }
        let mut hover_done = false;
        let mut pen_cursor = None;
        let ready = {
            let mut guard = self.active_stream();
            let Some(ActiveStream { input, out, .. }) = guard.as_mut() else {
                return false;
            };
            if matches!(pointer.phase, PointerPhase::Hover | PointerPhase::HoverLeave) {
                // Only the host's pen hovers; otherwise the toolkit makes it a mouse.
                if !(pointer.tool.is_pen() && input.pen_and_touch && input.focused) {
                    return false;
                }
                let video = input.video();
                let point = video.local(input.view_point(&pointer));
                if let Some(event) = stream_input::pen(&pointer, point, video.size) {
                    out.send_all(input.take_motion(Instant::now()));
                    out.send(&event);
                }
                pen_cursor = Some((point, video.size));
                hover_done = true;
                None
            } else {
                input.router.raw(pointer)
            }
        };
        if hover_done {
            // Cursor mode: the hovering pen places the host cursor, so the
            // overlay follows it (outside the stream lock).
            if let Some((point, size)) = pen_cursor {
                self.cursor_local(point, size);
            }
            return true;
        }
        if let Some(pointer) = ready {
            self.raw_stream_pointer(pointer);
        }
        false
    }

    /// A finger or pen of a touch that belongs to the stream.
    fn raw_stream_pointer(self: &Shared, pointer: RawPointer) {
        let (point, video, as_pen) = {
            let guard = self.active_stream();
            let Some(active) = guard.as_ref() else { return };
            (
                active.input.view_point(&pointer),
                active.input.video(),
                pointer.tool.is_pen() && active.input.pen_and_touch,
            )
        };
        if as_pen {
            let point = video.local(point);
            if let Some(event) = stream_input::pen(&pointer, point, video.size) {
                self.send_input(event);
            }
            // Cursor mode: the pen places the host cursor absolutely, so the
            // overlay follows it from the same coordinates.
            self.cursor_local(point, video.size);
            return;
        }
        let kind = match pointer.phase {
            PointerPhase::Down => 0,
            PointerPhase::Up => 1,
            PointerPhase::Move => 2,
            _ => 3,
        };
        // Finger 0 means the mouse to the gestures below.
        self.touch_pointer(kind, pointer.id.saturating_add(1), point, pointer.pressure);
    }

    /// A finger at `screen` (in the stream view): the on-screen controller,
    /// real touches, gestures, the trackpad or a direct pointer.
    fn touch_pointer(self: &Shared, kind: i32, finger: i32, screen: (f32, f32), pressure: Option<f32>) {
        if self.pad_event(kind, finger, screen) {
            return;
        }
        let video = {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            active.settle_mouse();
            active.input.video()
        };
        let local = video.local(screen);
        let mode = self.touch_mode();
        if mode == TouchMode::Touchscreen {
            if let Some(event) = stream_input::native_touch(kind, finger, local, video.size, pressure) {
                self.send_input(event);
            }
            return;
        }
        if self.multi_finger(kind, finger, screen, video.picture()) {
            return; // part of a multi-finger gesture, not a pointer action
        }
        if mode == TouchMode::Trackpad {
            return self.trackpad_event(kind, local.0, local.1, video.size.0);
        }
        if let Some(ActiveStream { input, out, .. }) = self.active_stream().as_mut() {
            input.direct_touch(kind, local, video.size, |event| out.send(&event));
        }
        // Cursor mode: mouse-mode touches place the host cursor absolutely,
        // so the overlay follows the finger from the same coordinates.
        self.cursor_local(local, video.size);
    }

    fn multi_finger(self: &Shared, kind: i32, finger: i32, point: (f32, f32), picture: Picture) -> bool {
        let action = {
            let mut guard = self.active_stream();
            let Some(ActiveStream { input, out, .. }) = guard.as_mut() else {
                return false;
            };
            input.multi_finger(kind, finger, point, picture, Instant::now(), |event| out.send(&event))
        };
        match action {
            GestureAction::Pointer => return false,
            GestureAction::Consumed => {}
            GestureAction::Zoom(factor, (px, py)) => self.ui(move |ui| {
                ui.set_stream_zoom(factor);
                ui.set_stream_pan_x(px);
                ui.set_stream_pan_y(py);
            }),
            GestureAction::ToggleKeyboard => self.ui(|ui| {
                ui.set_stream_keyboard_open(!ui.stream_keyboard_open());
            }),
        }
        true
    }

    /// Menu → Zoom: two fingers pinch and pan; turning it off resets.
    pub fn toggle_zoom(self: &Shared) {
        let on = {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            active.input.toggle_zoom()
        };
        self.ui(move |ui| {
            ui.set_stream_zoom_mode(on);
            ui.set_stream_zoom(1.0);
            ui.set_stream_pan_x(0.0);
            ui.set_stream_pan_y(0.0);
        });
        if on {
            self.toast("Zoom: pinch to zoom, drag with two fingers to move around");
        }
    }

    fn touch_mode(&self) -> TouchMode {
        TouchMode::ALL
            .get(usize::from(self.touch_mode.load(Ordering::Relaxed)))
            .copied()
            .unwrap_or_default()
    }

    /// Touches on the on-screen controller; true when the pad took it.
    fn pad_event(self: &Shared, kind: i32, finger: i32, point: (f32, f32)) -> bool {
        let now = Instant::now();
        let (state, click, generation) = {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return false };
            let Some((state, click)) = active.input.pad_event(kind, finger, point, now) else {
                return false;
            };
            (state, click, active.generation)
        };
        Self::send_pad(state, click);
        if click != 0 {
            // A stick tap clicks it: release shortly after.
            let c = self.clone();
            self.ui_after(Duration::from_millis(60), move |_| {
                let state = c
                    .active_stream()
                    .as_ref()
                    .filter(|active| active.generation == generation)
                    .and_then(|active| active.input.visible_pad_state());
                if let Some(state) = state {
                    Self::send_pad(state, 0);
                }
            });
        }
        self.push_pad_view();
        true
    }

    fn send_pad(state: PadState, extra_buttons: u32) {
        platform::onscreen_gamepad(
            state.buttons | extra_buttons,
            state.left_stick,
            state.right_stick,
            (state.left_trigger, state.right_trigger),
        );
    }

    /// Redraws the on-screen controller (layout, what's held, stick knobs).
    fn push_pad_view(self: &Shared) {
        let controls = {
            let guard = self.active_stream();
            let Some(active) = guard.as_ref() else { return };
            crate::pad_controls(active.input.pad())
        };
        self.ui(move |ui| ui.set_stream_pad_controls(controls));
    }

    /// Menu → On-screen controller (remembered for next time).
    pub fn toggle_pad(self: &Shared) {
        let on = {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            active.input.toggle_pad()
        };
        if on {
            self.push_pad_view();
        } else {
            platform::onscreen_gamepad_off();
        }
        self.ui(move |ui| ui.set_stream_pad_visible(on));
        let Some(core) = self.core() else { return };
        spawn("hestia-settings", move || {
            let mut settings = core.settings();
            settings.onscreen_controller = on;
            if let Err(e) = core.set_settings(settings) {
                warn!("saving the controller setting failed: {e}");
            }
        });
    }

    /// The stream view was laid out (or resized): re-lay the controller.
    /// `scale` is the window's logical-to-physical pixel ratio, for
    /// [`Controller::stream_raw_pointer`]'s positions.
    pub fn stream_view_size(self: &Shared, width: f32, height: f32, scale: f32) {
        let visible = {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            active.input.resize(width, height, scale)
        };
        if visible {
            self.push_pad_view();
        }
    }

    /// A controller's motion, unless the menu or another window has the input.
    pub(super) fn stream_motion(&self, index: u8, sensor: MotionSensor, value: [f32; 3]) {
        if let Some(active) = self.active_stream().as_ref().filter(|a| a.input.focused) {
            active.out.send(&InputEvent::GamepadMotion { index, sensor, value });
        }
    }

    /// The stream view laid the picture out at this place: its position and
    /// size, in the view's logical pixels. The stream report repeats it, which
    /// tells a black border the client left around the picture apart from one
    /// that came inside the stream.
    pub fn stream_view_geometry(self: &Shared, x: f32, y: f32, width: f32, height: f32) {
        if let Some(active) = self.active_stream().as_mut() {
            active.input.set_video(VideoRect {
                origin: (x, y),
                size: (width, height),
            });
        }
    }

    /// Take local commands out of the controller state before forwarding it.
    pub(super) fn stream_gamepad(self: &Shared, mut state: GamepadState, arrival: Option<GamepadInfo>) {
        let (action, toggled, timer) = {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            let now = Instant::now();
            if let Some(mut info) = arrival {
                info.model = active.out.controller_model.or(info.model);
                active.out.send(&InputEvent::GamepadArrival {
                    index: state.index,
                    info,
                });
            }
            let pad = &mut active.pad_shortcuts[usize::from(state.index)];
            let focused = active.input.focused;
            let send = |event| active.out.send(&event);
            if active.pad_menu.is_open() {
                let button = active.pad_menu.route(state, now, send);
                let action = pad.route(&mut state, active.out.shortcuts.gamepad, true);
                let timer = active.pad_menu.schedule().then_some(active.generation);
                drop(guard);
                return self.pad_in_menu(action, button, timer);
            }
            active.pad_menu.note(state);
            let action = pad.route(&mut state, active.out.shortcuts.gamepad, focused);
            let mouse = &mut active.controller_mouse;
            let toggled = (action == Some(GamepadAction::ControllerMouse)).then(|| mouse.toggle(state, send));
            let timer = mouse.route(state, focused, now, send).then_some(active.generation);
            (action, toggled, timer)
        };
        if let Some(generation) = timer {
            self.schedule_controller_mouse(generation);
        }
        if let Some(enabled) = toggled {
            info!("controller mouse enabled={enabled} slot={}", state.index);
            self.toast(if enabled {
                "Controller mouse on. Left stick moves, right stick scrolls, A/B click left/right."
            } else {
                "Controller mouse off"
            });
        }
        if let Some(GamepadAction::Shortcut(action)) = action {
            self.run_shortcut(action);
        }
    }

    /// The stream's menu opened or closed: the controllers go to it, or back
    /// to the host.
    pub fn stream_menu_changed(self: &Shared, open: bool) {
        let timer = {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            let send = |event| active.out.send(&event);
            if open {
                active.pad_menu.open(send);
                return;
            }
            let mut timer = false;
            for mut state in active.pad_menu.close() {
                // The press that closed the menu is not for the host.
                let pad = &mut active.pad_shortcuts[usize::from(state.index)];
                pad.hold_back();
                pad.route(&mut state, active.out.shortcuts.gamepad, false);
                timer |= active
                    .controller_mouse
                    .route(state, active.input.focused, Instant::now(), send);
            }
            timer.then_some(active.generation)
        };
        if let Some(generation) = timer {
            self.schedule_controller_mouse(generation);
        }
    }

    /// What a controller did while the menu was open.
    fn pad_in_menu(self: &Shared, action: Option<GamepadAction>, button: Option<u32>, timer: Option<u64>) {
        // The combination that opens the menu closes it too, whatever its
        // buttons do in there. The others are for the stream.
        if action == Some(GamepadAction::Shortcut(ShortcutAction::Menu)) {
            self.ui(|ui| ui.set_stream_menu_open(false));
        } else if let Some(button) = button {
            self.ui(move |ui| ui.press_stream_menu(button, false));
        }
        if let Some(generation) = timer {
            self.schedule_pad_menu(generation);
        }
    }

    fn schedule_pad_menu(self: &Shared, generation: u64) {
        let c = self.clone();
        self.ui_after(pad_menu::INTERVAL, move |ui| {
            let (held, again) = {
                let mut guard = c.active_stream();
                let Some(active) = guard.as_mut().filter(|a| a.generation == generation) else {
                    return;
                };
                (active.pad_menu.tick(Instant::now()), active.pad_menu.schedule())
            };
            for button in held {
                ui.press_stream_menu(button, true);
            }
            if again {
                c.schedule_pad_menu(generation);
            }
        });
    }

    fn schedule_controller_mouse(self: &Shared, generation: u64) {
        let c = self.clone();
        self.ui_after(controller_mouse::INTERVAL, move |_| {
            let again = {
                let mut guard = c.active_stream();
                let Some(active) = guard.as_mut().filter(|a| a.generation == generation) else {
                    return;
                };
                active
                    .controller_mouse
                    .tick(Instant::now(), |event| active.out.send(&event))
            };
            if again {
                c.schedule_controller_mouse(generation);
            }
        });
    }

    /// Text and deletions from the on-screen keyboard, typed on the host.
    pub(super) fn stream_ime(self: &Shared, event: ImeEvent) {
        if let Some(active) = self.active_stream().as_ref() {
            stream_input::ime(event, active.ascii_as_keys, |event| active.out.send(&event));
        }
    }

    fn trackpad_event(self: &Shared, kind: i32, x: f32, y: f32, video_width: f32) {
        let mut guard = self.active_stream();
        let Some(ActiveStream {
            input, out, generation, ..
        }) = guard.as_mut()
        else {
            return;
        };
        if let Some(touch_id) = input.trackpad_event(kind, (x, y), video_width, Instant::now(), |event| {
            out.send(&event);
        }) {
            let generation = *generation;
            let c = self.clone();
            self.ui_after(crate::touch::LONG_PRESS, move |_| {
                c.trackpad_long_press(generation, touch_id)
            });
        }
    }

    fn trackpad_long_press(&self, generation: u64, touch_id: u64) {
        let mut guard = self.active_stream();
        let Some(active) = guard.as_mut().filter(|active| active.generation == generation) else {
            return;
        };
        let ActiveStream { input, out, .. } = active;
        input.long_press(touch_id, Instant::now(), |event| out.send(&event));
    }

    /// Menu → Touch: trackpad → mouse → touchscreen (remembered).
    pub fn cycle_touch_mode(self: &Shared) {
        let mode = self.touch_mode().next();
        self.touch_mode.store(mode.index() as u8, Ordering::Relaxed);
        if let Some(ActiveStream { input, out, .. }) = self.active_stream().as_mut() {
            input.reset_touch(|event| out.send(&event));
        }
        self.ui(move |ui| ui.set_stream_touch_mode(mode.index()));
        self.toast(match mode {
            TouchMode::Trackpad => "Touch: trackpad. Tap to click, hold to right-click, tap then drag to drag.",
            TouchMode::Mouse => "Touch: mouse. The cursor goes where you touch.",
            TouchMode::Touchscreen => "Touch: touchscreen. Every finger reaches the host as a real touch.",
        });
        let Some(core) = self.core() else { return };
        spawn("hestia-settings", move || {
            let mut settings = core.settings();
            settings.set_touch(mode);
            if let Err(e) = core.set_settings(settings) {
                warn!("saving the touch mode failed: {e}");
            }
        });
    }

    /// A key from the stream menu's keyboard bar (Esc, Tab, Win, Alt+Tab…).
    pub fn stream_special_key(&self, name: &str) {
        if let Some(active) = self.active_stream().as_ref() {
            active.out.send_all(typing::special_key_events(name));
        }
    }

    /// Stream menu → "Fix picture".
    pub fn request_keyframe(self: &Shared) {
        if let Some(active) = self.active_stream().as_ref() {
            active.out.session.request_keyframe();
        }
        self.toast("Asked the host for a fresh frame");
    }

    pub fn stream_scroll(&self, dx: f32, dy: f32) {
        if let Some(event) = stream_input::scroll(dx, dy)
            && let Some(active) = self.active_stream().as_mut()
            && !active.input.capture_waits()
        {
            active.settle_mouse();
            active.out.send(&event);
        }
    }

    pub fn toggle_fullscreen(self: &Shared) {
        let menu = self
            .active_stream()
            .as_ref()
            .map(|a| a.out.shortcuts.get(ShortcutAction::Menu).label());
        let c = self.clone();
        self.ui(move |ui| {
            let on = !ui.stream_fullscreen();
            ui.set_window_fullscreen(on);
            ui.set_stream_fullscreen(on);
            // The way back: the host gets every other key.
            if let (true, Some(menu)) = (on, menu) {
                c.toast(format!("Full screen. {menu} opens the menu."));
            }
        });
    }

    /// Shows `text` at the bottom of the stream for a few seconds.
    fn show_stream_banner(self: &Shared, generation: u64, text: String) {
        if self.active_stream().as_ref().is_none_or(|a| a.generation != generation) {
            return;
        }
        self.note(
            super::notes::Kind::Banner { generation },
            text,
            Duration::from_secs(8),
            true,
        );
    }
}

/// The notice when the stream runs in another codec than the one chosen in
/// Settings: which side lacks it, and what plays instead. `formats` are the
/// ones the decoder takes.
fn codec_notice(
    chosen: CodecPreference,
    used: VideoCodec,
    formats: &[VideoFormat],
    mode: &str,
    decoder: &str,
) -> Option<String> {
    let label = |codec| match codec {
        VideoCodec::H264 => CodecPreference::H264.label(),
        VideoCodec::Hevc => CodecPreference::Hevc.label(),
        VideoCodec::Av1 => CodecPreference::Av1.label(),
        VideoCodec::PyroWave => CodecPreference::PyroWave.label(),
    };
    // H.264 has no HDR: with it chosen, another codec is what HDR takes.
    let wanted = match chosen {
        CodecPreference::Hevc => VideoCodec::Hevc,
        CodecPreference::Av1 => VideoCodec::Av1,
        CodecPreference::PyroWave => VideoCodec::PyroWave,
        CodecPreference::Auto | CodecPreference::H264 => return None,
    };
    if used == wanted {
        return None;
    }
    let (wanted_name, used_name) = (label(wanted), label(used));
    let why = if wanted == VideoCodec::PyroWave {
        "PyroWave has no HDR on this device".to_owned()
    } else if formats.iter().any(|f| f.codec == wanted) {
        format!("The host doesn't offer {wanted_name} for this stream")
    } else {
        format!("This device has no {wanted_name} decoder for {mode}")
    };
    let software = if decoder.contains("software") {
        ", decoded in software"
    } else {
        ""
    };
    Some(format!("{why}. Streaming in {used_name}{software}."))
}

/// The short notice when Vulkan Video decoding was asked for but another
/// decoder runs (the log says why). With HDR on, that is usually because
/// the other one decodes 10-bit.
fn vulkan_decode_notice(requested: bool, hdr: bool, decoder: &str) -> Option<String> {
    (requested && cfg!(target_os = "linux") && !decoder.starts_with("Vulkan Video")).then(|| {
        if hdr {
            format!("Vulkan Video can't decode HDR here, so {decoder} decodes this stream.")
        } else {
            format!("Vulkan Video decoding is unavailable here, so {decoder} decodes this stream.")
        }
    })
}

/// The notice when hardware decoding is on but the stream starts in software.
fn software_notice(hardware: bool, decoder: &str) -> Option<&'static str> {
    (hardware && decoder.contains("software")).then_some("Hardware decoding is unavailable here. Decoding in software.")
}

/// Whether to say now that software took over: once, with the picture on
/// screen, where the banner is seen.
fn software_took_over(in_hardware: &AtomicBool, revealed: bool, decoder: &str) -> bool {
    revealed && decoder.contains("software") && in_hardware.swap(false, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {

    #[test]
    fn software_taking_over_is_said_once() {
        let took_over = super::software_took_over;
        let in_hardware = super::AtomicBool::new(true);
        assert!(!took_over(&in_hardware, true, "VA-API (hardware)"));
        // Not before the picture is there to show it on.
        assert!(!took_over(&in_hardware, false, "OpenH264 (software)"));
        assert!(took_over(&in_hardware, true, "OpenH264 (software)"));
        assert!(!took_over(&in_hardware, true, "OpenH264 (software)"));
        // Hardware decoding off, or already said at the start.
        assert!(!took_over(&super::AtomicBool::new(false), true, "OpenH264 (software)"));
    }

    #[test]
    fn another_codec_than_the_chosen_one_is_explained() {
        use super::{CodecPreference, VideoCodec, VideoFormat, codec_notice};
        let format = |codec| VideoFormat {
            codec,
            ten_bit: false,
            yuv444: false,
        };
        let h264 = [format(VideoCodec::H264)];
        let both = [format(VideoCodec::Hevc), format(VideoCodec::H264)];
        let notice =
            |chosen, used, formats: &[_], decoder| codec_notice(chosen, used, formats, "2560×1440 at 120 fps", decoder);
        assert_eq!(
            notice(CodecPreference::Hevc, VideoCodec::H264, &h264, "OpenH264 (software)").as_deref(),
            Some("This device has no HEVC decoder for 2560×1440 at 120 fps. Streaming in H.264, decoded in software.")
        );
        assert_eq!(
            notice(CodecPreference::Hevc, VideoCodec::H264, &both, "VA-API (hardware)").as_deref(),
            Some("The host doesn't offer HEVC for this stream. Streaming in H.264.")
        );
        assert_eq!(
            notice(CodecPreference::PyroWave, VideoCodec::Hevc, &both, "MediaCodec").as_deref(),
            Some("PyroWave has no HDR on this device. Streaming in HEVC.")
        );
        for chosen in [CodecPreference::Auto, CodecPreference::H264, CodecPreference::Hevc] {
            assert_eq!(notice(chosen, VideoCodec::Hevc, &both, "VA-API (hardware)"), None);
        }
    }

    #[test]
    fn a_vulkan_decode_fallback_gets_a_notice() {
        assert_eq!(super::vulkan_decode_notice(false, false, "VA-API (hardware)"), None);
        assert_eq!(
            super::vulkan_decode_notice(true, true, "Vulkan Video (FFmpeg, hardware)"),
            None
        );
        let notice = super::vulkan_decode_notice(true, false, "VA-API (hardware)");
        assert_eq!(notice.is_some(), cfg!(target_os = "linux"));
        let hdr = super::vulkan_decode_notice(true, true, "VA-API (hardware)");
        assert_eq!(
            hdr.is_some_and(|n| n.contains("can't decode HDR")),
            cfg!(target_os = "linux")
        );
    }

    #[test]
    fn the_pixel_path_is_gpu_only_without_a_cpu_copy() {
        assert_eq!(pixel_path_verdict(0, 0), "-");
        assert_eq!(pixel_path_verdict(120, 0), "yes");
        assert_eq!(pixel_path_verdict(119, 1), "no");
        assert_eq!(pixel_path_verdict(0, 5), "no");
    }
    #[test]
    fn hermes_serverinfo_types_ascii_as_keys_without_the_hestia_api() {
        let mut snapshot = hestia_core::HostSnapshot {
            record: hestia_core::HostRecord::default(),
            online: true,
            paired: true,
            info: None,
            capabilities: None,
            diagnostics: None,
            error: None,
            answered_by: None,
        };
        // Nothing says Hermes: other hosts keep UTF-8 text for any layout.
        assert!(!super::types_ascii_as_keys(&snapshot));
        snapshot.info = Some(hestia_core::nvhttp::ServerInfo::default());
        assert!(!super::types_ascii_as_keys(&snapshot));
        // Away from home the Hestia API times out, but the paired
        // /serverinfo still carries Hermes' own fields.
        snapshot.info = Some(hestia_core::nvhttp::ServerInfo {
            av1_hdr10plus_status: Some("encoder".into()),
            ..Default::default()
        });
        assert!(super::types_ascii_as_keys(&snapshot));
        snapshot.info = Some(hestia_core::nvhttp::ServerInfo {
            hevc_hdr10plus_status: Some("available".into()),
            ..Default::default()
        });
        assert!(super::types_ascii_as_keys(&snapshot));
    }

    #[test]
    fn statistics_say_how_ten_bit_video_is_shown() {
        let sample = StatsSample::default();
        let line = |shown| super::format_stats("1920×1080 Hevc", None, None, shown, &sample, StatsLayout::Vertical);
        assert_eq!(line(None).lines().nth(1), Some("0 fps"));
        for (shown, text) in [
            (TenBitShown::Hdr, "HDR"),
            (TenBitShown::ToneMapped, "HDR shown as SDR"),
            (TenBitShown::Sdr, "10-bit SDR"),
        ] {
            let line = line(Some(shown));
            assert_eq!(line.lines().take(2).collect::<Vec<_>>(), ["1920×1080 Hevc", text]);
        }
    }

    /// A second in which WebTransport played: `received` pictures from it,
    /// `lost` ones, and nothing new from GameStream.
    fn second_without_gamestream(received: u64, lost: u64, direct: bool) -> (super::Totals, super::Totals) {
        let before = super::Totals {
            at: Instant::now(),
            stats: StreamStats {
                frames: 600,
                bytes: 30_000_000,
                lost_frames: 5,
                host_latency_us: 90_000,
                host_latency_frames: 10,
                target_kbps: Some(20_000),
                ..Default::default()
            },
            decoded: 600,
            decode_us: 0,
            decoder_dropped: 0,
            superseded: 0,
            direct_superseded: 0,
            direct_outputs: direct.then_some(600),
            direct_releases: direct.then_some(600),
            direct_surface_generation: direct.then_some(1),
        };
        let mut after = before.clone();
        after.stats.frames += received;
        after.stats.bytes += 2_500_000 * received / 60;
        after.stats.lost_frames += lost;
        after.decoded += received;
        after.decode_us += 3_000 * received;
        after.direct_outputs = after.direct_outputs.map(|n| n + received);
        after.direct_releases = after.direct_releases.map(|n| n + received);
        (before, after)
    }

    #[test]
    fn statistics_are_true_without_the_gamestream_copy() {
        for direct in [false, true] {
            let mut tracker = super::diagnosis::DiagnosisTracker::default();
            let (before, after) = second_without_gamestream(60, 0, direct);
            for _ in 0..10 {
                let (window, sample) = super::measure(&before, &after, 1.0, 60, false);
                assert_eq!(tracker.sample(&window).bottleneck, Bottleneck::None);
                let route = Some("WebTransport".into());
                let line = super::format_stats("1080p", None, route, None, &sample, StatsLayout::Horizontal);
                let rate = if direct { "60 in / 60 released fps" } else { "60 fps" };
                let start = format!("1080p  ·  WebTransport  ·  {rate}  ·  20.0 Mbps (target 20.0)");
                assert!(line.starts_with(&start), "{line}");
                // Only GameStream carries the host's own time: none is better than an old one.
                assert!(!line.contains("host "), "{line}");
            }
        }
    }

    #[test]
    fn webtransport_loss_is_a_network_problem() {
        for (received, lost) in [(57, 3), (20, 40), (0, 60)] {
            for direct in [false, true] {
                let (before, after) = second_without_gamestream(received, lost, direct);
                let (window, _) = super::measure(&before, &after, 1.0, 60, false);
                let verdict = super::diagnosis::diagnose(&window);
                assert_eq!(verdict.bottleneck, Bottleneck::Network, "{received} and {lost} lost");
            }
        }
    }

    #[test]
    fn hdr_notice_distinguishes_ten_bit_video_from_hdr10_and_dynamic_metadata() {
        let mut status = super::HdrStatus {
            requested: VideoRange::Hdr,
            ten_bit: Some(true),
            ..Default::default()
        };
        assert_eq!(status.notice(), None);
        status.host_hdr = Some(false);
        assert!(status.notice().unwrap().starts_with("The host's display is in SDR"));
        status.host_hdr = Some(true);
        assert_eq!(status.notice(), Some("Receiving HDR10 video."));
        status.shown = Some(TenBitShown::ToneMapped);
        assert!(status.notice().unwrap().contains("shown as SDR"));
        status.shown = Some(TenBitShown::Hdr);
        status.requested = VideoRange::Hdr10Plus;
        assert_eq!(
            status.notice(),
            Some("HDR10+ is unavailable for this stream. Receiving HDR10.")
        );
        status.hdr10plus_negotiated = true;
        assert_eq!(status.notice(), Some("Receiving HDR10. Waiting for HDR10+ metadata."));
        status.dynamic_metadata = true;
        assert_eq!(status.notice(), Some("Receiving HDR10+ video and dynamic metadata."));

        status.requested = VideoRange::DolbyVision;
        let notice = |status: &super::HdrStatus| status.notice().unwrap();
        assert_eq!(
            notice(&status),
            "Dolby Vision is unavailable for this stream. Receiving HDR10+ video."
        );
        status.dynamic_metadata = false;
        assert_eq!(
            notice(&status),
            "Dolby Vision is unavailable for this stream. Receiving HDR10."
        );
        status.dolby_vision_negotiated = true;
        assert_eq!(notice(&status), "Receiving HDR10. Waiting for Dolby Vision metadata.");
        status.dolby_vision_metadata = true;
        assert_eq!(notice(&status), "Receiving Dolby Vision video and metadata.");
        // The host's display goes to SDR and back.
        status.host_hdr = Some(false);
        assert!(notice(&status).starts_with("The host's display is in SDR"));
        status.host_hdr = Some(true);
        assert_eq!(notice(&status), "Receiving Dolby Vision video and metadata.");
    }

    use super::*;

    const ALL: Modifiers = Modifiers {
        shift: true,
        ctrl: true,
        alt: true,
        meta: false,
    };
    const NONE: Modifiers = Modifiers {
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
    };

    #[test]
    fn a_shortcut_keeps_its_press_and_release() {
        let keys = Shortcuts::default();
        let mut swallowed = HashSet::new();
        let q = b'Q' as u16;
        assert_eq!(
            route_key(&keys, &mut swallowed, q, None, true, ALL),
            KeyRoute::Run(ShortcutAction::Disconnect)
        );
        // Released after the modifiers: still not for the host.
        assert_eq!(
            route_key(&keys, &mut swallowed, q, None, false, NONE),
            KeyRoute::Swallow
        );
        assert_eq!(route_key(&keys, &mut swallowed, q, None, true, NONE), KeyRoute::Host);
        assert_eq!(route_key(&keys, &mut swallowed, q, None, false, NONE), KeyRoute::Host);
    }

    #[test]
    fn the_menu_has_a_shortcut_of_its_own() {
        use hestia_core::stream::input::vk;
        let keys = Shortcuts::default();
        let mut swallowed = HashSet::new();
        let m = b'M' as u16;
        assert_eq!(
            route_key(&keys, &mut swallowed, m, None, true, ALL),
            KeyRoute::Run(ShortcutAction::Menu)
        );
        assert_eq!(
            route_key(&keys, &mut swallowed, m, None, false, NONE),
            KeyRoute::Swallow
        );
        // Keys the desktop hands over are the host's like any other.
        for key in [vk::TAB, vk::LWIN, vk::ESCAPE] {
            assert_eq!(route_key(&keys, &mut swallowed, key, None, true, NONE), KeyRoute::Host);
        }
    }

    #[test]
    fn a_lost_release_does_not_eat_a_later_one() {
        let keys = Shortcuts::default();
        let mut swallowed = HashSet::new();
        let s = b'S' as u16;
        assert_eq!(
            route_key(&keys, &mut swallowed, s, None, true, ALL),
            KeyRoute::Run(ShortcutAction::Stats)
        );
        // Its release went to another window; then S is typed on its own.
        assert_eq!(route_key(&keys, &mut swallowed, s, None, true, NONE), KeyRoute::Host);
        assert_eq!(route_key(&keys, &mut swallowed, s, None, false, NONE), KeyRoute::Host);
    }

    fn radio(bluetooth: &str, outputs: &str, wifi: &str) -> Vec<(String, String)> {
        [
            ("Bluetooth", bluetooth),
            ("Bluetooth audio outputs", outputs),
            ("Wi-Fi", wifi),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
    }

    #[test]
    fn radio_watch_reports_bluetooth_turning_on_mid_stream() {
        let wifi = |dbm: i32| format!("2.4 GHz (channel 9, 2452 MHz), {dbm} dBm");
        let mut w = RadioWatch::default();
        w.begin(radio("off", "none", &wifi(-52)));
        let speaker = |_| Some("built-in speaker".to_owned());
        let headphones = |_| Some("Bluetooth A2DP".to_owned());
        // Second 1: the output opens (and the radios are read at once); the
        // signal moving is not a change.
        assert_eq!(
            w.tick(3, speaker, || radio("off", "none", &wifi(-51))),
            ["audio output: built-in speaker"]
        );
        // Seconds 2-4: only the output is checked.
        for _ in 2..5 {
            assert!(w.tick(3, speaker, || unreachable!("read every 5 s")).is_empty());
        }
        // Second 5: Bluetooth was turned on.
        let mut on = radio("on", "none", &wifi(-50));
        on.push(("Note".into(), "shared band".into()));
        assert_eq!(w.tick(3, speaker, || on.clone()), ["Bluetooth: on"]);
        // Second 6: headphones connect and the audio moves to them.
        assert_eq!(
            w.tick(10723, headphones, || radio("on", "Bluetooth A2DP", &wifi(-49))),
            [
                "audio output: Bluetooth A2DP",
                "Bluetooth audio outputs: Bluetooth A2DP"
            ]
        );
        for _ in 7..11 {
            assert!(
                w.tick(10723, headphones, || radio("on", "Bluetooth A2DP", &wifi(-49)))
                    .is_empty()
            );
        }
        // Second 11: Bluetooth off, and the phone moved to 5 GHz.
        assert_eq!(
            w.tick(3, speaker, || radio(
                "off",
                "none",
                "5 GHz (channel 36, 5180 MHz), -60 dBm"
            )),
            [
                "audio output: built-in speaker",
                "Bluetooth: off",
                "Bluetooth audio outputs: none",
                "Wi-Fi: 5 GHz (channel 36, 5180 MHz), -60 dBm"
            ]
        );
        assert_eq!(
            w.totals(),
            [
                ("Bluetooth on for", "6 s of 11 s".to_owned()),
                ("Bluetooth audio connected for", "5 s of 11 s".to_owned()),
                ("Note", "shared band".to_owned()),
            ]
        );
    }

    #[test]
    fn radio_watch_stays_quiet_where_the_platform_cannot_tell() {
        let mut w = RadioWatch::default();
        w.begin(Vec::new());
        for _ in 0..10 {
            assert!(w.tick(3, |_| unreachable!(), || unreachable!()).is_empty());
        }
        assert!(w.totals().is_empty());
    }
}
