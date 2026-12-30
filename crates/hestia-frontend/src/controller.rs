//! The app's logic between the screen and `hestia-core`, without a toolkit.
//!
//! The public methods are the user's intents (open a host, launch an app,
//! a key in the stream…); a UI shell calls them from its callbacks. Results
//! reach the screen through the [`UiHandle`] port as closures over a
//! [`View`].
//!
//! Rules: intents run on the UI thread and must never block, so every core
//! call goes to a worker thread; results come back through
//! [`Controller::ui`]. Shared state sits behind one mutex that is never held
//! across network calls.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use hestia_core::nvhttp::{AppInfo, NvHttpError, PairingOutcome, PairingPin};
use hestia_core::settings::ControllerDeadzones;
use hestia_core::shortcuts::{GamepadAction, ShortcutAction, ShortcutBinding, Shortcuts};
use hestia_core::{CoreError, DeviceInfo, HestiaClient, HostSnapshot, Preset, StreamingProtocol, VideoRange, presets};
use log::{info, warn};

use crate::presentation::GpuWindow;
use crate::ui::{Art, Screen, SettingsForm, UiHandle, View};
use crate::{platform, view};

mod artwork;
mod clipboard;
mod debug;
mod hdr_check;
mod launch;
mod microphone;
mod notes;
mod profiles;
mod report;
#[cfg(test)]
mod resume_tests;
mod route;
mod streaming;
mod tools;

#[derive(Default)]
struct State {
    snapshots: HashMap<String, HostSnapshot>,
    /// The app each host runs (0 = none), from the last answer that could
    /// tell or from what we started there ourselves.
    running: HashMap<String, u32>,
    /// The latest check of the open host's running app; older ones give up.
    running_check: u64,
    checking: HashSet<String>,
    current_host: Option<String>,
    apps_generation: u64,
    editing_host: Option<String>,
    apps: Vec<AppInfo>,
    /// Host being paired and a generation counter that invalidates results
    /// of abandoned attempts.
    pairing_host: Option<String>,
    pair_generation: u64,
    /// Hermes server commands on the tools screen, and the one waiting for
    /// its confirmation tap.
    tools_commands: Vec<hestia_core::api::ServerCommand>,
    tools_armed: Option<u32>,
    /// The launch in progress (sequence number, host id); cancelling clears
    /// it so the launch thread knows to back out.
    launching: Option<(u64, String)>,
    launch_seq: u64,
    /// The launch that only waits for its host's answer: it has no stream
    /// yet, and nothing else to do on this device.
    asking: Option<u64>,
    /// Cancelled launches that still wait for their host while another host
    /// starts an app. Until they end, their own host starts nothing new.
    overtaken: Vec<(u64, String)>,
    /// Settings → Debug as saved, and the taps on About that unlock it.
    debug: hestia_core::DebugOptions,
    debug_taps: debug::Taps,
    /// The app held back by the shared-band warning, and whether the user
    /// chose to stream anyway (not asked again until the app restarts).
    pending_launch: Option<u32>,
    shared_band_acknowledged: bool,
}

impl State {
    fn shows_apps(&self, generation: u64, host: &str) -> bool {
        self.apps_generation == generation && self.current_host.as_deref() == Some(host)
    }

    /// Keeps a host's latest answer. One that can't tell which app runs
    /// ([`HostSnapshot::running_app`]) leaves the app known until now.
    fn keep_snapshot(&mut self, mut snapshot: HostSnapshot) {
        let id = snapshot.record.id.clone();
        if let Some(app_id) = snapshot.running_app() {
            self.running.insert(id.clone(), app_id);
        } else if let Some(info) = &mut snapshot.info {
            info.current_game = self.running.get(&id).copied().unwrap_or(0);
        }
        self.snapshots.insert(id, snapshot);
    }

    /// What we just started (or quit, 0) on a host, until it answers itself.
    fn set_running(&mut self, host: &str, app_id: u32) {
        self.running.insert(host.to_owned(), app_id);
        if let Some(info) = self.snapshots.get_mut(host).and_then(|s| s.info.as_mut()) {
            info.current_game = app_id;
        }
    }

    /// Why a cancelled launch keeps `host` from starting an app, if one does.
    fn cancel_notice(&self, host: &str) -> Option<&'static str> {
        let last = self.launching.as_ref().map(|(seq, _)| *seq);
        if last == Some(self.launch_seq) {
            return None;
        }
        if self.overtaken.iter().any(|(_, h)| h == host) || (last.is_some() && last == self.asking) {
            return Some("Still cancelling the last start: this host has not answered it yet. Try again later.");
        }
        last.map(|_| "Still cancelling the last start. Try again in a moment.")
    }
}

#[cfg(test)]
mod apps_view_tests {
    use super::State;
    use hestia_core::nvhttp::ServerInfo;
    use hestia_core::{HostRecord, HostSnapshot};

    #[test]
    fn reopening_a_host_invalidates_previous_artwork() {
        let mut state = State {
            current_host: Some("host".into()),
            apps_generation: 1,
            ..State::default()
        };
        assert!(state.shows_apps(1, "host"));

        state.current_host = None;
        assert!(!state.shows_apps(1, "host"));

        state.current_host = Some("host".into());
        state.apps_generation += 1;
        assert!(!state.shows_apps(1, "host"));
        assert!(state.shows_apps(2, "host"));
        assert!(!state.shows_apps(2, "other-host"));
    }

    #[test]
    fn only_an_answer_that_can_tell_changes_the_running_app() {
        let answer = |app_id, secure_error: Option<&str>| HostSnapshot {
            record: HostRecord {
                id: "host".into(),
                ..Default::default()
            },
            online: true,
            paired: true,
            info: Some(ServerInfo {
                current_game: app_id,
                secure_error: secure_error.map(Into::into),
                ..Default::default()
            }),
            capabilities: None,
            diagnostics: None,
            error: None,
            answered_by: None,
        };
        let mut state = State::default();
        let running = |state: &State| state.snapshots["host"].info.as_ref().unwrap().current_game;

        state.keep_snapshot(answer(0, None));
        state.set_running("host", 7);
        assert_eq!(running(&state), 7);
        // Out of reach, then back with its HTTPS port still busy: over plain
        // HTTP it says "none".
        let mut offline = answer(0, None);
        (offline.online, offline.info) = (false, None);
        state.keep_snapshot(offline);
        state.keep_snapshot(answer(0, Some("timed out")));
        assert_eq!(running(&state), 7);
        state.keep_snapshot(answer(0, None));
        assert_eq!(running(&state), 0);
        state.keep_snapshot(answer(9, None));
        assert_eq!(running(&state), 9);
    }
}

pub struct Controller {
    /// The UI shell's side of the port.
    handle: Arc<dyn UiHandle>,
    core: OnceLock<Arc<HestiaClient>>,
    state: Mutex<State>,
    artwork_workers: artwork::Workers,
    stream: Mutex<Option<streaming::ActiveStream>>,
    /// The app is off the screen (Android). Changes under the stream's lock.
    hidden: AtomicBool,
    stream_generation: AtomicU64,
    /// Counts the changes of the display.
    display_changes: AtomicU64,
    /// Each worker holds its sender until it has finished writing its report.
    #[cfg(not(target_os = "android"))]
    reports_pending: Mutex<Vec<std::sync::mpsc::Receiver<()>>>,
    /// The window's GPU video renderer (Android zero-copy, desktop colour
    /// conversion) and the stream it draws.
    gpu_window: Arc<GpuWindow>,
    /// What a finger does in the stream (`TouchMode` index; persisted).
    touch_mode: AtomicU8,
    /// The platform hands every finger over itself
    /// ([`Controller::stream_raw_pointer`]), below the toolkit.
    raw_touch: AtomicBool,
    /// The report screen's content.
    reports: Mutex<report::Reports>,
    /// Toasts and the stream banner, shown one at a time.
    notes: Mutex<notes::NoteQueue>,
}

/// The controller is shared by the shell's callbacks and its worker threads.
pub type Shared = Arc<Controller>;

/// How often, and for how long, the host is asked again which app runs when
/// it didn't answer or couldn't tell.
const RUNNING_CHECK_INTERVAL: Duration = Duration::from_secs(3);
const RUNNING_CHECK_LIMIT: Duration = Duration::from_secs(60);

/// Whether the grid can show which app runs. One added on the host since the
/// list was read has no card here, so there is nothing to resume or quit.
fn lists(apps: &[AppInfo], running_app: u32) -> bool {
    running_app != 0 && apps.iter().any(|app| app.id == running_app)
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        warn!("failed to spawn {name}: {e}");
    }
}

/// The PIN is used up, or was for another attempt.
fn clear_otp(ui: &dyn View) {
    ui.set_otp_pin(String::new());
    ui.set_otp_passphrase(String::new());
}

/// The shortcut editor's labels, in [`ShortcutAction::ALL`] order.
fn shortcut_labels(shortcuts: Shortcuts) -> [String; 4] {
    ShortcutAction::ALL.map(|action| shortcuts.get(action).label())
}

impl Controller {
    /// `handle` reaches the shell's window; `gpu_window` is the window's GPU
    /// video renderer (the shell installs it, see `presentation`).
    pub fn new(handle: Arc<dyn UiHandle>, gpu_window: Arc<GpuWindow>) -> Shared {
        Arc::new(Self {
            handle,
            core: OnceLock::new(),
            state: Mutex::new(State::default()),
            artwork_workers: artwork::Workers::default(),
            stream: Mutex::new(None),
            hidden: AtomicBool::new(false),
            stream_generation: AtomicU64::new(0),
            display_changes: AtomicU64::new(0),
            #[cfg(not(target_os = "android"))]
            reports_pending: Mutex::default(),
            gpu_window,
            touch_mode: AtomicU8::new(0),
            raw_touch: AtomicBool::new(false),
            reports: Mutex::default(),
            notes: Mutex::new(notes::NoteQueue::default()),
        })
    }

    #[cfg(not(target_os = "android"))]
    fn track_report(&self) -> std::sync::mpsc::Sender<()> {
        use std::sync::mpsc::{TryRecvError, channel};
        let (tx, rx) = channel();
        let mut pending = self.reports_pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|r| matches!(r.try_recv(), Err(TryRecvError::Empty)));
        pending.push(rx);
        tx
    }

    /// Called after the desktop event loop exits. Disconnect without quitting
    /// the remote app and allow an in-flight stop to finish saving its report.
    #[cfg(not(target_os = "android"))]
    pub fn shutdown_desktop(self: &Shared) {
        self.state().launch_seq += 1;
        self.stream_disconnect();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let next = self.reports_pending.lock().unwrap_or_else(|e| e.into_inner()).pop();
            let Some(worker) = next else { break };
            if worker.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                == Err(RecvTimeoutError::Timeout)
            {
                warn!("Timed out waiting for the session report");
                break;
            }
        }
    }

    fn notes(&self) -> MutexGuard<'_, notes::NoteQueue> {
        self.notes.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn core(&self) -> Option<Arc<HestiaClient>> {
        self.core.get().cloned()
    }

    /// Runs `f` on the UI thread, with the window's view.
    fn ui(&self, f: impl FnOnce(&dyn View) + Send + 'static) {
        self.handle.run(Box::new(f));
    }

    /// Like [`Controller::ui`], once `delay` has passed.
    fn ui_after(&self, delay: Duration, f: impl FnOnce(&dyn View) + Send + 'static) {
        self.handle.run_after(delay, Box::new(f));
    }

    /// The UI port, for the video presenter.
    pub(crate) fn handle(&self) -> Arc<dyn UiHandle> {
        self.handle.clone()
    }

    /// Quick feedback: shown for 4 seconds, or until the next message after
    /// a second.
    fn toast(self: &Shared, message: impl Into<String>) {
        self.note(notes::Kind::Toast, message.into(), Duration::from_secs(4), false);
    }

    /// A toast to be read in full: shown for all of `shown_for`, after the
    /// message showing before it, if any.
    fn toast_for(self: &Shared, message: impl Into<String>, shown_for: Duration) {
        self.note(notes::Kind::Toast, message.into(), shown_for, true);
    }

    // ------------------------------------------------------------------
    // Navigation
    // ------------------------------------------------------------------

    /// Back from the apps page to the hosts.
    pub fn back_to_hosts(self: &Shared) {
        self.state().current_host = None;
        self.ui(|ui| ui.set_screen(Screen::Hosts));
        self.push_hosts();
    }

    /// Back from the launch, stream report or tools pages to the apps.
    pub fn back_to_apps(self: &Shared) {
        // While starting, "back" means cancel.
        if self.cancel_launch() {
            return;
        }
        // The report screen can be opened from Settings with no host open.
        let screen = if self.state().current_host.is_some() {
            Screen::Apps
        } else {
            Screen::Hosts
        };
        self.ui(move |ui| ui.set_screen(screen));
        self.refresh_current_running();
    }

    /// Load the settings for the selected host, or device defaults on the
    /// hosts screen. Hardware-specific controls depend on current capabilities.
    pub fn open_settings(self: &Shared, ui: &dyn View) {
        if let Some(core) = self.core() {
            let selected = self.state().current_host.clone();
            let (settings, host_name) = match selected {
                Some(ref id) => {
                    let (settings, _) = core.settings_for_host(id);
                    let name = core
                        .host(id)
                        .map(|host| host.display_name().to_owned())
                        .unwrap_or_default();
                    (settings, name)
                }
                None => (core.settings(), String::new()),
            };
            let shortcuts = core.settings().shortcuts;
            ui.set_settings_host_name(host_name);
            ui.set_physical_keyboard(platform::has_physical_keyboard());
            ui.set_shortcut_labels(shortcut_labels(shortcuts));
            ui.set_gamepad_shortcut_labels(GamepadAction::ALL.map(|action| shortcuts.gamepad.label(action)));
            view::load_settings_into(ui, &settings, platform::native_display());
            self.push_profiles();
            // The screen may have changed since the last look.
            let c = self.clone();
            spawn("hestia-display", move || {
                if platform::refresh_native_display() {
                    c.display_changed();
                }
            });
        }
    }

    /// What a stream from this host asks for now, the name of the host's
    /// stream profile, if it has one, and whether the preset was fitted to
    /// another screen than it was saved on. Looks at the screen: not for the
    /// UI thread.
    fn settings_to_ask_for(core: &HestiaClient, id: &str) -> (hestia_core::StreamSettings, Option<String>, bool) {
        let (mut settings, profile) = core.settings_for_host(id);
        // Apply this build's supported choices to imported profiles as well.
        settings.codec = view::client_codec(settings.codec);
        platform::refresh_native_display();
        let fitted = platform::native_display()
            .is_some_and(|native| presets::fit(&mut settings, native, platform::native_rate_known()));
        (settings, profile, fitted)
    }

    /// Another screen, or another mode: Settings shows what its presets mean
    /// there, and a running stream follows. The next one asks for itself.
    fn display_changed(self: &Shared) {
        self.fit_stream_to_screen();
        let Some(core) = self.core() else { return };
        let c = self.clone();
        self.ui(move |ui| {
            if ui.screen() == Screen::Settings {
                // Keeps what was edited in the meantime.
                let mut edited = view::read_settings_from(ui, &core.settings());
                // A preset fits from the mode it was saved with, as a launch
                // does. The form may show the one for the last screen.
                let selected = c.state().current_host.clone();
                let saved = match selected {
                    Some(id) => core.settings_for_host(&id).0,
                    None => core.settings(),
                };
                if edited.preset == saved.preset && edited.preset != Preset::Custom {
                    (edited.width, edited.height, edited.fps) = (saved.width, saved.height, saved.fps);
                    edited.bitrate_kbps = saved.bitrate_kbps;
                }
                view::load_settings_into(ui, &edited, platform::native_display());
            }
        });
    }

    // ------------------------------------------------------------------
    // Startup
    // ------------------------------------------------------------------

    /// Opens the core (identity, hosts, settings) from `data_dir` on a worker
    /// thread, fills the screens and starts host discovery. Call once, after
    /// the shell is ready to run [`UiHandle`] tasks.
    pub fn start(self: &Shared, data_dir: PathBuf) {
        // Keyboard text and game controllers reach the stream from the
        // platform layer, not from the toolkit.
        let c = Arc::downgrade(self);
        platform::set_ime_sink(move |event| {
            if let Some(c) = c.upgrade() {
                c.stream_ime(event);
            }
        });
        let c = Arc::downgrade(self);
        platform::set_gamepad_sink(move |state, arrival| {
            if let Some(c) = c.upgrade() {
                c.stream_gamepad(state, arrival);
            }
        });
        let c = Arc::downgrade(self);
        platform::set_motion_sink(move |index, sensor, value| {
            if let Some(c) = c.upgrade() {
                c.stream_motion(index, sensor, value);
            }
        });
        // Physical keys by position, and every finger and pen, below the
        // toolkit (Android; the desktop shell calls the intents itself).
        let c = Arc::downgrade(self);
        platform::set_key_sink(move |code, pressed, repeat| {
            c.upgrade()
                .is_some_and(|c| c.stream_physical_key(code, None, pressed, repeat))
        });
        let c = Arc::downgrade(self);
        platform::set_pointer_sink(move |pointer| c.upgrade().is_some_and(|c| c.stream_raw_pointer(pointer)));
        self.ui(|ui| {
            ui.set_stream_soft_keyboard(platform::has_soft_keyboard());
            ui.set_stream_pointer_capture_available(platform::has_pointer_capture());
        });
        let c = self.clone();
        spawn("hestia-init", move || {
            c.ui(|ui| ui.set_starting_text("Loading this device's identity…".into()));
            let core = match HestiaClient::open(&data_dir) {
                Ok(core) => Arc::new(core),
                Err(e) => {
                    let text = format!("Could not start: {e}\n({})", data_dir.display());
                    c.ui(move |ui| ui.set_starting_text(text.into()));
                    return;
                }
            };
            // The screens use this on the UI thread. Look it up here first:
            // the compositor may take its time to answer.
            #[cfg(target_os = "linux")]
            platform::native_display();
            // The settings page needs it too, and it opens a Vulkan device.
            hestia_media::video_decoder::pyrowave_device_supported();
            let changed = Arc::downgrade(&c);
            platform::on_native_display_change(move || {
                if let Some(c) = changed.upgrade() {
                    c.display_changed();
                }
            });
            let _ = c.core.set(core.clone());
            // Keep the log on disk too, so a killed app leaves it behind.
            if let Err(e) = hestia_core::logcapture::persist(&platform::reports_dir(core.data_dir())) {
                warn!("could not keep the log on disk: {e}");
            }
            info!("{} starting", view::version_text());
            if let Some(device) = platform::device_summary() {
                info!("device: {device}");
            }
            let settings = core.settings();
            platform::set_controller_deadzones(settings.controller_deadzones);
            #[cfg(target_os = "linux")]
            {
                crate::desktop_pads::set_source(settings.gamepad_source);
                crate::desktop_pads::watch_for_steam_only();
            }
            let debug = core.debug_options();
            c.touch_mode.store(settings.touch().index() as u8, Ordering::Relaxed);
            let client_id = core.identity().unique_id().to_owned();
            let dir = core.data_dir().display().to_string();
            c.ui(move |ui| {
                view::load_settings_into(ui, &settings, platform::native_display());
                ui.set_stream_touch_mode(settings.touch().index());
                ui.set_version_text(view::version_text().into());
                ui.set_client_id(client_id.into());
                ui.set_data_dir(dir.into());
                ui.set_starting(false);
            });
            c.apply_debug_options(debug);
            c.refresh_all(false);
            c.start_discovery();
        });
    }

    fn start_discovery(self: &Shared) {
        let controller = Arc::downgrade(self);
        spawn("hestia-discovery", move || {
            let (browser, rx) = match hestia_core::discovery::Browser::start() {
                Ok(v) => v,
                Err(e) => {
                    warn!("mDNS discovery unavailable: {e}");
                    return;
                }
            };
            if let Some(c) = controller.upgrade() {
                c.set_scanning_for(Duration::from_secs(5));
            }
            // Android can destroy and reopen the Activity in the same
            // process when PiP is dismissed. Stop the old window's browser.
            while controller.strong_count() > 0 {
                let found = match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(found) => found,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                let Some(c) = controller.upgrade() else { break };
                let Some(core) = c.core() else { break };
                match core.note_discovered(&found) {
                    Ok(note) => {
                        info!("discovered {} at {:?}", found.name, found.addresses);
                        // Check again when the host is new, showed up at a new
                        // address (a new DHCP lease, back on its LAN) or was
                        // offline: the record may now reach it another way.
                        let check = {
                            let st = c.state();
                            !st.checking.contains(&note.id)
                                && (note.learned_address || st.snapshots.get(&note.id).is_none_or(|s| !s.online))
                        };
                        if check {
                            c.refresh_host(note.id);
                        } else {
                            c.push_hosts();
                        }
                    }
                    Err(e) => warn!("ignoring discovered host {}: {e}", found.name),
                }
            }
            drop(browser);
        });
    }

    fn set_scanning_for(self: &Shared, duration: Duration) {
        self.ui(|ui| ui.set_scanning(true));
        let c = self.clone();
        spawn("hestia-scan-timer", move || {
            std::thread::sleep(duration);
            c.ui(|ui| ui.set_scanning(false));
        });
    }

    // ------------------------------------------------------------------
    // Hosts
    // ------------------------------------------------------------------

    fn push_hosts(self: &Shared) {
        let Some(core) = self.core() else { return };
        let cards: Vec<_> = {
            let st = self.state();
            core.hosts()
                .iter()
                .map(|r| view::host_card(r, st.snapshots.get(&r.id), st.checking.contains(&r.id)))
                .collect()
        };
        self.ui(move |ui| ui.set_hosts(cards));
    }

    /// Checks every known host again (`scan_indicator`: show the scanning
    /// spinner for a moment, as for a pull to refresh).
    pub fn refresh_all(self: &Shared, scan_indicator: bool) {
        let Some(core) = self.core() else { return };
        if scan_indicator {
            self.set_scanning_for(Duration::from_secs(3));
        }
        for host in core.hosts() {
            self.refresh_host(host.id);
        }
        self.push_hosts();
    }

    fn refresh_host(self: &Shared, id: String) {
        self.check_host(id, true);
    }

    /// With `follow`, another host that answers in its place is checked next.
    fn check_host(self: &Shared, id: String, follow: bool) {
        self.state().checking.insert(id.clone());
        self.push_hosts();
        let c = self.clone();
        spawn("hestia-refresh", move || {
            let Some(core) = c.core() else { return };
            let result = core.refresh(&id);
            let mut next = None;
            {
                let mut st = c.state();
                st.checking.remove(&id);
                if let Ok(snapshot) = &result
                    && core.host(&snapshot.record.id).is_ok()
                {
                    if snapshot.record.id != id {
                        st.snapshots.remove(&id);
                    }
                    if st.current_host.as_deref() == Some(id.as_str()) {
                        st.current_host = Some(snapshot.record.id.clone());
                    }
                    st.keep_snapshot(snapshot.clone());
                    next = snapshot.answered_by.clone().filter(|other| {
                        follow && !st.checking.contains(other) && st.snapshots.get(other).is_none_or(|s| !s.online)
                    });
                }
            }
            if let Err(e) = result {
                warn!("refresh of {id} failed: {e}");
            }
            match next {
                Some(other) => c.check_host(other, false),
                None => c.push_hosts(),
            }
        });
    }

    /// Adds a host by IP address or name.
    pub fn add_host(self: &Shared, address: String) {
        let address = address.trim().to_owned();
        if address.is_empty() {
            return;
        }
        self.ui(|ui| {
            ui.set_add_busy(true);
            ui.set_add_error(String::new());
        });
        let c = self.clone();
        spawn("hestia-add", move || {
            let Some(core) = c.core() else { return };
            match core.add_manual(&address) {
                Ok(snapshot) => {
                    let name = snapshot.record.display_name().to_owned();
                    c.state().keep_snapshot(snapshot);
                    c.ui(|ui| {
                        ui.set_add_busy(false);
                        ui.set_add_visible(false);
                        ui.set_add_address(String::new());
                    });
                    c.toast(format!("Added {name}"));
                }
                Err(e) => {
                    let text = e.to_string();
                    c.ui(move |ui| {
                        ui.set_add_busy(false);
                        ui.set_add_error(text.into());
                    });
                }
            }
            c.push_hosts();
        });
    }

    /// A host card tapped: its apps, pairing, or Wake-on-LAN.
    pub fn open_host(self: &Shared, id: String) {
        let Some(core) = self.core() else { return };
        let Ok(record) = core.host(&id) else { return };
        let snapshot = self.state().snapshots.get(&id).cloned();
        let name = record.display_name().to_owned();
        match snapshot {
            Some(s) if s.online && s.paired => self.show_apps(s),
            Some(s) if s.online => self.start_pairing(id, name),
            Some(_) if record.mac.is_some() => self.wake_host(id, name),
            Some(_) => {
                self.toast(format!(
                    "{name} is offline (Wake-on-LAN needs its MAC address, learned once it's been online)"
                ));
                self.refresh_host(id);
            }
            None => {
                self.toast(format!("Still contacting {name}…"));
                if !self.state().checking.contains(&id) {
                    self.refresh_host(id);
                }
            }
        }
    }

    /// Wake-on-LAN, then check every few seconds for a minute.
    fn wake_host(self: &Shared, id: String, name: String) {
        let c = self.clone();
        spawn("hestia-wake", move || {
            let Some(core) = c.core() else { return };
            match core.wake(&id) {
                Ok(_) => c.toast(format!("Waking {name}… this can take a minute")),
                Err(e) => return c.toast(format!("Could not wake {name}: {e}")),
            }
            for _ in 0..12 {
                std::thread::sleep(Duration::from_secs(5));
                if let Ok(snapshot) = core.refresh(&id) {
                    let online = snapshot.online;
                    c.state().keep_snapshot(snapshot);
                    c.push_hosts();
                    if online {
                        c.toast(format!("{name} is awake"));
                        return;
                    }
                }
            }
            c.toast(format!("{name} didn't answer; check that Wake-on-LAN is enabled on it"));
        });
    }

    /// Opens the editor from the host's apps page.
    pub fn edit_current_host(self: &Shared) {
        let Some(id) = self.state().current_host.clone() else {
            return;
        };
        self.edit_host(id);
    }

    /// Opens the editor for a saved host, including an offline host.
    pub fn edit_host(self: &Shared, id: String) {
        let Some(core) = self.core() else { return };
        let Ok(host) = core.host(&id) else {
            self.toast("The host list changed. Choose the host again.");
            return;
        };
        let name = host.display_name().to_owned();
        let active = host.active_address();
        let connections: Vec<_> = host
            .known_addresses()
            .into_iter()
            .map(|address| {
                let mut line = match &address.label {
                    Some(label) => format!("{label} · {address}"),
                    None => address.to_string(),
                };
                if address.is(&active.address) {
                    line.push_str(" (last used)");
                }
                line
            })
            .collect();
        self.state().editing_host = Some(id);
        self.ui(move |ui| {
            ui.set_host_edit_name(name);
            ui.set_host_edit_connections(connections);
            ui.set_host_edit_address(String::new());
            ui.set_host_edit_connection_name(String::new());
            ui.set_host_edit_error(String::new());
            ui.set_host_edit_visible(true);
        });
    }

    /// Saves the name and any additional connection on the paired host.
    pub fn save_host_edit(self: &Shared, name: String, address: String, connection_name: String) {
        let Some(core) = self.core() else { return };
        let Some(id) = self.state().editing_host.clone() else {
            return;
        };
        if let Err(e) = core.edit_host_details(&id, &name, &address, &connection_name) {
            let message = e.to_string();
            self.ui(move |ui| ui.set_host_edit_error(message));
            return;
        }
        let header = core.host(&id).ok().and_then(|record| {
            let mut st = self.state();
            let detail = match st.snapshots.get_mut(&id) {
                Some(snapshot) => {
                    snapshot.record = record;
                    (snapshot.record.display_name().to_owned(), view::host_detail(snapshot))
                }
                None => (record.display_name().to_owned(), record.address.clone()),
            };
            (st.current_host.as_deref() == Some(id.as_str())).then_some(detail)
        });
        self.state().editing_host = None;
        self.ui(move |ui| {
            if let Some((name, detail)) = header {
                ui.set_host_name(name);
                ui.set_host_detail(detail);
            }
            ui.set_host_edit_visible(false);
            ui.set_host_edit_error(String::new());
        });
        self.push_hosts();
        self.refresh_host(id);
        self.toast(if address.trim().is_empty() {
            "Host updated"
        } else {
            "Connection saved"
        });
    }

    /// Forgets the open host (its pairing too).
    pub fn forget_current(self: &Shared) {
        let Some(id) = self.state().current_host.clone() else {
            return;
        };
        self.forget_host(id);
    }

    /// Deletes a host and its local pairing directly from the saved list.
    pub fn forget_host(self: &Shared, id: String) {
        let Some(core) = self.core() else { return };
        let Ok(host) = core.host(&id) else {
            self.toast("The host list changed. Choose the host again.");
            return;
        };
        if let Err(e) = core.forget(&id) {
            self.toast(format!("Could not forget host: {e}"));
            return;
        }
        let was_open = {
            let mut st = self.state();
            st.snapshots.remove(&id);
            st.checking.remove(&id);
            let was_open = st.current_host.as_deref() == Some(id.as_str());
            if was_open {
                st.current_host = None;
            }
            was_open
        };
        if was_open {
            self.ui(|ui| ui.set_screen(Screen::Hosts));
        }
        self.push_hosts();
        let name = host.display_name();
        if host.is_paired() {
            self.toast(format!("Forgot {name}. Remove this device in the host's web UI too."));
        } else {
            self.toast(format!("Deleted {name}"));
        }
    }

    // ------------------------------------------------------------------
    // Pairing
    // ------------------------------------------------------------------

    fn start_pairing(self: &Shared, id: String, name: String) {
        let generation = {
            let mut st = self.state();
            st.pair_generation += 1;
            st.pairing_host = Some(id.clone());
            st.pair_generation
        };
        let pin = PairingPin::random();
        let pin_text = pin.as_str().to_owned();
        self.ui(move |ui| {
            ui.set_pair_host_name(name.into());
            ui.set_pair_pin(pin_text);
            ui.set_pair_status("Waiting for the PIN to be entered on the host…".into());
            ui.set_pair_busy(true);
            ui.set_pair_failed(false);
            ui.set_pair_otp_mode(false);
            ui.set_pair_visible(true);
        });
        self.run_pairing(id, generation, pin, None);
    }

    fn run_pairing(self: &Shared, id: String, generation: u64, pin: PairingPin, passphrase: Option<String>) {
        let c = self.clone();
        spawn("hestia-pair", move || {
            let Some(core) = c.core() else { return };
            let result = core.pair(&id, &pin, passphrase.as_deref());
            if c.state().pair_generation != generation {
                return; // abandoned attempt
            }
            let failure = match result {
                Ok((PairingOutcome::Paired { .. }, new_id)) => {
                    c.state().pairing_host = None;
                    c.ui(|ui| {
                        ui.set_pair_visible(false);
                        clear_otp(ui);
                    });
                    c.toast("Paired");
                    c.after_pairing(new_id);
                    return;
                }
                Ok((PairingOutcome::WrongPin, _)) => "That PIN didn't match. Try again with a new one.".to_owned(),
                Ok((PairingOutcome::AlreadyInProgress, _)) => {
                    "The host is busy with another pairing attempt. Try again in a moment.".to_owned()
                }
                Ok((PairingOutcome::Failed(why), _)) => why,
                Err(e) => {
                    let text = e.to_string();
                    match crate::hostinfo::network_hint(&text) {
                        Some(hint) => format!("{text}\n{hint}"),
                        None => text,
                    }
                }
            };
            c.ui(move |ui| {
                ui.set_pair_busy(false);
                ui.set_pair_failed(true);
                ui.set_pair_status(failure.into());
            });
        });
    }

    fn after_pairing(self: &Shared, id: String) {
        let c = self.clone();
        spawn("hestia-post-pair", move || {
            let Some(core) = c.core() else { return };
            match core.refresh(&id) {
                Ok(snapshot) => {
                    c.state().keep_snapshot(snapshot.clone());
                    c.push_hosts();
                    if snapshot.paired {
                        c.show_apps(snapshot);
                    }
                }
                Err(e) => warn!("refresh after pairing failed: {e}"),
            }
        });
    }

    /// Pairing failed: try again with a new PIN.
    pub fn restart_pairing(self: &Shared) {
        let Some(core) = self.core() else { return };
        let Some(id) = self.state().pairing_host.clone() else {
            return;
        };
        let name = core.host(&id).map(|h| h.display_name().to_owned()).unwrap_or_default();
        self.start_pairing(id, name);
    }

    /// Pair with a PIN and passphrase shown by the host (Hermes, Apollo).
    pub fn switch_to_otp(self: &Shared) {
        let Some(id) = self.state().pairing_host.clone() else {
            return;
        };
        self.state().pair_generation += 1;
        self.ui(|ui| {
            clear_otp(ui);
            ui.set_pair_otp_mode(true);
            ui.set_pair_busy(false);
            ui.set_pair_failed(false);
            ui.set_pair_status(String::new());
        });
        // Drop the pending client-PIN attempt on the host.
        let c = self.clone();
        spawn("hestia-pair-cancel", move || {
            if let Some(core) = c.core() {
                core.cancel_pairing(&id);
            }
        });
    }

    /// The PIN and passphrase the host showed.
    pub fn submit_otp(self: &Shared, pin: String, passphrase: String) {
        let Some(pin) = PairingPin::parse(&pin) else {
            self.ui(|ui| {
                ui.set_pair_failed(true);
                ui.set_pair_status("The PIN must be at least 4 digits.".into());
            });
            return;
        };
        let (id, generation) = {
            let mut st = self.state();
            st.pair_generation += 1;
            (st.pairing_host.clone(), st.pair_generation)
        };
        let Some(id) = id else { return };
        self.ui(|ui| {
            ui.set_pair_busy(true);
            ui.set_pair_failed(false);
            ui.set_pair_status("Pairing…".into());
        });
        self.run_pairing(id, generation, pin, Some(passphrase.trim().to_owned()));
    }

    pub fn cancel_pairing(self: &Shared) {
        let id = {
            let mut st = self.state();
            st.pair_generation += 1;
            st.pairing_host.take()
        };
        self.ui(|ui| {
            ui.set_pair_visible(false);
            clear_otp(ui);
        });
        if let Some(id) = id {
            let c = self.clone();
            spawn("hestia-pair-cancel", move || {
                if let Some(core) = c.core() {
                    core.cancel_pairing(&id);
                }
            });
        }
    }

    // ------------------------------------------------------------------
    // Apps
    // ------------------------------------------------------------------

    /// Applies a background result only to the app grid that requested it.
    fn ui_for_apps(
        self: &Shared,
        generation: u64,
        host: &Arc<str>,
        apply: impl FnOnce(&Shared, &dyn View) + Send + 'static,
    ) {
        let c = self.clone();
        let host = host.clone();
        self.ui(move |ui| {
            if c.state().shows_apps(generation, &host) {
                apply(&c, ui);
            }
        });
    }

    fn show_apps(self: &Shared, snapshot: HostSnapshot) {
        let id: Arc<str> = Arc::from(snapshot.record.id.as_str());
        let generation = {
            let mut state = self.state();
            state.current_host = Some(snapshot.record.id.clone());
            state.apps_generation += 1;
            state.apps_generation
        };
        let name = snapshot.record.display_name().to_owned();
        let detail = view::host_detail(&snapshot);
        let chips = view::host_chips(&snapshot);
        let running = snapshot.info.as_ref().is_some_and(|i| i.is_busy());
        let hermes = snapshot.capabilities.is_some();
        self.ui_for_apps(generation, &id, move |_, ui| {
            ui.set_host_hermes(hermes);
            ui.set_host_name(name);
            ui.set_host_detail(detail);
            ui.set_host_chips(chips);
            ui.set_apps(Vec::new());
            ui.set_apps_loading(true);
            ui.set_app_running(running);
            ui.set_screen(Screen::Apps);
        });
        self.push_profiles();

        let running_app = snapshot.info.as_ref().map_or(0, |i| i.current_game);
        let c = self.clone();
        spawn("hestia-apps", move || {
            let Some(core) = c.core() else { return };
            let (library, apps) = match core.app_library(&id) {
                Ok(library) => library,
                Err(e) => {
                    c.ui_for_apps(generation, &id, move |c, ui| {
                        ui.set_apps_loading(false);
                        c.toast(format!("Could not load apps: {e}"));
                    });
                    return;
                }
            };
            {
                let mut state = c.state();
                if !state.shows_apps(generation, &id) {
                    return;
                }
                state.apps.clone_from(&apps);
            }
            let cards = apps.iter().map(|app| view::app_card(app, running_app)).collect();
            let listed = lists(&apps, running_app);
            c.ui_for_apps(generation, &id, move |_, ui| {
                ui.set_app_running(listed);
                ui.set_apps(cards);
                ui.set_apps_loading(false);
            });
            // What we knew when the page opened may be old by now.
            if c.state().shows_apps(generation, &id) {
                c.refresh_current_running();
            }

            let is_current = || c.state().shows_apps(generation, &id);
            c.artwork_workers.for_each(apps.len(), is_current, |index| {
                let app_id = apps[index].id;
                let Ok(bytes) = library.box_art(app_id) else { return };
                if !is_current() {
                    return;
                }
                let Some((raw, w, h)) = view::decode_art(&bytes) else {
                    return;
                };
                let art = Art {
                    rgba: raw.into(),
                    width: w,
                    height: h,
                };
                c.ui_for_apps(generation, &id, move |_, ui| ui.set_app_art(index, app_id as i32, art));
            });
        });
    }

    /// Re-reads the host's running app and updates the app grid. A stream
    /// often ends because the host can't be reached, so an answer that can't
    /// tell changes nothing there, and the host is asked again for a minute.
    fn refresh_current_running(self: &Shared) {
        let (id, check) = {
            let mut st = self.state();
            let Some(id) = st.current_host.clone() else { return };
            st.running_check += 1;
            (id, st.running_check)
        };
        let c = self.clone();
        spawn("hestia-running", move || {
            let Some(core) = c.core() else { return };
            let wanted = || {
                let st = c.state();
                st.running_check == check && st.current_host.as_deref() == Some(id.as_str())
            };
            let started = Instant::now();
            while started.elapsed() < RUNNING_CHECK_LIMIT {
                let running_app = match core.refresh(&id) {
                    Ok(snapshot) => {
                        let running_app = snapshot.running_app();
                        c.state().keep_snapshot(snapshot);
                        c.push_hosts();
                        running_app
                    }
                    Err(CoreError::UnknownHost(_)) => return,
                    // Its addresses changed during the check, as when it
                    // comes back with a new one: that answer didn't count.
                    Err(_) => None,
                };
                if !wanted() {
                    return;
                }
                if let Some(running_app) = running_app {
                    let controller = c.clone();
                    let id = id.clone();
                    c.ui(move |ui| {
                        let listed = {
                            let st = controller.state();
                            (st.current_host.as_deref() == Some(id.as_str())).then(|| lists(&st.apps, running_app))
                        };
                        if let Some(listed) = listed {
                            ui.set_app_running(listed);
                            ui.set_running_app(running_app);
                        }
                    });
                    return;
                }
                std::thread::sleep(RUNNING_CHECK_INTERVAL);
                if !wanted() {
                    return;
                }
            }
        });
    }

    /// Starts (or resumes) an app on the open host and streams it. With
    /// Bluetooth on and the Wi-Fi on 2.4 GHz it asks first: the two share
    /// that band, and the stream stutters ([`platform::shared_band_warning`]).
    pub fn launch(self: &Shared, app_id: u32) {
        self.launch_after_checks(app_id, false, None);
    }

    /// "Stream anyway" in the shared-band warning: starts the app it held
    /// back, and doesn't ask again until the app restarts.
    pub fn launch_despite_shared_band(self: &Shared) {
        let pending = {
            let mut st = self.state();
            st.shared_band_acknowledged = true;
            st.pending_launch.take()
        };
        if let Some(app_id) = pending {
            info!("streaming despite Bluetooth on 2.4 GHz Wi-Fi");
            self.launch_after_checks(app_id, true, None);
        }
    }

    /// Cancel in the shared-band warning.
    pub fn cancel_shared_band_launch(self: &Shared) {
        if self.state().pending_launch.take().is_some() {
            info!("stream cancelled at the Bluetooth / 2.4 GHz Wi-Fi warning");
        }
    }

    /// Reserves the next launch, unless one is in progress. A cancelled one
    /// holds the place until it has ended: what it releases on the host then
    /// must not be the new session. While it only waits for its host's answer,
    /// that is no reason to keep other hosts from starting.
    fn reserve_launch(&self, host_id: &str) -> Option<u64> {
        let mut st = self.state();
        if st.overtaken.iter().any(|(_, host)| host == host_id) {
            return None;
        }
        let (current, asking) = (st.launch_seq, st.asking);
        let waits_elsewhere = st
            .launching
            .take_if(|(seq, host)| *seq != current && asking == Some(*seq) && host != host_id);
        st.overtaken.extend(waits_elsewhere);
        if st.launching.is_some() {
            return None;
        }
        st.launch_seq += 1;
        st.launching = Some((st.launch_seq, host_id.to_owned()));
        Some(st.launch_seq)
    }

    /// `warned`: the user saw the shared-band warning for this launch.
    /// `resume`: the app's stream ended and starts again by itself.
    fn launch_after_checks(self: &Shared, app_id: u32, warned: bool, resume: Option<launch::Resume>) {
        let id = match &resume {
            Some(resume) => resume.host_id.clone(),
            None => {
                let Some(id) = self.state().current_host.clone() else {
                    return;
                };
                id
            }
        };
        let (title, host_name, address, other_running) = {
            let st = self.state();
            let title = st
                .apps
                .iter()
                .find(|a| a.id == app_id)
                .map(|a| a.title.clone())
                .unwrap_or_default();
            let snapshot = st.snapshots.get(&id);
            let current = snapshot.and_then(|s| s.info.as_ref()).map_or(0, |i| i.current_game);
            let host_name = snapshot.map(|s| s.record.display_name().to_owned()).unwrap_or_default();
            let address = snapshot.map(|s| s.record.address.clone()).unwrap_or_default();
            (title, host_name, address, current != 0 && current != app_id)
        };
        if other_running && resume.is_none() {
            self.toast("Another app is running on this host. Quit it first.");
            return;
        }
        let acknowledged = warned || resume.is_some() || self.state().shared_band_acknowledged;
        if !acknowledged && let Some(text) = platform::shared_band_warning() {
            info!("Bluetooth is on and the Wi-Fi is on 2.4 GHz: asking before streaming");
            self.state().pending_launch = Some(app_id);
            self.ui(move |ui| ui.show_shared_band_warning(text));
            return;
        }

        let reserved = match &resume {
            Some(resume) => Some(resume.seq),
            None => self.reserve_launch(&id),
        };
        let Some(seq) = reserved else {
            let notice = self.state().cancel_notice(&id);
            if let Some(notice) = notice {
                self.toast(notice);
            }
            return;
        };
        let first_line = resume.as_ref().map_or("Starting on the host…", |r| r.why.status());
        let c = self.clone();
        self.ui(move |ui| {
            ui.set_session_title(title.clone());
            ui.set_session_subtitle(host_name.clone());
            // Back may have cancelled it before this ran.
            if !c.launch_current(seq) {
                c.finish_launch(seq);
                return;
            }
            ui.set_session_lines(lines(&[first_line]));
            ui.set_session_busy(true);
            ui.set_screen(Screen::Launching);
            let mut launch = launch::Launch {
                seq,
                shown_at: std::time::Instant::now(),
                mouse_capture: resume.as_ref().is_some_and(|r| r.mouse_capture),
                codec: Default::default(),
                hdr_fallback: None,
                no_webtransport: None,
                hdr: false,
                restarted: resume.as_ref().map(|r| r.why),
                preset: Default::default(),
                mode: Default::default(),
                keeps_app: false,
                microphone_off: resume.as_ref().is_some_and(|r| r.microphone_off),
                asked_fps: None,
            };

            // This display, landscape (streams are), else the window.
            let mut device = DeviceInfo::default();
            if let Some((w, h, hz)) = platform::native_display() {
                (device.display_width, device.display_height, device.refresh_rate) = (w, h, hz);
            } else {
                let (width, height) = ui.window_size();
                if width > 0 && height > 0 {
                    device.display_width = width.max(height);
                    device.display_height = width.min(height);
                }
            }
            #[cfg(not(target_os = "android"))]
            let pending = c.track_report();
            spawn("hestia-launch", move || {
                #[cfg(not(target_os = "android"))]
                let _pending = pending;
                let Some(core) = c.core() else { return };
                let asked = Self::settings_to_ask_for(&core, &id);
                if let Some((w, h, hz)) = platform::native_display() {
                    (device.display_width, device.display_height, device.refresh_rate) = (w, h, hz);
                }
                let session_report = report::begin(&title, &host_name, &device);
                if let Some(resume) = &resume {
                    let mut report = report::lock(&session_report);
                    report.field("Launch", "started again after", &resume.reason);
                    if let Some(path) = &resume.report {
                        report.field("Launch", "report of the stream before", path.display());
                    }
                }
                if warned {
                    report::lock(&session_report).field(
                        "Radio",
                        "warned before the stream",
                        "Bluetooth on with 2.4 GHz Wi-Fi; streamed anyway",
                    );
                }
                let failure: String;
                #[cfg_attr(not(target_os = "android"), allow(unused_mut))]
                let (mut settings, profile, fitted) = asked;
                launch.codec = settings.codec;
                launch.preset = settings.preset;
                launch.mode = (settings.width, settings.height, settings.fps);
                if fitted {
                    info!(
                        "{} for this screen: {}x{}@{}",
                        settings.preset.label(),
                        settings.width,
                        settings.height,
                        settings.fps
                    );
                    report::lock(&session_report).field(
                        "Settings",
                        "preset fitted to this screen",
                        settings.preset.label(),
                    );
                }
                #[cfg(target_os = "android")]
                let configured = settings.clone();
                #[cfg(target_os = "android")]
                let network_metered = || {
                    if let Ok(host) = core.host(&id)
                        && let Ok(ip) = host.address.parse::<std::net::IpAddr>()
                    {
                        platform::route_for(&std::net::SocketAddr::new(ip, host.http_port));
                    }
                    platform::stream_network_metered()
                };
                // Unknown here, so nothing depends on it.
                #[cfg(not(target_os = "android"))]
                let network_metered = || None;
                #[cfg(target_os = "android")]
                if settings.metered_bitrate_kbps != 0 {
                    let metered = network_metered();
                    // Resolve this launch's cap once. Fixed mode bakes it into
                    // bitrate_kbps below; the adaptive controller clamps its
                    // start and ceiling to metered_cap_kbps via the stream
                    // config (zero = the network is not metered, or no cap set).
                    settings.metered_cap_kbps = if metered == Some(true) {
                        settings.metered_bitrate_kbps
                    } else {
                        0
                    };
                    let mut report = report::lock(&session_report);
                    report.field("Settings", "normal bitrate", format!("{} kbps", settings.bitrate_kbps));
                    report.field(
                        "Settings",
                        "metered bitrate ceiling",
                        format!("{} kbps", settings.metered_bitrate_kbps),
                    );
                    report.field(
                        "Settings",
                        "metered network",
                        metered.map_or("unknown", |v| if v { "yes" } else { "no" }),
                    );
                    if settings.bitrate_kbps == 0 {
                        report.field(
                            "Settings",
                            "auto bitrate cap",
                            if settings.metered_cap_kbps > 0 {
                                format!("{} kbps", settings.metered_cap_kbps)
                            } else {
                                "none (not metered)".to_string()
                            },
                        );
                    }
                    settings.bitrate_kbps = settings.bitrate_for_network(metered == Some(true));
                }
                // The rate request the session launches with: a fixed number,
                // or adaptive — the controller then starts from the negotiated
                // format's band and steers it (see hestia-stream::bitrate).
                report::lock(&session_report).field(
                    "Settings",
                    "video bitrate request",
                    if settings.bitrate_kbps == 0 {
                        "adaptive (auto)".to_string()
                    } else {
                        format!("{} kbps", settings.bitrate_kbps)
                    },
                );
                if let Some(name) = profile {
                    info!("launching with stream profile “{name}”");
                    report::lock(&session_report).field("Settings", "profile", name);
                }
                report::lock(&session_report).field("Launch", "requested video range", settings.video_range.label());
                // A resume keeps its one line on the page until the picture is back.
                if settings.video_range.is_hdr() && launch.restarted.is_none() {
                    let controller = c.clone();
                    c.ui(move |ui| {
                        if controller.launch_current(seq) && ui.screen() == Screen::Launching {
                            ui.set_session_lines(lines(&["Checking HDR support on this device and host…"]));
                        }
                    });
                }
                let mut attempt = 0;
                let mut hdr_refused = false;
                let mut last_error = None;
                let answer_within = match &resume {
                    Some(_) => launch::RESUME_ANSWER,
                    None => hestia_core::nvhttp::LAUNCH_TIMEOUT,
                };
                let launched = loop {
                    if let Some(resume) = &resume
                        && let Some(error) = resume.late_error(std::time::Instant::now(), &mut last_error)
                    {
                        break Err(error);
                    }
                    c.launch_asks(seq);
                    let launched = core.launch_with_video_within(
                        &id,
                        app_id,
                        &device,
                        &|| c.launch_current(seq),
                        answer_within,
                        |info| {
                            use crate::video_backend::StreamVideo;
                            use hestia_core::CoreError;

                            if !c.launch_works_here(seq) {
                                return Err(CoreError::Invalid("cancelled".into()));
                            }
                            // Only pick the running app up again, never start it anew.
                            if resume.is_some() && info.current_game != app_id {
                                return Err(CoreError::Invalid("the app is no longer running on the host".into()));
                            }

                            let mut effective = settings.clone();
                            let without_hdr = hdr_refused && effective.video_range.is_hdr();
                            if without_hdr {
                                effective.video_range = VideoRange::Sdr;
                            }
                            let decoder = StreamVideo::for_launch(&mut effective, &c.gpu_window, info)
                                .map_err(CoreError::Invalid)?;
                            launch.asked_fps = (effective.fps != settings.fps).then_some(settings.fps);
                            if let Some(notice) = launch.rate_notice(&effective) {
                                report::lock(&session_report).field("Launch", "frame rate", notice);
                            }
                            launch.apply_hdr_limit(&mut effective, &decoder.decoder.1, info, &c.gpu_window.status);
                            if without_hdr {
                                launch.hdr_fallback = Some(launch::HDR_REFUSED);
                            }
                            launch.hdr = effective.video_range.is_hdr();
                            if let Some(why) = launch.hdr_fallback {
                                report::lock(&session_report).field("Launch", "HDR fallback", why);
                            }
                            if !c.launch_current(seq) {
                                return Err(CoreError::Invalid("cancelled".into()));
                            }
                            let codec_order = decoder.codec_order(
                                &effective,
                                c.gpu_window.clone(),
                                Some(info.codec_mode_support).filter(|&m| m != 0),
                                launch.shown_at + hestia_media::benchmark::BUDGET,
                                resume.as_ref().and_then(|r| r.codec),
                                |key| core.codec_check(key),
                            );
                            // Asked each time: a resume may come in on another network.
                            let metered = (effective.streaming_protocol == StreamingProtocol::WebTransport)
                                .then(&network_metered)
                                .flatten();
                            let (media_mirror, why_not) = route::request(&effective, metered);
                            launch.no_webtransport = why_not;
                            c.launch_asks(seq);
                            Ok((effective, media_mirror, (decoder, codec_order)))
                        },
                    );
                    if let Err(CoreError::Host(NvHttpError::HdrRefused(why))) = &launched
                        && launch.hdr
                        && c.launch_current(seq)
                    {
                        warn!("asking again in SDR: {why}");
                        report::lock(&session_report).event(format!("the host refused HDR: {why}"));
                        hdr_refused = true;
                        continue;
                    }
                    if let (Err(e), Some(resume)) = (&launched, &resume)
                        && let Some(delay) = resume.retry_after(e, attempt, std::time::Instant::now())
                        && c.launch_current(seq)
                    {
                        warn!("could not resume the stream yet: {e}");
                        report::lock(&session_report).event(format!("could not resume the stream yet: {e}"));
                        attempt += 1;
                        hdr_refused |= resume.hdr_refused(e, launch.hdr);
                        if c.launch_waits(seq, delay) {
                            // The network may be another one now, or only now be back.
                            // Then the host may answer at another of its addresses.
                            if matches!(e, CoreError::Host(NvHttpError::Io(_))) {
                                if let Err(e) = core.find_address(&id) {
                                    warn!("could not look for the host's address: {e}");
                                }
                                if !c.launch_current(seq) {
                                    break launched;
                                }
                            }
                            #[cfg(target_os = "android")]
                            if configured.metered_bitrate_kbps != 0 {
                                let metered = network_metered() == Some(true);
                                settings.metered_cap_kbps = if metered { configured.metered_bitrate_kbps } else { 0 };
                                settings.bitrate_kbps = configured.bitrate_for_network(metered);
                            }
                            last_error = launched.err();
                            continue;
                        }
                    }
                    break launched;
                }
                .map(|(session, (decoder, codec_order))| (core.stream_host(&session), session, decoder, codec_order))
                .map_err(|error| error.to_string());
                if !c.launch_current(seq) {
                    // Release the preparation before another attempt can start.
                    drop(launched);
                    c.launch_cancelled(
                        seq,
                        session_report,
                        "cancelled while starting",
                        &id,
                        launch.restarted.is_some(),
                    );
                    return;
                }
                let text: Vec<String> = match launched {
                    Ok((host, session, mut decoder, codec_order)) => {
                        if let Some(codec_order) = codec_order {
                            let result = codec_order.apply(&mut decoder.decoder.1, |key, order, summary| {
                                // Written before the stream starts, so that a failed
                                // start always finds it to remove.
                                core.keep_codec_check(key, order, summary);
                            });
                            report::lock(&session_report).field("Stream", "Auto codec benchmark", result);
                        }
                        if !c.launch_works_here(seq) {
                            drop(host);
                            c.launch_cancelled(
                                seq,
                                session_report,
                                "cancelled while starting",
                                &id,
                                launch.restarted.is_some(),
                            );
                            return;
                        }
                        launch.keeps_app = session.prepared.as_ref().is_some_and(|p| p.keeps_app());
                        report::launched(&session_report, &session);
                        c.state().set_running(&id, app_id);
                        if let Some(why) = &session.prepare_error {
                            c.toast(format!(
                                "Hermes declined to prepare this session ({why}); streaming in standard mode"
                            ));
                        }
                        if launch.restarted.is_none() {
                            c.ui(|ui| ui.set_session_lines(lines(&["Connecting to the stream…"])));
                        }
                        match c.start_stream(id.clone(), &session, host, decoder, session_report.clone(), launch) {
                            Ok(()) => {
                                c.refresh_current_running();
                                return;
                            }
                            Err(_) if !c.launch_current(seq) => {
                                c.launch_cancelled(
                                    seq,
                                    session_report,
                                    "cancelled while connecting",
                                    &id,
                                    launch.restarted.is_some(),
                                );
                                return;
                            }
                            Err(e) => {
                                // Maybe no decoder opened: measure again next time.
                                core.forget_codec_checks();
                                failure = format!("the stream could not start: {e}");
                                let mut out = vec![format!(
                                    "{} on {}, but the stream could not start: {e}",
                                    if session.response.resumed { "Resumed" } else { "Started" },
                                    session.host.name
                                )];
                                if let Some(p) = &session.prepared {
                                    let vd = &p.virtual_display;
                                    out.push(format!(
                                        "Hermes display: {} via {}, {}×{} @ {}{}",
                                        vd.name,
                                        vd.backend,
                                        vd.width,
                                        vd.height,
                                        vd.fps,
                                        if vd.hdr { ", HDR" } else { "" }
                                    ));
                                    out.extend(p.warnings.iter().map(|w| format!("Warning: {w}")));
                                }
                                out.extend(crate::hostinfo::stream_hint(&e.to_string()).map(str::to_owned));
                                out.push("The app keeps running on the host until you quit it.".into());
                                out
                            }
                        }
                    }
                    Err(e) => {
                        report::settings(&session_report, &settings);
                        session_report
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .field("Host", "address", &address);
                        // What went wrong, then what to do about it.
                        let hint = crate::hostinfo::network_hint(&e).map(|hint| format!(". {hint}"));
                        let why = format!("{e}{}", hint.unwrap_or_default());
                        if let Some(restart) = launch.restarted {
                            let text = format!("{}, and the stream could not start again: {why}", restart.failure());
                            failure = text.clone();
                            vec![text]
                        } else {
                            failure = format!("could not start the app: {why}");
                            vec![format!("Could not start the app: {why}")]
                        }
                    }
                };
                let show_report = c.finish_report(session_report, &failure, Some(id.clone()));
                let controller = c.clone();
                c.ui(move |ui| {
                    let current = controller.launch_current(seq);
                    controller.finish_launch(seq);
                    if !current || ui.screen() != Screen::Launching {
                        return;
                    }
                    streaming::leave_fullscreen(ui);
                    ui.set_session_lines(text);
                    ui.set_session_busy(false);
                    ui.set_screen(if show_report { Screen::Report } else { Screen::Session });
                });
                c.refresh_current_running();
            });
        });
    }

    fn launch_current(&self, seq: u64) -> bool {
        let state = self.state();
        state.launch_seq == seq && state.launching.as_ref().is_some_and(|(s, _)| *s == seq)
    }

    /// Launch `seq` only waits for its host from here on.
    fn launch_asks(&self, seq: u64) {
        let mut st = self.state();
        if st.launching.as_ref().is_some_and(|(s, _)| *s == seq) {
            st.asking = Some(seq);
        }
    }

    /// Launch `seq` opens decoders or its stream on this device now, which
    /// only one launch may do at a time. False if it was cancelled.
    fn launch_works_here(&self, seq: u64) -> bool {
        let mut st = self.state();
        let current = st.launch_seq == seq && st.launching.as_ref().is_some_and(|(s, _)| *s == seq);
        if current {
            st.asking = None;
        }
        current
    }

    /// Waits for `delay`; false as soon as launch `seq` is cancelled.
    fn launch_waits(&self, seq: u64, delay: Duration) -> bool {
        let until = std::time::Instant::now() + delay;
        while self.launch_current(seq) {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
        false
    }

    /// Gives up the place of launch `seq`. Returns whether another host's
    /// launch had overtaken it.
    fn finish_launch(&self, seq: u64) -> bool {
        let mut st = self.state();
        if st.launching.as_ref().is_some_and(|(s, _)| *s == seq) {
            st.launching = None;
        }
        let before = st.overtaken.len();
        st.overtaken.retain(|(s, _)| *s != seq);
        st.overtaken.len() != before
    }

    /// The end of a cancelled launch, once it let go of the host. The app may
    /// have started there before the cancel: the library shows it if so.
    /// A cancelled resume saves no report: the last one stays that of the
    /// stream that dropped. Nor does an overtaken launch: the last one stays
    /// that of the newer launch.
    fn launch_cancelled(
        self: &Shared,
        seq: u64,
        report: report::SharedReport,
        outcome: &str,
        host_id: &str,
        resumed: bool,
    ) {
        let overtaken = self.finish_launch(seq);
        if resumed {
            info!("the stream was not resumed: {outcome}");
        } else if overtaken {
            info!("the start before this one has ended: {outcome}");
        } else {
            self.finish_report(report, outcome, Some(host_id.to_owned()));
        }
        self.refresh_current_running();
    }

    /// Cancels the launch in progress, if any: back to the apps right away;
    /// the launch thread backs out and Hermes gets its display back.
    fn cancel_launch(self: &Shared) -> bool {
        let seq = {
            let mut state = self.state();
            if !state
                .launching
                .as_ref()
                .is_some_and(|(seq, _)| *seq == state.launch_seq)
            {
                return false;
            }
            let seq = state.launch_seq;
            state.launch_seq += 1;
            seq
        };
        self.stop_launch_stream(seq);
        info!("launch cancelled by the user");
        self.ui(|ui| {
            streaming::leave_fullscreen(ui);
            ui.set_session_busy(false);
            ui.set_screen(Screen::Apps);
        });
        self.toast("Cancelled. If the app already started on the host, quit it from the app list.");
        true
    }

    /// Quits the app running on the open host.
    pub fn quit_app(self: &Shared) {
        let Some(id) = self.state().current_host.clone() else {
            return;
        };
        self.ui(|ui| ui.set_session_busy(true));
        let c = self.clone();
        spawn("hestia-quit", move || {
            let Some(core) = c.core() else { return };
            let started = std::time::Instant::now();
            let result = core.quit(&id);
            info!(
                "quit on the host answered after {:?}: {:?}",
                started.elapsed(),
                result.as_ref().err()
            );
            match result {
                Ok(()) => {
                    c.state().set_running(&id, 0);
                    c.toast("App closed");
                }
                Err(e) => c.toast(format!("Could not quit: {e}")),
            }
            c.ui(|ui| {
                ui.set_session_busy(false);
                if ui.screen() == Screen::Session {
                    ui.set_screen(Screen::Apps);
                }
            });
            c.refresh_current_running();
        });
    }

    // ------------------------------------------------------------------
    // Settings
    // ------------------------------------------------------------------

    /// Saves the settings form: the device's settings, or, opened from a
    /// host's page, that host's quality settings and the device's others.
    pub fn save_settings(self: &Shared, form: &SettingsForm) -> Result<(), String> {
        let core = self.core().ok_or("Hestia is still starting. Try again.")?;
        let selected = self.state().current_host.clone();
        let global = core.settings();
        let base = selected
            .as_deref()
            .map(|id| core.settings_for_host(id).0)
            .unwrap_or_else(|| global.clone());
        let edited = view::settings_from_form(form, &base);
        let device = if selected.is_some() {
            hestia_core::profiles::StreamProfile::from_settings("", &global).apply(&edited)
        } else {
            edited.clone()
        };

        let device_result = core.set_settings(device);
        #[cfg(target_os = "linux")]
        if device_result.is_ok() {
            crate::desktop_pads::set_source(edited.gamepad_source);
        }
        // A stream goes without it until the permission is there. Android
        // stops showing the question once it was refused for good.
        if edited.microphone && !crate::platform::microphone_allowed() {
            crate::platform::request_microphone();
        }
        let host_result = selected.as_deref().map(|id| core.set_host_settings(id, &edited));
        match (device_result, host_result) {
            (Ok(()), None | Some(Ok(()))) => Ok(()),
            (Err(e), None) => Err(format!("Could not save device settings: {e}")),
            (Err(e), Some(Ok(()))) => Err(format!(
                "Host stream settings saved. Could not save device settings: {e}"
            )),
            (Ok(()), Some(Err(e))) => Err(format!(
                "Device settings saved. Could not save host stream settings: {e}"
            )),
            (Err(device), Some(Err(host))) => Err(format!(
                "Could not save device settings: {device}\nCould not save host stream settings: {host}"
            )),
        }
    }

    /// The answer to Home's offer when only Steam Input has a controller.
    #[cfg(target_os = "linux")]
    pub fn answer_steam_offer(self: &Shared, switch: bool) {
        use hestia_core::settings::GamepadSource;
        if switch && let Some(core) = self.core() {
            let mut settings = core.settings();
            settings.gamepad_source = GamepadSource::Steam;
            match core.set_settings(settings) {
                Ok(()) => {
                    crate::desktop_pads::set_source(GamepadSource::Steam);
                    self.toast("Controller source changed to Steam Input");
                }
                Err(e) => self.toast(format!("Could not save device settings: {e}")),
            }
        }
        // Last: the Steam controller stays connected across the switch.
        crate::desktop_pads::close_steam_offer();
    }

    pub fn settings_saved(self: &Shared) {
        self.toast("Settings saved");
    }

    /// Controller calibration is local to this client, independent of the
    /// currently selected host. Publish it to the input path only after save.
    pub fn save_controller_deadzones(&self, zones: ControllerDeadzones) -> Result<(), String> {
        let core = self.core().ok_or("Hestia is still starting. Try again.")?;
        let mut settings = core.settings();
        settings.controller_deadzones = zones.bounded();
        core.set_settings(settings)
            .map_err(|e| format!("Could not save deadzones: {e}"))?;
        platform::set_controller_deadzones(zones);
        Ok(())
    }

    /// Settings → a shortcut's Apply (`which`: its place in
    /// [`ShortcutAction::ALL`]). Saved at once, with the device's settings;
    /// the row goes back to the saved shortcut when `text` isn't one.
    pub fn update_shortcut(self: &Shared, which: i32, text: String) {
        let Some(core) = self.core() else { return };
        let Some(action) = ShortcutAction::from_index(which) else {
            return;
        };
        let mut settings = core.settings();
        let outcome = ShortcutBinding::parse(&text).and_then(|binding| settings.shortcuts.assign(action, binding));
        match outcome {
            Ok(()) => match core.set_settings(settings) {
                Ok(()) => self.toast("Keyboard shortcut updated"),
                Err(e) => self.toast(format!("Could not save shortcut: {e}")),
            },
            Err(why) => self.toast(format!("Invalid shortcut: {why}")),
        }
        let keys = core.settings().shortcuts;
        self.ui(move |ui| ui.set_shortcut_labels(shortcut_labels(keys)));
    }

    /// Settings opens a recorder for one action, or closes it with -1.
    pub fn record_gamepad_shortcut(self: &Shared, which: i32) {
        let Some(action) = GamepadAction::from_index(which) else {
            platform::record_gamepad(None);
            return;
        };
        let weak = Arc::downgrade(self);
        platform::record_gamepad(Some(Box::new(move |mask| {
            let Some(c) = weak.upgrade() else { return };
            let controller = c.clone();
            c.ui(move |ui| {
                if ui.finish_gamepad_recording(which) && mask != hestia_core::stream::input::buttons::B {
                    controller.save_gamepad_shortcut(action, mask);
                }
            });
        })));
    }

    pub fn clear_gamepad_shortcut(self: &Shared, which: i32) {
        if let Some(action) = GamepadAction::from_index(which) {
            self.save_gamepad_shortcut(action, 0);
        }
    }

    fn save_gamepad_shortcut(self: &Shared, action: GamepadAction, mask: u32) {
        let Some(core) = self.core() else { return };
        let mut settings = core.settings();
        let bindings = &mut settings.shortcuts.gamepad;
        if let Err(why) = bindings.assign(action, mask) {
            self.toast(format!("Invalid shortcut: {why}"));
            return;
        }
        let labels = GamepadAction::ALL.map(|a| bindings.label(a));
        match core.set_settings(settings) {
            Ok(()) => {
                self.ui(move |ui| ui.set_gamepad_shortcut_labels(labels));
                self.toast(if mask == 0 {
                    "Controller shortcut disabled"
                } else {
                    "Controller shortcut updated"
                });
            }
            Err(e) => self.toast(format!("Could not save shortcut: {e}")),
        }
    }

    /// A preset picked in Settings: fill in resolution, frame rate and
    /// bitrate for this display (saved with the rest on Save).
    pub fn apply_preset(self: &Shared, index: i32) {
        let Some(core) = self.core() else { return };
        let Some(&preset) = Preset::ALL.get(index.max(0) as usize) else {
            return;
        };
        self.ui(move |ui| {
            let native = platform::native_display();
            let mut settings = view::read_settings_from(ui, &core.settings());
            settings.preset = preset;
            presets::fit(&mut settings, native.unwrap_or((1920, 1080, 60)), true);
            view::load_settings_into(ui, &settings, native);
        });
    }

    /// Settings → Custom resolution: adds it to the list and selects it.
    pub fn custom_resolution(self: &Shared, text: &str) {
        let Some((width, height)) = view::parse_resolution(text) else {
            self.toast("Type a size like 2560x1080 (320x200 to 7680x4320)");
            return;
        };
        let Some(core) = self.core() else { return };
        self.ui(move |ui| {
            let mut settings = view::read_settings_from(ui, &core.settings());
            (settings.width, settings.height) = (width, height);
            settings.preset = Preset::Custom;
            view::load_settings_into(ui, &settings, platform::native_display());
        });
        self.toast(format!("Resolution set to {width}×{height}; Save to keep it"));
    }

    /// Fit → Fill → Stretch, from the stream menu; remembered for next time.
    pub fn cycle_video_scale(self: &Shared) {
        let Some(core) = self.core() else { return };
        let controller = self.clone();
        self.ui(move |ui| {
            let mut settings = core.settings();
            let current = ui
                .stream_video_scale()
                .and_then(|index| view::VIDEO_SCALES.get(index as usize).copied())
                .unwrap_or(settings.video_scale);
            let scale = current.next();
            settings.video_scale = scale;
            platform::set_direct_video_scale(scale);
            ui.set_stream_video_scale(scale.index());
            ui.set_cfg_video_scale(scale.index());
            controller.toast(match scale {
                hestia_core::VideoScale::Fit => "Picture: fit (whole picture, black bars if needed)",
                hestia_core::VideoScale::Fill => "Picture: fill (no bars, edges cropped)",
                hestia_core::VideoScale::Stretch => "Picture: stretch (no bars, distorted)",
            });
            spawn("hestia-settings", move || {
                if let Err(e) = core.set_settings(settings) {
                    warn!("saving the picture scale failed: {e}");
                }
            });
        });
    }
}

fn lines(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}
