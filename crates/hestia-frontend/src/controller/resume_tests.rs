//! Drops a stream and resumes it, against a fake host: HTTP and HTTPS here,
//! the stream itself from `hestia-stream`'s mock host with real H.264.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use hestia_core::stream::MicrophoneSender;
use hestia_core::stream::mock_host::MockHost;
use hestia_core::{CodecPreference, HestiaClient, HostAddress, HostRecord, Store, StreamSettings, StreamingProtocol};
use hestia_crypto::ClientIdentity;

use super::launch::{Restart, Resume};
use super::{Controller, Shared};
use crate::presentation::GpuWindow;
use crate::ui::*;
use hestia_media::DecodedFrame;

const CLIP: &[u8] = include_bytes!("../../../hestia-media/tests/data/red-blue-64x36-high.h264");
const APP: u32 = 7;

// ----------------------------------------------------------------------
// The window
// ----------------------------------------------------------------------

#[derive(Default)]
struct Shown {
    screen: Screen,
    screens: Vec<Screen>,
    lines: Vec<String>,
    busy: bool,
    toasts: Vec<String>,
    fullscreen: bool,
    /// On in the menu, and the pointer is locked.
    mouse_capture: (bool, bool),
    running_app: Option<u32>,
    microphone: Option<bool>,
    /// It was on before the stream's menu could mute it.
    unseen_microphone: bool,
    tools_clipboard: String,
    /// The statistics overlay's text.
    stats: String,
}

struct Window(Arc<Mutex<Shown>>);

impl Window {
    fn shown(&self) -> MutexGuard<'_, Shown> {
        self.0.lock().unwrap()
    }
}

/// Setters the tests don't look at, by the types they take.
macro_rules! ignored {
    ($($types:tt $($name:ident)+;)+) => { $(ignored!(@row $types $($name)+);)+ };
    (@row $types:tt $($name:ident)+) => { $(ignored!(@one $name $types);)+ };
    (@one $name:ident ()) => { fn $name(&self) {} };
    (@one $name:ident ($a:ty)) => { fn $name(&self, _: $a) {} };
    (@one $name:ident ($a:ty, $b:ty)) => { fn $name(&self, _: $a, _: $b) {} };
    (@one $name:ident ($a:ty, $b:ty, $c:ty)) => { fn $name(&self, _: $a, _: $b, _: $c) {} };
}

impl View for Window {
    fn set_screen(&self, screen: Screen) {
        let mut shown = self.shown();
        shown.screen = screen;
        shown.screens.push(screen);
    }
    fn screen(&self) -> Screen {
        self.shown().screen
    }
    fn window_size(&self) -> (u32, u32) {
        (1280, 720)
    }
    fn set_toast(&self, text: String) {
        self.shown().toasts.push(text);
    }
    fn toast(&self) -> String {
        self.shown().toasts.last().cloned().unwrap_or_default()
    }
    fn set_session_lines(&self, lines: Vec<String>) {
        self.shown().lines = lines;
    }
    fn set_running_app(&self, app_id: u32) {
        self.shown().running_app = Some(app_id);
    }
    fn set_session_busy(&self, on: bool) {
        self.shown().busy = on;
    }
    fn set_stream_fullscreen(&self, on: bool) {
        self.shown().fullscreen = on;
    }
    fn stream_fullscreen(&self) -> bool {
        self.shown().fullscreen
    }
    fn set_stream_microphone(&self, on: Option<bool>) {
        let mut shown = self.shown();
        shown.unseen_microphone |= on == Some(true) && shown.screen != Screen::Stream;
        shown.microphone = on;
    }
    fn set_tools_clipboard_text(&self, text: String) {
        self.shown().tools_clipboard = text;
    }
    fn set_stream_stats(&self, text: String) {
        self.shown().stats = text;
    }
    fn stream_show_stats(&self) -> bool {
        false
    }
    fn stream_keyboard_open(&self) -> bool {
        false
    }
    fn stream_banner(&self) -> String {
        String::new()
    }
    fn set_stream_mouse_capture(&self, on: bool) {
        self.shown().mouse_capture.0 = on;
    }
    fn set_pointer_capture(&self, on: bool) -> bool {
        self.shown().mouse_capture.1 = on;
        true
    }
    fn finish_gamepad_recording(&self, _: i32) -> bool {
        false
    }
    fn settings_form(&self) -> SettingsForm {
        SettingsForm::default()
    }

    ignored! {
        (bool) set_window_fullscreen set_starting set_debug_options set_debug_verbose_log set_scanning set_add_visible set_add_busy set_pair_visible set_pair_busy set_pair_failed set_pair_otp_mode set_host_edit_visible set_host_hermes set_apps_loading set_app_running set_report_can_send set_report_busy set_tools_loading set_tools_busy set_tools_display_allowed set_tools_commands_allowed set_tools_clipboard_allowed set_stream_show_stats set_stream_menu_open set_has_touch_input set_stream_pad_visible set_stream_clipboard set_stream_zoom_mode set_stream_keyboard_open set_stream_show_menu_button set_stream_soft_keyboard set_stream_pointer_capture_available set_physical_keyboard;
        (String) set_starting_text set_version_text set_client_id set_data_dir set_debug_info set_add_error set_add_address set_pair_host_name set_pair_pin set_pair_status set_otp_pin set_otp_passphrase set_host_name show_shared_band_warning set_host_edit_name set_host_edit_address set_host_edit_connection_name set_host_edit_error set_host_detail set_session_title set_session_subtitle set_report_title set_report_path set_report_export_label set_tools_message set_tools_display_status set_tools_permissions set_stream_status set_stream_banner set_settings_host_name;
        (Vec<HostCard>) set_hosts;
        (Vec<String>) set_host_edit_connections set_host_chips set_apps_profile_options set_report_summary set_report_log_tail set_tools_diagnostics set_tools_status_lines;
        (Vec<AppCard>) set_apps;
        (usize, i32, Art) set_app_art;
        (i32) set_apps_profile_index set_stream_stats_position set_stream_touch_mode set_stream_video_scale set_cfg_video_scale;
        (Vec<CommandRow>) set_tools_commands;
        (Vec<PreflightRow>) set_tools_preflight;
        (&DecodedFrame) show_video_frame;
        () clear_video request_redraw;
        (u32, bool) press_stream_menu;
        (Vec<PadControl>) set_stream_pad_controls;
        (f32) set_stream_zoom set_stream_pan_x set_stream_pan_y;
        ([String; 4]) set_shortcut_labels;
        ([String; 5]) set_gamepad_shortcut_labels;
        (SettingsForm) show_settings;
    }
}

/// Runs the tasks on one thread, as a toolkit does.
struct Tasks(Sender<(Instant, UiTask)>);

impl Tasks {
    fn start(shown: Arc<Mutex<Shown>>) -> Self {
        let (tx, rx) = channel::<(Instant, UiTask)>();
        std::thread::spawn(move || {
            let window = Window(shown);
            let mut waiting: Vec<(Instant, UiTask)> = Vec::new();
            loop {
                let now = Instant::now();
                let next = waiting.iter().map(|(due, _)| *due).min();
                let wait = next.map_or(Duration::from_secs(60), |due| due.saturating_duration_since(now));
                match rx.recv_timeout(wait) {
                    Ok(task) => waiting.push(task),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
                waiting.extend(rx.try_iter());
                let now = Instant::now();
                let (mut due, later): (Vec<_>, Vec<_>) = waiting.into_iter().partition(|(due, _)| *due <= now);
                waiting = later;
                // Stable: tasks for the same moment keep their order.
                due.sort_by_key(|(due, _)| *due);
                for (_, task) in due {
                    task(&window);
                }
            }
        });
        Self(tx)
    }
}

impl UiHandle for Tasks {
    fn run(&self, task: UiTask) {
        self.run_after(Duration::ZERO, task);
    }
    fn run_after(&self, delay: Duration, task: UiTask) {
        let _ = self.0.send((Instant::now() + delay, task));
    }
}

/// This device has no microphone. Only for a test in a process of its own.
static NO_MICROPHONE: AtomicBool = AtomicBool::new(false);

/// Stands in for this device's microphone: sends a packet as soon as it opens.
pub(super) struct Microphone {
    _sender: Arc<MicrophoneSender>,
}

impl Microphone {
    pub(super) fn start(
        sender: Arc<MicrophoneSender>,
        heard: impl FnOnce() + Send + 'static,
        failed: impl FnOnce(String) + Send + 'static,
    ) -> Result<Self, String> {
        if NO_MICROPHONE.load(Ordering::Relaxed) {
            std::thread::spawn(move || failed("no microphone found".into()));
            return Ok(Self { _sender: sender });
        }
        sender.send(b"sound").map_err(|e| e.to_string())?;
        std::thread::spawn(heard);
        Ok(Self { _sender: sender })
    }
}

// ----------------------------------------------------------------------
// The host
// ----------------------------------------------------------------------

#[derive(Default)]
struct HostState {
    running: u32,
    /// What a Hermes says happens to the app when the stream ends. Empty for
    /// another host.
    on_disconnect: &'static str,
    /// The mode of each `/launch` and `/resume`.
    modes: Vec<String>,
    /// The next HTTPS connections closed without an answer.
    https_down: u32,
    /// The device was removed: HTTPS refuses its certificate.
    unpaired: bool,
    /// HTTPS connections are taken and never answered.
    silent: bool,
    /// Codes for the next `/resume` requests, before one succeeds.
    refusals: Vec<u32>,
    /// The next `/launch` and `/resume` requests that get no answer for a while.
    stuck: u32,
    /// The host takes the client's microphone.
    takes_microphone: bool,
    /// The next stream ends with a termination message, or its video stops
    /// after a few pictures. Otherwise the pictures go on.
    ends: bool,
    stalls: bool,
    /// The `/launch`, `/resume` and `/cancel` requests, with the reports saved by then.
    requests: Vec<(String, usize)>,
    https_dropped: u32,
    /// The tools API keeps its answers back, and how many it has given.
    tools_held: bool,
    tools_answers: u32,
    stream: Option<MockHost>,
    webtransport: WebTransport,
    /// The host says that it can pause its GameStream copy. It never does.
    can_pause: bool,
    /// Whether each `/launch` and `/resume` asked for WebTransport.
    asked_for_webtransport: Vec<bool>,
    /// What serves the latest offer.
    mirror: Option<Mirror>,
}

/// What the host answers when it is asked for WebTransport.
#[derive(Clone, Copy, Default, PartialEq)]
enum WebTransport {
    #[default]
    NotOffered,
    /// Offered, but nothing answers on the port.
    Silent,
    Works,
}

/// The host's WebTransport side: the pictures GameStream sends too, behind a
/// link that can be blocked.
struct Mirror {
    /// The port of the offer.
    port: UdpSocket,
    ticket: String,
    blocked: Arc<AtomicBool>,
    /// Every how many packets from the host one is lost. 0 is never.
    loses_every: Arc<AtomicU32>,
    /// Ends its threads.
    stop: Arc<AtomicBool>,
}

impl Drop for Mirror {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Mirror {
    fn start(works: bool) -> Self {
        let port = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut mirror = Self {
            port,
            ticket: "00".repeat(16),
            blocked: Arc::default(),
            loses_every: Arc::default(),
            stop: Arc::default(),
        };
        if works {
            mirror.serve();
        }
        mirror
    }

    fn serve(&mut self) {
        use hestia_webtransport::native::Listener;

        let (ready, listening) = channel();
        let stop = self.stop.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let key = rustls::pki_types::PrivatePkcs8KeyDer::from(identity().key_der().to_vec());
                let listener = Listener::bind(
                    (Ipv4Addr::LOCALHOST, 0).into(),
                    vec![identity().cert_der().to_vec().into()],
                    key.into(),
                    |_, _| true,
                )
                .unwrap();
                let offer = listener.media_offers().prepare(identity().cert_der()).unwrap();
                ready.send((listener.local_addr().unwrap(), offer)).unwrap();
                listener
                    .run(async {
                        while !stop.load(Ordering::Relaxed) {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    })
                    .await;
            });
        });
        let (host, (ticket, source)) = listening.recv().unwrap();
        self.ticket = hestia_crypto::hex::encode(&ticket.to_bytes());

        // As fast as the other route.
        let stop = self.stop.clone();
        std::thread::spawn(move || {
            let pictures = pictures();
            for number in 0.. {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let picture = pictures[number as usize % pictures.len()].clone();
                let _ = source.try_video(number, u64::from(number) * 5_000, picture);
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        let inner = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        inner.connect(host).unwrap();
        let client = Arc::new(Mutex::new(None));
        for to_host in [true, false] {
            let (outer, inner) = (self.port.try_clone().unwrap(), inner.try_clone().unwrap());
            let (client, blocked, stop) = (client.clone(), self.blocked.clone(), self.stop.clone());
            let (loses_every, mut packets) = (self.loses_every.clone(), 0_u32);
            let from = if to_host { &outer } else { &inner };
            from.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
            std::thread::spawn(move || {
                let mut packet = [0; 2048];
                while !stop.load(Ordering::Relaxed) {
                    let received = if to_host {
                        outer.recv_from(&mut packet).map(|(n, from)| {
                            *client.lock().unwrap() = Some(from);
                            n
                        })
                    } else {
                        inner.recv(&mut packet)
                    };
                    let Ok(n) = received else { continue };
                    packets += 1;
                    let every = loses_every.load(Ordering::Relaxed);
                    let lost = !to_host && every != 0 && packets % every == 0;
                    if lost || blocked.load(Ordering::Relaxed) {
                        continue;
                    }
                    let _ = match *client.lock().unwrap() {
                        _ if to_host => inner.send(&packet[..n]),
                        Some(client) => outer.send_to(&packet[..n], client),
                        None => continue,
                    };
                }
            });
        }
    }

    fn offer(&self) -> String {
        format!(
            "<hestiaWebTransportPort>{}</hestiaWebTransportPort>\
             <hestiaWebTransportTicket>{}</hestiaWebTransportTicket>",
            self.port.local_addr().unwrap().port(),
            self.ticket
        )
    }
}

struct FakeHost {
    http: u16,
    https: u16,
    state: Arc<Mutex<HostState>>,
}

/// One key pair for all tests: making one is slow in a debug build.
fn identity() -> &'static ClientIdentity {
    static IDENTITY: OnceLock<ClientIdentity> = OnceLock::new();
    IDENTITY.get_or_init(|| ClientIdentity::generate().unwrap())
}

/// The clip's pictures (one slice each), in Annex B.
fn pictures() -> Vec<Vec<u8>> {
    let starts: Vec<usize> = (0..CLIP.len() - 3)
        .filter(|&i| CLIP[i..i + 3] == [0, 0, 1])
        .map(|i| if i > 0 && CLIP[i - 1] == 0 { i - 1 } else { i })
        .collect();
    let mut pictures = vec![Vec::new()];
    for (n, &start) in starts.iter().enumerate() {
        let nal = &CLIP[start..starts.get(n + 1).copied().unwrap_or(CLIP.len())];
        let header = nal[nal.iter().position(|&b| b == 1).unwrap() + 1];
        pictures.last_mut().unwrap().extend_from_slice(nal);
        if matches!(header & 0x1f, 1 | 5) {
            pictures.push(Vec::new());
        }
    }
    pictures.pop();
    pictures
}

fn parameter<'a>(target: &'a str, name: &str) -> &'a str {
    target
        .split(['?', '&'])
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_default()
}

/// Reads a request; answers it with what `answer` makes of its target.
fn serve(mut socket: impl Read + Write, answer: impl FnOnce(&str) -> String) -> std::io::Result<()> {
    let mut reader = BufReader::new(&mut socket);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    reader.read_exact(&mut vec![0; length])?;
    let body = answer(first.split(' ').nth(1).unwrap_or_default());
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    socket.flush()
}

fn server_info(state: &HostState, https: u16, paired: bool) -> String {
    let busy = if state.running == 0 { "FREE" } else { "BUSY" };
    format!(
        "<root status_code=\"200\"><hostname>fake</hostname><appversion>7.1.431.-1</appversion>\
         <uniqueid>FAKE</uniqueid><HttpsPort>{https}</HttpsPort><ServerCodecModeSupport>1</ServerCodecModeSupport>\
         <PairStatus>{}</PairStatus><currentgame>{}</currentgame><state>SUNSHINE_SERVER_{busy}</state></root>",
        u8::from(paired),
        state.running
    )
}

/// Prepares every session. `on_disconnect` is what its end does to the app.
fn hestia_api(on_disconnect: &str, target: &str) -> String {
    if target.ends_with("/capabilities") {
        r#"{"ok": true, "hestia_protocol": 1, "min_client_protocol": 1, "max_client_protocol": 1}"#.into()
    } else {
        format!(r#"{{"ok": true, "session_id": "s", "settings": {{"on_disconnect": "{on_disconnect}"}}}}"#)
    }
}

impl FakeHost {
    fn start(reports: PathBuf) -> Self {
        // The tools API is on the port after the plain one.
        let (http, tools) = std::iter::repeat_with(|| {
            let http = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let next = http.local_addr().unwrap().port().wrapping_add(1);
            Some((http, TcpListener::bind((Ipv4Addr::LOCALHOST, next)).ok()?))
        })
        .take(100)
        .find_map(|pair| pair)
        .expect("two free ports in a row");
        let https = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let state = Arc::new(Mutex::new(HostState::default()));
        let host = Self {
            http: http.local_addr().unwrap().port(),
            https: https.local_addr().unwrap().port(),
            state: state.clone(),
        };
        let https_port = host.https;
        let plain = state.clone();
        std::thread::spawn(move || {
            for socket in http.incoming().flatten() {
                let _ = serve(socket, |_| server_info(&plain.lock().unwrap(), https_port, false));
            }
        });
        let provider = hestia_core::nvhttp::tls::client_config(identity(), identity().cert_der())
            .unwrap()
            .crypto_provider()
            .clone();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(identity().key_der().to_vec());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![identity().cert_der().to_vec().into()], key.into())
            .unwrap();
        let config = Arc::new(config);
        let (tools_config, tools_state) = (config.clone(), state.clone());
        std::thread::spawn(move || {
            for socket in tools.incoming().flatten() {
                let tls = rustls::ServerConnection::new(tools_config.clone()).unwrap();
                let state = tools_state.clone();
                std::thread::spawn(move || {
                    let _ = serve(rustls::StreamOwned::new(tls, socket), |target| {
                        while state.lock().unwrap().tools_held {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        let mut state = state.lock().unwrap();
                        if !state.on_disconnect.is_empty()
                            && (target.ends_with("/capabilities") || target.contains("/session/"))
                        {
                            return hestia_api(state.on_disconnect, target);
                        }
                        state.tools_answers += 1;
                        tools_answer(target).into()
                    });
                });
            }
        });
        std::thread::spawn(move || {
            let mut silenced = Vec::new();
            for socket in https.incoming().flatten() {
                {
                    let mut state = state.lock().unwrap();
                    if state.https_down > 0 {
                        state.https_down -= 1;
                        state.https_dropped += 1;
                        continue;
                    }
                    if state.silent {
                        silenced.push(socket);
                        continue;
                    }
                }
                let tls = rustls::ServerConnection::new(config.clone()).unwrap();
                let (state, reports) = (state.clone(), reports.clone());
                std::thread::spawn(move || {
                    let _ = serve(rustls::StreamOwned::new(tls, socket), |target| {
                        if target.starts_with("/resume") || target.starts_with("/launch") {
                            let mut state = state.lock().unwrap();
                            if state.stuck > 0 {
                                state.stuck -= 1;
                                state.requests.push((target[1..7].into(), 0));
                                drop(state);
                                std::thread::sleep(Duration::from_secs(10));
                                return String::new();
                            }
                        }
                        answer(&mut state.lock().unwrap(), https_port, &reports, target)
                    });
                });
            }
        });
        host
    }

    fn state(&self) -> MutexGuard<'_, HostState> {
        self.state.lock().unwrap()
    }

    fn requests(&self) -> Vec<String> {
        self.state().requests.iter().map(|(verb, _)| verb.clone()).collect()
    }

    /// Whether the stream running now got sound from the microphone.
    fn heard(&self) -> bool {
        let state = self.state();
        let microphone = &state.stream.as_ref().unwrap().microphone;
        microphone.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        microphone.recv(&mut [0; 1500]).is_ok()
    }

    /// Loses the control connection of the stream running now.
    fn drop_stream(&self) {
        self.state().stream.as_ref().unwrap().hang_up();
    }
}

fn tools_answer(target: &str) -> &'static str {
    match target.trim_start_matches("/api/hestia/v1") {
        "/client/permissions" => r#"{"ok": true, "permissions": {"server_commands": true, "clipboard_sync": true}}"#,
        "/commands" => r#"{"commands": [{"id": 3, "name": "Lights off"}]}"#,
        "/clipboard" => r#"{"ok": true, "text": "from the first host"}"#,
        "/diagnostics/report" => "Hermes says it is fine",
        _ => "{}",
    }
}

fn answer(state: &mut HostState, https: u16, reports: &std::path::Path, target: &str) -> String {
    let verb = target.trim_start_matches('/').split('?').next().unwrap();
    if state.unpaired {
        return "<root status_code=\"401\" status_message=\"The client is not authorized.\"/>".into();
    }
    if verb == "serverinfo" {
        return server_info(state, https, true);
    }
    let saved = std::fs::read_dir(reports).map_or(0, |files| files.count());
    state.requests.push((verb.to_owned(), saved));
    match verb {
        "cancel" => {
            state.running = 0;
            return "<root status_code=\"200\"><cancel>1</cancel></root>".into();
        }
        "resume" if !state.refusals.is_empty() => {
            let code = state.refusals.remove(0);
            return format!("<root status_code=\"{code}\" status_message=\"not now\"/>");
        }
        "launch" | "resume" => {}
        _ => return "<root status_code=\"404\"/>".into(),
    }
    state.running = parameter(target, "appid").parse().unwrap();
    state.modes.push(parameter(target, "mode").to_owned());
    let asked = parameter(target, "hestiaWebTransportMedia") == "1";
    state.asked_for_webtransport.push(asked);
    state.mirror = match state.webtransport {
        WebTransport::NotOffered => None,
        offered => Some(Mirror::start(offered == WebTransport::Works)),
    };
    let mut offer = state.mirror.as_ref().filter(|_| asked).map(Mirror::offer);
    if let Some(offer) = offer.as_mut().filter(|_| state.can_pause) {
        offer.push_str("<hestiaWebTransportPause>84</hestiaWebTransportPause>");
    }
    let key = hestia_crypto::hex::decode(parameter(target, "rikey")).unwrap();
    let key: [u8; 16] = key.try_into().unwrap();
    let packet_size = hestia_core::stream::StreamConfig::LAN_PACKET_SIZE as usize;
    // About 200 pictures a second.
    let frames = |count| pictures().into_iter().cycle().take(count).collect();
    let stream = if std::mem::take(&mut state.ends) {
        // Long enough to be shown before it ends.
        MockHost::start_on(Ipv4Addr::LOCALHOST.into(), key, frames(900), packet_size)
    } else if state.takes_microphone {
        // It encrypts the video too, and the header for that takes some room.
        let header = hestia_core::stream::sdp::ENC_VIDEO_HEADER_LEN as usize;
        MockHost::start_protected_video(key, frames(12_000), packet_size - header)
    } else {
        let count = if std::mem::take(&mut state.stalls) { 6 } else { 12_000 };
        MockHost::stall_video(key, frames(count), packet_size)
    };
    let url = format!("rtsp://{}", stream.rtsp_addr);
    state.stream = Some(stream);
    format!(
        "<root status_code=\"200\"><sessionUrl0>{url}</sessionUrl0><gamesession>1</gamesession>\
         <resume>1</resume>{}</root>",
        offer.unwrap_or_default()
    )
}

// ----------------------------------------------------------------------
// The app
// ----------------------------------------------------------------------

/// What cancels a resume, and the requests the host gets then.
type Cancel = (fn(&Shared), &'static [&'static str]);

struct App {
    controller: Shared,
    host: FakeHost,
    shown: Arc<Mutex<Shown>>,
    dir: PathBuf,
    _streams: std::sync::RwLockReadGuard<'static, ()>,
}

impl Drop for App {
    fn drop(&mut self) {
        // Waits for the stream's worker threads.
        self.controller.shutdown_desktop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl App {
    fn open() -> Self {
        Self::open_with("127.0.0.1", &[])
    }

    /// The host is saved with `address` in use, and at `others` too.
    fn open_with(address: &str, others: &[&str]) -> Self {
        let streams = crate::platform::TEST_STREAMS.read().unwrap_or_else(|p| p.into_inner());
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("hestia-resume-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let host = FakeHost::start(dir.join("reports"));
        let store = Store::open(&dir).unwrap();
        store
            .save_identity(&hestia_core::store::StoredIdentity {
                unique_id: identity().unique_id().to_owned(),
                certificate_pem: identity().cert_pem(),
                private_key_pem: identity().key_pem(),
            })
            .unwrap();
        store
            // Two hosts for the client, one behind both.
            .save_hosts(&["FAKE", "OTHER"].map(|id| HostRecord {
                id: id.into(),
                name: "fake".into(),
                address: address.into(),
                addresses: others.iter().map(|a| HostAddress::new(*a, host.http)).collect(),
                http_port: host.http,
                https_port: host.https,
                server_cert_pem: Some(identity().cert_pem()),
                ..Default::default()
            }))
            .unwrap();
        store
            .save_settings(&StreamSettings {
                codec: CodecPreference::H264,
                hardware_decoding: false,
                gpu_video: false,
                show_stream_report: true,
                ..Default::default()
            })
            .unwrap();
        let shown = Arc::new(Mutex::new(Shown::default()));
        let controller = Controller::new(Arc::new(Tasks::start(shown.clone())), Arc::new(GpuWindow::default()));
        let _ = controller.core.set(Arc::new(HestiaClient::open(&dir).unwrap()));
        controller.state().current_host = Some("FAKE".into());
        Self {
            controller,
            host,
            shown,
            dir,
            _streams: streams,
        }
    }

    /// Sets the protocol, and what the host answers when it is asked for WebTransport.
    fn open_for(protocol: StreamingProtocol, host: WebTransport) -> Self {
        let app = Self::open();
        let core = app.controller.core().unwrap();
        core.set_settings(StreamSettings {
            streaming_protocol: protocol,
            ..core.settings()
        })
        .unwrap();
        app.host.state().webtransport = host;
        app
    }

    fn wait_stats(&self, text: &str) {
        self.wait(text, |shown| {
            shown.screen == Screen::Stream && shown.stats.contains(text)
        });
    }

    /// The overlay's frame rate and its number of lost pictures.
    fn rate_and_losses(&self) -> (u32, u32) {
        let shown = self.shown();
        let number = |metric: Option<&str>| metric.and_then(|text| text.trim().parse().ok());
        let mut metrics = shown.stats.lines().next().unwrap().split("  ·  ");
        let rate = number(metrics.clone().find_map(|m| m.strip_suffix(" fps")));
        let lost = number(metrics.find_map(|m| m.strip_prefix("lost ")));
        (rate.unwrap(), lost.unwrap())
    }

    /// Reads the player of the stream running now, without keeping it.
    fn player(&self) -> hestia_core::webtransport_media::RouteMonitor {
        let stream = self.controller.active_stream();
        stream.as_ref().unwrap().webtransport.as_ref().unwrap().monitor()
    }

    /// Starts the app and waits for its first picture.
    fn streaming() -> Self {
        let app = Self::open();
        app.controller.launch(APP);
        app.wait("the first stream", |shown| shown.screen == Screen::Stream);
        assert_eq!(app.host.requests(), ["launch"]);
        app
    }

    fn shown(&self) -> MutexGuard<'_, Shown> {
        self.shown.lock().unwrap()
    }

    fn wait(&self, what: &str, done: impl Fn(&Shown) -> bool) {
        self.until(what, || done(&self.shown()));
    }

    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            if Instant::now() > deadline {
                let shown = self.shown();
                panic!(
                    "no {what}: screens {:?}, lines {:?}, toasts {:?}, requests {:?}",
                    shown.screens,
                    shown.lines,
                    shown.toasts,
                    self.host.requests()
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_reconnecting(&self) {
        self.wait("reconnecting page", |shown| {
            shown.screen == Screen::Launching && shown.busy && shown.lines == [Restart::Drop.status()]
        });
    }

    /// Long enough for a resume that should not happen.
    fn settle(&self) {
        std::thread::sleep(Duration::from_millis(1500));
    }

    fn reports(&self) -> Vec<String> {
        let mut paths: Vec<_> = std::fs::read_dir(self.dir.join("reports"))
            .map(|files| files.map(|f| f.unwrap().path()).collect())
            .unwrap_or_default();
        paths.sort();
        paths.iter().map(|p| std::fs::read_to_string(p).unwrap()).collect()
    }
}

// ----------------------------------------------------------------------
// The tests
// ----------------------------------------------------------------------

#[test]
fn a_stream_that_starts_in_software_says_so() {
    for hardware in [true, false] {
        let app = App::open();
        let core = app.controller.core().unwrap();
        let mut settings = core.settings();
        settings.hardware_decoding = hardware;
        core.set_settings(settings).unwrap();
        app.controller.launch(APP);
        app.wait("the stream", |shown| shown.screen == Screen::Stream);
        app.settle();
        // A machine with a hardware decoder has nothing to say.
        let decode = app.controller.active_stream().as_ref().unwrap().decode.clone();
        let software = decode.decoder.lock().unwrap().contains("software");
        let said = (app.shown().toasts.iter()).any(|t| t.contains("Decoding in software."));
        assert_eq!(said, hardware && software);
    }
}

#[test]
fn a_dropped_stream_resumes_once() {
    let app = App::streaming();
    app.shown().fullscreen = true;
    app.host.drop_stream();
    app.wait_reconnecting();
    app.wait("resumed stream", |shown| shown.screen == Screen::Stream);
    assert_eq!(app.host.requests(), ["launch", "resume"]);
    assert_eq!(
        app.host.state().requests[1].1,
        1,
        "the first stream's report is saved before the host is asked again"
    );
    assert!(app.shown().fullscreen);
    app.wait("toast", |shown| {
        shown.toasts.iter().any(|t| t.contains(Restart::Drop.notice()))
    });

    // The second drop is final, and says so.
    app.host.drop_stream();
    app.wait("report", |shown| shown.screen == Screen::Report);
    app.wait("reason", |shown| {
        shown.toasts.iter().any(|t| t == "lost the connection to the host")
    });
    app.settle();
    assert_eq!(app.shown().screen, Screen::Report);
    assert!(!app.shown().fullscreen);
    assert_eq!(app.host.requests(), ["launch", "resume"]);
    let reports = app.reports();
    assert_eq!(reports.len(), 2);
    assert!(reports[0].contains("ended: lost the connection to the host"));
    assert!(!reports[0].contains("started again after"));
    assert!(reports[1].contains("started again after"));
    assert!(reports[1].contains("report of the stream before"));
}

#[test]
fn without_the_setting_nothing_is_asked_for_or_shown() {
    let app = App::open_for(StreamingProtocol::GameStream, WebTransport::Works);
    app.controller.launch(APP);
    app.wait_stats("RTT");
    assert_eq!(app.host.state().asked_for_webtransport, [false]);
    assert!(app.controller.active_stream().as_ref().unwrap().webtransport.is_none());
    let stats = app.shown().stats.clone();
    assert!(
        !stats.contains("GameStream") && !stats.contains("WebTransport"),
        "{stats}"
    );
    app.controller.stream_disconnect();
    app.wait("report", |shown| shown.screen == Screen::Report);
    let report = &app.reports()[0];
    assert!(!report.contains("Media route") && !report.contains("media route"));
    assert!(report.contains("Frames: host sent"));
}

#[test]
fn a_host_that_offers_no_webtransport_plays_over_gamestream() {
    let app = App::open_for(StreamingProtocol::WebTransport, WebTransport::NotOffered);
    app.controller.launch(APP);
    app.wait_stats("GameStream (the host does not offer WebTransport)");
    assert_eq!(app.host.state().asked_for_webtransport, [true]);
    app.controller.stream_disconnect();
    app.wait("report", |shown| shown.screen == Screen::Report);
    assert!(app.reports()[0].contains("media route: GameStream (the host does not offer WebTransport)"));
}

#[test]
fn a_blocked_webtransport_port_is_named_and_delays_nothing() {
    let app = App::open_for(StreamingProtocol::WebTransport, WebTransport::Silent);
    let start = Instant::now();
    app.controller.launch(APP);
    app.wait("the stream", |shown| shown.screen == Screen::Stream);
    // The launch page stays for two seconds anyway.
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    let port = app
        .host
        .state()
        .mirror
        .as_ref()
        .unwrap()
        .port
        .local_addr()
        .unwrap()
        .port();
    app.wait_stats(&format!("GameStream (UDP port {port} did not answer)"));
    assert!(app.rate_and_losses().0 > 0);
    assert_eq!(app.host.requests(), ["launch"]);
}

#[test]
fn a_stream_on_webtransport_goes_on_when_that_is_blocked() {
    let app = App::open_for(StreamingProtocol::WebTransport, WebTransport::Works);
    app.controller.launch(APP);
    app.wait_stats("  ·  WebTransport  ·  ");
    let player = app.player();
    let on_webtransport = player.status().unwrap().webtransport.pictures;
    app.settle();
    let status = player.status().unwrap();
    assert!(status.webtransport.pictures > on_webtransport, "{status:?}");
    let (rate, lost) = app.rate_and_losses();
    assert!(rate > 20, "the pictures of the route that plays: {rate} fps");

    let mirror_blocked = app.host.state().mirror.as_ref().unwrap().blocked.clone();
    mirror_blocked.store(true, Ordering::Relaxed);
    app.wait_stats("GameStream (WebTransport stopped: leave and resume)");
    app.settle();
    let (rate_after, lost_after) = app.rate_and_losses();
    assert!(rate_after > 20, "{rate_after} fps after the fallback");
    // Those that nobody showed before GameStream took over.
    let gap = lost_after - lost;
    assert!((1..60).contains(&gap), "the total goes on: {lost_after} after {lost}");
    assert_eq!(app.shown().screen, Screen::Stream);
    assert_eq!(app.host.requests(), ["launch"]);

    app.controller.stream_disconnect();
    app.wait("report", |shown| shown.screen == Screen::Report);
    app.until("the player's end", || player.status().is_none());
    let report = &app.reports()[0];
    for text in [
        "media route: WebTransport",
        "media route: GameStream (WebTransport stopped: leave and resume)",
        "WebTransport pictures submitted",
        "at the end",
        "WebTransport video received",
        "Frames: host sent",
    ] {
        assert!(report.contains(text), "no {text:?} in {report}");
    }
}

#[test]
fn a_host_that_can_pause_its_gamestream_copy_is_asked_to() {
    let app = App::open_for(StreamingProtocol::WebTransport, WebTransport::Works);
    app.host.state().can_pause = true;
    app.controller.launch(APP);
    let asked = || -> Vec<Vec<u8>> {
        let state = app.host.state();
        let stream = state.stream.as_ref();
        let messages = stream.map(|stream| stream.control_messages.lock().unwrap().clone());
        let pauses = messages.into_iter().flatten().filter(|message| message.0 == 0x5508);
        pauses.map(|message| message.1).collect()
    };
    // Only the video: this host's sound stays on GameStream.
    app.until("pause of the GameStream video", || asked() == [[1]]);
    app.wait_stats("  ·  WebTransport  ·  ");
    let mirror_blocked = app.host.state().mirror.as_ref().unwrap().blocked.clone();
    mirror_blocked.store(true, Ordering::Relaxed);
    app.wait_stats("GameStream (WebTransport stopped)");
    assert_eq!(asked(), [[1], [0]]);
}

#[test]
fn the_statistics_are_right_without_the_gamestream_copy() {
    let app = App::open_for(StreamingProtocol::WebTransport, WebTransport::Works);
    app.host.state().stalls = true;
    app.controller.launch(APP);
    app.wait_stats("  ·  WebTransport  ·  ");
    std::thread::sleep(Duration::from_secs(4));
    let stats = app.shown().stats.clone();
    let (rate, lost) = app.rate_and_losses();
    assert!(rate > 20 && lost == 0, "{stats}");
    assert!(!stats.contains(" 0.0 Mbps") && !stats.contains('⚠'), "{stats}");

    // Losses on the route that plays are the network's.
    let loses_every = app.host.state().mirror.as_ref().unwrap().loses_every.clone();
    loses_every.store(20, Ordering::Relaxed);
    app.wait_stats("⚠ The network is dropping frames");
    assert!(app.shown().stats.contains("  ·  WebTransport  ·  "));

    app.controller.stream_disconnect();
    app.wait("report", |shown| shown.screen == Screen::Report);
    let report = &app.reports()[0];
    let frames = report.lines().find_map(|l| l.trim().strip_prefix("Frames: host sent "));
    let sent = frames.and_then(|l| l.split(' ').next()?.parse::<u32>().ok());
    // GameStream brought six.
    assert!(sent.is_some_and(|sent| sent > 100), "{report}");
}

#[test]
fn a_resumed_stream_gets_webtransport_of_its_own() {
    let app = App::open_for(StreamingProtocol::WebTransport, WebTransport::Works);
    app.controller.launch(APP);
    app.wait_stats("  ·  WebTransport  ·  ");
    let first = app.player();
    app.host.drop_stream();
    app.wait_reconnecting();
    app.shown().stats.clear();
    app.wait_stats("  ·  WebTransport  ·  ");
    assert_eq!(app.host.requests(), ["launch", "resume"]);
    assert_eq!(app.host.state().asked_for_webtransport, [true, true]);
    assert!(first.status().is_none(), "the first player is gone");
    assert!(app.player().status().unwrap().webtransport.pictures > 0);
}

#[test]
fn a_start_cancelled_while_webtransport_connects_leaves_no_player() {
    let app = App::open_for(StreamingProtocol::WebTransport, WebTransport::Silent);
    app.controller.launch(APP);
    app.until("the player", || app.controller.active_stream().is_some());
    let player = app.player();
    app.controller.back_to_apps();
    app.wait("apps page", |shown| shown.screen == Screen::Apps);
    app.until("the player's end", || player.status().is_none());
}

#[test]
fn video_that_stops_arriving_resumes_too() {
    let app = App::open();
    app.host.state().stalls = true;
    app.controller.launch(APP);
    app.wait("the first stream", |shown| shown.screen == Screen::Stream);
    app.wait_reconnecting();
    app.wait("resumed stream", |shown| shown.screen == Screen::Stream);
    assert_eq!(app.host.requests(), ["launch", "resume"]);
    assert!(app.reports()[0].contains("ended: video stopped arriving from the host"));
}

#[test]
fn mouse_capture_comes_back_with_the_stream() {
    // A host on this PC gets no input without this variable. The other tests
    // must not see it, so the streams run in a process of their own.
    const VARIABLE: &str = "HESTIA_SAME_PC_INPUT";
    const TEST: &str = "controller::resume_tests::mouse_capture_comes_back_with_the_stream";
    if std::env::var_os(VARIABLE).is_none_or(|v| v != "1") {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(VARIABLE, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    for captured in [true, false] {
        let app = App::open();
        let core = app.controller.core().unwrap();
        let mut settings = core.settings();
        settings.shortcuts.mouse_capture = hestia_core::shortcuts::ShortcutBinding::parse("F9").unwrap();
        core.set_settings(settings).unwrap();
        app.controller.launch(APP);
        app.wait("the first stream", |shown| shown.screen == Screen::Stream);
        let mouse = |menu, locked| {
            app.wait("mouse capture change", |shown| shown.mouse_capture == (menu, locked));
        };
        app.controller.stream_input_focus(true);
        app.controller.toggle_mouse_capture();
        mouse(true, true);
        app.wait("its shortcut", |shown| {
            shown.toasts.iter().any(|t| t.contains("F9 frees it"))
        });
        if !captured {
            app.controller.toggle_mouse_capture();
            mouse(false, false);
        }

        app.host.drop_stream();
        app.wait_reconnecting();
        app.wait("resumed stream", |shown| shown.screen == Screen::Stream);
        // The pointer stays free as long as the stream has no focus.
        app.settle();
        assert_eq!(app.shown().mouse_capture, (captured, false));
        app.controller.stream_input_focus(true);
        app.settle();
        assert_eq!(app.shown().mouse_capture, (captured, captured));
        if !captured {
            continue;
        }

        // A stream the user starts has it off, whatever the last one had.
        app.controller.stream_disconnect();
        app.wait("report", |shown| shown.screen == Screen::Report);
        app.controller.launch(APP);
        app.wait("the stream", |shown| shown.screen == Screen::Stream);
        app.controller.stream_input_focus(true);
        app.settle();
        assert_eq!(app.shown().mouse_capture, (false, false));
    }
}

#[test]
fn an_app_started_for_nothing_is_closed_again() {
    let app = App::open();
    let core = app.controller.core().unwrap();
    // This host doesn't know the setting, so it doesn't confirm it.
    let settings = StreamSettings {
        strict_gpu_only: true,
        ..core.settings()
    };
    let launch = || core.launch_with("FAKE", APP, &hestia_core::DeviceInfo::default(), settings.clone());
    assert!(launch().is_err());
    assert_eq!(app.host.requests(), ["launch", "cancel"]);

    // One that was there before stays.
    app.host.state().running = APP;
    assert!(launch().is_err());
    assert_eq!(app.host.requests(), ["launch", "cancel", "resume"]);
}

#[test]
fn resuming_retries_network_errors_and_a_busy_host() {
    let app = App::streaming();
    {
        let mut host = app.host.state();
        host.https_down = 3;
        host.refusals = vec![503, 409];
    }
    app.host.drop_stream();
    app.wait_reconnecting();
    app.wait("resumed stream", |shown| shown.screen == Screen::Stream);
    assert_eq!(app.host.requests(), ["launch", "resume", "resume", "resume"]);
    assert_eq!(app.host.state().https_down, 0);
}

#[test]
fn a_resume_without_an_answer_is_tried_again() {
    let app = App::streaming();
    app.host.state().stuck = 1;
    app.host.drop_stream();
    app.wait_reconnecting();
    app.wait("resumed stream", |shown| shown.screen == Screen::Stream);
    assert_eq!(app.host.requests(), ["launch", "resume", "resume"]);
}

#[test]
fn a_resume_finds_the_host_at_its_other_address() {
    // Nothing listens at the address the stream ran on any more.
    let app = App::open_with("127.0.0.2", &["127.0.0.1"]);
    app.host.state().running = APP;
    let resume = Resume {
        why: Restart::Drop,
        seq: app.controller.reserve_launch("FAKE").unwrap(),
        host_id: "FAKE".into(),
        app_id: APP,
        mouse_capture: false,
        dropped_at: Instant::now(),
        microphone_off: false,
        hdr: false,
        codec: None,
        reason: "lost".into(),
        report: None,
    };
    app.controller.launch_after_checks(APP, false, Some(resume));
    app.wait("resumed stream", |shown| shown.screen == Screen::Stream);
    assert_eq!(app.host.requests(), ["resume"]);
    let core = app.controller.core().unwrap();
    assert_eq!(core.host("FAKE").unwrap().address, "127.0.0.1");
}

#[test]
fn a_launch_after_a_cancelled_resume_says_why_it_waits() {
    let app = App::streaming();
    app.host.state().stuck = 1;
    app.host.drop_stream();
    app.until("stuck resume", || app.host.requests().len() == 2);
    app.controller.back_to_apps();
    app.controller.launch(APP);
    app.wait("toast", |shown| {
        shown.toasts.iter().any(|t| t.contains("Still cancelling"))
    });
    // Soon it works again.
    app.until("free launch", || app.controller.state().launching.is_none());
    assert_eq!(app.host.requests(), ["launch", "resume"]);
    app.controller.launch(APP);
    app.wait("the stream", |shown| shown.screen == Screen::Stream);
}

#[test]
fn a_cancelled_start_without_an_answer_blocks_only_its_own_host() {
    let app = App::open();
    app.host.state().stuck = 1;
    app.controller.launch(APP);
    app.until("stuck launch", || app.host.requests() == ["launch"]);
    app.controller.back_to_apps();
    app.wait("apps page", |shown| shown.screen == Screen::Apps);

    app.controller.launch(APP);
    app.wait("toast", |shown| {
        shown.toasts.iter().any(|t| t.contains("has not answered it yet"))
    });
    assert_eq!(app.host.requests(), ["launch"]);

    app.controller.state().current_host = Some("OTHER".into());
    app.controller.launch(APP);
    app.wait("the other host's stream", |shown| shown.screen == Screen::Stream);
    assert_eq!(app.host.requests(), ["launch", "launch"]);
    // The first host is still not free, and its late end changes nothing here.
    assert!(app.controller.reserve_launch("FAKE").is_none());
    app.until("end of the first launch", || {
        app.controller.state().overtaken.is_empty()
    });
    app.settle();
    assert_eq!(app.shown().screen, Screen::Stream);
    assert!(app.reports().is_empty());
    app.controller.stream_disconnect();
    app.wait("report", |shown| shown.screen == Screen::Report);
    assert_eq!(app.reports().len(), 1);
    let seq = app.controller.reserve_launch("FAKE").unwrap();
    app.controller.finish_launch(seq);
}

#[test]
fn a_cancelled_start_on_a_silent_host_leaves_the_others_free() {
    let app = App::open();
    app.host.state().silent = true;
    app.controller.launch(APP);
    app.until("question to the host", || app.controller.state().asking.is_some());
    app.controller.back_to_apps();
    assert!(app.controller.reserve_launch("FAKE").is_none());
    let seq = app.controller.reserve_launch("OTHER").unwrap();
    app.until("end of the first launch", || {
        app.controller.state().overtaken.is_empty()
    });
    assert!(app.controller.launch_current(seq));
    app.controller.finish_launch(seq);
    assert!(app.host.requests().is_empty());
}

#[test]
fn a_cancelled_start_that_connects_its_stream_blocks_every_host() {
    let app = App::open();
    let c = &app.controller;
    let first = c.reserve_launch("FAKE").unwrap();
    c.launch_asks(first);
    assert!(c.reserve_launch("OTHER").is_none(), "not cancelled");
    assert!(c.launch_works_here(first));
    assert!(c.cancel_launch());
    assert!(c.reserve_launch("OTHER").is_none());
    c.finish_launch(first);

    // Cancelled before the answer: it never connects, and its host stays taken.
    let second = c.reserve_launch("FAKE").unwrap();
    c.launch_asks(second);
    assert!(c.cancel_launch());
    let third = c.reserve_launch("OTHER").unwrap();
    assert!(!c.launch_works_here(second));
    assert!(c.launch_current(third));
    c.launch_asks(third);
    assert!(c.cancel_launch());
    assert!(c.reserve_launch("FAKE").is_none());
    assert!(c.finish_launch(second));
    let fourth = c.reserve_launch("FAKE").unwrap();
    assert!(!c.finish_launch(fourth));
    c.finish_launch(third);
}

#[test]
fn nothing_is_asked_of_the_host_too_long_after_the_drop() {
    let app = App::open();
    app.host.state().running = APP;
    let seq = app.controller.reserve_launch("FAKE").unwrap();
    let resume = Resume {
        why: Restart::Drop,
        seq,
        host_id: "FAKE".into(),
        app_id: APP,
        mouse_capture: false,
        dropped_at: Instant::now().checked_sub(Duration::from_secs(31)).unwrap(),
        microphone_off: false,
        hdr: false,
        codec: None,
        reason: "lost".into(),
        report: None,
    };
    app.controller.launch_after_checks(APP, false, Some(resume));
    app.wait("report", |shown| shown.screen == Screen::Report);
    assert!(app.shown().lines[0].contains("ending the old stream took too long"));
    assert!(app.host.requests().is_empty());
}

#[test]
fn an_app_that_is_gone_or_another_one_is_not_started() {
    for (running, reason) in [(0, "no longer running"), (9, "another app is running")] {
        let app = App::streaming();
        app.host.state().running = running;
        app.host.drop_stream();
        app.wait("report", |shown| shown.screen == Screen::Report);
        app.settle();
        assert_eq!(app.host.requests(), ["launch"]);
        assert!(app.shown().lines[0].contains(reason), "{:?}", app.shown().lines);
        let reports = app.reports();
        assert_eq!(reports.len(), 2);
        assert!(reports[0].contains("ended: lost the connection to the host"));
        assert!(reports[1].contains(reason));
    }
}

#[test]
fn a_refused_resume_is_not_retried() {
    let app = App::streaming();
    app.host.state().refusals = vec![403, 503];
    app.host.drop_stream();
    app.wait("report", |shown| shown.screen == Screen::Report);
    app.settle();
    assert_eq!(app.host.requests(), ["launch", "resume"]);
    assert!(app.shown().lines[0].contains("host returned 403"));
}

#[test]
fn back_disconnect_and_quit_cancel_the_wait() {
    let ways: [Cancel; 3] = [
        (Controller::back_to_apps, &["launch"]),
        (Controller::stream_disconnect, &["launch"]),
        (Controller::stream_quit, &["launch", "cancel"]),
    ];
    for (cancel, requests) in ways {
        let app = App::streaming();
        app.host.state().https_down = u32::MAX;
        app.host.drop_stream();
        app.wait_reconnecting();
        app.until("attempt", || app.host.state().https_dropped >= 2);
        app.host.state().https_down = 0;
        cancel(&app.controller);
        app.wait("apps page", |shown| shown.screen == Screen::Apps);
        app.until("free launch", || app.controller.state().launching.is_none());
        app.settle();
        assert_eq!(app.shown().screen, Screen::Apps);
        assert_eq!(app.host.requests(), requests);
        // The last report is still the dropped stream's.
        assert_eq!(app.reports().len(), 1);
        let last = app.controller.last_report_path().unwrap();
        assert!(
            std::fs::read_to_string(last)
                .unwrap()
                .contains("ended: lost the connection")
        );
    }
}

#[test]
fn a_cancel_right_after_the_drop_wins() {
    let app = App::streaming();
    app.host.drop_stream();
    app.until("reserved resume", || app.controller.state().launching.is_some());
    app.controller.stream_disconnect();
    app.until("free launch", || app.controller.state().launching.is_none());
    app.settle();
    assert_eq!(app.shown().screen, Screen::Apps);
    assert_eq!(app.host.requests(), ["launch"]);
}

#[test]
fn an_ended_stream_is_not_resumed() {
    // By the user.
    let app = App::streaming();
    app.controller.stream_disconnect();
    app.wait("report", |shown| shown.screen == Screen::Report);
    app.settle();
    assert_eq!(app.host.requests(), ["launch"]);
    drop(app);

    // By the host, with a termination message.
    let app = App::open();
    app.host.state().ends = true;
    app.controller.launch(APP);
    app.wait("the stream", |shown| shown.screen == Screen::Stream);
    app.wait("report", |shown| shown.screen == Screen::Report);
    app.settle();
    assert_eq!(app.host.requests(), ["launch"]);
    assert!(app.reports()[0].contains("ended: the app was closed on the host"));
    drop(app);

    // The host says the same when it removed this device.
    let app = App::open();
    app.host.state().ends = true;
    app.controller.launch(APP);
    app.wait("the stream", |shown| shown.screen == Screen::Stream);
    app.host.state().unpaired = true;
    app.wait("report", |shown| shown.screen == Screen::Report);
    assert!(app.reports()[0].contains("ended: the host no longer accepts this device's pairing"));
}

#[test]
fn a_host_that_moves_during_the_check_is_asked_again() {
    let app = App::open();
    app.controller.state().set_running("FAKE", APP);
    // The host takes its time to answer, and gets another address meanwhile.
    let busy = app.host.state();
    app.controller.refresh_current_running();
    std::thread::sleep(Duration::from_millis(300));
    let core = app.controller.core().unwrap();
    let moved = format!("127.0.0.2:{}", app.host.http);
    core.edit_host_details("FAKE", "", &moved, "").unwrap();
    drop(busy);
    app.wait("answer about the running app", |shown| shown.running_app == Some(0));
}

/// A host on this PC gets no microphone without a variable. The other tests
/// must not see it, so `test` runs again in a process of its own: true there.
fn in_microphone_process(test: &str) -> bool {
    const VARIABLE: &str = "HESTIA_SAME_PC_INPUT";
    if std::env::var_os(VARIABLE).is_some_and(|v| v == "1") {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("controller::resume_tests::{test}"), "--nocapture"])
        .env(VARIABLE, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

fn app_with_microphone() -> App {
    let app = App::open();
    let core = app.controller.core().unwrap();
    core.set_settings(StreamSettings {
        microphone: true,
        media_encryption: hestia_core::MediaEncryptionPolicy::Require,
        ..core.settings()
    })
    .unwrap();
    app.host.state().takes_microphone = true;
    app
}

#[test]
fn the_microphone_is_closed_while_the_app_is_off_the_screen() {
    if !in_microphone_process("the_microphone_is_closed_while_the_app_is_off_the_screen") {
        return;
    }
    let app = app_with_microphone();
    let stream_with_microphone = |on| {
        app.wait("stream", |shown| {
            shown.screen == Screen::Stream && shown.microphone == Some(on)
        });
    };
    app.controller.launch(APP);
    stream_with_microphone(true);
    assert!(app.host.heard());

    // The microphone here sends once each time it opens.
    app.controller.app_visible(false);
    assert!(!app.host.heard());
    app.controller.app_visible(true);
    assert!(app.host.heard(), "opened again");
    app.controller.app_visible(true);
    assert!(!app.host.heard(), "was open already");

    // A stream that resumes off the screen waits too.
    app.controller.app_visible(false);
    app.host.drop_stream();
    app.wait_reconnecting();
    stream_with_microphone(true);
    assert!(!app.host.heard());
    app.controller.app_visible(true);
    assert!(app.host.heard());

    // Muted, it stays closed.
    app.controller.toggle_microphone();
    stream_with_microphone(false);
    app.controller.app_visible(false);
    app.controller.app_visible(true);
    assert!(!app.host.heard());
    stream_with_microphone(false);
}

#[test]
fn a_muted_microphone_stays_muted_when_the_stream_resumes() {
    if !in_microphone_process("a_muted_microphone_stays_muted_when_the_stream_resumes") {
        return;
    }
    for muted in [true, false] {
        let app = app_with_microphone();
        let stream_with_microphone = |on| {
            app.wait("stream", |shown| {
                shown.screen == Screen::Stream && shown.microphone == Some(on)
            });
        };
        let told = |times| {
            app.wait("notice", |shown| {
                let on = shown.toasts.iter().filter(|t| t.contains(super::microphone::IS_ON));
                on.count() == times
            });
            assert!(!app.shown().unseen_microphone);
        };
        app.controller.launch(APP);
        stream_with_microphone(true);
        assert!(app.host.heard());
        told(1);
        // Until it is gone, the same notice isn't shown again.
        std::thread::sleep(Duration::from_secs(4));
        if muted {
            app.controller.toggle_microphone();
            stream_with_microphone(false);
        }

        app.host.drop_stream();
        app.wait_reconnecting();
        stream_with_microphone(!muted);
        assert_eq!(app.host.requests(), ["launch", "resume"]);
        assert_eq!(app.host.heard(), !muted);
        told(if muted { 1 } else { 2 });
        if !muted {
            continue;
        }

        // The menu turns it on again.
        app.controller.toggle_microphone();
        stream_with_microphone(true);
        assert!(app.host.heard());

        told(1);

        // A stream the user starts has it on, whatever the last one had.
        app.controller.toggle_microphone();
        stream_with_microphone(false);
        app.controller.stream_disconnect();
        app.wait("report", |shown| shown.screen == Screen::Report);
        app.controller.launch(APP);
        stream_with_microphone(true);
        assert!(app.host.heard());
        told(2);
    }

    // The app is off the screen, so the microphone is closed, when the notice
    // had its turn: it comes once the microphone is open again.
    let app = app_with_microphone();
    let is_on = |t: &String| t.contains(super::microphone::IS_ON);
    app.controller.toast_for("one", Duration::from_secs(10));
    app.controller.launch(APP);
    app.wait("microphone", |shown| {
        shown.screen == Screen::Stream && shown.microphone == Some(true)
    });
    assert!(app.host.heard());
    app.controller.app_visible(false);
    app.controller.toast_for("two", Duration::from_secs(1));
    app.wait("next message", |shown| shown.toasts.iter().any(|t| t == "two"));
    assert!(!app.shown().toasts.iter().any(is_on));
    app.controller.app_visible(true);
    app.wait("notice", |shown| shown.toasts.last().is_some_and(is_on));
    // Muted: it goes at once.
    let muted = Instant::now();
    app.controller.toggle_microphone();
    app.wait("no notice", |shown| shown.toasts.last().is_some_and(String::is_empty));
    assert!(muted.elapsed() < Duration::from_secs(2));

    // Without one, nothing says that the host can hear it.
    NO_MICROPHONE.store(true, Ordering::Relaxed);
    let app = app_with_microphone();
    app.controller.launch(APP);
    app.wait("notice", |shown| {
        shown
            .toasts
            .iter()
            .any(|t| t == "The microphone is off: no microphone found")
    });
    app.settle();
    assert!(!app.shown().toasts.iter().any(|t| t.contains(super::microphone::IS_ON)));
}

#[test]
fn a_stream_with_a_preset_follows_the_screen() {
    let screen = |app: &App, w, h, hz| {
        *crate::platform::TEST_SCREEN.lock().unwrap() = Some((w, h, hz));
        if crate::platform::refresh_native_display() {
            app.controller.display_changed();
        }
    };
    let modes = |app: &App| app.host.state().modes.clone();
    let back = |app: &App, streams: usize| {
        app.until("fitted stream", || {
            modes(app).len() == streams && app.shown().screen == Screen::Stream
        });
    };
    let app = App::open();
    let preset = |preset| {
        let core = app.controller.core().unwrap();
        let settings = StreamSettings {
            preset,
            ..core.settings()
        };
        core.set_settings(settings).unwrap();
    };
    screen(&app, 1920, 1080, 60);
    preset(hestia_core::Preset::Quality);
    app.host.state().on_disconnect = "keeps_app";
    app.controller.launch(APP);
    back(&app, 1);
    // Reports are named after the second their stream started in.
    std::thread::sleep(Duration::from_secs(1));
    app.shown().fullscreen = true;
    app.settle();
    assert_eq!(modes(&app), ["1920x1080x60"], "nothing changed");

    // Plugged in, and the window moves there.
    screen(&app, 2560, 1440, 144);
    app.wait("fitting page", |shown| {
        shown.screen == Screen::Launching && shown.busy && shown.lines == [Restart::Screen.status()]
    });
    back(&app, 2);
    assert_eq!(app.host.requests(), ["launch", "resume"], "the app keeps running");
    assert_eq!(modes(&app)[1], "2560x1440x144");
    assert!(app.shown().fullscreen);
    app.wait("toast", |shown| {
        shown.toasts.iter().any(|t| t.contains(Restart::Screen.notice()))
    });

    // Only for moments, as while a cable is plugged in.
    for _ in 0..4 {
        screen(&app, 1920, 1080, 60);
        std::thread::sleep(Duration::from_millis(40));
        screen(&app, 2560, 1440, 144);
        std::thread::sleep(Duration::from_millis(20));
    }
    app.settle();
    assert_eq!(modes(&app).len(), 2);

    // And back, as often as it takes. A drop in between still resumes.
    screen(&app, 1920, 1080, 60);
    back(&app, 3);
    app.host.drop_stream();
    app.wait_reconnecting();
    back(&app, 4);
    screen(&app, 3840, 2160, 120);
    back(&app, 5);
    assert_eq!(modes(&app)[2..], ["1920x1080x60", "1920x1080x60", "3840x2160x120"]);
    let why = "ended: the screen changed, 2560x1440 at 144 fps fits it";
    assert!(app.reports().iter().any(|report| report.contains(why)));

    // A mode the user picked stays. So does a stream whose end would close the
    // app, run the host's commands, move its windows, or do nobody knows what.
    let mut streams = 5;
    for (what, on_disconnect) in [
        (hestia_core::Preset::Custom, "keeps_app"),
        (hestia_core::Preset::Quality, "ends_app"),
        (hestia_core::Preset::Quality, "runs_commands"),
        (hestia_core::Preset::Quality, "disturbs_app"),
        (hestia_core::Preset::Quality, ""),
    ] {
        app.controller.stream_disconnect();
        app.wait("report", |shown| shown.screen == Screen::Report);
        preset(what);
        app.host.state().on_disconnect = on_disconnect;
        app.controller.launch(APP);
        streams += 1;
        back(&app, streams);
        screen(&app, 1280 + 2 * streams as u32, 720, 60);
        app.settle();
        assert_eq!(modes(&app).len(), streams, "{on_disconnect}");
        assert_eq!(app.shown().screen, Screen::Stream);
    }
    *crate::platform::TEST_SCREEN.lock().unwrap() = None;
}

#[test]
fn the_tools_page_takes_only_its_own_hosts_answers() {
    let app = App::open();
    let commands = || app.controller.state().tools_commands.len();
    app.controller.open_tools();
    app.until("the host's commands", || commands() == 1);
    app.controller.tools_fetch_clipboard();
    app.wait("the host's clipboard", |shown| !shown.tools_clipboard.is_empty());

    // The host is slow this time, and another one's tools are opened.
    let before = app.host.state().tools_answers;
    app.host.state().tools_held = true;
    app.controller.open_tools();
    app.controller.tools_fetch_clipboard();
    assert_eq!(commands(), 0);
    app.wait("an empty page", |shown| shown.tools_clipboard.is_empty());
    std::thread::sleep(Duration::from_millis(200));
    app.controller.state().current_host = Some("OTHER".into());
    app.host.state().tools_held = false;
    app.until("the slow answers", || app.host.state().tools_answers == before + 5);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(commands(), 0, "a tap would run the first host's command on this one");
    assert_eq!(app.shown().tools_clipboard, "");
}

#[test]
fn a_late_host_report_does_not_cover_the_stream() {
    let app = App::open();
    app.controller.open_tools();
    app.controller.tools_host_report();
    app.wait("the host's report", |shown| shown.screen == Screen::Report);
    app.host.state().tools_held = true;
    app.controller.open_tools();
    app.controller.tools_host_report();
    app.controller.back_to_apps();
    app.controller.launch(APP);
    app.wait("the stream", |shown| shown.screen == Screen::Stream);
    app.host.state().tools_held = false;
    app.until("the late report", || app.reports().len() == 2);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(app.shown().screen, Screen::Stream);

    // The app log covers the stream's report only until that is asked for.
    app.controller.stream_disconnect();
    app.wait("the stream's report", |shown| shown.screen == Screen::Report);
    let title = |c: &Controller| c.reports.lock().unwrap().shown().unwrap().title().to_owned();
    let stream = title(&app.controller);
    app.controller.ui(|ui| ui.set_screen(Screen::Settings));
    app.controller.open_app_log();
    app.until("the app log", || title(&app.controller) == "App log");
    app.controller.open_last_report();
    assert_eq!(title(&app.controller), stream);
}
