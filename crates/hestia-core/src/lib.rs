//! UI-agnostic client facade. The graphical client (`hestia-frontend`, drawn
//! by a UI shell) and the CLI both drive hosts through [`HestiaClient`]:
//!
//! * loads or creates the client identity,
//! * keeps the list of known hosts (manual + discovered) on disk,
//! * pairs, lists apps, fetches box art,
//! * probes Hermes' Hestia API and uses it when present,
//! * launches/quits apps, handing the streaming layer what it needs.
//!
//! All methods are blocking and thread-safe; call them from worker threads.

pub mod address;
pub mod appearance;
pub mod diagnosis;
pub mod hostaddr;
pub mod logcapture;
pub mod presets;
pub mod profiles;
pub mod redact;
pub mod report;
pub mod settings;
pub mod shortcuts;
pub mod store;
#[cfg(feature = "webtransport-media")]
pub mod webtransport_media;
pub mod wol;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hestia_api::{
    AppRequest, Capabilities, ClientDescription, HestiaApi, SessionPrepareRequest, SessionPrepareResponse,
    StreamRequest, VirtualDisplayRequest,
};
use hestia_crypto::{ClientIdentity, pem};
use hestia_discovery::{DiscoveredHost, netif};
use hestia_nvhttp::{
    AppInfo, AudioConfig, DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT, LAUNCH_TIMEOUT, LaunchRequest, LaunchResponse,
    NvHttpClient, PairingOutcome, PairingPin, ServerInfo, launch::MediaMirrorRequest,
};
use log::{info, warn};
use serde::{Deserialize, Serialize};

pub use hestia_api as api;
pub use hestia_discovery as discovery;
pub use hestia_nvhttp as nvhttp;
pub use hestia_stream as stream;
pub use hestia_stream::MediaEncryptionPolicy;
pub use hostaddr::HostAddress;
pub use presets::Preset;
pub use settings::{
    AudioLayout, CodecPreference, FramePacing, LaunchMode, StatsLayout, StatsPosition, StreamOrientation,
    StreamSettings, StreamingProtocol, TouchMode, VideoRange, VideoScale,
};
pub use store::{CodecCheck, DebugOptions, Store};

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("storage error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Crypto(#[from] hestia_crypto::CryptoError),
    #[error(transparent)]
    Host(#[from] hestia_nvhttp::NvHttpError),
    #[error(transparent)]
    Api(#[from] hestia_api::ApiError),
    #[error("unknown host {0}")]
    UnknownHost(String),
    #[error("invalid address: {0}")]
    InvalidAddress(String),
    #[error("{0}")]
    Invalid(String),
    /// Its addresses were edited, or a new one was found, while it was asked.
    #[error("host connections changed during the check")]
    HostChanged,
}

pub type Result<T, E = CoreError> = std::result::Result<T, E>;

/// Longest name kept for a host on this device ([`HostRecord::display_name`]).
pub const MAX_HOST_NAME_CHARS: usize = 80;

/// A host as remembered on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostRecord {
    /// The host's GameStream unique id once known; a placeholder before the
    /// first successful `/serverinfo`.
    pub id: String,
    pub name: String,
    /// Name given on this device; discovery and `/serverinfo` only change
    /// `name`. See [`HostRecord::display_name`].
    pub display_name: Option<String>,
    /// Address in use (IP or DNS name): the last one that answered.
    pub address: String,
    pub http_port: u16,
    /// Every address the host is known by, most recently used first, the one
    /// in use included: LAN, VPN (Tailscale…), DNS names. All are tried on
    /// each check; the pairing belongs to the host, not to an address.
    pub addresses: Vec<HostAddress>,
    pub https_port: u16,
    /// Pinned host certificate (PEM), present once paired.
    pub server_cert_pem: Option<String>,
    pub mac: Option<String>,
    /// Added by hand rather than discovered.
    pub manual: bool,
    /// Unix seconds of the last successful contact.
    pub last_seen: Option<u64>,
    /// Stream profile this host launches with (by name); the regular
    /// settings when unset or gone.
    pub profile: Option<String>,
    /// This host's stream profiles (each host has its own).
    pub profiles: Vec<profiles::StreamProfile>,
    /// This host's quality settings when it launches with no profile; the
    /// device's settings when unset.
    pub default_profile: Option<profiles::StreamProfile>,
}

impl Default for HostRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            display_name: None,
            address: String::new(),
            http_port: DEFAULT_HTTP_PORT,
            addresses: Vec::new(),
            https_port: DEFAULT_HTTPS_PORT,
            server_cert_pem: None,
            mac: None,
            manual: false,
            last_seen: None,
            profile: None,
            profiles: Vec::new(),
            default_profile: None,
        }
    }
}

/// Id of a record whose host hasn't answered yet.
const PENDING_PREFIX: &str = "pending:";

/// The id for a new record at `address`. A record keeps its id when its port
/// is corrected, so the plain one can belong to a host that is now at another.
fn pending_id(hosts: &[HostRecord], address: &HostAddress) -> String {
    let plain = format!("{PENDING_PREFIX}{}:{}", address.address, address.http_port);
    let mut id = plain.clone();
    let mut number = 1;
    while hosts.iter().any(|h| h.id == id) {
        number += 1;
        id = format!("{plain}#{number}");
    }
    id
}

impl HostRecord {
    /// The name to show: the one given on this device, else the host's
    /// own, else its address.
    pub fn display_name(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .or_else(|| (!self.name.is_empty()).then_some(self.name.as_str()))
            .unwrap_or(&self.address)
    }

    pub fn is_paired(&self) -> bool {
        self.server_cert_pem.is_some()
    }

    fn server_cert_der(&self) -> Option<Vec<u8>> {
        self.server_cert_pem
            .as_deref()
            .and_then(|p| pem::decode("CERTIFICATE", p))
    }

    /// A new record for the host that gave this answer at `address`.
    fn at(address: &HostAddress, https_port: u16, info: &ServerInfo) -> Self {
        let address = HostAddress {
            label: None,
            ..address.clone()
        };
        Self {
            id: info.unique_id.clone(),
            name: info.hostname.clone(),
            address: address.address.clone(),
            http_port: address.http_port,
            addresses: vec![address],
            https_port,
            mac: info.mac.clone(),
            last_seen: Some(now_secs()),
            ..Default::default()
        }
    }

    /// Whether the host's unique id is known yet.
    pub fn has_unique_id(&self) -> bool {
        !self.id.starts_with(PENDING_PREFIX)
    }

    /// The address in use.
    pub fn active_address(&self) -> HostAddress {
        HostAddress::new(self.address.clone(), self.http_port)
    }

    /// Every address to try, the one in use first. Records saved before
    /// `addresses` existed only have `address`.
    pub fn known_addresses(&self) -> Vec<HostAddress> {
        let mut list = self.addresses.clone();
        hostaddr::promote(&mut list, self.active_address());
        list
    }

    /// Whether `address` (IP or name, port aside) is one of this host's.
    pub fn knows(&self, address: &str) -> bool {
        self.known_addresses().iter().any(|a| a.is(address))
    }

    /// Whether this host is known at exactly this address and port.
    fn knows_exactly(&self, address: &HostAddress) -> bool {
        self.known_addresses().iter().any(|a| a.is_exactly(address))
    }

    fn sync_addresses(&mut self) {
        let active = self.active_address();
        hostaddr::promote(&mut self.addresses, active);
    }

    /// Makes `address` the one in use.
    fn set_active(&mut self, address: HostAddress) {
        self.address = address.address.clone();
        self.http_port = address.http_port;
        hostaddr::promote(&mut self.addresses, address);
    }

    /// Adds an address the host can be reached at. Returns whether it is new
    /// (or its port changed).
    fn remember_address(&mut self, address: HostAddress) -> bool {
        self.sync_addresses();
        if address.is(&self.address) {
            self.http_port = address.http_port;
        }
        hostaddr::remember(&mut self.addresses, address)
    }

    /// Drops an address that now belongs to another host. The address in use
    /// moves to the next one; the last address is kept so the record stays
    /// usable (forgetting the host is the user's call).
    fn forget_address(&mut self, address: &str) {
        self.sync_addresses();
        if self.addresses.len() < 2 {
            return;
        }
        let was_active = self.active_address().is(address);
        hostaddr::forget(&mut self.addresses, address);
        if was_active && let Some(next) = self.addresses.first().cloned() {
            self.set_active(next);
        }
    }

    /// Folds in another record of the same host (same unique id): its
    /// addresses, and its pairing, MAC and profile when this one lacks them.
    fn absorb(&mut self, other: HostRecord) {
        self.sync_addresses();
        hostaddr::union(&mut self.addresses, &other.known_addresses());
        self.server_cert_pem = self.server_cert_pem.take().or(other.server_cert_pem);
        self.mac = self.mac.take().or(other.mac);
        self.profile = self.profile.take().or(other.profile);
        self.display_name = self.display_name.take().or(other.display_name);
        if self.default_profile.is_none() {
            self.default_profile = other.default_profile;
        }
        for profile in other.profiles {
            if profiles::find(&self.profiles, &profile.name).is_none() {
                profiles::upsert(&mut self.profiles, profile);
            }
        }
        self.manual |= other.manual;
        self.last_seen = self.last_seen.max(other.last_seen);
        if self.name.is_empty() {
            self.name = other.name;
        }
    }
}

/// Stores `record`, whose id may just have changed from `old_id`. If another
/// record already has that id (the same PC discovered and added by hand, or
/// known by another address), the two become one, in the older one's place.
fn store_merged(hosts: &mut Vec<HostRecord>, old_id: &str, mut record: HostRecord) -> HostRecord {
    let own = hosts.iter().position(|h| h.id == old_id);
    let other = hosts.iter().position(|h| h.id == record.id && h.id != old_id);
    match (own, other) {
        (own, Some(other)) => {
            record.absorb(hosts[other].clone());
            hosts[other] = record.clone();
            if let Some(own) = own {
                hosts.remove(own);
            }
        }
        (Some(own), None) => hosts[own] = record.clone(),
        (None, None) => hosts.push(record.clone()),
    }
    record
}

/// Profiles used to be the device's, shared by every host (`profiles.json`).
/// Now each host has its own: the hosts saved then each get a copy, which
/// keeps the profile a host was set to. Done once: the old file is then
/// renamed (kept, not deleted). A failure only costs the migration, never
/// the start; it is tried again next time.
fn adopt_legacy_profiles(store: &Store, hosts: &mut [HostRecord]) {
    if hosts.is_empty() {
        // Kept for the first host saved.
        return;
    }
    let legacy = match store.load_profiles() {
        Ok(legacy) => legacy,
        Err(e) => {
            warn!("ignoring unreadable stream profiles: {e}");
            return;
        }
    };
    if copy_legacy_profiles(hosts, &legacy) {
        if let Err(e) = store.save_hosts(hosts) {
            warn!("could not move the stream profiles to the hosts: {e}");
            return;
        }
        info!(
            "moved {} stream profiles to each of {} hosts",
            legacy.len(),
            hosts.len()
        );
    }
    if let Err(e) = store.archive_legacy_profiles() {
        warn!("could not archive the old stream profiles: {e}");
    }
}

/// [`adopt_legacy_profiles`] in memory: hosts without profiles of their own
/// get `legacy`. Returns whether any host changed.
fn copy_legacy_profiles(hosts: &mut [HostRecord], legacy: &[profiles::StreamProfile]) -> bool {
    if legacy.is_empty() {
        return false;
    }
    let mut changed = false;
    for host in hosts.iter_mut().filter(|h| h.profiles.is_empty()) {
        host.profiles = legacy.to_vec();
        changed = true;
    }
    changed
}

/// What mDNS discovery taught us about a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryNote {
    /// Id of the matching record.
    pub id: String,
    /// The record is new, or gained an address (worth checking it again).
    pub learned_address: bool,
}

/// After the first address of a host answers, how long to wait for a better
/// one (see [`hostaddr::pick`]).
const PROBE_GRACE: Duration = Duration::from_millis(250);

/// Addresses off the LAN are asked this long after the LAN ones. On Android
/// the route hook binds the whole process to a network right before each
/// connection, so the LAN connections must have their sockets before a VPN
/// or internet one rebinds to the default network. It also gives the LAN a
/// head start.
const OFF_LAN_DELAY: Duration = Duration::from_millis(150);

/// How long [`HestiaClient::find_address`] looks: enough for a phone that just
/// changed networks, less than the timeout of an address that is gone.
const FIND_ADDRESS_LIMIT: Duration = Duration::from_secs(3);

/// The result of asking every address of a host for `/serverinfo`.
#[derive(Default)]
struct Probe {
    /// The answer to use: the address, its client and what it said.
    answer: Option<(HostAddress, NvHttpClient, ServerInfo)>,
    /// Addresses now answering as another host we know, and its id.
    taken: Vec<(HostAddress, String)>,
    /// The address in use answers as a host we don't know, which can't show
    /// our certificate: another system on the same PC, or another PC.
    stranger: Option<(HostAddress, u16, ServerInfo)>,
    /// Why nothing usable answered.
    error: Option<String>,
}

/// Live view of a host after talking to it.
#[derive(Debug, Clone)]
pub struct HostSnapshot {
    pub record: HostRecord,
    pub online: bool,
    /// The host still accepts our certificate.
    pub paired: bool,
    pub info: Option<ServerInfo>,
    /// Present when the host is Hermes (Hestia protocol v1) and we are paired.
    pub capabilities: Option<Capabilities>,
    /// Hermes readiness preflight, runtime status and dependencies, when the
    /// host offers them to this client.
    pub diagnostics: Option<hestia_api::HostDiagnostics>,
    pub error: Option<String>,
    /// The host that answered in its place, when this one didn't.
    pub answered_by: Option<String>,
}

impl HostSnapshot {
    /// The app running on the host (0 = none), when this answer can tell.
    /// Over plain HTTP, all there is while the HTTPS port doesn't answer,
    /// hosts always say none.
    pub fn running_app(&self) -> Option<u32> {
        let info = self.info.as_ref().filter(|info| info.secure_error.is_none())?;
        Some(info.current_game)
    }
}

/// Everything the streaming layer needs once `/launch` succeeded.
#[derive(Debug, Clone)]
pub struct LaunchedSession {
    pub host: HostRecord,
    pub request: LaunchRequest,
    pub response: LaunchResponse,
    pub server_info: ServerInfo,
    /// Hermes session preparation result, when the host supports it.
    pub prepared: Option<SessionPrepareResponse>,
    /// Why the capability check or session preparation failed. The app
    /// was launched in plain GameStream mode instead.
    pub prepare_error: Option<String>,
    /// Settings in effect when the app was launched.
    pub settings: StreamSettings,
}

/// The address a session connects to.
fn session_ip(url: &stream::SessionUrl) -> Option<std::net::IpAddr> {
    use std::net::ToSocketAddrs;
    url.host.parse().ok().or_else(|| {
        let mut addresses = (url.host.as_str(), url.port).to_socket_addrs().ok()?;
        addresses.next().map(|a| a.ip())
    })
}

/// Whether the host is this very computer. Its desktop would hand the input
/// it gets back to our own window, which would send it again, without end,
/// and it would record the sound we play. `HESTIA_SAME_PC_INPUT=1` treats it
/// like any other host, for a session with its own desktop, input and sound.
pub fn host_is_this_pc(url: &stream::SessionUrl) -> bool {
    session_ip(url).is_some_and(|ip| netif::is_own(ip, &netif::local_addresses()))
        && std::env::var_os("HESTIA_SAME_PC_INPUT").is_none_or(|v| v != "1")
}

/// Owns the host-side preparation while the data plane is being opened.
pub struct StreamHost {
    // Keep the already paired client so cleanup needs only one API call.
    hermes: Option<NvHttpClient>,
}

impl StreamHost {
    pub fn connect(
        self,
        config: stream::StreamConfig,
        video: Box<dyn stream::VideoSink>,
        audio: Box<dyn stream::AudioSink>,
        listener: Arc<dyn stream::SessionListener>,
    ) -> std::result::Result<ManagedStream, stream::StreamError> {
        let view_only = host_is_this_pc(&config.session_url);
        if view_only {
            info!("the host is this PC: showing the picture without input or sound");
        }
        let stream = stream::StreamSession::start(config, video, audio, listener)?;
        Ok(ManagedStream {
            _host: self,
            stream,
            view_only,
        })
    }
}

impl Drop for StreamHost {
    fn drop(&mut self) {
        if let Some(client) = &self.hermes {
            release_hermes_session(client);
        }
    }
}

/// A stream's final network counters ([`ManagedStream::stop_with_stats`]).
pub struct SessionTotals {
    pub video: Option<report::VideoTransportStats>,
    pub audio: Option<report::AudioTransportStats>,
}

/// A local stream and the Hermes resources it owns. Field order releases the
/// host resources before tearing down the GameStream connection.
pub struct ManagedStream {
    _host: StreamHost,
    stream: stream::StreamSession,
    view_only: bool,
}

/// The agreed media formats and encryption state, independent of the handshake.
pub struct StreamDetails {
    pub video_format: stream::VideoFormat,
    pub hdr10plus: bool,
    pub hevc_dolby_vision: bool,
    pub audio_format: stream::AudioFormat,
    pub encryption_enabled: u32,
    /// `x-ss-general.featureFlags` from the host (`stream::sdp::SS_FF_*`).
    pub host_feature_flags: u32,
}

impl StreamDetails {
    /// The host takes pen and touch events.
    pub fn pen_and_touch(&self) -> bool {
        self.host_feature_flags & stream::sdp::SS_FF_PEN_TOUCH_EVENTS != 0
    }
}

impl ManagedStream {
    /// Where to send the microphone, if the host takes it.
    pub fn microphone(&self) -> Option<std::sync::Arc<stream::MicrophoneSender>> {
        self.stream.microphone()
    }

    pub fn details(&self) -> StreamDetails {
        let details = self.stream.negotiated();
        StreamDetails {
            video_format: details.video_format,
            hdr10plus: details.hdr10plus,
            hevc_dolby_vision: details.hevc_dolby_vision,
            audio_format: details.audio_format,
            encryption_enabled: details.encryption_enabled,
            host_feature_flags: details.host_feature_flags,
        }
    }

    pub fn report_negotiation(&self, report: &mut report::StreamReport) {
        add_negotiated_to_report(self.stream.negotiated(), report);
    }

    /// The host is this PC, so it gets no keyboard, mouse, touch or
    /// controller input ([`Self::send_input`] drops it).
    pub fn view_only(&self) -> bool {
        self.view_only
    }

    pub fn send_input(&self, event: &stream::InputEvent) {
        if !self.view_only {
            self.stream.send_input(event);
        }
    }

    pub fn request_keyframe(&self) {
        self.stream.request_keyframe();
    }

    pub fn stop(self) {
        drop(self);
    }

    /// Snapshot final counters after the receive and control workers have stopped.
    pub fn stop_with_stats(self) -> SessionTotals {
        let video = self.stream.video_counters();
        let audio = self.stream.audio_counters();
        self.stop();
        SessionTotals {
            video: video.as_deref().map(report::VideoTransportStats::from),
            audio: audio.as_deref().map(report::AudioTransportStats::from),
        }
    }
}

/// How long a launch waits for the host to give up an earlier one whose stream
/// never connected: a little over the host's own 10 s.
const LAUNCH_PENDING_WAIT: Duration = Duration::from_secs(12);

/// Asks the host to start (`attempt`) once it isn't waiting for an earlier
/// launch's stream, and never after the launch stopped being `wanted`: the
/// host would start an app nobody asked for any more.
fn launch_when_free(
    wanted: &dyn Fn() -> bool,
    patience: Duration,
    mut attempt: impl FnMut() -> hestia_nvhttp::Result<LaunchResponse>,
) -> Result<LaunchResponse> {
    let deadline = Instant::now() + patience;
    loop {
        if !wanted() {
            return Err(CoreError::Invalid("cancelled".into()));
        }
        match attempt() {
            Err(e) if e.is_launch_pending() && Instant::now() < deadline => {
                info!("the host still waits for an earlier launch; trying again");
                std::thread::sleep((patience / 20).min(Duration::from_millis(600)));
            }
            answer => return Ok(answer?),
        }
    }
}

fn release_hermes_session(client: &NvHttpClient) {
    match HestiaApi::new(client).stop_session() {
        Ok(()) => info!("Hermes session released"),
        Err(e) => warn!("Hermes session release failed: {e}"),
    }
}

impl LaunchedSession {
    /// Adds what was asked for and what `/launch` (and Hermes session
    /// preparation) answered to a session report.
    pub fn add_to_report(&self, r: &mut report::StreamReport) {
        self.settings.add_to_report(r);
        let info = &self.server_info;
        r.field("Host", "name", &self.host.name);
        r.field("Host", "address", &self.host.address);
        r.field("Host", "version", &info.app_version);
        if !info.gfe_version.is_empty() {
            r.field("Host", "GFE version", &info.gfe_version);
        }
        r.field(
            "Host",
            "codecs",
            hestia_nvhttp::codecs::describe(info.codec_mode_support).join(", "),
        );
        r.field("Launch", "session URL", &self.response.session_url);
        r.field("Launch", "resumed", self.response.resumed);
        r.field(
            "Launch",
            "requested",
            format!("{}x{} @ {}", self.request.width, self.request.height, self.request.fps),
        );
        match &self.prepared {
            Some(p) => {
                let vd = &p.virtual_display;
                r.field("Launch", "Hermes session", &p.session_id);
                r.field(
                    "Launch",
                    "Hermes display",
                    format!(
                        "{} via {}, {}x{} @ {}{}",
                        vd.name,
                        vd.backend,
                        vd.width,
                        vd.height,
                        vd.fps,
                        if vd.hdr { ", HDR" } else { "" }
                    ),
                );
                for w in &p.warnings {
                    r.field("Launch", "Hermes warning", w);
                }
            }
            None => match &self.prepare_error {
                Some(why) => r.field(
                    "Launch",
                    "Hermes session",
                    format!("not prepared: {why} (plain GameStream used)"),
                ),
                None => r.field("Launch", "Hermes session", "not prepared (Hestia API unavailable)"),
            },
        }
        r.event(if self.response.resumed {
            "app resumed on the host"
        } else {
            "app launched on the host"
        });
    }

    /// Hermes said while preparing the session that this stream is SDR, even
    /// if HDR was asked for. Other and older hosts never say so.
    pub fn host_streams_sdr(&self) -> bool {
        self.prepared.as_ref().is_some_and(|p| !p.virtual_display.hdr)
    }

    /// Parameters for [`hestia_stream::StreamSession`] matching this launch.
    /// `decoder_formats` are the formats the chosen decoder handles; they are
    /// ordered by the dynamic range to expect, then by the user's codec preference.
    pub fn stream_config(&self, decoder_formats: &[hestia_stream::VideoFormat]) -> Result<hestia_stream::StreamConfig> {
        use hestia_stream::{SessionUrl, StreamConfig, VideoCodec, is_private_address};

        let mut session_url = SessionUrl::parse(&self.response.session_url, &self.host.address)
            .map_err(|e| CoreError::Invalid(format!("bad session URL {:?}: {e}", self.response.session_url)))?;
        if let Some(peer) = self.response.authenticated_peer {
            session_url.use_authenticated_peer(peer);
        }
        let remote_ip = session_ip(&session_url);
        // On a network we're attached to (an IPv6 global address of the home
        // network included), the stream stays local. A VPN also leads to
        // private addresses, but its packets are smaller and cross the internet.
        let locals = netif::local_addresses();
        let streaming_remotely = remote_ip.is_some_and(|ip| {
            hostaddr::in_vpn_range(ip)
                || (!is_private_address(ip) && !netif::on_link(ip, &locals))
                || netif::through_tunnel(ip, &locals)
        });

        let preferred = match self.settings.codec {
            CodecPreference::Auto => None,
            CodecPreference::H264 => Some(VideoCodec::H264),
            CodecPreference::Hevc => Some(VideoCodec::Hevc),
            CodecPreference::Av1 => Some(VideoCodec::Av1),
            CodecPreference::PyroWave => Some(VideoCodec::PyroWave),
        };
        let mut video_formats: Vec<_> = decoder_formats
            .iter()
            .copied()
            .filter(|f| (f.codec == VideoCodec::PyroWave) == (preferred == Some(VideoCodec::PyroWave)))
            .filter(|f| match f.codec {
                // The host's display may be in HDR by now, and an 8-bit
                // stream of that has wrong colours: 10-bit or nothing.
                VideoCodec::PyroWave if self.request.hdr => f.ten_bit && self.server_info.pyrowave_hdr10,
                _ => self.request.hdr || !f.ten_bit,
            })
            .collect();
        // Ten bits cost more to copy and decode, and an SDR stream gains little.
        let ten_bit_first = !self.host_streams_sdr();
        video_formats.sort_by_key(|f| {
            (
                f.ten_bit != ten_bit_first,
                preferred.is_some_and(|codec| f.codec != codec),
            )
        });
        if video_formats.is_empty() {
            return Err(CoreError::Invalid("the decoder supports no usable video format".into()));
        }

        Ok(StreamConfig {
            session_url,
            server_codec_modes: self.server_info.codec_mode_support,
            width: self.request.width,
            height: self.request.height,
            fps: self.request.fps,
            bitrate_kbps: self.settings.bitrate_kbps,
            metered_cap_kbps: self.settings.metered_cap_kbps,
            packet_size: if streaming_remotely {
                StreamConfig::WAN_PACKET_SIZE
            } else {
                StreamConfig::LAN_PACKET_SIZE
            },
            video_formats,
            media_encryption: self.settings.media_encryption,
            hdr10plus_codecs: Vec::new(),
            hevc_dolby_vision: false,
            hdr_game_peak_nits: None,
            audio_channels: self.request.audio.channel_count() as u8,
            audio_channel_mask: self.request.audio.channel_mask(),
            // For callers that open one: the host makes it its input.
            microphone: false,
            remote_input_key: self.request.remote_input_key,
            remote_input_key_id: self.request.remote_input_key_id,
            streaming_remotely,
            show_video_through_loss: self.settings.show_video_through_loss,
            cursor_mode: self.settings.draw_host_cursor,
        })
    }
}

/// Hermes v1 validates `client.platform` against this list; anything else
/// (Android included) must be sent as `unknown`.
fn hermes_platform(platform: &str) -> &'static str {
    match platform {
        "linux" => "linux",
        "windows" => "windows",
        "macos" => "macos",
        "steamdeck" => "steamdeck",
        _ => "unknown",
    }
}

/// A missing API endpoint is an ordinary GameStream fallback. Keep probe
/// failures and incompatible responses available to the launch report.
fn session_prepare_capabilities(probe: hestia_api::Result<Capabilities>) -> Result<Option<Capabilities>, String> {
    match probe {
        Ok(caps) if caps.is_compatible() => Ok(Some(caps)),
        Ok(caps) => Err(format!(
            "incompatible Hestia capabilities (host protocol {}, supported client versions {}–{})",
            caps.hestia_protocol, caps.min_client_protocol, caps.max_client_protocol,
        )),
        Err(error) if error.is_unsupported() => Ok(None),
        Err(error) => Err(format!("Hestia capabilities check failed: {error}")),
    }
}

/// The mode must be one Hermes advertises (frame rates are a fixed list).
fn check_prepare_limits(limits: &hestia_api::Limits, s: &StreamSettings) -> std::result::Result<(), String> {
    if limits.max_width > 0 && (s.width > limits.max_width || s.height > limits.max_height) {
        return Err(format!(
            "{}x{} is above the host's limit of {}x{}",
            s.width, s.height, limits.max_width, limits.max_height
        ));
    }
    if limits.max_fps > 0 && s.fps > limits.max_fps {
        return Err(format!("{} fps is above the host's limit of {}", s.fps, limits.max_fps));
    }
    if !limits.supported_fps.is_empty() && !limits.supported_fps.contains(&s.fps) {
        let list: Vec<String> = limits.supported_fps.iter().map(u32::to_string).collect();
        return Err(format!(
            "Hermes doesn't offer {} fps (it offers {})",
            s.fps,
            list.join(", ")
        ));
    }
    if !(1..=500).contains(&s.scale_factor) {
        return Err(format!("scale factor {}% is outside 1-500%", s.scale_factor));
    }
    Ok(())
}

/// The rate a session preparation names. Hermes 0.8 refuses the zero that
/// stands for the adaptive bitrate, and without a preparation it doesn't
/// learn the launch mode. It doesn't use the number: the stream asks for its
/// own rate later.
fn prepare_bitrate_kbps(s: &StreamSettings) -> u32 {
    match s.bitrate_kbps {
        0 => StreamSettings::suggested_bitrate_kbps(s.width, s.height, s.fps),
        kbps => kbps,
    }
}

/// The rate a bandwidth test measures up to. Zero is the adaptive bitrate; it
/// stands for the usual rate of the configured mode. `cap_kbps` is the ceiling
/// for metered networks, zero for none.
fn probe_rate_kbps(s: &StreamSettings, bitrate_kbps: u32, cap_kbps: u32) -> u32 {
    use hestia_stream::media_probe::{MAX_RATE_KBPS, MIN_RATE_KBPS};

    let wanted = match bitrate_kbps {
        0 => StreamSettings::suggested_bitrate_kbps(s.width, s.height, s.fps),
        kbps => kbps,
    };
    let allowed = if cap_kbps == 0 { wanted } else { wanted.min(cap_kbps) };
    allowed.clamp(MIN_RATE_KBPS, MAX_RATE_KBPS)
}

/// Facts about this device that go into Hermes' session preparation.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub platform: &'static str,
    pub display_width: u32,
    pub display_height: u32,
    pub refresh_rate: u32,
}

impl Default for DeviceInfo {
    fn default() -> Self {
        Self {
            platform: if cfg!(target_os = "android") {
                "android"
            } else if cfg!(target_os = "linux") {
                "linux"
            } else if cfg!(target_os = "windows") {
                "windows"
            } else if cfg!(target_os = "macos") {
                "macos"
            } else {
                "unknown"
            },
            display_width: 1920,
            display_height: 1080,
            refresh_rate: 60,
        }
    }
}

pub struct HestiaClient {
    store: Store,
    identity: Arc<ClientIdentity>,
    hosts: Mutex<Vec<HostRecord>>,
    settings: Mutex<StreamSettings>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl HestiaClient {
    /// Opens (or initialises) the client state in `data_dir`. Generates the
    /// identity on first run, which takes a moment.
    pub fn open(data_dir: impl Into<PathBuf>) -> Result<Self> {
        let store = Store::open(data_dir)?;
        let identity = match store.load_identity()? {
            Some(saved) => ClientIdentity::from_pem(&saved.unique_id, &saved.certificate_pem, &saved.private_key_pem)?,
            None => {
                info!("generating a new client identity");
                let identity = ClientIdentity::generate()?;
                store.save_identity(&store::StoredIdentity {
                    unique_id: identity.unique_id().to_owned(),
                    certificate_pem: identity.cert_pem(),
                    private_key_pem: identity.key_pem(),
                })?;
                identity
            }
        };
        let mut hosts = store.load_hosts()?;
        let settings = store.load_settings().unwrap_or_else(|e| {
            warn!("ignoring unreadable settings: {e}");
            StreamSettings::default()
        });
        adopt_legacy_profiles(&store, &mut hosts);
        Ok(Self {
            store,
            identity: Arc::new(identity),
            hosts: Mutex::new(hosts),
            settings: Mutex::new(settings),
        })
    }

    pub fn identity(&self) -> &ClientIdentity {
        &self.identity
    }

    pub fn data_dir(&self) -> &std::path::Path {
        self.store.dir()
    }

    // ------------------------------------------------------------------
    // Settings
    // ------------------------------------------------------------------

    pub fn settings(&self) -> StreamSettings {
        self.settings.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn set_settings(&self, settings: StreamSettings) -> Result<()> {
        let mut current = self.settings.lock().unwrap_or_else(|p| p.into_inner());
        self.store.save_settings(&settings)?;
        *current = settings;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Debug options
    // ------------------------------------------------------------------

    /// Settings → Debug, as saved; off when never saved or unreadable.
    pub fn debug_options(&self) -> DebugOptions {
        self.store.load_debug_options().unwrap_or_else(|e| {
            warn!("ignoring unreadable debug options: {e}");
            DebugOptions::default()
        })
    }

    /// The codec benchmark kept for `key`, unless it is too old or unreadable.
    pub fn codec_check(&self, key: &str) -> Option<CodecCheck> {
        self.store.load_codec_check(key, now_secs()).unwrap_or_else(|e| {
            warn!("ignoring unreadable codec benchmarks: {e}");
            None
        })
    }

    pub fn keep_codec_check(&self, key: String, order: Vec<String>, summary: String) {
        let check = CodecCheck {
            key,
            order,
            summary,
            measured_at: now_secs(),
        };
        if let Err(e) = self.store.save_codec_check(check) {
            warn!("could not keep the codec benchmark: {e}");
        }
    }

    pub fn forget_codec_checks(&self) {
        if let Err(e) = self.store.clear_codec_checks() {
            warn!("could not remove the kept codec benchmarks: {e}");
        }
    }

    pub fn set_debug_options(&self, options: DebugOptions) -> Result<()> {
        self.store.save_debug_options(&options)?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Stream profiles
    // ------------------------------------------------------------------

    /// Host `id`'s stream profiles, by name. They belong to that host: two
    /// hosts can each have a "Couch TV" of their own.
    pub fn profiles(&self, id: &str) -> Result<Vec<profiles::StreamProfile>> {
        Ok(self.host(id)?.profiles)
    }

    /// Saves `settings`' quality side as host `id`'s profile `name`
    /// (replacing one of that name). Returns the name as kept.
    pub fn save_profile(&self, id: &str, name: &str, settings: &StreamSettings) -> Result<String> {
        self.store_profile(id, name, settings, false)
    }

    /// Create a profile and select it in the same host-list write.
    pub fn create_and_select_profile(&self, id: &str, name: &str, settings: &StreamSettings) -> Result<String> {
        self.store_profile(id, name, settings, true)
    }

    fn store_profile(&self, id: &str, name: &str, settings: &StreamSettings, select: bool) -> Result<String> {
        let name = profiles::clean_name(name).ok_or_else(|| CoreError::Invalid("the profile needs a name".into()))?;
        self.update_host(id, |host| {
            if select
                && (name.eq_ignore_ascii_case(profiles::HOST_DEFAULTS)
                    || profiles::find(&host.profiles, &name).is_some())
            {
                return Err(CoreError::Invalid(format!(
                    "“{name}” already exists. Select it and use Save to update it."
                )));
            }
            profiles::upsert(
                &mut host.profiles,
                profiles::StreamProfile::from_settings(&name, settings),
            );
            if select {
                host.profile = Some(name.clone());
            }
            Ok(name)
        })
    }

    /// Saves `settings`' quality side for host `id`: into the profile it
    /// launches with, or into its own defaults when it has none.
    pub fn set_host_settings(&self, id: &str, settings: &StreamSettings) -> Result<()> {
        self.update_host(id, |host| {
            // The stored name, not the choice: a choice whose profile is gone
            // must not bring it back.
            let chosen = host
                .profile
                .as_deref()
                .and_then(|name| profiles::find(&host.profiles, name))
                .map(|p| p.name.clone());
            match chosen {
                Some(name) => {
                    profiles::upsert(
                        &mut host.profiles,
                        profiles::StreamProfile::from_settings(&name, settings),
                    );
                }
                None => {
                    host.default_profile = Some(profiles::StreamProfile::from_settings(
                        profiles::HOST_DEFAULTS,
                        settings,
                    ));
                }
            }
            Ok(())
        })
    }

    /// Deletes host `id`'s profile `name`; the host goes back to its own
    /// defaults if it launched with it. Other hosts aren't touched.
    pub fn delete_profile(&self, id: &str, name: &str) -> Result<()> {
        self.update_host(id, |host| {
            host.profiles.retain(|p| !p.name.eq_ignore_ascii_case(name));
            if host.profile.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(name)) {
                host.profile = None;
            }
            Ok(())
        })
    }

    /// Makes host `id` launch with its profile `name` (None: its defaults).
    pub fn set_host_profile(&self, id: &str, name: Option<&str>) -> Result<()> {
        self.update_host(id, |host| {
            let chosen = name
                .map(|name| {
                    profiles::find(&host.profiles, name)
                        .map(|p| p.name.clone())
                        .ok_or_else(|| CoreError::Invalid(format!("this host has no profile “{name}”")))
                })
                .transpose()?;
            host.profile = chosen;
            Ok(())
        })
    }

    /// What host `id` launches with: the device's settings with the quality
    /// side of its profile (or of its own defaults) over them, and the
    /// profile's name. Touch, decoding and the rest of the device's choices
    /// always come from the device's settings.
    pub fn settings_for_host(&self, id: &str) -> (StreamSettings, Option<String>) {
        let settings = self.settings();
        let Ok(host) = self.host(id) else {
            return (settings, None);
        };
        if let Some(profile) = host
            .profile
            .as_deref()
            .and_then(|name| profiles::find(&host.profiles, name))
        {
            return (profile.apply(&settings), Some(profile.name.clone()));
        }
        match &host.default_profile {
            Some(defaults) => (defaults.apply(&settings), None),
            None => (settings, None),
        }
    }

    // ------------------------------------------------------------------
    // Host registry
    // ------------------------------------------------------------------

    pub fn hosts(&self) -> Vec<HostRecord> {
        self.lock_hosts().clone()
    }

    pub fn host(&self, id: &str) -> Result<HostRecord> {
        self.lock_hosts()
            .iter()
            .find(|h| h.id == id)
            .cloned()
            .ok_or_else(|| CoreError::UnknownHost(id.to_owned()))
    }

    fn lock_hosts(&self) -> std::sync::MutexGuard<'_, Vec<HostRecord>> {
        self.hosts.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn update_hosts<R>(&self, f: impl FnOnce(&mut Vec<HostRecord>) -> R) -> Result<R> {
        self.change_hosts(|hosts| Ok(f(hosts)))
    }

    /// Changes the list only once it is saved. The app and the command-line
    /// tool share it, so what the other one saved meanwhile stays.
    fn change_hosts<R>(&self, f: impl FnOnce(&mut Vec<HostRecord>) -> Result<R>) -> Result<R> {
        let mut hosts = self.lock_hosts();
        // Android has no such lock, nor another Hestia with these files.
        let _turn = self.store.lock_hosts();
        match self.store.saved_hosts() {
            // Taken over even if `f` fails, or it would fail the same way again.
            Ok(Some(saved)) => *hosts = saved,
            Ok(None) => {}
            Err(e) => warn!("replacing an unreadable host list: {e}"),
        }
        let mut updated = hosts.clone();
        let result = f(&mut updated)?;
        if updated != *hosts {
            self.store.save_hosts(&updated)?;
            *hosts = updated;
        }
        Ok(result)
    }

    /// Changes host `id` only after the updated list is saved.
    fn update_host<R>(&self, id: &str, f: impl FnOnce(&mut HostRecord) -> Result<R>) -> Result<R> {
        self.change_hosts(|hosts| {
            let host = hosts
                .iter_mut()
                .find(|h| h.id == id)
                .ok_or_else(|| CoreError::UnknownHost(id.to_owned()))?;
            f(host)
        })
    }

    /// Adds a host by address (`192.168.0.10`, `pc.local:47989`, `[fe80::1]:47989`)
    /// and contacts it.
    pub fn add_manual(&self, address: &str) -> Result<HostSnapshot> {
        let (host, port) = address::parse(address)?;
        let id = self.save_manual_address(HostAddress::new(host, port))?;
        let mut snapshot = self.refresh(&id)?;
        if let Some(other) = snapshot.answered_by.take() {
            snapshot = self.refresh(&other)?;
        }
        if !snapshot.online {
            // Keep it so the user can retry, but report the failure.
            return Err(CoreError::Invalid(
                snapshot.error.unwrap_or_else(|| "host did not answer".into()),
            ));
        }
        Ok(snapshot)
    }

    fn save_manual_address(&self, typed: HostAddress) -> Result<String> {
        // An address we already know: check that host. A new one gets its own
        // record until the host answers; if it turns out to be a host we know
        // (its Tailscale address, a new DHCP lease, another port…), `refresh`
        // merges the two and the pairing carries over. A known address with
        // another port is new too: it may be a second host on the same PC.
        // Only one typed before that never answered takes the new port.
        self.update_hosts(|hosts| {
            let known = hosts.iter().position(|h| h.knows_exactly(&typed)).or_else(|| {
                hosts
                    .iter()
                    .position(|h| h.manual && !h.has_unique_id() && h.knows(&typed.address))
            });
            if let Some(host) = known.map(|index| &mut hosts[index]) {
                host.remember_address(typed);
                return host.id.clone();
            }
            let id = pending_id(hosts, &typed);
            hosts.push(HostRecord {
                id: id.clone(),
                name: typed.address.clone(),
                address: typed.address.clone(),
                http_port: typed.http_port,
                addresses: vec![typed],
                manual: true,
                ..Default::default()
            });
            id
        })
    }

    /// Records a host seen via mDNS: a new record, or its addresses added to
    /// the matching one (they are all tried on the next check, so a new DHCP
    /// lease doesn't lose the pairing). A known address or name with another
    /// port gets its own record until it answers: only its unique id tells a
    /// host that changed its port, which `refresh` merges, from a second one
    /// on the same PC.
    pub fn note_discovered(&self, found: &DiscoveredHost) -> Result<DiscoveryNote> {
        let addresses: Vec<HostAddress> = found
            .addresses
            .iter()
            .filter(|ip| hostaddr::worth_keeping(**ip))
            .map(|ip| HostAddress::new(ip.to_string(), found.port))
            .collect();
        let Some(primary) = addresses.first().cloned() else {
            return Err(CoreError::InvalidAddress(format!(
                "{} has no usable address",
                found.name
            )));
        };
        self.update_hosts(|hosts| {
            // mDNS names come in lowercase, a host's own as it writes them.
            let named = |h: &HostRecord| h.name.eq_ignore_ascii_case(&found.name);
            let at_new_address = |h: &HostRecord| {
                !h.name.is_empty()
                    && named(h)
                    && h.known_addresses().iter().any(|a| a.http_port == found.port)
                    && !addresses.iter().any(|a| h.knows(&a.address))
            };
            let known = |h: &HostRecord| addresses.iter().any(|a| h.knows_exactly(a));
            let index = hosts
                .iter()
                // Two systems on one PC share its addresses.
                .position(|h| named(h) && known(h))
                .or_else(|| hosts.iter().position(known))
                .or_else(|| hosts.iter().position(at_new_address));
            if let Some(h) = index.map(|index| &mut hosts[index]) {
                let mut learned = false;
                for a in &addresses {
                    learned |= h.remember_address(a.clone());
                }
                return DiscoveryNote {
                    id: h.id.clone(),
                    learned_address: learned,
                };
            }
            let record = HostRecord {
                id: pending_id(hosts, &primary),
                name: found.name.clone(),
                address: primary.address.clone(),
                http_port: primary.http_port,
                addresses: addresses.clone(),
                ..Default::default()
            };
            let id = record.id.clone();
            hosts.push(record);
            DiscoveryNote {
                id,
                learned_address: true,
            }
        })
    }

    /// Sends Wake-on-LAN to a host whose MAC address is known (from an
    /// earlier `/serverinfo`). Returns how many packets went out.
    pub fn wake(&self, id: &str) -> Result<usize> {
        let record = self.host(id)?;
        let mac = record
            .mac
            .as_deref()
            .and_then(wol::parse_mac)
            .ok_or_else(|| CoreError::Invalid(format!("no MAC address known for {}", record.name)))?;
        // Every known IPv4 address gets its directed broadcast: the address in
        // use may be the VPN one while we're back on the host's LAN. IPv6
        // goes to the all-nodes group on each interface instead.
        let ips: Vec<std::net::IpAddr> = record
            .known_addresses()
            .iter()
            .filter_map(HostAddress::ip)
            .filter(std::net::IpAddr::is_ipv4)
            .collect();
        let mut sent = 0;
        let mut last_err = None;
        let targets = if ips.is_empty() {
            vec![None]
        } else {
            ips.into_iter().map(Some).collect()
        };
        for ip in targets {
            match wol::wake(mac, ip, hestia_nvhttp::http::route) {
                Ok(n) => sent += n,
                Err(e) => last_err = Some(e),
            }
        }
        match wol::wake_ipv6(mac, &netif::ipv6_interfaces(&netif::local_addresses())) {
            Ok(n) => sent += n,
            Err(e) => last_err = Some(e),
        }
        if let (0, Some(e)) = (sent, last_err) {
            return Err(CoreError::Invalid(format!("Wake-on-LAN: {e}")));
        }
        info!("Wake-on-LAN sent to {} ({sent} packets)", record.name);
        Ok(sent)
    }

    /// Renames host `id` locally and remembers an optional connection alongside
    /// its existing addresses. A subsequent probe can select the new address.
    /// An empty name follows the name the host reports.
    pub fn edit_host_details(&self, id: &str, name: &str, address: &str, connection_name: &str) -> Result<()> {
        let name = name.trim();
        if name.chars().count() > MAX_HOST_NAME_CHARS {
            return Err(CoreError::Invalid(format!(
                "the name can be up to {MAX_HOST_NAME_CHARS} characters"
            )));
        }
        let connection_name = connection_name.trim();
        if connection_name.chars().count() > MAX_HOST_NAME_CHARS {
            return Err(CoreError::Invalid(format!(
                "the connection name can be up to {MAX_HOST_NAME_CHARS} characters"
            )));
        }
        let connection = if address.trim().is_empty() {
            if !connection_name.is_empty() {
                return Err(CoreError::Invalid("enter an address for the connection name".into()));
            }
            None
        } else {
            let (host, port) = address::parse(address)?;
            let mut connection = HostAddress::new(host, port);
            connection.label = (!connection_name.is_empty()).then(|| connection_name.to_owned());
            Some(connection)
        };
        self.update_host(id, |host| {
            host.display_name = (!name.is_empty() && name != host.name).then(|| name.to_owned());
            if let Some(connection) = connection {
                host.remember_address(connection);
                host.manual = true;
            }
            Ok(())
        })
    }

    /// Forgets a host locally (the host keeps its own paired-client entry
    /// until removed in its web UI).
    pub fn forget(&self, id: &str) -> Result<()> {
        self.update_hosts(|hosts| hosts.retain(|h| h.id != id))
    }

    /// A ready-to-use GameStream client for a host, at the address in use.
    pub fn nvhttp(&self, record: &HostRecord) -> NvHttpClient {
        self.nvhttp_at(record, &record.active_address())
    }

    fn nvhttp_at(&self, record: &HostRecord, address: &HostAddress) -> NvHttpClient {
        NvHttpClient::new(address.address.clone(), address.http_port, self.identity.clone())
            .with_https_port(record.https_port)
            .with_server_cert(record.server_cert_der())
    }

    /// Asks every known address of the host for `/serverinfo` at once and
    /// keeps the best answer (see [`hostaddr::pick`]): the LAN when we're on
    /// it, the VPN or the internet otherwise. With `within`, addresses that
    /// have not answered by then don't count.
    fn probe(&self, record: &HostRecord, within: Option<Duration>) -> Probe {
        let candidates = record.known_addresses();
        let pinned = record.is_paired();
        // Unique ids of the other hosts we know: an address answering with one
        // of those now belongs to that host.
        let others: Vec<String> = if record.has_unique_id() {
            self.lock_hosts()
                .iter()
                .filter(|h| h.id != record.id && h.has_unique_id())
                .map(|h| h.id.clone())
                .collect()
        } else {
            Vec::new()
        };
        // What each address offers: the kind of network (what shares a link
        // with this device is LAN) and its family (IPv6 first).
        let locals = netif::local_addresses();
        let offers: Vec<(hostaddr::AddressKind, u8)> = candidates
            .iter()
            .map(|a| (a.kind_with(|ip| netif::on_link(ip, &locals)), a.family_rank()))
            .collect();
        let best = offers
            .iter()
            .min()
            .copied()
            .unwrap_or((hostaddr::AddressKind::Other, u8::MAX));

        let (tx, rx) = mpsc::channel();
        for (index, address) in candidates.iter().enumerate() {
            let mut client = self.nvhttp_at(record, address);
            let delay =
                (offers[index].0 != hostaddr::AddressKind::Lan && candidates.len() > 1).then_some(OFF_LAN_DELAY);
            let tx = tx.clone();
            let spawned = std::thread::Builder::new().name("hestia-probe".into()).spawn(move || {
                if let Some(delay) = delay {
                    std::thread::sleep(delay);
                }
                let result = match client.server_info() {
                    Ok(info) => Ok((client, info)),
                    Err(e) => Err(e.to_string()),
                };
                // The receiver is gone once a better address answered.
                let _ = tx.send((index, result));
            });
            if let Err(e) = spawned {
                warn!("could not check {}: {e}", address.address);
            }
        }
        drop(tx);

        let mut answers: Vec<(hostaddr::Answer, NvHttpClient, ServerInfo)> = Vec::new();
        let mut errors: Vec<(usize, String)> = Vec::new();
        let mut taken = Vec::new();
        let mut deadline = within.map(|limit| Instant::now() + limit);
        loop {
            let message = match deadline {
                None => rx.recv().ok(),
                Some(deadline) => rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok(),
            };
            let Some((index, result)) = message else { break };
            let address = &candidates[index];
            let (client, info) = match result {
                Ok(answer) => answer,
                Err(e) => {
                    log::debug!("{} at {}: {e}", record.name, address.address);
                    errors.push((index, e));
                    continue;
                }
            };
            if !info.unique_id.is_empty() && others.contains(&info.unique_id) {
                info!(
                    "{} now answers as another known host ({}); forgetting it for {}",
                    address.address, info.hostname, record.name
                );
                taken.push((address.clone(), info.unique_id));
                continue;
            }
            let answer = hostaddr::Answer {
                index,
                kind: offers[index].0,
                family: offers[index].1,
                verified: info.paired,
                same_host: !record.has_unique_id() || info.unique_id.is_empty() || info.unique_id == record.id,
            };
            let ideal = answer.is_ideal(pinned, best);
            if answer.same_host {
                let grace = Instant::now() + PROBE_GRACE;
                deadline = Some(deadline.map_or(grace, |limit| limit.min(grace)));
            }
            answers.push((answer, client, info));
            if ideal {
                break;
            }
        }

        let picked = hostaddr::pick(&answers.iter().map(|(a, ..)| *a).collect::<Vec<_>>());
        let mut stranger = None;
        let answer = picked.and_then(|i| {
            let (answer, client, info) = answers.swap_remove(i);
            let address = candidates[answer.index].clone();
            if pinned && !answer.same_host && !answer.verified {
                stranger = Some((address, client.https_port(), info));
                return None;
            }
            if answer.index != 0 {
                info!("{} answers at {} now", record.name, address.address);
            }
            Some((address, client, info))
        });
        let different =
            |address: &HostAddress, name: &str| format!("{} now answers as a different host ({name})", address.address);
        let error = if answer.is_some() {
            None
        } else if let Some((address, _, info)) = &stranger {
            Some(different(address, &info.hostname))
        } else if let Some(other) = answers.first() {
            Some(different(&candidates[other.0.index], &other.2.hostname))
        } else {
            // The address in use says the most about why the host is offline.
            Some(
                errors
                    .into_iter()
                    .min_by_key(|(index, _)| *index)
                    .map(|(_, e)| e)
                    .unwrap_or_else(|| "host did not answer".into()),
            )
        };
        Probe {
            answer,
            taken,
            stranger,
            error,
        }
    }

    /// Applies a probe only while the saved host is still at the address it
    /// used when the check started, including when none of its addresses answered.
    fn save_probe(&self, checked: &HostRecord, probe: &Probe) -> Result<HostRecord> {
        self.change_hosts(|hosts| Self::apply_probe(hosts, checked, probe))
    }

    fn apply_probe(hosts: &mut Vec<HostRecord>, checked: &HostRecord, probe: &Probe) -> Result<HostRecord> {
        let mut updated = hosts
            .iter()
            .find(|host| host.id == checked.id)
            .cloned()
            .ok_or_else(|| CoreError::UnknownHost(checked.id.clone()))?;
        if updated.known_addresses() != checked.known_addresses() {
            return Err(CoreError::HostChanged);
        }
        if probe.answer.is_none() && probe.taken.is_empty() && probe.stranger.is_none() {
            return Ok(updated);
        }

        for (taken, _) in &probe.taken {
            updated.forget_address(&taken.address);
        }
        if let Some((address, client, info)) = &probe.answer {
            updated.set_active(address.clone());
            if !info.unique_id.is_empty() {
                updated.id = info.unique_id.clone();
            }
            if !info.hostname.is_empty() {
                updated.name = info.hostname.clone();
            }
            updated.https_port = client.https_port();
            updated.mac = info.mac.clone().or(updated.mac);
            updated.last_seen = Some(now_secs());
        }

        // A new address of a known host can merge into its paired record.
        let updated = store_merged(hosts, &checked.id, updated);
        for (address, id) in &probe.taken {
            if let Some(owner) = hosts.iter_mut().find(|h| h.id == *id && h.id != updated.id) {
                owner.remember_address(HostAddress {
                    label: None,
                    ..address.clone()
                });
            }
        }
        if let Some((address, https_port, info)) = &probe.stranger {
            info!(
                "{} answers as another host ({}); keeping the pairing of {}",
                address.address, info.hostname, updated.name
            );
            store_merged(hosts, "", HostRecord::at(address, *https_port, info));
        }
        Ok(updated)
    }

    /// Talks to the host: `/serverinfo` on every address it is known by, and
    /// for paired Hermes hosts the Hestia capabilities. Updates the stored
    /// record (id, name, ports, the address in use...), merging it with
    /// another record of the same host.
    pub fn refresh(&self, id: &str) -> Result<HostSnapshot> {
        let mut record = self.host(id)?;
        let mut probe = self.probe(&record, None);
        let record = match self.save_probe(&record, &probe) {
            // Discovery found another address meanwhile: that one may be the
            // one that answers. Once is enough, the next check comes anyway.
            Err(CoreError::HostChanged) => {
                record = self.host(id)?;
                probe = self.probe(&record, None);
                self.save_probe(&record, &probe)?
            }
            saved => saved?,
        };
        let Some((_, mut client, mut info)) = probe.answer else {
            let answered_by = probe.stranger.map(|(.., info)| info.unique_id);
            return Ok(HostSnapshot {
                paired: record.is_paired(),
                record,
                online: false,
                info: None,
                capabilities: None,
                diagnostics: None,
                error: probe.error,
                answered_by: answered_by.or_else(|| probe.taken.pop().map(|(_, id)| id)),
            });
        };

        if record.is_paired() && !client.is_pinned() {
            // We only learned this is a paired host from the answer (over
            // plain HTTP): ask again with its certificate for the real status.
            client.set_server_cert(record.server_cert_der());
            match client.server_info() {
                Ok(fresh) => info = fresh,
                Err(e) => info.secure_error = Some(e.to_string()),
            }
        }

        // When only the HTTPS port failed (busy host, blocked port), plain
        // HTTP can't tell whether we're paired: keep what we know.
        let paired = record.is_paired() && (info.paired || info.secure_error.is_some());
        let capabilities = if paired {
            match HestiaApi::new(&client).capabilities() {
                Ok(caps) if caps.is_compatible() => Some(caps),
                Ok(caps) => {
                    info!(
                        "{} speaks Hestia protocol {}, which we don't",
                        record.name, caps.hestia_protocol
                    );
                    None
                }
                Err(e) => {
                    log::debug!("no Hestia API on {}: {e}", record.name);
                    None
                }
            }
        } else {
            None
        };
        // Readiness preflight for the host health badge (best effort: the
        // endpoint can be permission-gated or absent on older Hermes).
        let diagnostics = capabilities
            .as_ref()
            .and_then(|_| match HestiaApi::new(&client).host_diagnostics() {
                Ok(d) => Some(d),
                Err(e) => {
                    log::debug!("Hermes diagnostics unavailable on {}: {e}", record.name);
                    None
                }
            });

        Ok(HostSnapshot {
            record,
            online: true,
            paired,
            info: Some(info),
            capabilities,
            diagnostics,
            error: None,
            answered_by: None,
        })
    }

    /// Looks for a paired host at all its addresses after the one in use
    /// failed, and uses the one that answers from now on. An answer that is
    /// not paired with us is ignored: on another network, something else may
    /// be at the old address. Quicker than [`refresh`](Self::refresh), and
    /// nothing to do for a host with a single address.
    pub fn find_address(&self, id: &str) -> Result<()> {
        let record = self.host(id)?;
        if !record.is_paired() || record.known_addresses().len() < 2 {
            return Ok(());
        }
        let probe = self.probe(&record, Some(FIND_ADDRESS_LIMIT));
        if matches!(&probe.answer, Some((_, _, info)) if info.paired && info.secure_error.is_none()) {
            self.save_probe(&record, &probe)?;
        }
        Ok(())
    }

    /// Whether the host refuses our certificate now. A host that doesn't
    /// answer within a second or two says nothing about it.
    pub fn pairing_refused(&self, id: &str) -> bool {
        let Ok(record) = self.host(id) else { return false };
        let mut client = self.nvhttp(&record);
        client.set_timeout(Duration::from_secs(1));
        record.is_paired()
            && client
                .server_info()
                .is_ok_and(|info| !info.paired && info.secure_error.is_none())
    }

    // ------------------------------------------------------------------
    // Pairing
    // ------------------------------------------------------------------

    /// Pairs with the host. With `otp_passphrase` = None, `pin` must be typed
    /// into the host's web UI while this call blocks. With a passphrase, `pin`
    /// and passphrase are the one-time values the host displayed.
    ///
    /// Returns the outcome and the host's id afterwards (a placeholder id is
    /// replaced by the host's unique id once known).
    pub fn pair(&self, id: &str, pin: &PairingPin, otp_passphrase: Option<&str>) -> Result<(PairingOutcome, String)> {
        let record = self.host(id)?;
        let mut client = self.nvhttp(&record);
        client.set_server_cert(None);
        let info = client.server_info()?;
        let outcome = client.pair(info.major_version(), pin, otp_passphrase)?;
        let mut final_id = record.id.clone();
        if let PairingOutcome::Paired { server_cert_der } = &outcome {
            let cert_pem = pem::encode("CERTIFICATE", server_cert_der);
            let https_port = client.https_port();
            let host_id = record.id.clone();
            final_id = self.update_hosts(|hosts| {
                let Some(mut paired) = hosts.iter().find(|h| h.id == host_id).cloned() else {
                    return host_id.clone();
                };
                let another = !info.unique_id.is_empty() && info.unique_id != host_id;
                let mut old_id = host_id.as_str();
                if another && paired.is_paired() && paired.has_unique_id() {
                    // Not the host we have a pairing with, which stays.
                    paired = HostRecord::at(&paired.active_address(), https_port, &info);
                    old_id = "";
                }
                paired.server_cert_pem = Some(cert_pem);
                paired.https_port = https_port;
                if !info.unique_id.is_empty() {
                    paired.id = info.unique_id.clone();
                }
                if !info.hostname.is_empty() {
                    paired.name = info.hostname.clone();
                }
                // Another record of the same host (an older pairing, another
                // address of it) merges in; this pairing wins.
                store_merged(hosts, old_id, paired).id
            })?;
        }
        Ok((outcome, final_id))
    }

    /// Asks the host to drop a pending pairing attempt (best effort).
    pub fn cancel_pairing(&self, id: &str) {
        if let Ok(record) = self.host(id) {
            self.nvhttp(&record).cancel_pairing();
        }
    }

    // ------------------------------------------------------------------
    // Apps & sessions
    // ------------------------------------------------------------------

    pub fn apps(&self, id: &str) -> Result<Vec<AppInfo>> {
        self.app_library(id).map(|(_, apps)| apps)
    }

    /// List apps and return the same paired client for subsequent library artwork reads.
    pub fn app_library(&self, id: &str) -> Result<(NvHttpClient, Vec<AppInfo>)> {
        let client = self.nvhttp(&self.host(id)?);
        let apps = client.app_list()?;
        Ok((client, apps))
    }

    pub fn box_art(&self, id: &str, app_id: u32) -> Result<Vec<u8>> {
        let record = self.host(id)?;
        Ok(self.nvhttp(&record).box_art(app_id)?)
    }

    pub fn capabilities(&self, id: &str) -> Result<Capabilities> {
        let record = self.host(id)?;
        Ok(HestiaApi::new(&self.nvhttp(&record)).capabilities()?)
    }

    /// Measure the paired host’s UDP media path without launching an app.
    /// `bitrate_kbps` is zero for the adaptive bitrate, `cap_kbps` is zero for
    /// a network without a ceiling.
    pub fn test_media_route(
        &self,
        id: &str,
        bitrate_kbps: u32,
        cap_kbps: u32,
        packet_size: u32,
    ) -> Result<hestia_stream::media_probe::ProbeReport> {
        use hestia_stream::media_probe;

        let tested_kbps = probe_rate_kbps(&self.settings_for_host(id).0, bitrate_kbps, cap_kbps);
        let (peer, offer) = self
            .with_api(id, |api| api.start_media_probe(tested_kbps, packet_size))?
            .map_err(|e| CoreError::Invalid(format!("could not start bandwidth test: {e}")))?;
        let key: [u8; 16] = hestia_crypto::hex::decode(&offer.key)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| CoreError::Invalid("invalid media probe key".into()))?;
        let mut report = media_probe::measure(peer, key, offer.packets, offer.interval_ms, tested_kbps, packet_size)
            .map_err(|e| CoreError::Invalid(format!("media test failed: {e}")))?;
        report.requested_kbps = bitrate_kbps;
        Ok(report)
    }

    /// Runs `f` with a Hestia API handle for the host.
    pub fn with_api<R>(&self, id: &str, f: impl FnOnce(&HestiaApi<'_>) -> R) -> Result<R> {
        let record = self.host(id)?;
        let client = self.nvhttp(&record);
        Ok(f(&HestiaApi::new(&client)))
    }

    /// Fetch capabilities from the paired host without preparing a session.
    pub fn query_server_info(&self, id: &str) -> Result<ServerInfo> {
        let record = self.host(id)?;
        if !record.is_paired() {
            return Err(CoreError::Host(hestia_nvhttp::NvHttpError::NotPaired));
        }
        let info = self.nvhttp(&record).server_info()?;
        if !info.paired {
            return Err(CoreError::Invalid(info.secure_error.unwrap_or_else(|| {
                "The host did not confirm the paired connection.".to_owned()
            })));
        }
        Ok(info)
    }

    /// Starts (or resumes) an app with the current settings. On Hermes the
    /// session is prepared first through the Hestia API.
    pub fn launch(&self, id: &str, app_id: u32, device: &DeviceInfo) -> Result<LaunchedSession> {
        self.launch_with(id, app_id, device, self.settings())
    }

    /// Like [`launch`](Self::launch) with one-off settings (not persisted).
    pub fn launch_with(
        &self,
        id: &str,
        app_id: u32,
        device: &DeviceInfo,
        settings: StreamSettings,
    ) -> Result<LaunchedSession> {
        self.launch_with_video(id, app_id, device, &|| true, |_| Ok((settings, ())))
            .map(|(session, ())| session)
    }

    /// Select effective playback settings using the same server information
    /// as the upcoming prepare, launch or resume request.
    pub fn launch_with_video<T>(
        &self,
        id: &str,
        app_id: u32,
        device: &DeviceInfo,
        wanted: &dyn Fn() -> bool,
        select: impl FnOnce(&ServerInfo) -> Result<(StreamSettings, T)>,
    ) -> Result<(LaunchedSession, T)> {
        self.launch_with_video_options(id, app_id, device, MediaMirrorRequest::Off, wanted, select)
    }

    /// [`launch_with_video`](Self::launch_with_video) that waits only
    /// `answer_within` for the host to start or resume the app. Below
    /// [`LAUNCH_TIMEOUT`] the caller also asks again itself, so a host busy
    /// with an earlier launch is an error right away. `select` also says which
    /// media offer to ask the host for.
    pub fn launch_with_video_within<T>(
        &self,
        id: &str,
        app_id: u32,
        device: &DeviceInfo,
        wanted: &dyn Fn() -> bool,
        answer_within: Duration,
        select: impl FnOnce(&ServerInfo) -> Result<(StreamSettings, MediaMirrorRequest, T)>,
    ) -> Result<(LaunchedSession, T)> {
        self.launch_within(id, app_id, device, wanted, answer_within, select)
    }

    /// Opt in to an experimental mirrored media offer for this launch only.
    /// The regular GameStream configuration is still returned.
    pub fn launch_with_media_mirror(
        &self,
        id: &str,
        app_id: u32,
        device: &DeviceInfo,
        settings: StreamSettings,
    ) -> Result<LaunchedSession> {
        self.launch_with_video_options(id, app_id, device, MediaMirrorRequest::Native, &|| true, |_| {
            Ok((settings, ()))
        })
        .map(|(session, ())| session)
    }

    /// Request a media offer for one enrolled browser while starting a GameStream session.
    pub fn launch_with_browser_media_mirror(
        &self,
        id: &str,
        app_id: u32,
        device: &DeviceInfo,
        settings: StreamSettings,
        public_key: [u8; 65],
    ) -> Result<LaunchedSession> {
        self.launch_with_video_options(
            id,
            app_id,
            device,
            MediaMirrorRequest::Browser(public_key),
            &|| true,
            |_| Ok((settings, ())),
        )
        .map(|(session, ())| session)
    }

    /// Request a browser mirror with controller input for this paired launch.
    pub fn launch_with_browser_gamepad_mirror(
        &self,
        id: &str,
        app_id: u32,
        device: &DeviceInfo,
        settings: StreamSettings,
        public_key: [u8; 65],
    ) -> Result<LaunchedSession> {
        self.launch_with_video_options(
            id,
            app_id,
            device,
            MediaMirrorRequest::BrowserGamepad(public_key),
            &|| true,
            |_| Ok((settings, ())),
        )
        .map(|(session, ())| session)
    }

    /// [`launch_with_video`](Self::launch_with_video) that can also ask for
    /// an experimental mirrored media offer.
    pub fn launch_with_video_options<T>(
        &self,
        id: &str,
        app_id: u32,
        device: &DeviceInfo,
        media_mirror: MediaMirrorRequest,
        wanted: &dyn Fn() -> bool,
        select: impl FnOnce(&ServerInfo) -> Result<(StreamSettings, T)>,
    ) -> Result<(LaunchedSession, T)> {
        self.launch_within(id, app_id, device, wanted, LAUNCH_TIMEOUT, |info| {
            let (settings, video) = select(info)?;
            Ok((settings, media_mirror, video))
        })
    }

    fn launch_within<T>(
        &self,
        id: &str,
        app_id: u32,
        device: &DeviceInfo,
        wanted: &dyn Fn() -> bool,
        answer_within: Duration,
        select: impl FnOnce(&ServerInfo) -> Result<(StreamSettings, MediaMirrorRequest, T)>,
    ) -> Result<(LaunchedSession, T)> {
        let record = self.host(id)?;
        if !record.is_paired() {
            return Err(CoreError::Host(hestia_nvhttp::NvHttpError::NotPaired));
        }
        let mut client = self.nvhttp(&record);
        client.set_launch_timeout(answer_within);
        // The paired GameStream and Hestia API listeners are independent.
        // Start the read-only probe now, but validate server info and select
        // video settings before using it to prepare anything on the host.
        let probe_client = self.nvhttp(&record);
        let capabilities_probe = std::thread::Builder::new()
            .name("hestia-launch-capabilities".into())
            .spawn(move || HestiaApi::new(&probe_client).capabilities());
        let mut server_info = client.server_info()?;
        if !server_info.paired {
            return Err(CoreError::Host(match server_info.secure_error.take() {
                // HTTPS did not answer, so the reply came over plain HTTP,
                // which never says paired.
                Some(why) => hestia_nvhttp::NvHttpError::Io(std::io::Error::other(why)),
                None => hestia_nvhttp::NvHttpError::NotPaired,
            }));
        }
        if server_info.is_busy() && server_info.current_game != app_id {
            return Err(CoreError::Invalid(
                "another app is running on this host; quit it first".into(),
            ));
        }

        let (settings, media_mirror, video) = select(&server_info)?;
        if settings.codec == CodecPreference::PyroWave {
            if settings.video_range.is_hdr() && !server_info.pyrowave_hdr10 {
                return Err(CoreError::Invalid(
                    "PyroWave requires SDR. Turn off HDR in stream settings.".into(),
                ));
            }
            if server_info.codec_mode_support & hestia_nvhttp::codecs::SCM_PYROWAVE == 0 {
                return Err(CoreError::Invalid(
                    "The host does not advertise PyroWave. Enable it in Hermes or choose another codec.".into(),
                ));
            }
        }

        let mut request = LaunchRequest::new(app_id, settings.width, settings.height, settings.fps);
        request.optimize_game_settings = settings.optimize_game_settings;
        request.play_audio_on_host = settings.play_audio_on_host;
        request.audio = match settings.audio {
            AudioLayout::Stereo => AudioConfig::Stereo,
            AudioLayout::Surround51 => AudioConfig::Surround51,
            AudioLayout::Surround71 => AudioConfig::Surround71,
        };
        request.hdr = settings.video_range.is_hdr();
        request.virtual_display = settings.virtual_display && server_info.virtual_display_capable;
        request.prefer_vulkan_video = settings.prefers_vulkan_encoder();
        request.strict_gpu_only = settings.strict_gpu_only;
        request.media_mirror = media_mirror;
        if settings.scale_factor != 100 {
            request.scale_factor = Some(settings.scale_factor);
        }

        let capabilities = capabilities_probe
            .ok()
            .and_then(|probe| probe.join().ok())
            .unwrap_or_else(|| HestiaApi::new(&client).capabilities());
        let (prepared, prepare_error) =
            match self.prepare_hermes_session(&client, &settings, device, app_id, capabilities) {
                Ok(prepared) => (prepared, None),
                Err(why) => {
                    warn!("Hermes session not prepared, continuing with plain GameStream: {why}");
                    (None, Some(why))
                }
            };

        let patience = if answer_within < LAUNCH_TIMEOUT {
            Duration::ZERO
        } else {
            LAUNCH_PENDING_WAIT
        };
        let response = launch_when_free(wanted, patience, || {
            if server_info.is_busy() {
                client.resume(&request)
            } else {
                client.launch(&request)
            }
        })
        .inspect_err(|_| {
            if prepared.is_some() {
                release_hermes_session(&client);
            }
        })?;
        if let Err(why) = strict_gpu_only_confirmed(request.strict_gpu_only, response.strict_gpu_only) {
            // Not one that ran before: it may hold a game.
            if !response.resumed
                && let Err(e) = client.quit_app()
            {
                warn!("the app just started keeps running on {}: {e}", record.name);
            }
            if prepared.is_some() {
                release_hermes_session(&client);
            }
            return Err(why);
        }
        if let Some(codec_mode_support) = response.codec_mode_support {
            server_info.codec_mode_support = codec_mode_support;
        }
        info!("session started on {}: {}", record.name, response.session_url);

        Ok((
            LaunchedSession {
                host: record,
                request,
                response,
                server_info,
                prepared,
                prepare_error,
                settings,
            },
            video,
        ))
    }

    fn prepare_hermes_session(
        &self,
        client: &NvHttpClient,
        settings: &StreamSettings,
        device: &DeviceInfo,
        app_id: u32,
        capabilities: hestia_api::Result<Capabilities>,
    ) -> Result<Option<SessionPrepareResponse>, String> {
        let api = HestiaApi::new(client);
        let Some(caps) = session_prepare_capabilities(capabilities)? else {
            return Ok(None);
        };
        // Hermes rejects (400) rather than negotiates: check what it says it
        // accepts and explain, instead of sending something it will refuse.
        check_prepare_limits(&caps.limits, settings)?;
        let features = &caps.features;
        let hdr = settings.video_range.is_hdr() && features.hdr_mode_control;
        let request = SessionPrepareRequest {
            client: ClientDescription {
                name: "Hestia".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                platform: hermes_platform(device.platform).into(),
                display_width: device.display_width,
                display_height: device.display_height,
                refresh_rate: device.refresh_rate,
                hdr,
            },
            stream: StreamRequest {
                requested_width: settings.width,
                requested_height: settings.height,
                requested_fps: settings.fps,
                codec: settings.codec.api_name().into(),
                bitrate_kbps: prepare_bitrate_kbps(settings),
                hdr_mode: if hdr { "hdr" } else { "sdr" }.into(),
                scale_factor: if features.scale_factor {
                    settings.scale_factor
                } else {
                    100
                },
            },
            virtual_display: VirtualDisplayRequest {
                enabled: features.virtual_display && settings.virtual_display,
                backend: "auto".into(),
                desktop_integration: "auto".into(),
                recover_physical_monitor: features.display_recovery,
            },
            app: AppRequest {
                id: app_id.to_string(),
                launch_mode: if features.gamescope_session && settings.launch_mode == LaunchMode::Gamescope {
                    "gamescope"
                } else {
                    "normal"
                }
                .into(),
            },
        };
        match api.prepare_session(&request) {
            Ok(prepared) => {
                for warning in &prepared.warnings {
                    warn!("Hermes session warning: {warning}");
                }
                for notice in prepared.user_notices() {
                    warn!("Hermes notice: {notice}");
                }
                Ok(Some(prepared))
            }
            Err(e) => Err(if e.is_permission_denied() {
                "this device is not allowed to prepare sessions".to_owned()
            } else {
                e.to_string()
            }),
        }
    }

    /// Claims the preparation for a streaming launch. Dropping this before
    /// connecting also rolls back a launch cancelled by the local client.
    pub fn stream_host(&self, launch: &LaunchedSession) -> StreamHost {
        StreamHost {
            hermes: launch.prepared.as_ref().map(|_| self.nvhttp(&launch.host)),
        }
    }

    /// Hermes: releases this client's prepared session (virtual display,
    /// Gamescope session) when its stream ends. Best effort; plain hosts and
    /// errors are ignored. Only this client's session is affected.
    pub fn end_hermes_session(&self, id: &str) {
        let Ok(record) = self.host(id) else { return };
        let client = self.nvhttp(&record);
        let api = HestiaApi::new(&client);
        if api.capabilities().is_ok_and(|c| c.is_compatible()) {
            match api.stop_session() {
                Ok(()) => info!("Hermes session on {} stopped", record.name),
                Err(e) => log::debug!("Hermes session stop failed: {e}"),
            }
        }
    }

    /// The host's web UI (Hermes/Sunshine/Apollo serve it on the HTTP port + 1).
    pub fn web_ui_url(&self, id: &str) -> Result<String> {
        let record = self.host(id)?;
        let host = if record.address.contains(':') && !record.address.starts_with('[') {
            format!("[{}]", record.address)
        } else {
            record.address.clone()
        };
        Ok(format!("https://{host}:{}", record.http_port + 1))
    }

    /// Quits the running app (and, on Hermes, clears the prepared session).
    pub fn quit(&self, id: &str) -> Result<()> {
        let record = self.host(id)?;
        let client = self.nvhttp(&record);
        let api = HestiaApi::new(&client);
        if api.capabilities().is_ok_and(|c| c.is_compatible()) {
            if let Err(e) = api.stop_session() {
                log::debug!("Hestia session stop failed: {e}");
            }
        }
        client.quit_app()?;
        Ok(())
    }
}

/// Adds the stream parameters a session asked for to a report.
pub fn add_stream_config_to_report(c: &hestia_stream::StreamConfig, decoder: &str, r: &mut report::StreamReport) {
    // The address actually dialed, then the host's URL, which can name its
    // private address behind a port forward.
    let url = &c.session_url;
    let target = url.address();
    r.field(
        "Stream",
        "RTSP",
        if url.raw.is_empty() {
            target
        } else {
            format!("{target} (host sent {})", url.raw)
        },
    );
    r.field("Stream", "decoder", decoder);
    r.field("Stream", "offered formats", format!("{:?}", c.video_formats));
    r.field("Stream", "packet size", c.packet_size);
    r.field("Stream", "remote (WAN)", c.streaming_remotely);
    r.field("Stream", "media encryption policy", c.media_encryption.label());
    r.field("Stream", "microphone", if c.microphone { "requested" } else { "off" });
}

/// Adds what the RTSP handshake settled on to a report.
fn add_negotiated_to_report(n: &hestia_stream::rtsp::Negotiated, r: &mut report::StreamReport) {
    r.field("Negotiated", "video", format!("{:?}", n.video_format));
    if n.hevc_dolby_vision {
        r.field("Negotiated", "Dolby Vision Profile 8.1", "requested");
    }
    if n.hdr10plus {
        r.field(
            "Negotiated",
            "HDR10+",
            format!("requested over {:?}", n.video_format.codec),
        );
    }
    r.field(
        "Negotiated",
        "audio",
        format!(
            "{} ch, {} streams, {} ms packets{}",
            n.audio_format.channels,
            n.audio_format.streams,
            n.audio_packet_duration_ms,
            if n.audio_encrypted { ", encrypted" } else { "" }
        ),
    );
    use hestia_stream::sdp::{SS_ENC_CONTROL_V2, SS_ENC_VIDEO};
    for (channel, protected, mode) in [
        ("video protection", n.encryption_enabled & SS_ENC_VIDEO != 0, "AES-GCM"),
        ("audio protection", n.audio_encrypted, "AES-CBC"),
        (
            "control protection",
            n.encryption_enabled & SS_ENC_CONTROL_V2 != 0,
            "AES-GCM",
        ),
    ] {
        r.field("Negotiated", channel, if protected { mode } else { "unencrypted" });
    }
    r.field("Negotiated", "encryption flags", format!("{:#x}", n.encryption_enabled));
    r.field(
        "Negotiated",
        "host feature flags",
        format!("{:#x}", n.host_feature_flags),
    );
    r.field(
        "Negotiated",
        "ports",
        format!(
            "video {} · audio {} · control {}",
            n.video_port, n.audio_port, n.control_port
        ),
    );
    r.field("Negotiated", "packet size", n.packet_size);
}

/// Strict GPU-only asks the host too; a host that does not confirm it (an
/// older one ignores the request) cannot be trusted to keep the capture in
/// GPU memory, so the stream is refused rather than started.
fn strict_gpu_only_confirmed(requested: bool, confirmed: bool) -> Result<(), CoreError> {
    if requested && !confirmed {
        return Err(CoreError::Invalid(
            "Strict GPU-only is on, and this host did not confirm it keeps the stream in GPU memory. \
             Update Hermes, or turn off Strict GPU-only."
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_gpu_only_needs_the_host_to_confirm_it() {
        assert!(strict_gpu_only_confirmed(false, false).is_ok());
        assert!(strict_gpu_only_confirmed(true, true).is_ok());
        // An older host ignores the request and never confirms it.
        assert!(strict_gpu_only_confirmed(true, false).is_err());
    }

    #[test]
    fn hermes_prepare_validation() {
        assert_eq!(hermes_platform("android"), "unknown");
        assert_eq!(hermes_platform("linux"), "linux");
        let limits = hestia_api::Limits {
            max_width: 7680,
            max_height: 4320,
            max_fps: 240,
            supported_fps: vec![30, 40, 45, 60, 90, 120],
            supported_codecs: vec![],
        };
        let mut s = StreamSettings::default();
        (s.width, s.height, s.fps) = (1920, 1080, 60);
        assert_eq!(check_prepare_limits(&limits, &s), Ok(()));
        s.fps = 144;
        assert!(check_prepare_limits(&limits, &s).unwrap_err().contains("144 fps"));
        s.fps = 360;
        assert_eq!(
            check_prepare_limits(&limits, &s),
            Err("360 fps is above the host's limit of 240".into())
        );
        s.fps = 60;
        s.width = 8000;
        assert!(check_prepare_limits(&limits, &s).is_err());
        assert_eq!(check_prepare_limits(&hestia_api::Limits::default(), &s), Ok(()));
    }

    #[test]
    fn hermes_prepare_never_names_a_zero_bitrate() {
        let mut s = StreamSettings {
            bitrate_kbps: 35_000,
            ..Default::default()
        };
        assert_eq!(prepare_bitrate_kbps(&s), 35_000);
        s.bitrate_kbps = 0; // adaptive
        (s.width, s.height, s.fps) = (1920, 1080, 60);
        assert_eq!(prepare_bitrate_kbps(&s), 20_000);
    }

    #[test]
    fn the_bandwidth_test_measures_a_real_rate_on_auto() {
        let s = StreamSettings {
            width: 1920,
            height: 1080,
            fps: 60,
            ..Default::default()
        };
        assert_eq!(probe_rate_kbps(&s, 0, 0), 20_000);
        // Not more on mobile data than the user allows there.
        assert_eq!(probe_rate_kbps(&s, 0, 2_500), 2_500);
        assert_eq!(probe_rate_kbps(&s, 0, 50_000), 20_000);
        // A fixed rate is tested as it is, within the limits of the test.
        assert_eq!(probe_rate_kbps(&s, 35_000, 0), 35_000);
        assert_eq!(probe_rate_kbps(&s, 500, 0), 1_000);
        assert_eq!(probe_rate_kbps(&s, 150_000, 0), 100_000);
    }
    use hestia_stream::{StreamConfig, VideoCodec, VideoFormat};

    fn session(url: &str, codec: CodecPreference) -> LaunchedSession {
        let mut request = LaunchRequest::new(7, 1280, 720, 120);
        request.audio = AudioConfig::Surround51;
        request.remote_input_key = [9; 16];
        request.remote_input_key_id = 42;
        LaunchedSession {
            host: HostRecord {
                address: "192.168.1.20".into(),
                ..Default::default()
            },
            request,
            response: LaunchResponse {
                session_url: url.into(),
                resumed: false,
                codec_mode_support: None,
                authenticated_peer: None,
                strict_gpu_only: false,
                webtransport_media: None,
                browser_media: None,
            },
            server_info: ServerInfo {
                codec_mode_support: 0x0101,
                ..Default::default()
            },
            prepared: None,
            prepare_error: None,
            settings: StreamSettings {
                bitrate_kbps: 15_000,
                codec,
                ..Default::default()
            },
        }
    }

    #[test]
    fn launch_report_distinguishes_capability_probe_failure_from_a_missing_endpoint() {
        let unsupported = hestia_api::ApiError::Host {
            status: 404,
            code: String::new(),
            message: String::new(),
        };
        assert!(session_prepare_capabilities(Err(unsupported)).unwrap().is_none());
        let mut launch = session("rtspenc://192.168.1.20:48010", CodecPreference::Auto);
        let mut fallback = report::StreamReport::new("Desktop", 0);
        launch.add_to_report(&mut fallback);
        assert!(fallback.render().contains("not prepared (Hestia API unavailable)"));

        let timeout = hestia_api::ApiError::Transport(hestia_nvhttp::NvHttpError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "probe timed out",
        )));
        launch.response.resumed = true;
        launch.prepare_error = Some(session_prepare_capabilities(Err(timeout)).unwrap_err());
        let mut resumed = report::StreamReport::new("Desktop", 0);
        launch.add_to_report(&mut resumed);
        let rendered = resumed.render();
        assert!(rendered.contains("Hestia capabilities check failed: network error: probe timed out"));
        assert!(!rendered.contains("not a Hermes host"));
    }

    #[test]
    fn session_preparation_requires_compatible_capabilities() {
        let caps = Capabilities {
            ok: true,
            hestia_protocol: 2,
            min_client_protocol: 2,
            max_client_protocol: 3,
            ..Default::default()
        };
        let why = session_prepare_capabilities(Ok(caps.clone())).unwrap_err();
        assert!(why.contains("host protocol 2"));
        let compatible = Capabilities {
            min_client_protocol: 1,
            ..caps
        };
        assert!(session_prepare_capabilities(Ok(compatible)).unwrap().is_some());
    }

    const H264: VideoFormat = VideoFormat {
        codec: VideoCodec::H264,
        ten_bit: false,
        yuv444: false,
    };
    const HEVC: VideoFormat = VideoFormat {
        codec: VideoCodec::Hevc,
        ten_bit: false,
        yuv444: false,
    };
    const HEVC10: VideoFormat = VideoFormat {
        codec: VideoCodec::Hevc,
        ten_bit: true,
        yuv444: false,
    };

    #[test]
    fn stream_config_from_launch() {
        // This machine: a VPN may lead to any other private address.
        let s = session("rtspenc://127.0.0.1:48010", CodecPreference::Auto);
        let c = s.stream_config(&[HEVC10, HEVC, H264]).unwrap();
        assert!(c.session_url.encrypted);
        assert_eq!((c.width, c.height, c.fps, c.bitrate_kbps), (1280, 720, 120, 15_000));
        assert_eq!((c.audio_channels, c.audio_channel_mask), (6, 0x3f));
        assert_eq!((c.remote_input_key, c.remote_input_key_id), ([9; 16], 42));
        assert_eq!(c.server_codec_modes, 0x0101);
        assert!(!c.streaming_remotely);
        assert_eq!(c.packet_size, StreamConfig::LAN_PACKET_SIZE);
        // No HDR requested: 10-bit formats are not offered.
        assert_eq!(c.video_formats, vec![HEVC, H264]);
    }

    #[test]
    fn the_route_decides_whether_a_private_address_is_remote() {
        // What the route is depends on the machine that runs this.
        for (ip, host) in [("192.168.1.20", "192.168.1.20"), ("fd00::5", "[fd00::5]")] {
            let tunnel = netif::through_tunnel(ip.parse().unwrap(), &netif::local_addresses());
            let c = session(&format!("rtspenc://{host}:48010"), CodecPreference::Auto)
                .stream_config(&[H264])
                .unwrap();
            assert_eq!(c.streaming_remotely, tunnel, "{ip}");
            assert_eq!(c.packet_size == StreamConfig::WAN_PACKET_SIZE, tunnel, "{ip}");
        }
    }

    #[test]
    fn hdr_launch_offers_ten_bit_before_sdr_codec_choices() {
        // The benchmark can put a fast SDR decoder first. A saved AV1
        // preference can also coexist with HEVC as the only HDR10 decoder.
        let av1 = VideoFormat {
            codec: VideoCodec::Av1,
            ..HEVC
        };
        for codec in [CodecPreference::Auto, CodecPreference::Av1] {
            let mut launched = session("", codec);
            launched.request.hdr = true;
            let config = launched.stream_config(&[av1, H264, HEVC, HEVC10]).unwrap();
            assert_eq!(config.video_formats, [HEVC10, av1, H264, HEVC]);
        }
    }

    #[test]
    fn an_hdr_launch_the_host_streams_in_sdr_offers_eight_bit_first() {
        let av1 = VideoFormat {
            codec: VideoCodec::Av1,
            ..HEVC
        };
        let av1_10 = VideoFormat { ten_bit: true, ..av1 };
        let offered = |codec, hdr, formats: &[VideoFormat]| {
            let mut launched = session("", codec);
            launched.request.hdr = true;
            launched.prepared = Some(SessionPrepareResponse {
                virtual_display: hestia_api::PreparedDisplay {
                    hdr,
                    ..Default::default()
                },
                ..Default::default()
            });
            launched.stream_config(formats).unwrap().video_formats
        };
        let formats = [HEVC10, HEVC, av1_10, av1, H264];
        assert_eq!(
            offered(CodecPreference::Auto, false, &formats),
            [HEVC, av1, H264, HEVC10, av1_10]
        );
        assert_eq!(
            offered(CodecPreference::Av1, false, &formats),
            [av1, HEVC, H264, av1_10, HEVC10]
        );
        // The host streams HDR after all, or the decoder has nothing else.
        assert_eq!(offered(CodecPreference::Auto, true, &formats)[0], HEVC10);
        assert_eq!(offered(CodecPreference::Auto, false, &[HEVC10]), [HEVC10]);
    }

    #[test]
    fn pyrowave_is_explicit_even_with_a_multi_format_sink() {
        let pyro = VideoFormat {
            codec: VideoCodec::PyroWave,
            ..H264
        };
        for (pref, expected) in [(CodecPreference::Auto, H264), (CodecPreference::PyroWave, pyro)] {
            assert_eq!(
                session("", pref).stream_config(&[pyro, H264]).unwrap().video_formats,
                [expected]
            );
        }
        assert!(session("", CodecPreference::PyroWave).stream_config(&[H264]).is_err());
    }

    #[test]
    fn an_hdr_launch_offers_pyrowave_in_ten_bits_only() {
        let pyro = VideoFormat {
            codec: VideoCodec::PyroWave,
            ..H264
        };
        let ten = VideoFormat { ten_bit: true, ..pyro };
        let offered = |hdr, capable, formats: &[VideoFormat]| {
            let mut launched = session("", CodecPreference::PyroWave);
            launched.request.hdr = hdr;
            launched.server_info.pyrowave_hdr10 = capable;
            launched.stream_config(formats).ok().map(|c| c.video_formats)
        };
        assert_eq!(offered(true, true, &[pyro, ten, HEVC10]), Some(vec![ten]));
        assert_eq!(offered(true, true, &[pyro]), None);
        assert_eq!(offered(true, false, &[pyro, ten]), None);
        for capable in [true, false] {
            assert_eq!(offered(false, capable, &[pyro, ten]), Some(vec![pyro]));
        }
    }

    #[test]
    fn host_records_saved_before_addresses_load() {
        let json = r#"{"id":"UUID","name":"cachy","address":"192.168.0.10","http_port":47989,"manual":true}"#;
        let record: HostRecord = serde_json::from_str(json).unwrap();
        assert!(record.addresses.is_empty());
        assert_eq!(record.known_addresses(), [HostAddress::new("192.168.0.10", 47989)]);
    }

    #[test]
    fn stream_config_preferences_and_fallbacks() {
        let s = session("rtsp://203.0.113.9:48010", CodecPreference::H264);
        let c = s.stream_config(&[HEVC, H264]).unwrap();
        assert_eq!(c.video_formats, vec![H264, HEVC]);
        assert!(c.streaming_remotely);
        assert_eq!(c.packet_size, StreamConfig::WAN_PACKET_SIZE);

        // Old hosts send no session URL: use the stored address.
        let c = session("", CodecPreference::Auto).stream_config(&[H264]).unwrap();
        assert_eq!(
            (c.session_url.host.as_str(), c.session_url.port),
            ("192.168.1.20", 48010)
        );

        assert!(session("", CodecPreference::Auto).stream_config(&[HEVC10]).is_err());

        // Through Tailscale the packets go into a tunnel, by IPv4 or IPv6.
        for host in ["100.101.102.103", "[fd7a:115c:a1e0::5]"] {
            let c = session(&format!("rtsp://{host}:48010"), CodecPreference::Auto)
                .stream_config(&[H264])
                .unwrap();
            assert_eq!(c.packet_size, StreamConfig::WAN_PACKET_SIZE, "{host}");
        }
    }

    #[test]
    fn stream_through_a_port_forward_uses_the_address_that_answered() {
        // Through a port forward, the host reports its private LAN address.
        let mut s = session("rtspenc://192.168.1.20:48010", CodecPreference::Auto);
        s.host.address = "203.0.113.9".into();
        s.response.authenticated_peer = Some("203.0.113.9:47984".parse().unwrap());
        let c = s.stream_config(&[H264]).unwrap();
        assert_eq!(
            (c.session_url.host.as_str(), c.session_url.port),
            ("203.0.113.9", 48010)
        );
        assert!(c.session_url.encrypted);
        assert!(c.streaming_remotely);
        let mut r = report::StreamReport::new("Desktop", 0);
        add_stream_config_to_report(&c, "test", &mut r);
        assert!(
            r.render()
                .contains("[public IPv4 1]:48010 (host sent rtspenc://192.168.1.20:48010)"),
            "{}",
            r.render()
        );
    }
}

#[cfg(test)]
mod host_records {
    use super::*;

    /// A fresh directory for one test's store.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hestia-core-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn host_records_saved_before_profiles_load() {
        // A profile missing a field (an older file) doesn't lose the host.
        let json = r#"{"hosts":[{"id":"UUID","name":"cachy","address":"192.168.0.10",
            "profile":"Couch","profiles":[{"name":"Couch","fps":120}]}]}"#;
        let stored: store::StoredHosts = serde_json::from_str(json).unwrap();
        let [record] = stored.hosts.as_slice() else {
            panic!("one host expected");
        };
        assert_eq!(record.profiles.len(), 1);
        assert_eq!(record.profiles[0].fps, 120);
        assert_eq!(record.profiles[0].width, StreamSettings::default().width);
        assert_eq!(record.display_name(), "cachy");
        assert_eq!(record.default_profile, None);
    }

    #[test]
    fn legacy_profiles_move_into_each_host_once() {
        let dir = test_dir("legacy-profiles");
        let store = Store::open(&dir).unwrap();
        let couch = profiles::StreamProfile::from_settings(
            "Couch",
            &StreamSettings {
                fps: 120,
                ..StreamSettings::default()
            },
        );
        std::fs::write(dir.join("profiles.json"), serde_json::to_vec(&[&couch]).unwrap()).unwrap();
        let own = profiles::StreamProfile::from_settings("Own", &StreamSettings::default());
        let mut hosts = vec![
            HostRecord {
                profile: Some("Couch".into()),
                ..host("A", "192.168.0.10")
            },
            HostRecord {
                profiles: vec![own.clone()],
                ..host("B", "192.168.0.11")
            },
        ];
        adopt_legacy_profiles(&store, &mut hosts);
        assert_eq!(hosts[0].profiles, [couch.clone()]);
        assert_eq!(hosts[0].profile.as_deref(), Some("Couch"));
        assert_eq!(hosts[1].profiles, [own]);
        assert_eq!(store.load_hosts().unwrap()[0].profiles, [couch]);
        assert!(!dir.join("profiles.json").exists());
        assert!(dir.join("profiles.legacy.json").exists());
        // Once: profiles a host deletes later don't come back.
        hosts[0].profiles.clear();
        adopt_legacy_profiles(&store, &mut hosts);
        assert!(hosts[0].profiles.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_host_write_keeps_the_saved_profiles_until_retry() {
        let dir = test_dir("host-write-retry");
        Store::open(&dir)
            .unwrap()
            .save_hosts(&[host("A", "192.168.0.10")])
            .unwrap();
        let client = HestiaClient::open(&dir).unwrap();
        let settings = StreamSettings {
            hardware_decoding: false,
            fps: 120,
            ..StreamSettings::default()
        };
        let hosts = dir.join("hosts.json");
        let backup = dir.join("hosts.previous");
        std::fs::rename(&hosts, &backup).unwrap();
        std::fs::create_dir(&hosts).unwrap();
        assert!(client.create_and_select_profile("A", "Desk", &settings).is_err());
        assert!(client.profiles("A").unwrap().is_empty());
        assert!(client.host("A").unwrap().profile.is_none());

        client.set_settings(settings.clone()).unwrap();
        assert!(!Store::open(&dir).unwrap().load_settings().unwrap().hardware_decoding);
        assert!(!client.settings_for_host("A").0.hardware_decoding);

        std::fs::remove_dir(&hosts).unwrap();
        std::fs::rename(&backup, &hosts).unwrap();
        client.create_and_select_profile("A", "Desk", &settings).unwrap();
        assert!(
            client
                .create_and_select_profile("A", "desk", &StreamSettings::default())
                .is_err()
        );
        let reopened = HestiaClient::open(&dir).unwrap();
        let (effective, active) = reopened.settings_for_host("A");
        assert_eq!(active.as_deref(), Some("Desk"));
        assert_eq!(effective.fps, 120);
        assert!(!effective.hardware_decoding);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_programs_can_change_the_host_list() {
        let dir = test_dir("shared-hosts");
        Store::open(&dir)
            .unwrap()
            .save_hosts(&[host("A", "192.168.0.10"), host("B", "192.168.0.11")])
            .unwrap();
        let app = HestiaClient::open(&dir).unwrap();
        let tool = HestiaClient::open(&dir).unwrap();
        tool.update_host("A", |host| {
            host.server_cert_pem = Some("paired".into());
            Ok(())
        })
        .unwrap();
        tool.forget("B").unwrap();
        app.edit_host_details("A", "Den", "", "").unwrap();
        let saved = HestiaClient::open(&dir).unwrap().hosts();
        assert_eq!(saved, app.hosts());
        assert_eq!(saved.len(), 1);
        assert!(saved[0].is_paired());
        assert_eq!(saved[0].display_name(), "Den");

        // Both at the same time.
        std::thread::scope(|scope| {
            for (name, client) in [("app", &app), ("tool", &tool)] {
                scope.spawn(move || {
                    for i in 0..50 {
                        client
                            .save_profile("A", &format!("{name} {i}"), &StreamSettings::default())
                            .unwrap();
                    }
                });
            }
        });
        assert_eq!(Store::open(&dir).unwrap().load_hosts().unwrap()[0].profiles.len(), 100);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_check_follows_what_the_other_program_saved() {
        let dir = test_dir("shared-check");
        // Nothing answers on these ports.
        let at = |port| HostAddress::new("127.0.0.1", port);
        let mut saved = host("A", "127.0.0.1");
        saved.http_port = 1;
        Store::open(&dir).unwrap().save_hosts(&[saved]).unwrap();
        let app = HestiaClient::open(&dir).unwrap();
        let tool = HestiaClient::open(&dir).unwrap();
        tool.update_host("A", |host| {
            host.http_port = 2;
            Ok(())
        })
        .unwrap();
        assert_eq!(app.host("A").unwrap().known_addresses(), [at(1)]);
        assert!(!app.refresh("A").unwrap().online);
        assert_eq!(app.host("A").unwrap().known_addresses(), [at(2)]);

        tool.forget("A").unwrap();
        assert!(matches!(app.refresh("A"), Err(CoreError::UnknownHost(_))));
        assert!(app.hosts().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_choice_from_a_newer_version_does_not_lose_the_hosts() {
        let dir = test_dir("newer-hosts");
        let settings = StreamSettings {
            fps: 120,
            codec: CodecPreference::Hevc,
            ..StreamSettings::default()
        };
        let mut saved = host("A", "192.168.0.10");
        saved.server_cert_pem = Some("paired".into());
        saved.default_profile = Some(profiles::StreamProfile::from_settings("", &settings));
        saved.profiles = vec![profiles::StreamProfile::from_settings("TV", &settings)];
        let store = Store::open(&dir).unwrap();
        store.save_hosts(&[saved]).unwrap();
        let path = dir.join("hosts.json");
        let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for profile in ["/hosts/0/default_profile", "/hosts/0/profiles/0"] {
            let profile = json.pointer_mut(profile).unwrap();
            for choice in ["codec", "preset", "audio", "video_range", "launch_mode"] {
                assert!(profile[choice].is_string(), "{choice}");
                profile[choice] = "from-the-future".into();
            }
        }
        std::fs::write(&path, json.to_string()).unwrap();

        let client = HestiaClient::open(&dir).unwrap();
        assert!(client.host("A").unwrap().is_paired());
        let (settings, _) = client.settings_for_host("A");
        assert_eq!((settings.fps, settings.codec), (120, CodecPreference::default()));
        assert_eq!(client.profiles("A").unwrap()[0].video_range, VideoRange::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn profiles_names_and_addresses_belong_to_their_host() {
        let dir = test_dir("host-profiles");
        Store::open(&dir)
            .unwrap()
            .save_hosts(&[host("A", "192.168.0.10"), host("B", "192.168.0.11")])
            .unwrap();
        let client = HestiaClient::open(&dir).unwrap();
        let tv = StreamSettings {
            width: 3840,
            height: 2160,
            ..StreamSettings::default()
        };
        assert_eq!(client.save_profile("A", " Couch  TV ", &tv).unwrap(), "Couch TV");
        client.set_host_profile("A", Some("couch tv")).unwrap();
        assert_eq!(client.host("A").unwrap().profile.as_deref(), Some("Couch TV"));
        assert!(client.set_host_profile("B", Some("Couch TV")).is_err());
        assert!(client.profiles("B").unwrap().is_empty());
        let (settings, profile) = client.settings_for_host("A");
        assert_eq!((settings.width, profile.as_deref()), (3840, Some("Couch TV")));
        assert_eq!(client.settings_for_host("B"), (client.settings(), None));

        // Saving the page goes to the profile in use, or the host's defaults.
        let fast = StreamSettings {
            fps: 120,
            ..StreamSettings::default()
        };
        client.set_host_settings("A", &fast).unwrap();
        client.set_host_settings("B", &fast).unwrap();
        assert_eq!(client.profiles("A").unwrap()[0].fps, 120);
        assert_eq!(client.settings_for_host("B").0.fps, 120);
        assert_eq!(client.settings().fps, StreamSettings::default().fps);

        client.delete_profile("A", "COUCH TV").unwrap();
        assert_eq!(client.host("A").unwrap().profile, None);

        client.edit_host_details("B", "  Desk ", "10.0.0.5:48000", "").unwrap();
        let b = client.host("B").unwrap();
        assert_eq!(b.display_name(), "Desk");
        assert_eq!(b.active_address(), HostAddress::new("192.168.0.11", DEFAULT_HTTP_PORT));
        assert!(b.known_addresses().contains(&HostAddress::new("10.0.0.5", 48000)));
        // Its own name again, with no connection edit.
        client.edit_host_details("B", "cachy", "", "").unwrap();
        assert_eq!(client.host("B").unwrap().display_name, None);
        assert!(client.edit_host_details("B", &"x".repeat(81), "10.0.0.5", "").is_err());
        assert!(matches!(
            client.edit_host_details("C", "", "10.0.0.6", ""),
            Err(CoreError::UnknownHost(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn host(id: &str, address: &str) -> HostRecord {
        HostRecord {
            id: id.into(),
            name: "cachy".into(),
            address: address.into(),
            addresses: vec![HostAddress::new(address, DEFAULT_HTTP_PORT)],
            ..Default::default()
        }
    }

    #[test]
    fn a_launch_reports_the_network_error_of_https_not_a_missing_pairing() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = test_dir("launch-secure-error");
        let http = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        // Closed again at once: nothing answers on the HTTPS port.
        let https_port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut saved = host("A", "127.0.0.1");
        saved.http_port = http.local_addr().unwrap().port();
        saved.addresses = vec![HostAddress::new("127.0.0.1", saved.http_port)];
        saved.https_port = https_port;
        let core = HestiaClient::open(&dir).unwrap();
        saved.server_cert_pem = Some(core.identity.cert_pem());
        core.update_hosts(|hosts| hosts.push(saved)).unwrap();
        std::thread::spawn(move || {
            for mut socket in http.incoming().flatten() {
                let _ = socket.read(&mut [0; 4096]);
                let body = format!(
                    "<root status_code=\"200\"><HttpsPort>{https_port}</HttpsPort><PairStatus>0</PairStatus></root>"
                );
                let _ = write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        let Err(error) = core.launch("A", 1, &DeviceInfo::default()) else {
            panic!("there is nothing to launch on");
        };
        assert!(
            matches!(&error, CoreError::Host(hestia_nvhttp::NvHttpError::Io(_))),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finding_the_address_is_short_and_ignores_an_unpaired_answer() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = test_dir("find-address");
        // The address in use now belongs to another machine: it answers over
        // plain HTTP, with another id. The second one never answers.
        let other = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let silent = TcpListener::bind(("127.0.0.2", 0)).unwrap();
        let mut saved = host("A", "127.0.0.1");
        saved.http_port = other.local_addr().unwrap().port();
        saved.addresses = vec![
            HostAddress::new("127.0.0.1", saved.http_port),
            HostAddress::new("127.0.0.2", silent.local_addr().unwrap().port()),
        ];
        saved.https_port = silent.local_addr().unwrap().port();
        let core = HestiaClient::open(&dir).unwrap();
        saved.server_cert_pem = Some(core.identity.cert_pem());
        core.update_hosts(|hosts| hosts.push(saved.clone())).unwrap();
        let https_port = saved.https_port;
        std::thread::spawn(move || {
            for mut socket in other.incoming().flatten() {
                let _ = socket.read(&mut [0; 4096]);
                let body = format!(
                    "<root status_code=\"200\"><uniqueid>B</uniqueid><HttpsPort>{https_port}</HttpsPort>\
                     <PairStatus>0</PairStatus></root>"
                );
                let _ = write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        let start = Instant::now();
        core.find_address("A").unwrap();
        assert!(start.elapsed() < FIND_ADDRESS_LIMIT * 2);
        assert_eq!(core.hosts(), std::slice::from_ref(&saved));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Answers like a host, over plain HTTP only: no HTTPS port to verify it.
    /// `id` is its unique id, empty while it is off.
    fn fake_host(id: &Arc<Mutex<String>>) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let id = id.clone();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let id = id.lock().unwrap().clone();
                if id.is_empty() {
                    continue;
                }
                let _ = socket.read(&mut [0; 4096]);
                let body = format!(
                    "<root status_code=\"200\"><hostname>{}</hostname><uniqueid>{id}</uniqueid>\
                     <HttpsPort>1</HttpsPort><PairStatus>0</PairStatus></root>",
                    id.to_lowercase()
                );
                let _ = write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        port
    }

    #[test]
    fn two_systems_on_one_pc_keep_a_pairing_each() {
        let dir = test_dir("dual-boot");
        let running = Arc::new(Mutex::new("LINUX".to_owned()));
        let port = fake_host(&running);
        let client = HestiaClient::open(&dir).unwrap();
        let mut linux = host("LINUX", "127.0.0.1");
        linux.http_port = port;
        linux.name = "linux".into();
        linux.server_cert_pem = Some(client.identity.cert_pem());
        linux.remember_address(HostAddress::new("pc.invalid", port));
        client.update_hosts(|hosts| hosts.push(linux.clone())).unwrap();
        assert!(client.refresh("LINUX").unwrap().online);

        // The other system starts, unknown so far.
        *running.lock().unwrap() = "WINDOWS".into();
        let snapshot = client.refresh("LINUX").unwrap();
        assert!(!snapshot.online);
        assert!(snapshot.error.unwrap().contains("different host (windows)"));
        assert_eq!(snapshot.answered_by.as_deref(), Some("WINDOWS"));
        let kept = client.host("LINUX").unwrap();
        assert_eq!(kept.name, "linux");
        assert_eq!(kept.server_cert_pem, linux.server_cert_pem);
        let windows = client.refresh("WINDOWS").unwrap();
        assert!(windows.online && !windows.paired);
        assert_eq!(windows.record.name, "windows");
        assert!(!windows.record.is_paired());
        assert_eq!(client.hosts().len(), 2);

        // Known by now: Linux gives the address up while it has another one.
        let snapshot = client.refresh("LINUX").unwrap();
        assert_eq!(snapshot.answered_by.as_deref(), Some("WINDOWS"));
        assert!(!client.host("LINUX").unwrap().knows("127.0.0.1"));

        // Back in Linux, asking the other one is enough to find it again.
        *running.lock().unwrap() = "LINUX".into();
        let snapshot = client.refresh("WINDOWS").unwrap();
        assert!(!snapshot.online);
        assert_eq!(snapshot.answered_by.as_deref(), Some("LINUX"));
        assert!(client.refresh("LINUX").unwrap().online);
        assert!(client.host("LINUX").unwrap().is_paired());
        // Adding the address by hand gives the one that is running.
        let added = client.add_manual(&format!("127.0.0.1:{port}")).unwrap();
        assert_eq!(added.record.id, "LINUX");
        *running.lock().unwrap() = "WINDOWS".into();
        let added = client.add_manual(&format!("127.0.0.1:{port}")).unwrap();
        assert_eq!(added.record.id, "WINDOWS");
        assert_eq!(client.hosts().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_in_capitals_tells_two_systems_on_one_pc_apart() {
        let dir = test_dir("capitals");
        let client = HestiaClient::open(&dir).unwrap();
        let mut linux = host("LINUX", "192.168.0.10");
        linux.name = "linux".into();
        let mut windows = host("WINDOWS", "192.168.0.10");
        windows.name = "DESKTOP-ABC".into();
        client.update_hosts(|hosts| hosts.extend([linux, windows])).unwrap();
        let note = client
            .note_discovered(&DiscoveredHost {
                name: "desktop-abc".into(),
                hostname: "desktop-abc.local".into(),
                addresses: vec!["192.168.0.10".parse().unwrap(), "192.168.0.11".parse().unwrap()],
                port: DEFAULT_HTTP_PORT,
            })
            .unwrap();
        assert_eq!(note.id, "WINDOWS");
        assert!(client.host("WINDOWS").unwrap().knows("192.168.0.11"));
        assert!(!client.host("LINUX").unwrap().knows("192.168.0.11"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_host_never_paired_with_takes_its_new_id() {
        let dir = test_dir("reinstalled-unpaired");
        let running = Arc::new(Mutex::new("NEW".to_owned()));
        let client = HestiaClient::open(&dir).unwrap();
        let mut old = host("OLD", "127.0.0.1");
        old.http_port = fake_host(&running);
        client.update_hosts(|hosts| hosts.push(old)).unwrap();
        let snapshot = client.refresh("OLD").unwrap();
        assert!(snapshot.online);
        assert_eq!(snapshot.record.id, "NEW");
        assert_eq!(client.hosts().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_address_found_during_a_check_is_asked_too() {
        let dir = test_dir("found-during-check");
        let running = Arc::new(Mutex::new("A".to_owned()));
        let port = fake_host(&running);
        // Its old address: something there takes the connection, says nothing
        // until discovery has found the new one, and hangs up.
        let old = std::net::TcpListener::bind(("127.0.0.2", port)).unwrap();
        let client = Arc::new(HestiaClient::open(&dir).unwrap());
        let mut saved = host("A", "127.0.0.2");
        saved.http_port = port;
        client.update_hosts(|hosts| hosts.push(saved)).unwrap();
        let discovery = client.clone();
        std::thread::spawn(move || {
            let mut found = false;
            for socket in old.incoming().flatten() {
                if !std::mem::replace(&mut found, true) {
                    discovery
                        .update_host("A", |host| {
                            host.remember_address(HostAddress::new("127.0.0.1", port));
                            Ok(())
                        })
                        .unwrap();
                }
                drop(socket);
            }
        });
        let snapshot = client.refresh("A").unwrap();
        assert!(snapshot.online, "{:?}", snapshot.error);
        assert_eq!(snapshot.record.address, "127.0.0.1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adding_connections_keeps_one_paired_host_after_reopening() {
        let dir = test_dir("paired-host-connections");
        let core = HestiaClient::open(&dir).unwrap();
        let mut paired = host("paired-host", "192.168.1.10");
        let pinned_certificate = core.identity.cert_pem();
        paired.server_cert_pem = Some(pinned_certificate.clone());
        let host_id = paired.id.clone();
        core.update_hosts(|hosts| hosts.push(paired)).unwrap();

        core.edit_host_details(&host_id, "Haven", "haven.example.net:48089", "Public Wi-Fi")
            .unwrap();
        core.edit_host_details(&host_id, "Haven", "100.101.102.103", "Tailscale")
            .unwrap();
        core.edit_host_details(&host_id, "Haven", "HAVEN.example.net:47989", "")
            .unwrap();
        let before = core.host(&host_id).unwrap();
        assert!(
            core.edit_host_details(&host_id, "Changed", "https://", "Invalid")
                .is_err()
        );
        assert_eq!(core.host(&host_id).unwrap(), before);
        drop(core);

        let core = HestiaClient::open(&dir).unwrap();
        assert_eq!(core.hosts().len(), 1);
        let saved = core.host(&host_id).unwrap();
        assert_eq!(saved.server_cert_pem.as_deref(), Some(pinned_certificate.as_str()));
        assert_eq!(
            saved.active_address(),
            HostAddress::new("192.168.1.10", DEFAULT_HTTP_PORT)
        );
        assert_eq!(saved.known_addresses().len(), 3);
        assert!(
            saved
                .known_addresses()
                .iter()
                .any(|address| { address.is("100.101.102.103") && address.label.as_deref() == Some("Tailscale") })
        );
        let direct = saved
            .known_addresses()
            .into_iter()
            .find(|address| address.is("haven.example.net"))
            .unwrap();
        assert_eq!(direct.http_port, 47989);
        assert_eq!(direct.label.as_deref(), Some("Public Wi-Fi"));
        let probe = Probe {
            answer: Some((
                direct.clone(),
                core.nvhttp_at(&saved, &direct),
                ServerInfo {
                    unique_id: host_id.clone(),
                    paired: true,
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        let switched = core.save_probe(&saved, &probe).unwrap();
        assert_eq!(switched.id, host_id);
        assert!(switched.active_address().is(&direct.address));
        assert_eq!(switched.known_addresses()[0].label, direct.label);
        // The app library's client still authenticates the same paired host,
        // even after the winning connection changes.
        assert_eq!(core.nvhttp(&switched).server_cert(), core.nvhttp(&saved).server_cert());
        assert!(core.nvhttp(&switched).is_pinned());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_manual_adds_save_one_host() {
        let dir = test_dir("concurrent-manual-adds");
        let client = HestiaClient::open(&dir).unwrap();
        let address = HostAddress::new("192.168.0.10", DEFAULT_HTTP_PORT);
        let ready = std::sync::Barrier::new(2);
        let (first, second) = std::thread::scope(|scope| {
            let add = || {
                ready.wait();
                client.save_manual_address(address.clone()).unwrap()
            };
            let first = scope.spawn(add);
            let second = scope.spawn(add);
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_eq!(first, second);
        let hosts = client.hosts();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].id, first);
        assert_eq!(hosts[0].active_address(), address);
        assert_eq!(Store::open(&dir).unwrap().load_hosts().unwrap(), hosts);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_server_on_the_same_pc_keeps_its_own_record() {
        let dir = test_dir("two-servers-one-address");
        let store = Store::open(&dir).unwrap();
        let mut first = host("FIRST", "192.168.0.10");
        first.server_cert_pem = Some("CERT".into());
        store.save_hosts(std::slice::from_ref(&first)).unwrap();
        let client = HestiaClient::open(&dir).unwrap();
        let second = HostAddress::new("192.168.0.10", 48489);

        // The address and port we know is that host; another port isn't yet.
        assert_eq!(client.save_manual_address(first.active_address()).unwrap(), "FIRST");
        let id = client.save_manual_address(second.clone()).unwrap();
        assert_ne!(id, "FIRST");
        assert_eq!(client.host("FIRST").unwrap(), first);
        assert_eq!(client.host(&id).unwrap().active_address(), second);

        // It answered as a host of its own, on the same PC.
        let mut pending = client.host(&id).unwrap();
        pending.name = "cachy".into();
        client
            .update_hosts(|hosts| store_merged(hosts, &id, answered(&pending, "SECOND")))
            .unwrap();
        assert_eq!(client.hosts().len(), 2);
        assert_eq!(client.save_manual_address(second.clone()).unwrap(), "SECOND");

        // Both announce themselves by the PC's name.
        let found = |ip: &str, port| DiscoveredHost {
            name: "cachy".into(),
            port,
            hostname: "cachy.local".into(),
            addresses: vec![ip.parse().unwrap()],
        };
        for (port, id) in [(48489, "SECOND"), (47989, "FIRST")] {
            let note = client.note_discovered(&found("192.168.0.10", port)).unwrap();
            assert_eq!((note.id.as_str(), note.learned_address), (id, false));
        }
        // The PC's new lease: each server is still told apart by its port.
        for (port, id) in [(48489, "SECOND"), (47989, "FIRST")] {
            let note = client.note_discovered(&found("192.168.0.11", port)).unwrap();
            assert_eq!((note.id.as_str(), note.learned_address), (id, true));
        }
        let first = client.host("FIRST").unwrap();
        assert!(first.is_paired());
        assert_eq!(
            first.known_addresses(),
            [
                HostAddress::new("192.168.0.10", 47989),
                HostAddress::new("192.168.0.11", 47989)
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_host_on_a_new_port_keeps_its_pairing_once_it_answers() {
        let dir = test_dir("host-changed-port");
        let mut paired = host("UUID", "192.168.0.10");
        paired.server_cert_pem = Some("CERT".into());
        Store::open(&dir)
            .unwrap()
            .save_hosts(std::slice::from_ref(&paired))
            .unwrap();
        let client = HestiaClient::open(&dir).unwrap();
        let moved = HostAddress::new("192.168.0.10", 48000);

        // No answer yet: the pairing and the port that worked are untouched.
        let id = client.save_manual_address(moved.clone()).unwrap();
        assert_eq!(client.host("UUID").unwrap(), paired);

        let pending = client.host(&id).unwrap();
        let merged = client
            .update_hosts(|hosts| store_merged(hosts, &id, answered(&pending, "UUID")))
            .unwrap();
        assert_eq!(client.hosts(), std::slice::from_ref(&merged));
        assert!(merged.is_paired());
        assert_eq!(merged.known_addresses(), [moved]);

        // A port mistyped before any answer is corrected, not kept beside it.
        let typo = client
            .save_manual_address(HostAddress::new("192.168.0.20", 4798))
            .unwrap();
        let retyped = HostAddress::new("192.168.0.20", DEFAULT_HTTP_PORT);
        assert_eq!(client.save_manual_address(retyped.clone()).unwrap(), typo);
        assert_eq!(client.host(&typo).unwrap().known_addresses(), [retyped]);

        // A server does answer on the first port: it is another host, and
        // forgetting one keeps the other.
        let found = DiscoveredHost {
            name: "other".into(),
            port: 4798,
            hostname: "other.local".into(),
            addresses: vec!["192.168.0.20".parse().unwrap()],
        };
        let other = client.note_discovered(&found).unwrap().id;
        assert_ne!(other, typo);
        assert_eq!(client.note_discovered(&found).unwrap().id, other);
        client.forget(&typo).unwrap();
        assert_eq!(client.host(&other).unwrap().active_address().http_port, 4798);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_probe_does_not_change_an_edited_or_deleted_host() {
        let dir = test_dir("stale-host-probe");
        let store = Store::open(&dir).unwrap();
        let new_address = "192.168.0.11";
        let mut old = host("A", "192.168.0.10");
        old.remember_address(HostAddress::new(new_address, DEFAULT_HTTP_PORT));
        store.save_hosts(std::slice::from_ref(&old)).unwrap();
        let client = HestiaClient::open(&dir).unwrap();
        let probe = Probe {
            taken: vec![(HostAddress::new(new_address, DEFAULT_HTTP_PORT), "B".into())],
            error: Some("host did not answer".into()),
            ..Default::default()
        };
        client.edit_host_details("A", "Desk", new_address, "New LAN").unwrap();
        let edited = client.host("A").unwrap();

        // A probe that started before the connection was edited cannot
        // remove it from the newly saved list.
        assert!(matches!(client.save_probe(&old, &probe), Err(CoreError::HostChanged)));
        assert_eq!(client.host("A").unwrap(), edited);
        assert_eq!(store.load_hosts().unwrap(), std::slice::from_ref(&edited));

        client.forget("A").unwrap();
        assert!(matches!(
            client.save_probe(&edited, &probe),
            Err(CoreError::UnknownHost(_))
        ));
        assert!(client.hosts().is_empty());
        assert!(store.load_hosts().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What `refresh` stores once a new address answered as a known host.
    fn answered(pending: &HostRecord, id: &str) -> HostRecord {
        let mut answered = pending.clone();
        answered.set_active(pending.active_address());
        answered.id = id.into();
        answered
    }

    #[test]
    fn tailscale_address_merges_into_the_paired_host() {
        let mut lan = host("UUID", "192.168.0.10");
        lan.server_cert_pem = Some("CERT".into());
        lan.profile = Some("Couch".into());
        let pending = host("pending:100.101.102.103:47989", "100.101.102.103");
        let mut hosts = vec![lan, host("OTHER", "192.168.0.20"), pending.clone()];

        let merged = store_merged(&mut hosts, &pending.id, answered(&pending, "UUID"));

        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0], merged, "keeps the older record's place");
        assert_eq!(hosts[1].id, "OTHER");
        assert!(merged.is_paired());
        assert_eq!(merged.profile.as_deref(), Some("Couch"));
        assert_eq!(merged.address, "100.101.102.103");
        assert!(merged.knows("192.168.0.10"));
        assert!(merged.knows("100.101.102.103"));
    }

    #[test]
    fn unknown_host_keeps_its_own_record() {
        let pending = host("pending:192.168.0.30:47989", "192.168.0.30");
        let mut hosts = vec![host("OTHER", "192.168.0.20"), pending.clone()];
        let stored = store_merged(&mut hosts, &pending.id, answered(&pending, "NEW"));
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[1], stored);
        assert_eq!(stored.id, "NEW");
        assert!(!stored.is_paired());

        let mut hosts = vec![host("OTHER", "192.168.0.20")];
        store_merged(&mut hosts, "gone", host("NEW", "192.168.0.30"));
        assert_eq!(hosts.len(), 2);
    }

    #[test]
    fn a_launch_waits_for_an_earlier_one_and_never_outlives_its_cancel() {
        use hestia_nvhttp::NvHttpError;
        let pending = || {
            Err(NvHttpError::Host {
                code: 503,
                message: "Another client is still completing its RTSP handshake. Please retry.".into(),
            })
        };
        let started = || {
            Ok(LaunchResponse {
                session_url: "rtsp://192.0.2.1:48010".into(),
                resumed: false,
                codec_mode_support: None,
                authenticated_peer: None,
                strict_gpu_only: false,
                webtransport_media: None,
                browser_media: None,
            })
        };
        let patience = Duration::from_millis(200);

        let mut asked = 0;
        let answer = launch_when_free(&|| true, patience, || {
            asked += 1;
            if asked < 3 { pending() } else { started() }
        });
        assert!(answer.is_ok());
        assert_eq!(asked, 3);

        // The host's answer once it takes too long, or for anything else.
        let refused = launch_when_free(&|| true, patience, pending).unwrap_err();
        assert!(refused.to_string().contains("RTSP handshake"), "{refused}");
        let mut asked = 0;
        let refused = launch_when_free(&|| true, patience, || {
            asked += 1;
            Err(NvHttpError::Host {
                code: 503,
                message: "No capture backend.".into(),
            })
        });
        assert!(refused.is_err());
        assert_eq!(asked, 1);

        // Cancelled before the first request, then while waiting.
        assert!(launch_when_free(&|| false, patience, || panic!("asked the host to start")).is_err());
        let wanted = std::cell::Cell::new(true);
        let mut asked = 0;
        let cancelled = launch_when_free(&|| wanted.get(), patience, || {
            asked += 1;
            wanted.set(false);
            pending()
        });
        assert_eq!(cancelled.unwrap_err().to_string(), "cancelled");
        assert_eq!(asked, 1);
    }

    #[test]
    fn pairing_again_keeps_the_new_certificate() {
        let mut old = host("UUID", "192.168.0.10");
        old.server_cert_pem = Some("OLD".into());
        let mut fresh = host("pending:x", "100.101.102.103");
        fresh.server_cert_pem = Some("NEW".into());
        let mut hosts = vec![old, fresh.clone()];
        fresh.id = "UUID".into();
        let merged = store_merged(&mut hosts, "pending:x", fresh);
        assert_eq!(hosts.len(), 1);
        assert_eq!(merged.server_cert_pem.as_deref(), Some("NEW"));
        assert!(merged.knows("192.168.0.10"));
    }

    #[test]
    fn new_lease_and_reused_address() {
        let mut h = host("UUID", "192.168.0.10");
        assert!(h.remember_address(HostAddress::new("192.168.0.11", DEFAULT_HTTP_PORT)));
        assert!(!h.remember_address(HostAddress::new("192.168.0.11", DEFAULT_HTTP_PORT)));
        assert_eq!(h.address, "192.168.0.10", "learning an address doesn't switch to it");

        // The old lease went to another PC we know.
        h.forget_address("192.168.0.10");
        assert_eq!(h.address, "192.168.0.11");
        assert!(!h.knows("192.168.0.10"));
        // The last address stays.
        h.forget_address("192.168.0.11");
        assert_eq!(h.address, "192.168.0.11");
    }

    #[test]
    fn records_from_before_addresses() {
        let legacy = HostRecord {
            id: "UUID".into(),
            address: "192.168.0.10".into(),
            http_port: 48000,
            ..Default::default()
        };
        assert_eq!(legacy.known_addresses(), [HostAddress::new("192.168.0.10", 48000)]);
        assert!(legacy.knows("192.168.0.10"));

        let mut legacy = legacy;
        assert!(legacy.remember_address(HostAddress::new("100.101.102.103", DEFAULT_HTTP_PORT)));
        assert_eq!(
            legacy.addresses,
            [
                HostAddress::new("192.168.0.10", 48000),
                HostAddress::new("100.101.102.103", DEFAULT_HTTP_PORT)
            ]
        );
        // The port of the address in use follows what we learn about it.
        legacy.remember_address(HostAddress::new("192.168.0.10", DEFAULT_HTTP_PORT));
        assert_eq!(legacy.http_port, DEFAULT_HTTP_PORT);
    }
}
