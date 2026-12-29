//! RTSP as GameStream hosts speak it, plus the AES-GCM framing of encrypted
//! RTSP (`rtspenc://`, negotiated with `corever=1` at launch), and the
//! handshake itself: OPTIONS → DESCRIBE → SETUP ×3 → ANNOUNCE → PLAY
//! (port of moonlight-common-c `RtspConnection.c`, 7.1.431+ path).
//!
//! Every request goes over its own TCP connection; the host closes the
//! connection after responding.

use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use hestia_crypto::stream::{gcm_decrypt, gcm_encrypt};
use log::{debug, info, warn};

use crate::MediaEncryptionPolicy;
use crate::sdp::{self, AnnounceParams, HostSdp};
use crate::sink::{AudioFormat, VideoFormat};

pub const DEFAULT_RTSP_PORT: u16 = 48010;
const ENCRYPTED_BIT: u32 = 0x8000_0000;
const ENC_HEADER_LEN: usize = 4 + 4 + 16;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PRECONNECT_HEADER: &str = "X-Hestia-RTSP-Preconnect";
const PRECONNECT_MIN_OPTIONS_TIME: Duration = Duration::from_millis(40);
const PRECONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const PRECONNECT_WAIT: Duration = Duration::from_millis(10);
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE: usize = 1024 * 1024;
const RTSP_CLIENT_VERSION: u32 = 14;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtspError {
    Malformed(&'static str),
    /// The stream stopped being wanted between two requests, or while the
    /// host refused the connection.
    Cancelled,
    Crypto,
    NoCommonVideoFormat,
    VideoDecoder(String),
    MediaEncryptionUnavailable,
    HostMediaEncryptionIncompatible,
    Io(String),
    Status {
        request: &'static str,
        code: u16,
    },
}

impl fmt::Display for RtspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(what) => write!(f, "malformed RTSP message: {what}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Crypto => f.write_str("RTSP decryption failed"),
            Self::NoCommonVideoFormat => f.write_str("no video format supported by both the host and the decoder"),
            Self::VideoDecoder(e) => write!(f, "none of the common video formats could initialize: {e}"),
            Self::MediaEncryptionUnavailable => {
                f.write_str("the host must support encryption for both video and audio")
            }
            Self::HostMediaEncryptionIncompatible => {
                f.write_str("the host requires a media encryption mode that it did not offer")
            }
            Self::Io(e) => write!(f, "RTSP connection failed: {e}"),
            Self::Status { request, code } => write!(f, "RTSP {request} failed with status {code}"),
        }
    }
}

impl std::error::Error for RtspError {}

impl From<std::io::Error> for RtspError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// Where to connect, parsed from the `sessionUrl0` of `/launch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionUrl {
    pub host: String,
    pub port: u16,
    pub encrypted: bool,
    pub raw: String,
}

impl SessionUrl {
    /// Connect to the peer that answered the authenticated launch request.
    /// Hosts put the address the request arrived on in `sessionUrl0`. Behind a
    /// port forward that is the host's private LAN address, which a client on
    /// another network can't reach. Only the port and scheme of the URL are
    /// kept, as Moonlight does.
    pub fn use_authenticated_peer(&mut self, peer: SocketAddr) {
        self.host = match peer {
            SocketAddr::V6(addr) if addr.scope_id() != 0 => format!("{}%{}", addr.ip(), addr.scope_id()),
            _ => peer.ip().to_canonical().to_string(),
        };
    }

    /// The `host:port` RTSP connects to.
    pub fn address(&self) -> String {
        format!("{}:{}", bracketed(&self.host), self.port)
    }

    /// The `Host` header: the host the URL names, as Moonlight sends, even
    /// when another address is dialed. Wolf finds the session by it.
    fn host_header(&self) -> Option<String> {
        let named = Self::parse(&self.raw, "").ok()?.host;
        (!named.is_empty()).then(|| bracketed(&named))
    }

    /// Parses `rtsp://host:port` / `rtspenc://host:port`. An empty URL (very
    /// old hosts) falls back to the given host and the default port.
    pub fn parse(url: &str, fallback_host: &str) -> Result<Self, RtspError> {
        let url = url.trim();
        if url.is_empty() {
            return Ok(Self {
                host: fallback_host.to_owned(),
                port: DEFAULT_RTSP_PORT,
                encrypted: false,
                raw: String::new(),
            });
        }
        let (encrypted, rest) = if let Some(rest) = url.strip_prefix("rtspenc://") {
            (true, rest)
        } else if let Some(rest) = url.strip_prefix("rtsp://") {
            (false, rest)
        } else {
            return Err(RtspError::Malformed("unknown session URL scheme"));
        };
        let rest = rest.split('/').next().unwrap_or_default();
        let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or(RtspError::Malformed("bad IPv6 literal"))?;
            (h, after.strip_prefix(':'))
        } else if let Some((h, p)) = rest.rsplit_once(':') {
            (h, Some(p))
        } else {
            (rest, None)
        };
        let port = match port {
            Some(p) => p.parse().map_err(|_| RtspError::Malformed("bad port"))?,
            None => DEFAULT_RTSP_PORT,
        };
        let host = if host.is_empty() || host == "0.0.0.0" || host == "::" {
            fallback_host
        } else {
            host
        };
        Ok(Self {
            host: host.to_owned(),
            port,
            encrypted,
            raw: url.to_owned(),
        })
    }
}

fn bracketed(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Message {
    /// `Some((method, target))` for requests, `None` for responses.
    pub request_line: Option<(String, String)>,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Message {
    pub fn request(method: &str, target: &str) -> Self {
        Self {
            request_line: Some((method.to_owned(), target.to_owned())),
            ..Default::default()
        }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    pub fn with_body(mut self, content_type: &str, body: Vec<u8>) -> Self {
        self.headers.push(("Content-type".into(), content_type.to_owned()));
        self.headers.push(("Content-length".into(), body.len().to_string()));
        self.body = body;
        self
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn serialize(&self) -> Vec<u8> {
        let mut out = String::new();
        match &self.request_line {
            Some((method, target)) => out.push_str(&format!("{method} {target} RTSP/1.0\r\n")),
            None => out.push_str(&format!("RTSP/1.0 {} {}\r\n", self.status, self.reason)),
        }
        for (k, v) in &self.headers {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }

    pub fn parse(data: &[u8]) -> Result<Self, RtspError> {
        let split = data
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| (i, i + 4))
            .or_else(|| data.windows(2).position(|w| w == b"\n\n").map(|i| (i, i + 2)))
            .unwrap_or((data.len(), data.len()));
        let head = std::str::from_utf8(&data[..split.0]).map_err(|_| RtspError::Malformed("non UTF-8 header"))?;
        let mut lines = head.lines();
        let first = lines.next().ok_or(RtspError::Malformed("empty message"))?;
        let mut msg = Message::default();
        if let Some(rest) = first.strip_prefix("RTSP/1.0 ") {
            let (code, reason) = rest.split_once(' ').unwrap_or((rest, ""));
            msg.status = code
                .trim()
                .parse()
                .map_err(|_| RtspError::Malformed("bad status code"))?;
            msg.reason = reason.trim().to_owned();
        } else {
            let mut parts = first.split_whitespace();
            let method = parts.next().ok_or(RtspError::Malformed("missing method"))?;
            let target = parts.next().ok_or(RtspError::Malformed("missing target"))?;
            msg.request_line = Some((method.to_owned(), target.to_owned()));
        }
        msg.headers = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            .collect();
        let body = &data[split.1..];
        let len = msg
            .get("Content-length")
            .and_then(|l| l.parse::<usize>().ok())
            .unwrap_or(body.len())
            .min(body.len());
        msg.body = body[..len].to_vec();
        Ok(msg)
    }
}

/// AES-128-GCM sealing of RTSP messages. Client→host frames use IV bytes
/// `seq(le32) .. 'C' 'R'`, host→client frames `'H' 'R'`.
pub struct RtspCipher {
    key: [u8; 16],
    next_seq: u32,
}

impl RtspCipher {
    /// `key` is the `rikey` sent with `/launch`.
    pub fn new(key: &[u8; 16]) -> Self {
        Self { key: *key, next_seq: 0 }
    }

    fn iv(seq: u32, origin: u8) -> [u8; 12] {
        let mut iv = [0u8; 12];
        iv[..4].copy_from_slice(&seq.to_le_bytes());
        iv[10] = origin;
        iv[11] = b'R';
        iv
    }

    /// Encrypts a serialized client message into a framed packet.
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, RtspError> {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.seal_with(plaintext, self.next_seq, b'C')
    }

    fn seal_with(&self, plaintext: &[u8], seq: u32, origin: u8) -> Result<Vec<u8>, RtspError> {
        let len = u32::try_from(plaintext.len())
            .ok()
            .filter(|l| l & ENCRYPTED_BIT == 0)
            .ok_or(RtspError::Malformed("message too large"))?;
        let (ciphertext, tag) = gcm_encrypt(&self.key, &Self::iv(seq, origin), plaintext);
        let mut out = Vec::with_capacity(ENC_HEADER_LEN + ciphertext.len());
        out.extend_from_slice(&(ENCRYPTED_BIT | len).to_be_bytes());
        out.extend_from_slice(&seq.to_be_bytes());
        out.extend_from_slice(&tag);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Decrypts a host frame. Returns `Ok(None)` if more bytes are needed.
    pub fn unseal(&self, frame: &[u8]) -> Result<Option<Vec<u8>>, RtspError> {
        self.unseal_with(frame, b'H')
    }

    fn unseal_with(&self, frame: &[u8], origin: u8) -> Result<Option<Vec<u8>>, RtspError> {
        if frame.len() < ENC_HEADER_LEN {
            return Ok(None);
        }
        let type_and_len = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
        if type_and_len & ENCRYPTED_BIT == 0 {
            return Err(RtspError::Malformed("expected an encrypted frame"));
        }
        let len = (type_and_len & !ENCRYPTED_BIT) as usize;
        if frame.len() < ENC_HEADER_LEN + len {
            return Ok(None);
        }
        let seq = u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]);
        let plaintext = gcm_decrypt(
            &self.key,
            &Self::iv(seq, origin),
            &frame[ENC_HEADER_LEN..ENC_HEADER_LEN + len],
            &frame[8..24],
        )
        .ok_or(RtspError::Crypto)?;
        Ok(Some(plaintext))
    }
}

/// Inputs to the handshake.
#[derive(Debug, Clone)]
pub struct HandshakeConfig {
    pub session_url: SessionUrl,
    pub server_codec_modes: u32,
    pub remote_input_key: [u8; 16],
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// The metered cap for an adaptive session; zero means no cap. See
    /// [`crate::StreamConfig::metered_cap_kbps`].
    pub metered_cap_kbps: u32,
    pub packet_size: u32,
    pub formats: Vec<VideoFormat>,
    pub hdr10plus_codecs: Vec<crate::sink::VideoCodec>,
    pub media_encryption: MediaEncryptionPolicy,
    pub hevc_dolby_vision: bool,
    pub hdr_game_peak_nits: Option<u16>,
    pub audio_channels: u8,
    pub audio_channel_mask: u32,
    pub microphone: bool,
    pub streaming_remotely: bool,
    /// Ask the host to publish cursor state (cursor mode); see
    /// [`crate::StreamConfig::cursor_mode`].
    pub cursor_mode: bool,
}

/// What the handshake negotiated; everything the UDP/ENet streams need.
#[derive(Debug, Clone)]
pub struct Negotiated {
    pub remote: SocketAddr,
    /// Source address selected by the RTSP PLAY connection.
    pub local: Option<SocketAddr>,
    pub audio_port: u16,
    pub video_port: u16,
    pub control_port: u16,
    /// Where the host takes this device's microphone; `None` if it was not
    /// asked to, or does not.
    pub microphone_port: Option<u16>,
    pub audio_ping_payload: Option<[u8; 16]>,
    pub video_ping_payload: Option<[u8; 16]>,
    pub control_connect_data: u32,
    pub video_format: VideoFormat,
    /// The client requested in-band HDR10+. Receipt is confirmed separately.
    pub hdr10plus: bool,
    pub hevc_dolby_vision: bool,
    pub audio_format: AudioFormat,
    pub audio_packet_duration_ms: u32,
    pub encryption_enabled: u32,
    pub audio_encrypted: bool,
    pub packet_size: u32,
    pub host_feature_flags: u32,
    pub controller_protocol: crate::input::ControllerProtocol,
    pub supports_fec_status: bool,
}

impl Negotiated {
    /// Preserve the interface scope of the resolved RTSP peer for UDP streams.
    pub(crate) fn endpoint(&self, port: u16) -> SocketAddr {
        let mut endpoint = self.remote;
        endpoint.set_port(port);
        endpoint
    }
}

pub(crate) fn media_source(mut local: SocketAddr, remote: SocketAddr) -> SocketAddr {
    local.set_port(0);
    if let (SocketAddr::V6(local), SocketAddr::V6(remote)) = (&mut local, remote)
        && local.scope_id() == 0
        && local.ip().is_unicast_link_local()
    {
        local.set_scope_id(remote.scope_id());
    }
    local
}

struct RtspClient<'a> {
    remote: SocketAddr,
    host_header: String,
    cipher: Option<RtspCipher>,
    seq: u32,
    session: Option<String>,
    local: Option<SocketAddr>,
    preconnect_enabled: bool,
    pending_socket: Option<Receiver<Option<TcpStream>>>,
    wanted: &'a dyn Fn() -> bool,
}

// Use the target and fields already consumed by the CLI's --timing collector.
fn timed<T>(
    operation: &'static str,
    phase: &'static str,
    work: impl FnOnce() -> Result<T, RtspError>,
) -> Result<T, RtspError> {
    if !log::log_enabled!(target: "hestia_timing", log::Level::Debug) {
        return work();
    }

    let start = Instant::now();
    let result = work();
    debug!(
        target: "hestia_timing",
        "op={operation} transport=rtsp phase={phase} elapsed_ms={:.3} ok={}",
        start.elapsed().as_secs_f64() * 1000.0,
        result.is_ok()
    );
    result
}

impl RtspClient<'_> {
    fn transact(
        &mut self,
        method: &'static str,
        target: &str,
        extra: Vec<(&str, String)>,
        body: Option<Vec<u8>>,
    ) -> Result<Message, RtspError> {
        if !(self.wanted)() {
            return Err(RtspError::Cancelled);
        }
        let mut req = Message::request(method, target)
            .header("CSeq", self.seq.to_string())
            .header("X-GS-ClientVersion", RTSP_CLIENT_VERSION.to_string())
            .header("Host", self.host_header.clone());
        self.seq += 1;
        if let Some(session) = &self.session {
            req = req.header("Session", session.clone());
        }
        for (k, v) in extra {
            req = req.header(k, v);
        }
        if let Some(body) = body {
            req = req.with_body("application/sdp", body);
        }
        let plaintext = req.serialize();
        let wire = match &mut self.cipher {
            Some(c) => c.seal(&plaintext)?,
            None => plaintext,
        };

        let operation = match (method, target) {
            ("OPTIONS", _) => "rtsp_options",
            ("DESCRIBE", _) => "rtsp_describe",
            ("SETUP", "streamid=audio/0/0") => "rtsp_setup_audio",
            ("SETUP", "streamid=video/0/0") => "rtsp_setup_video",
            ("SETUP", "streamid=control/13/0") => "rtsp_setup_control",
            ("ANNOUNCE", _) => "rtsp_announce",
            ("PLAY", _) => "rtsp_play",
            _ => "rtsp_other",
        };
        let mut stream = timed(operation, "connect", || self.next_connection())?;
        if self.preconnect_enabled && method != "PLAY" {
            self.prepare_next_connection();
        }
        timed(operation, "exchange", || {
            self.exchange(method, target, &mut stream, &wire)
        })
    }

    fn prepare_next_connection(&mut self) {
        let remote = self.remote;
        let (sender, receiver) = mpsc::channel();
        let worker = thread::Builder::new().name("hestia-rtsp-connect".into());
        if worker
            .spawn(move || {
                let stream = TcpStream::connect_timeout(&remote, PRECONNECT_TIMEOUT).ok();
                let _ = sender.send(stream);
            })
            .is_ok()
        {
            self.pending_socket = Some(receiver);
        } else {
            self.preconnect_enabled = false;
        }
    }

    fn next_connection(&mut self) -> Result<TcpStream, RtspError> {
        if let Some(pending) = self.pending_socket.take() {
            if let Ok(Some(stream)) = pending.recv_timeout(PRECONNECT_WAIT)
                && Self::idle_and_configured(&stream)
            {
                return Ok(stream);
            }
            // Abandon overlap for the rest of this handshake when the host or
            // route cannot accept the speculative socket in time.
            self.preconnect_enabled = false;
        }
        self.connect()
    }

    fn idle_and_configured(stream: &TcpStream) -> bool {
        if stream.set_nonblocking(true).is_err() {
            return false;
        }
        let idle = matches!(
            stream.peek(&mut [0]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        );
        idle && stream.set_nonblocking(false).is_ok() && Self::configure(stream).is_ok()
    }

    fn configure(stream: &TcpStream) -> std::io::Result<()> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(RECEIVE_TIMEOUT))
    }

    fn connect(&self) -> Result<TcpStream, RtspError> {
        // The host can start listening shortly after /launch returns.
        let started = Instant::now();
        let mut remaining = CONNECT_TIMEOUT;
        let mut retry_delay = Duration::from_millis(25);
        let stream = loop {
            match TcpStream::connect_timeout(&self.remote, remaining) {
                Ok(stream) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                    if !(self.wanted)() {
                        return Err(RtspError::Cancelled);
                    }
                    let remaining_before_retry = CONNECT_TIMEOUT.saturating_sub(started.elapsed());
                    std::thread::sleep(retry_delay.min(remaining_before_retry));
                    remaining = CONNECT_TIMEOUT.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Err(error.into());
                    }
                    retry_delay = (retry_delay * 2).min(Duration::from_millis(100));
                }
                Err(error) => return Err(error.into()),
            }
        };
        Self::configure(&stream)?;
        Ok(stream)
    }

    fn exchange(
        &mut self,
        method: &'static str,
        target: &str,
        stream: &mut TcpStream,
        wire: &[u8],
    ) -> Result<Message, RtspError> {
        stream.write_all(wire)?;

        let mut buf = Vec::new();
        let mut chunk = [0u8; 16384];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > MAX_RESPONSE {
                        return Err(RtspError::Malformed("response too large"));
                    }
                    // Encrypted frames carry their length; stop once complete.
                    if self.cipher.is_some() && buf.len() >= 4 {
                        let len = (u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) & !ENCRYPTED_BIT) as usize;
                        if buf.len() >= ENC_HEADER_LEN + len {
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset && !buf.is_empty() => break,
                // Linux says "Resource temporarily unavailable".
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    return Err(
                        std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out waiting for an answer").into(),
                    );
                }
                Err(e) => return Err(e.into()),
            }
        }
        let plaintext = match &self.cipher {
            Some(c) => c
                .unseal(&buf)?
                .ok_or(RtspError::Malformed("truncated encrypted response"))?,
            None => buf,
        };
        let response = Message::parse(&plaintext)?;
        debug!("RTSP {method} {target} -> {}", response.status);
        if response.status != 200 {
            return Err(RtspError::Status {
                request: method,
                code: response.status,
            });
        }
        if method == "PLAY"
            && let Ok(local) = stream.local_addr()
        {
            info!("RTSP PLAY completed from {local} to {}", self.remote);
            self.local = Some(local);
        }
        Ok(response)
    }
}

fn server_port(msg: &Message) -> Option<u16> {
    msg.get("Transport")?.split([';', ',']).find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("server_port") {
            return None;
        }
        let first = value.split('-').next()?.trim();
        first.parse::<u16>().ok().filter(|port| *port != 0)
    })
}

fn ping_payload(msg: &Message) -> Option<[u8; 16]> {
    let p = msg.get("X-SS-Ping-Payload")?.as_bytes();
    p.try_into().ok()
}

fn select_video(
    cfg: &HandshakeConfig,
    host: &HostSdp,
    mut prepare: impl FnMut(VideoFormat, bool) -> Result<(), String>,
) -> Result<(VideoFormat, bool, bool), RtspError> {
    let dolby = cfg
        .hevc_dolby_vision
        .then(|| host.negotiate_dolby_vision(&cfg.formats, cfg.server_codec_modes))
        .flatten();
    let hdr10plus = cfg.formats.iter().filter_map(|format| {
        host.negotiate_hdr10plus(
            std::slice::from_ref(format),
            cfg.server_codec_modes,
            &cfg.hdr10plus_codecs,
        )
    });
    let base = cfg
        .formats
        .iter()
        .filter_map(|format| host.negotiate_video(std::slice::from_ref(format), cfg.server_codec_modes));
    let mut rejected = Vec::new();
    let mut last_error = RtspError::NoCommonVideoFormat;
    for (format, hdr10plus, dolby) in dolby
        .into_iter()
        .map(|format| (format, false, true))
        .chain(hdr10plus.map(|format| (format, true, false)))
        .chain(base.map(|format| (format, false, false)))
    {
        // Main 10 and HDR10+ use the same decoder setup. Dolby Vision may
        // select a separate decoder, so its HEVC base remains eligible.
        if rejected.contains(&(format, dolby)) {
            continue;
        }
        match prepare(format, dolby) {
            Ok(()) => return Ok((format, hdr10plus, dolby)),
            Err(e) => {
                warn!("Could not initialize {format:?}: {e}. Trying the next video format.");
                rejected.push((format, dolby));
                last_error = RtspError::VideoDecoder(e);
            }
        }
    }
    Err(last_error)
}

fn accelerated_video_encryption() -> bool {
    // ring looks for the same CPU instructions before it uses them.
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    return std::arch::is_x86_feature_detected!("aes") && std::arch::is_x86_feature_detected!("pclmulqdq");
    #[cfg(target_arch = "aarch64")]
    return std::arch::is_aarch64_feature_detected!("aes") && std::arch::is_aarch64_feature_detected!("pmull");
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
    false
}

fn negotiate_encryption(
    host: &HostSdp,
    policy: MediaEncryptionPolicy,
    accelerated_video: bool,
) -> Result<u32, RtspError> {
    use MediaEncryptionPolicy::{Automatic, HostRequirements, Prefer, Require};

    const MEDIA: u32 = sdp::SS_ENC_VIDEO | sdp::SS_ENC_AUDIO;
    let supported = host.encryption_supported();
    let required = host.encryption_requested() & MEDIA;
    // Older Sunshine-family hosts may require audio through the legacy
    // feature flag without including it in the supported mask.
    let offered = supported | (required & sdp::SS_ENC_AUDIO);
    if required & !offered != 0 {
        return Err(RtspError::HostMediaEncryptionIncompatible);
    }
    let optional = match policy {
        HostRequirements => 0,
        Automatic if !accelerated_video => sdp::SS_ENC_AUDIO,
        Automatic | Prefer | Require => MEDIA,
    };
    let media = offered & (required | optional);
    if policy == Require && media != MEDIA {
        return Err(RtspError::MediaEncryptionUnavailable);
    }
    Ok((supported & sdp::SS_ENC_CONTROL_V2) | media)
}

/// Runs the full handshake.
pub fn handshake(cfg: &HandshakeConfig) -> Result<Negotiated, RtspError> {
    handshake_with_decoder(cfg, |_, _| Ok(()), &|| true)
}

/// Lets a sink try the offered video formats before committing to the stream,
/// and gives up before the next request once the stream isn't `wanted`.
pub(crate) fn handshake_with_decoder(
    cfg: &HandshakeConfig,
    prepare: impl FnMut(VideoFormat, bool) -> Result<(), String>,
    wanted: &dyn Fn() -> bool,
) -> Result<Negotiated, RtspError> {
    let url = &cfg.session_url;
    let remote = timed("rtsp_handshake", "resolve", || {
        (url.host.as_str(), url.port)
            .to_socket_addrs()?
            .next()
            .ok_or(RtspError::Malformed("RTSP host did not resolve"))
    })?;
    let host_for_url = match remote {
        SocketAddr::V6(a) => format!("[{}]", a.ip()),
        SocketAddr::V4(a) => a.ip().to_string(),
    };
    let target = if url.raw.is_empty() {
        format!("rtsp://{host_for_url}:{}", url.port)
    } else {
        url.raw.clone()
    };
    let mut client = RtspClient {
        remote,
        host_header: url.host_header().unwrap_or_else(|| host_for_url.clone()),
        cipher: url.encrypted.then(|| RtspCipher::new(&cfg.remote_input_key)),
        seq: 1,
        session: None,
        local: None,
        preconnect_enabled: false,
        pending_socket: None,
        wanted,
    };
    info!(
        "RTSP handshake with {remote} ({})",
        if url.encrypted { "encrypted" } else { "plain" }
    );

    let options_started = Instant::now();
    let options = client.transact("OPTIONS", &target, vec![], None)?;
    client.preconnect_enabled =
        options.get(PRECONNECT_HEADER) == Some("1") && options_started.elapsed() >= PRECONNECT_MIN_OPTIONS_TIME;

    let describe = client.transact(
        "DESCRIBE",
        &target,
        vec![
            ("Accept", "application/sdp".into()),
            ("If-Modified-Since", "Thu, 01 Jan 1970 00:00:00 GMT".into()),
        ],
        None,
    )?;
    let host_sdp = HostSdp::new(String::from_utf8_lossy(&describe.body).into_owned());
    let encryption = negotiate_encryption(&host_sdp, cfg.media_encryption, accelerated_video_encryption())?;
    let (video_format, hdr10plus, hevc_dolby_vision) =
        timed("rtsp_decoder", "prepare", || select_video(cfg, &host_sdp, prepare))?;
    // Adaptive bitrate: the settings' zero asks for a format-appropriate
    // starting rate, which the session then steers (see crate::bitrate). A
    // codec without a band (PyroWave) starts at zero, which the host reads as
    // "use your own configured bitrate". On a metered network the cap pulls
    // the start down with it, so the session never asks for more than the cap.
    let effective_bitrate_kbps = if cfg.bitrate_kbps == 0 {
        crate::bitrate::auto_start_capped(&video_format, cfg.width, cfg.height, cfg.fps, cfg.metered_cap_kbps)
    } else {
        cfg.bitrate_kbps
    };
    let (normal_audio, high_audio) = host_sdp.opus_configs(cfg.audio_channels);
    let high_quality_audio = effective_bitrate_kbps >= 15_000 && cfg.audio_channels > 2 && high_audio.is_some();
    let audio_format = if high_quality_audio { high_audio } else { normal_audio }
        .ok_or(RtspError::Malformed("host offered no usable audio layout"))?;

    let setup = |client: &mut RtspClient, stream: &str| {
        client.transact(
            "SETUP",
            stream,
            vec![
                ("Transport", "unicast;X-GS-ClientPort=50000-50001".into()),
                ("If-Modified-Since", "Thu, 01 Jan 1970 00:00:00 GMT".into()),
            ],
            None,
        )
    };

    let audio = setup(&mut client, "streamid=audio/0/0")?;
    let session = audio
        .get("Session")
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(RtspError::Malformed("SETUP reply without Session"))?
        .to_owned();
    client.session = Some(session);
    let video = setup(&mut client, "streamid=video/0/0")?;
    let control = setup(&mut client, "streamid=control/13/0")?;
    // The stream is worth having without the microphone.
    let microphone_port = (cfg.microphone && host_sdp.encryption_supported() & sdp::SS_ENC_MICROPHONE != 0)
        .then(|| match setup(&mut client, "streamid=mic/0/0") {
            Ok(reply) => server_port(&reply),
            Err(e) => {
                warn!("the host offered to take the microphone but refused it: {e}");
                None
            }
        })
        .flatten();
    let encryption = encryption | microphone_port.map_or(0, |_| sdp::SS_ENC_MICROPHONE);

    let packet_size = cfg.packet_size - cfg.packet_size % 16;
    let mut negotiated = Negotiated {
        remote,
        local: None,
        audio_port: server_port(&audio).unwrap_or(48000),
        video_port: server_port(&video).unwrap_or(47998),
        microphone_port,
        control_port: server_port(&control).unwrap_or_else(|| {
            warn!("RTSP SETUP returned no usable control server_port; using UDP 47999");
            47999
        }),
        audio_ping_payload: ping_payload(&audio),
        video_ping_payload: ping_payload(&video),
        control_connect_data: control
            .get("X-SS-Connect-Data")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(0),
        video_format,
        hdr10plus,
        hevc_dolby_vision,
        audio_format,
        audio_packet_duration_ms: 5,
        encryption_enabled: encryption,
        audio_encrypted: encryption & sdp::SS_ENC_AUDIO != 0,
        packet_size,
        host_feature_flags: host_sdp.feature_flags(),
        controller_protocol: host_sdp.controller_protocol(),
        // Sunshine-family protocol extension, independent of host input feature bits.
        supports_fec_status: host_sdp.raw.lines().any(|line| line.trim().starts_with("a=x-ss-"))
            || video.get("X-SS-Ping-Payload").is_some(),
    };

    if negotiated.hdr10plus {
        info!(
            "requesting in-band HDR10+ on the negotiated {:?} Main10 stream",
            video_format.codec
        );
    } else if !cfg.hdr10plus_codecs.is_empty() {
        info!("this host session did not offer a compatible HDR10+ format");
    }
    if negotiated.hevc_dolby_vision {
        info!("requesting Dolby Vision Profile 8.1 on the negotiated HEVC Main10 stream");
    } else if cfg.hevc_dolby_vision {
        info!("this host session did not offer a compatible Dolby Vision Profile 8.1 stream");
    }
    let hdr_game_peak_nits = cfg.hdr_game_peak_nits.filter(|peak| {
        host_sdp.supports_game_hdr_mapping()
            && video_format.codec == crate::sink::VideoCodec::Hevc
            && video_format.ten_bit
            && !video_format.yuv444
            && !negotiated.hdr10plus
            && !negotiated.hevc_dolby_vision
            && (100..=10_000).contains(peak)
    });
    if let Some(peak) = hdr_game_peak_nits {
        info!("requesting host game HDR tone mapping to {peak} nits");
    }
    let announce = sdp::build_announce(&AnnounceParams {
        width: cfg.width,
        height: cfg.height & !1,
        fps: cfg.fps,
        packet_size,
        bitrate_kbps: effective_bitrate_kbps,
        format: video_format,
        hdr10plus: negotiated.hdr10plus,
        hevc_dolby_vision: negotiated.hevc_dolby_vision,
        hdr_game_peak_nits,
        audio_channels: cfg.audio_channels,
        audio_channel_mask: cfg.audio_channel_mask,
        high_quality_audio,
        audio_packet_duration_ms: negotiated.audio_packet_duration_ms,
        encryption_enabled: encryption,
        audio_encryption: negotiated.audio_encrypted,
        streaming_remotely: cfg.streaming_remotely,
        ipv6: remote.is_ipv6(),
        host_address: remote.ip().to_string(),
        video_port: negotiated.video_port,
        refresh_rate_x100: cfg.fps * 100,
        cursor_mode: cfg.cursor_mode,
        encoder_csc_mode: if video_format.codec == crate::sink::VideoCodec::PyroWave {
            2
        } else {
            0
        },
    });
    client.transact("ANNOUNCE", "streamid=control/13/0", vec![], Some(announce.into_bytes()))?;
    client.transact("PLAY", "/", vec![], None)?;
    negotiated.local = client.local;

    info!(
        "RTSP done: video {:?} on {}, audio {} ch on {}, control on {}, encryption {:#x}",
        negotiated.video_format.codec,
        negotiated.video_port,
        negotiated.audio_format.channels,
        negotiated.audio_port,
        negotiated.control_port,
        negotiated.encryption_enabled
    );
    Ok(negotiated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_rtsp_client(remote: SocketAddr) -> RtspClient<'static> {
        RtspClient {
            remote,
            host_header: remote.ip().to_string(),
            cipher: None,
            seq: 1,
            session: None,
            local: None,
            preconnect_enabled: true,
            pending_socket: None,
            wanted: &|| true,
        }
    }

    #[test]
    fn preconnect_opens_the_next_socket_while_the_request_is_in_flight() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut client = local_rtsp_client(listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            fn accept(listener: &std::net::TcpListener) -> TcpStream {
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                            return stream;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(error) => panic!("RTSP fixture accept failed: {error}"),
                    }
                }
            }
            fn read_method(mut stream: &TcpStream, expected: &[u8]) {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                assert!(request.starts_with(expected));
            }

            let mut describe = accept(&listener);
            read_method(&describe, b"DESCRIBE ");
            let mut play = accept(&listener);
            play.set_nonblocking(true).unwrap();
            assert_eq!(play.peek(&mut [0]).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            play.set_nonblocking(false).unwrap();

            describe.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n").unwrap();
            drop(describe);
            read_method(&play, b"PLAY ");
            play.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 2\r\n\r\n").unwrap();
        });
        client.transact("DESCRIBE", "/", vec![], None).unwrap();
        client.transact("PLAY", "/", vec![], None).unwrap();
        assert!(client.pending_socket.is_none());
        server.join().unwrap();
    }

    #[test]
    fn a_discarded_preconnection_uses_a_fresh_socket_and_disables_overlap() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = local_rtsp_client(listener.local_addr().unwrap());
        let (sender, receiver) = mpsc::channel();
        drop(sender);
        client.pending_socket = Some(receiver);
        let stream = client.next_connection().unwrap();
        let (_, peer) = listener.accept().unwrap();
        assert_eq!(stream.local_addr().unwrap(), peer);
        assert!(!client.preconnect_enabled);
        assert!(client.pending_socket.is_none());
    }

    const AV1_HDR: VideoFormat = VideoFormat {
        codec: crate::sink::VideoCodec::Av1,
        ten_bit: true,
        yuv444: false,
    };
    const HEVC_HDR: VideoFormat = VideoFormat {
        codec: crate::sink::VideoCodec::Hevc,
        ..AV1_HDR
    };
    const SDR: VideoFormat = VideoFormat {
        codec: crate::sink::VideoCodec::H264,
        ten_bit: false,
        yuv444: false,
    };

    fn fallback_offer() -> HandshakeConfig {
        HandshakeConfig {
            session_url: SessionUrl::parse("", "localhost").unwrap(),
            server_codec_modes: u32::MAX,
            remote_input_key: [0; 16],
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 15000,
            metered_cap_kbps: 0,
            packet_size: 1024,
            formats: vec![AV1_HDR, HEVC_HDR, SDR],
            hdr10plus_codecs: vec![AV1_HDR.codec, HEVC_HDR.codec],
            media_encryption: MediaEncryptionPolicy::Automatic,
            hevc_dolby_vision: false,
            hdr_game_peak_nits: None,
            audio_channels: 2,
            audio_channel_mask: 3,
            microphone: false,
            streaming_remotely: false,
            cursor_mode: false,
        }
    }

    #[test]
    fn decoder_rejection_keeps_hdr10plus_on_the_other_codec_when_possible() {
        let cfg = fallback_offer();
        let host = HostSdp::new(concat!(
            "a=rtpmap:98 AV1/90000
",
            "sprop-parameter-sets=AAAAAU
",
            "a=x-hermes-video[0].av1Hdr10Plus:1
",
            "a=x-hermes-video[0].hdr10plus:1
",
        ));
        let mut tried = Vec::new();
        let selected = select_video(&cfg, &host, |format, dolby| {
            tried.push((format, dolby));
            if format == AV1_HDR {
                Err("decoder rejected AV1".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(selected, Ok((HEVC_HDR, true, false)));
        assert_eq!(tried, [(AV1_HDR, false), (HEVC_HDR, false)]);
    }

    #[test]
    fn decoder_fallback_tries_base_hdr_before_sdr_and_does_not_repeat_a_decoder() {
        let cfg = fallback_offer();
        let host = HostSdp::new(concat!(
            "a=rtpmap:98 AV1/90000
",
            "sprop-parameter-sets=AAAAAU
",
            "a=x-hermes-video[0].av1Hdr10Plus:1
",
        ));
        let fallback = |wanted| {
            let mut tried = Vec::new();
            let selected = select_video(&cfg, &host, |format, _| {
                tried.push(format);
                if format == wanted {
                    Ok(())
                } else {
                    Err("decoder rejected format".into())
                }
            });
            (selected, tried)
        };
        assert_eq!(
            fallback(HEVC_HDR),
            (Ok((HEVC_HDR, false, false)), vec![AV1_HDR, HEVC_HDR])
        );
        assert_eq!(fallback(SDR), (Ok((SDR, false, false)), vec![AV1_HDR, HEVC_HDR, SDR]));
    }

    #[test]
    fn session_urls() {
        let u = SessionUrl::parse("rtspenc://192.168.0.10:48010", "x").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.encrypted), ("192.168.0.10", 48010, true));
        let u = SessionUrl::parse("rtsp://[fe80::2]:48011", "x").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.encrypted), ("fe80::2", 48011, false));
        let u = SessionUrl::parse("", "pc").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("pc", DEFAULT_RTSP_PORT));
        // An unspecified address stands for the host we asked.
        let u = SessionUrl::parse("rtsp://[::]:48010", "fd00::20").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("fd00::20", 48010));
        assert!(SessionUrl::parse("http://x", "x").is_err());
    }

    fn encryption_offer(supported: u32, required: u32) -> HostSdp {
        HostSdp::new(format!(
            "a=x-ss-general.encryptionSupported:{supported}\na=x-ss-general.encryptionRequested:{required}\n",
        ))
    }

    #[test]
    fn strict_policy_rejects_an_incompatible_host_before_decoder_preflight() {
        let host = crate::mock_host::MockHost::stall_video([0; 16], Vec::new(), 1024);
        let mut cfg = fallback_offer();
        cfg.session_url = SessionUrl::parse(&format!("rtsp://{}", host.rtsp_addr), "localhost").unwrap();
        cfg.media_encryption = MediaEncryptionPolicy::Require;
        let result = handshake_with_decoder(
            &cfg,
            |_, _| panic!("decoder preflight ran before the encryption policy check"),
            &|| true,
        );
        assert!(matches!(result, Err(RtspError::MediaEncryptionUnavailable)));
    }

    #[test]
    fn optional_media_encryption_respects_the_device_policy() {
        use MediaEncryptionPolicy::*;
        let host = encryption_offer(7, 1);
        assert_eq!(negotiate_encryption(&host, HostRequirements, true), Ok(1));
        assert_eq!(negotiate_encryption(&host, Automatic, false), Ok(5));
        assert_eq!(negotiate_encryption(&host, Automatic, true), Ok(7));
        assert_eq!(negotiate_encryption(&host, Prefer, false), Ok(7));
        assert_eq!(negotiate_encryption(&host, Require, false), Ok(7));
    }

    #[test]
    fn host_policy_overrides_preferences_and_strict_clients_reject_unavailable_media() {
        use MediaEncryptionPolicy::*;
        let mandatory = encryption_offer(7, 7);
        for policy in MediaEncryptionPolicy::ALL {
            assert_eq!(negotiate_encryption(&mandatory, policy, false), Ok(7));
        }
        let legacy = encryption_offer(1, 5);
        assert_eq!(negotiate_encryption(&legacy, HostRequirements, false), Ok(5));
        assert_eq!(negotiate_encryption(&legacy, Prefer, false), Ok(5));
        assert_eq!(
            negotiate_encryption(&legacy, Require, false),
            Err(RtspError::MediaEncryptionUnavailable)
        );
        let audio_only = encryption_offer(13, 1);
        assert_eq!(negotiate_encryption(&audio_only, Prefer, true), Ok(5));
        assert_eq!(
            negotiate_encryption(&audio_only, Require, true),
            Err(RtspError::MediaEncryptionUnavailable)
        );
        let inconsistent = encryption_offer(5, 3);
        assert_eq!(
            negotiate_encryption(&inconsistent, HostRequirements, false),
            Err(RtspError::HostMediaEncryptionIncompatible)
        );
    }

    #[test]
    fn connect_to_the_authenticated_peer_whatever_the_url_names() {
        let peer = "[fe80::1%7]:47984".parse().unwrap();
        for url in ["", "rtspenc://[::]:48010", "rtspenc://home.example:48010"] {
            let mut session = SessionUrl::parse(url, "Home.Example.").unwrap();
            session.use_authenticated_peer(peer);
            assert_eq!(session.host, "fe80::1%7");
            assert_eq!(session.port, 48010);
            assert_eq!(session.raw, url);
        }
        // Through a port forward, the host reports its private address.
        let peer = "203.0.113.7:47984".parse().unwrap();
        let mut session = SessionUrl::parse("rtspenc://192.168.1.20:48011", "203.0.113.7").unwrap();
        session.use_authenticated_peer(peer);
        assert_eq!(session.host, "203.0.113.7");
        assert_eq!(session.port, 48011);
        assert!(session.encrypted);
        assert_eq!(session.raw, "rtspenc://192.168.1.20:48011");
        assert_eq!(session.address(), "203.0.113.7:48011");
        session.use_authenticated_peer("[::ffff:203.0.113.7]:47984".parse().unwrap());
        assert_eq!(session.host, "203.0.113.7");
        session.use_authenticated_peer("[2001:db8::7]:47984".parse().unwrap());
        assert_eq!(session.address(), "[2001:db8::7]:48011");
    }

    #[test]
    fn handshake_dials_the_peer_and_names_the_host_from_the_url() {
        // (host in the session URL, Host header). Nothing answers on 192.0.2.1.
        for (named, header) in [
            ("192.0.2.1", "192.0.2.1"),
            ("[2001:db8::1]", "[2001:db8::1]"),
            ("0.0.0.0", "127.0.0.1"),
        ] {
            let host = crate::mock_host::MockHost::stall_video([0; 16], Vec::new(), 1024);
            let url = format!("rtsp://{named}:{}", host.rtsp_addr.port());
            let mut cfg = fallback_offer();
            cfg.session_url = SessionUrl::parse(&url, "localhost").unwrap();
            cfg.session_url.use_authenticated_peer(host.rtsp_addr);
            handshake_with_decoder(&cfg, |_, _| Ok(()), &|| true).unwrap();
            let sent = host.host_headers.lock().unwrap().clone();
            assert!(sent.len() > 5, "{sent:?}");
            assert!(sent.iter().all(|h| h == header), "{url}: {sent:?}");
        }
    }

    #[test]
    fn an_unwanted_handshake_stops_before_the_next_request() {
        let host = crate::mock_host::MockHost::stall_video([0; 16], Vec::new(), 1024);
        let mut cfg = fallback_offer();
        cfg.session_url = SessionUrl::parse(&format!("rtsp://{}", host.rtsp_addr), "localhost").unwrap();
        // The user cancels while the client tries its decoder, after DESCRIBE.
        let wanted = std::cell::Cell::new(true);
        let result = handshake_with_decoder(
            &cfg,
            |_, _| {
                wanted.set(false);
                Ok(())
            },
            &|| wanted.get(),
        );
        assert_eq!(result.err(), Some(RtspError::Cancelled));
        assert_eq!(host.host_headers.lock().unwrap().len(), 2, "OPTIONS and DESCRIBE");
        assert!(host.announce.lock().unwrap().is_none());
    }

    #[test]
    fn an_unwanted_handshake_stops_dialling_a_host_that_refuses() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cfg = fallback_offer();
        let url = format!("rtsp://{}", closed.local_addr().unwrap());
        cfg.session_url = SessionUrl::parse(&url, "localhost").unwrap();
        drop(closed);
        let started = Instant::now();
        let wanted = || started.elapsed() < Duration::from_millis(200);
        let result = handshake_with_decoder(&cfg, |_, _| Ok(()), &wanted);
        assert_eq!(result.err(), Some(RtspError::Cancelled));
        assert!(started.elapsed() < CONNECT_TIMEOUT / 2, "{:?}", started.elapsed());
    }

    #[test]
    fn source_binding_uses_an_ephemeral_port_and_keeps_link_scope() {
        let local = "[fe80::1]:50000".parse().unwrap();
        let remote = "[fe80::2%7]:47998".parse().unwrap();
        assert_eq!(media_source(local, remote), "[fe80::1%7]:0".parse().unwrap());
        let local = "127.0.0.1:50000".parse().unwrap();
        let remote = "127.0.0.2:47998".parse().unwrap();
        assert_eq!(media_source(local, remote), "127.0.0.1:0".parse().unwrap());
    }

    #[test]
    fn message_roundtrip() {
        let req = Message::request("ANNOUNCE", "streamid=control/13/0")
            .header("CSeq", "6")
            .header("X-GS-ClientVersion", "14")
            .with_body("application/sdp", b"v=0\r\n".to_vec());
        let parsed = Message::parse(&req.serialize()).unwrap();
        assert_eq!(parsed, req);

        let resp = Message::parse(
            b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nSession: DEADBEEFCAFE;timeout = 90\r\nTransport: server_port=47998\r\nX-SS-Ping-Payload: 0123456789abcdef\r\n\r\n",
        )
        .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.get("session"), Some("DEADBEEFCAFE;timeout = 90"));
        assert_eq!(server_port(&resp), Some(47998));
        assert_eq!(ping_payload(&resp), Some(*b"0123456789abcdef"));
        assert!(resp.request_line.is_none());
    }

    #[test]
    fn server_port_accepts_ranges_and_ignores_unrelated_parameters() {
        let transport = |value| Message::default().header("Transport", value);
        assert_eq!(
            server_port(&transport("RTP/AVP/UDP;unicast; Server_Port = 54007-54008;mode=play")),
            Some(54007)
        );
        assert_eq!(server_port(&transport("x-server_port=54007;server_port=0")), None);
    }

    #[test]
    fn encrypted_framing() {
        let key = [3u8; 16];
        let mut client = RtspCipher::new(&key);
        let sealed = client.seal(b"OPTIONS rtsp://x RTSP/1.0\r\n\r\n").unwrap();
        assert_eq!(sealed[0] & 0x80, 0x80);
        assert_eq!(&sealed[4..8], &1u32.to_be_bytes());

        // A host frame (origin 'H') decrypts; our own 'C' frame must not.
        let host = RtspCipher::new(&key);
        let from_host = host.seal_with(b"RTSP/1.0 200 OK\r\n\r\n", 7, b'H').unwrap();
        assert_eq!(client.unseal(&from_host).unwrap().unwrap(), b"RTSP/1.0 200 OK\r\n\r\n");
        assert_eq!(client.unseal(&sealed), Err(RtspError::Crypto));
        assert_eq!(client.unseal(&from_host[..10]).unwrap(), None);
    }
}
