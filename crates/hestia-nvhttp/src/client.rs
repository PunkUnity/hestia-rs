//! Per-host GameStream HTTP client.

use std::io::{self, BufReader};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hestia_crypto::{ClientIdentity, hex, pairing::random_bytes};
use log::{debug, warn};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;

use crate::apps::{AppInfo, parse_app_list};
use crate::http::{self, Request, Response};
use crate::launch::{BrowserMediaOffer, LaunchRequest, LaunchResponse, MediaMirrorRequest, WebTransportMediaOffer};
use crate::serverinfo::ServerInfo;
use crate::timing::Timing;
use crate::xml::{self, Element};
use crate::{NvHttpError, Result, tls, url};

pub const DEFAULT_HTTP_PORT: u16 = 47989;
pub const DEFAULT_HTTPS_PORT: u16 = 47984;

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(120);
pub const QUIT_TIMEOUT: Duration = Duration::from_secs(30);

// The Hermes listener waits five seconds for the next request.
const READ_IDLE_LIMIT: Duration = Duration::from_secs(2);
const GAMESTREAM_IDLE_SOCKETS: usize = 4;
const GAMESTREAM_KEEP_ALIVE: &str = "X-Hestia-Read-Keep-Alive";
type HttpsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadEndpoint {
    Api,
    GameStream,
}

struct IdleReadConnection {
    endpoint: ReadEndpoint,
    stream: BufReader<HttpsStream>,
    idle_since: Instant,
}

pub struct NvHttpClient {
    host: String,
    http_port: u16,
    https_port: u16,
    identity: Arc<ClientIdentity>,
    server_cert: Option<Vec<u8>>,
    tls: OnceLock<Arc<ClientConfig>>,
    idle_reads: Mutex<Vec<IdleReadConnection>>,
    gamestream_keep_alive: AtomicBool,
    timeout: Duration,
    launch_timeout: Duration,
}

impl std::fmt::Debug for NvHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NvHttpClient")
            .field("host", &self.host)
            .field("http_port", &self.http_port)
            .field("https_port", &self.https_port)
            .field("pinned", &self.server_cert.is_some())
            .finish()
    }
}

impl NvHttpClient {
    pub fn new(host: impl Into<String>, http_port: u16, identity: Arc<ClientIdentity>) -> Self {
        Self {
            host: host.into(),
            http_port,
            https_port: DEFAULT_HTTPS_PORT,
            identity,
            server_cert: None,
            tls: OnceLock::new(),
            idle_reads: Mutex::new(Vec::new()),
            gamestream_keep_alive: AtomicBool::new(false),
            timeout: REQUEST_TIMEOUT,
            launch_timeout: LAUNCH_TIMEOUT,
        }
    }

    /// Pins the host certificate obtained at pairing time.
    pub fn with_server_cert(mut self, der: Option<Vec<u8>>) -> Self {
        self.set_server_cert(der);
        self
    }

    pub fn with_https_port(mut self, port: u16) -> Self {
        self.set_https_port(port);
        self
    }

    fn set_https_port(&mut self, port: u16) {
        if port != self.https_port {
            self.https_port = port;
            *self.gamestream_keep_alive.get_mut() = false;
            self.idle_reads
                .get_mut()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|connection| connection.endpoint != ReadEndpoint::GameStream);
        }
    }

    pub fn set_server_cert(&mut self, der: Option<Vec<u8>>) {
        self.server_cert = der;
        self.tls = OnceLock::new();
        self.idle_reads = Mutex::new(Vec::new());
        *self.gamestream_keep_alive.get_mut() = false;
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// How long [`launch`](Self::launch) and [`resume`](Self::resume) wait
    /// for the answer, instead of [`LAUNCH_TIMEOUT`].
    pub fn set_launch_timeout(&mut self, timeout: Duration) {
        self.launch_timeout = timeout;
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn http_port(&self) -> u16 {
        self.http_port
    }

    pub fn https_port(&self) -> u16 {
        self.https_port
    }

    /// Port of the web UI / Hestia API server (HTTP port + 1 by convention).
    pub fn api_port(&self) -> u16 {
        self.http_port.wrapping_add(1)
    }

    pub fn server_cert(&self) -> Option<&[u8]> {
        self.server_cert.as_deref()
    }

    pub fn identity(&self) -> &ClientIdentity {
        &self.identity
    }

    pub fn is_pinned(&self) -> bool {
        self.server_cert.is_some()
    }

    // ------------------------------------------------------------------
    // Transport
    // ------------------------------------------------------------------

    pub(crate) fn target(&self, command: &str, args: &[(&str, String)]) -> String {
        let mut pairs = vec![
            ("uniqueid", self.identity.unique_id().to_owned()),
            ("uuid", hex::encode(&random_bytes::<16>())),
        ];
        pairs.extend(args.iter().cloned());
        format!("/{command}?{}", url::query(&pairs))
    }

    fn tls_config(&self) -> Result<Arc<ClientConfig>> {
        if let Some(cfg) = self.tls.get() {
            return Ok(cfg.clone());
        }
        let cert = self.server_cert.as_deref().ok_or(NvHttpError::NotPaired)?;
        let cfg = tls::client_config(&self.identity, cert)?;
        Ok(self.tls.get_or_init(|| cfg).clone())
    }

    pub fn http_request(&self, request: &Request<'_>, timeout: Duration) -> Result<Response> {
        let timing = Timing::new(request.target, "http");
        timing.measure("total", || {
            let mut stream = timing.measure("resolve_and_tcp_connect", || {
                http::connect(&self.host, self.http_port, self.timeout)
            })?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(self.timeout))?;
            Ok(timing.measure("http_exchange", || {
                http::exchange(&mut stream, &http::authority(&self.host, self.http_port), request)
            })?)
        })
    }

    /// HTTPS request to `port` with our client certificate and the pinned host cert.
    pub fn https_request(&self, port: u16, request: &Request<'_>, timeout: Duration) -> Result<Response> {
        self.https_request_with_peer(port, request, timeout)
            .map(|(response, _)| response)
    }

    /// Return the verified HTTPS responder for a related data connection.
    pub fn https_request_with_peer(
        &self,
        port: u16,
        request: &Request<'_>,
        timeout: Duration,
    ) -> Result<(Response, Option<std::net::SocketAddr>)> {
        let timing = Timing::new(request.target, "https");
        timing.measure("total", || self.https_exchange(port, request, timeout, &timing))
    }

    /// Fetch one of the two readiness probes on the paired API port.
    ///
    /// The single idle socket belongs to this client's host, port and pin.
    /// Hosts which close the connection still work through a fresh dial.
    pub fn https_api_probe(&self, request: &Request<'_>, timeout: Duration) -> Result<Response> {
        if http::has_route_hook()
            || request.method != "GET"
            || request.body.is_some()
            || !matches!(
                request.target,
                "/api/hestia/v1/capabilities" | "/api/hestia/v1/diagnostics"
            )
        {
            return self.https_request(self.api_port(), request, timeout);
        }

        self.https_pooled_read(ReadEndpoint::Api, request, timeout)
    }

    fn https_gamestream_read(&self, request: &Request<'_>) -> Result<Response> {
        if http::has_route_hook() || !self.gamestream_keep_alive.load(Ordering::Relaxed) {
            return self.https_request(self.https_port, request, self.timeout);
        }
        self.https_pooled_read(ReadEndpoint::GameStream, request, self.timeout)
    }

    fn https_pooled_read(&self, endpoint: ReadEndpoint, request: &Request<'_>, timeout: Duration) -> Result<Response> {
        let timing = Timing::new(request.target, "https");
        timing.measure("total", || {
            let started = Instant::now();
            if let Some(idle) = self.take_idle_read(endpoint) {
                match timing.measure("http_exchange_reused", || {
                    self.exchange_pooled_read(endpoint, idle.stream, request, timeout)
                }) {
                    Ok(response) => return Ok(response),
                    Err(error) if stale_connection(&error) => {
                        let remaining = timeout.saturating_sub(started.elapsed());
                        if remaining.is_zero() {
                            return Err(https_io_error(error));
                        }
                        return timing.measure("stale_reconnect", || {
                            self.fresh_pooled_read(endpoint, request, remaining, &timing)
                        });
                    }
                    Err(error) => return Err(https_io_error(error)),
                }
            }
            self.fresh_pooled_read(endpoint, request, timeout, &timing)
        })
    }

    fn read_port(&self, endpoint: ReadEndpoint) -> u16 {
        match endpoint {
            ReadEndpoint::Api => self.api_port(),
            ReadEndpoint::GameStream => self.https_port,
        }
    }

    fn take_idle_read(&self, endpoint: ReadEndpoint) -> Option<IdleReadConnection> {
        let mut idle = self.idle_reads.lock().unwrap_or_else(|p| p.into_inner());
        idle.retain(|connection| connection.idle_since.elapsed() < READ_IDLE_LIMIT);
        let index = idle.iter().rposition(|connection| connection.endpoint == endpoint)?;
        Some(idle.swap_remove(index))
    }

    fn fresh_pooled_read(
        &self,
        endpoint: ReadEndpoint,
        request: &Request<'_>,
        timeout: Duration,
        timing: &Timing,
    ) -> Result<Response> {
        let stream = BufReader::new(self.open_https(self.read_port(endpoint), timeout, timing)?);
        timing
            .measure("http_exchange", || {
                self.exchange_pooled_read(endpoint, stream, request, timeout)
            })
            .map_err(https_io_error)
    }

    fn exchange_pooled_read(
        &self,
        endpoint: ReadEndpoint,
        mut stream: BufReader<HttpsStream>,
        request: &Request<'_>,
        timeout: Duration,
    ) -> io::Result<Response> {
        stream.get_ref().sock.set_read_timeout(Some(timeout))?;
        stream.get_ref().sock.set_write_timeout(Some(self.timeout))?;
        let (response, reusable) = http::exchange_keep_alive(
            &mut stream,
            &http::authority(&self.host, self.read_port(endpoint)),
            request,
        )?;
        let acknowledged = endpoint == ReadEndpoint::Api
            || response
                .header("Connection")
                .is_some_and(|value| value.eq_ignore_ascii_case("keep-alive"));
        if reusable && response.is_success() && acknowledged {
            let mut idle = self.idle_reads.lock().unwrap_or_else(|p| p.into_inner());
            idle.retain(|connection| connection.idle_since.elapsed() < READ_IDLE_LIMIT);
            let max_idle = match endpoint {
                ReadEndpoint::Api => 1,
                ReadEndpoint::GameStream => GAMESTREAM_IDLE_SOCKETS,
            };
            if idle.iter().filter(|connection| connection.endpoint == endpoint).count() < max_idle {
                idle.push(IdleReadConnection {
                    endpoint,
                    stream,
                    idle_since: Instant::now(),
                });
            }
        }
        Ok(response)
    }

    fn https_exchange(
        &self,
        port: u16,
        request: &Request<'_>,
        timeout: Duration,
        timing: &Timing,
    ) -> Result<(Response, Option<std::net::SocketAddr>)> {
        let mut stream = self.open_https(port, timeout, timing)?;
        let peer = stream.sock.peer_addr().ok();
        timing
            .measure("http_exchange", || {
                http::exchange(&mut stream, &http::authority(&self.host, port), request)
            })
            .map(|response| (response, peer))
            .map_err(https_io_error)
    }

    fn open_https(&self, port: u16, timeout: Duration, timing: &Timing) -> Result<HttpsStream> {
        let config = self.tls_config()?;
        let bare_host = self.host.trim_start_matches('[').trim_end_matches(']');
        let server_name = ServerName::try_from(bare_host.to_owned())
            .map_err(|_| NvHttpError::InvalidResponse(format!("invalid host name {bare_host}")))?;
        let conn = rustls::ClientConnection::new(config, server_name)?;
        let tcp = timing.measure("resolve_and_tcp_connect", || {
            http::connect(&self.host, port, self.timeout)
        })?;
        tcp.set_read_timeout(Some(timeout))?;
        tcp.set_write_timeout(Some(self.timeout))?;
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        // Rustls normally completes the handshake before the first write.
        if timing.enabled() {
            timing
                .measure("tls_handshake", || stream.conn.complete_io(&mut stream.sock))
                .map_err(https_io_error)?;
        }
        Ok(stream)
    }

    fn xml_from(response: Response) -> Result<Element> {
        let text = response.text();
        let root = match xml::parse(&text) {
            Ok(root) => root,
            Err(e) if !response.is_success() => {
                debug!("non-XML error body ({e}): {text}");
                return Err(NvHttpError::HttpStatus(response.status));
            }
            Err(e) => return Err(e.into()),
        };
        verify_status(&root)?;
        Ok(root)
    }

    pub fn get_http_xml(&self, command: &str, args: &[(&str, String)], timeout: Duration) -> Result<Element> {
        let target = self.target(command, args);
        Self::xml_from(self.http_request(&Request::get(&target), timeout)?)
    }

    pub fn get_https_xml(&self, command: &str, args: &[(&str, String)], timeout: Duration) -> Result<Element> {
        let target = self.target(command, args);
        Self::xml_from(self.https_request(self.https_port, &Request::get(&target), timeout)?)
    }

    // ------------------------------------------------------------------
    // API
    // ------------------------------------------------------------------

    /// Fetches `/serverinfo`, over HTTPS when we are paired (it is the only way
    /// to learn the real pair status) and falling back to HTTP when the host no
    /// longer accepts our certificate.
    pub fn server_info(&mut self) -> Result<ServerInfo> {
        let mut secure_error = None;
        if self.is_pinned() {
            match self.get_https_read_xml("serverinfo") {
                Ok(root) => return Ok(ServerInfo::from_xml(&root)),
                Err(e) if e.is_unauthorized() => {
                    warn!("{} rejected our certificate ({e}); falling back to HTTP", self.host);
                }
                Err(NvHttpError::Io(e)) => {
                    // Not a verdict on the pairing: the HTTPS port didn't
                    // answer (host busy with a launch, firewall…).
                    warn!("HTTPS serverinfo on {} failed ({e}); falling back to HTTP", self.host);
                    secure_error = Some(e.to_string());
                }
                Err(e) => return Err(e),
            }
        }

        let root = self.get_http_xml("serverinfo", &[], self.timeout)?;
        let mut info = ServerInfo::from_xml(&root);
        info.secure_error = secure_error;
        let https_port = if info.https_port == 0 {
            DEFAULT_HTTPS_PORT
        } else {
            info.https_port
        };
        if https_port != self.https_port {
            self.set_https_port(https_port);
            if self.is_pinned() {
                // The HTTPS attempt above used a stale port; try once more.
                // This answer counts, not the stale port's.
                info.secure_error = match self.get_https_read_xml("serverinfo") {
                    Ok(root) => return Ok(ServerInfo::from_xml(&root)),
                    Err(e) if e.is_unauthorized() => {
                        warn!("{} rejected our certificate ({e})", self.host);
                        None
                    }
                    Err(NvHttpError::Io(e)) => Some(e.to_string()),
                    Err(e) => return Err(e),
                };
            }
        }
        Ok(info)
    }

    fn get_https_read_xml(&self, command: &str) -> Result<Element> {
        let target = self.target(command, &[]);
        let response = self.https_gamestream_read(&Request::get(&target))?;
        let supports_keep_alive = response.header(GAMESTREAM_KEEP_ALIVE) == Some("1");
        let root = Self::xml_from(response)?;
        self.gamestream_keep_alive.store(supports_keep_alive, Ordering::Relaxed);
        Ok(root)
    }

    pub fn app_list(&self) -> Result<Vec<AppInfo>> {
        self.get_https_read_xml("applist").map(|root| parse_app_list(&root))
    }

    /// Box art as encoded image bytes (usually PNG).
    pub fn box_art(&self, app_id: u32) -> Result<Vec<u8>> {
        let target = self.target(
            "appasset",
            &[
                ("appid", app_id.to_string()),
                ("AssetType", "2".into()),
                ("AssetIdx", "0".into()),
            ],
        );
        let response = self.https_gamestream_read(&Request::get(&target))?;
        if !response.is_success() {
            return Err(NvHttpError::HttpStatus(response.status));
        }
        let looks_like_xml = response.body.starts_with(b"<?xml") || response.body.starts_with(b"<root");
        if looks_like_xml {
            // Error responses come back as XML with a status code.
            Self::xml_from(response)?;
            return Err(NvHttpError::InvalidResponse("expected an image".into()));
        }
        Ok(response.body)
    }

    pub fn launch(&self, request: &LaunchRequest) -> Result<LaunchResponse> {
        self.start("launch", request)
    }

    pub fn resume(&self, request: &LaunchRequest) -> Result<LaunchResponse> {
        self.start("resume", request)
    }

    fn start(&self, verb: &str, request: &LaunchRequest) -> Result<LaunchResponse> {
        let target = self.target(verb, &request.query_pairs());
        let (response, authenticated_peer) =
            self.https_request_with_peer(self.https_port, &Request::get(&target), self.launch_timeout)?;
        let root = Self::xml_from(response)?;
        let session_url = root.child_text("sessionUrl0").unwrap_or_default().to_owned();
        let ok = root.child_text("gamesession") == Some("1") || root.child_text("resume") == Some("1");
        if !ok && session_url.is_empty() {
            return Err(NvHttpError::InvalidResponse(format!("{verb} did not start a session")));
        }
        let (webtransport_media, browser_media) = match (ok, authenticated_peer, request.media_mirror) {
            (true, Some(peer), MediaMirrorRequest::Native) => (WebTransportMediaOffer::from_launch(&root, peer), None),
            (true, Some(peer), MediaMirrorRequest::Browser(_) | MediaMirrorRequest::BrowserGamepad(_)) => {
                (None, BrowserMediaOffer::from_launch(&root, peer))
            }
            _ => (None, None),
        };
        Ok(LaunchResponse {
            session_url,
            resumed: verb == "resume",
            codec_mode_support: root
                .child_text("ServerCodecModeSupport")
                .and_then(|value| value.parse().ok()),
            authenticated_peer,
            strict_gpu_only: root.child_text("strictGpuOnly") == Some("1"),
            webtransport_media,
            browser_media,
        })
    }

    /// Quits the running app. Only the client that started it may do this on
    /// most hosts.
    pub fn quit_app(&self) -> Result<()> {
        self.get_https_xml("cancel", &[], QUIT_TIMEOUT)?;
        Ok(())
    }
}

/// Checks `<root status_code="...">`. Hosts occasionally send 0xFFFFFFFF, so
/// the code is parsed unsigned and reinterpreted.
pub fn verify_status(root: &Element) -> Result<()> {
    if root.name != "root" {
        return Err(NvHttpError::InvalidResponse(format!("unexpected root <{}>", root.name)));
    }
    let code = root
        .attribute("status_code")
        .and_then(|c| c.trim().parse::<i64>().ok())
        .map(|c| if c > i32::MAX as i64 { c as u32 as i32 as i64 } else { c })
        .ok_or_else(|| NvHttpError::InvalidResponse("missing status_code".into()))?;
    if code == 200 {
        Ok(())
    } else {
        let message = root.attribute("status_message").unwrap_or_default().to_owned();
        // Hermes: ask again in SDR.
        if code == 503 && root.attribute("hdr_fallback") == Some("sdr") {
            return Err(NvHttpError::HdrRefused(message));
        }
        Err(NvHttpError::Host { code, message })
    }
}

fn stale_connection(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
    )
}

fn https_io_error(error: io::Error) -> NvHttpError {
    if tls::is_certificate_rejection(&error) {
        NvHttpError::CertificateMismatch
    } else if let Some(tls_error) = error.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()) {
        NvHttpError::TlsHandshake(tls_error.to_string())
    } else {
        NvHttpError::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_that_stays_silent_is_a_timeout() {
        // Connections are taken, and never answered.
        let silent = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = silent.local_addr().unwrap().port();
        let identity = Arc::new(ClientIdentity::generate().unwrap());
        let cert = identity.cert_der().to_vec();
        let client = NvHttpClient::new("127.0.0.1", port, identity)
            .with_https_port(port)
            .with_server_cert(Some(cert));
        let request = Request::get("/serverinfo");
        let short = Duration::from_millis(50);
        for result in [
            client.http_request(&request, short),
            client.https_request(port, &request, short),
            client.https_pooled_read(ReadEndpoint::GameStream, &request, short),
        ] {
            let Err(NvHttpError::Io(error)) = result else {
                panic!("not a network error: {result:?}");
            };
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(error.to_string().contains("timed out"), "{error}");
        }
    }

    #[test]
    fn a_changed_https_port_with_another_certificate_is_not_a_network_error() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let identity = Arc::new(ClientIdentity::generate().unwrap());
        let other = ClientIdentity::generate().unwrap();
        let provider = tls::client_config(&identity, identity.cert_der())
            .unwrap()
            .crypto_provider()
            .clone();
        let server_config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![rustls::pki_types::CertificateDer::from(other.cert_der().to_vec())],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(other.key_der().to_vec()).into(),
                )
                .unwrap(),
        );
        // Closed again at once: nothing answers there.
        let closed_port = || {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let https = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let https_port = https.local_addr().unwrap().port();
        thread::spawn(move || {
            for tcp in https.incoming().flatten() {
                let tls = rustls::ServerConnection::new(server_config.clone()).unwrap();
                let _ = rustls::StreamOwned::new(tls, tcp).read(&mut [0; 4096]);
            }
        });

        for (new_port, network_error) in [(https_port, false), (closed_port(), true)] {
            let http = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let http_port = http.local_addr().unwrap().port();
            let host = thread::spawn(move || {
                let (mut socket, _) = http.accept().unwrap();
                let _ = socket.read(&mut [0; 4096]);
                let body = format!("<root status_code=\"200\"><HttpsPort>{new_port}</HttpsPort></root>");
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            });
            let mut client = NvHttpClient::new("127.0.0.1", http_port, identity.clone())
                .with_https_port(closed_port())
                .with_server_cert(Some(identity.cert_der().to_vec()));
            let info = client.server_info().unwrap();
            host.join().unwrap();
            assert!(!info.paired);
            assert_eq!(info.secure_error.is_some(), network_error, "{:?}", info.secure_error);
        }
    }

    #[test]
    fn paired_reads_reuse_connections_only_after_the_host_advertises_support() {
        use std::io::{BufRead, Write};
        use std::net::TcpListener;
        use std::thread;

        let identity = Arc::new(ClientIdentity::generate().unwrap());
        let provider = tls::client_config(&identity, identity.cert_der())
            .unwrap()
            .crypto_provider()
            .clone();
        let server_config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![rustls::pki_types::CertificateDer::from(identity.cert_der().to_vec())],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(identity.key_der().to_vec()).into(),
                )
                .unwrap(),
        );

        for supports_keep_alive in [false, true] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let config = server_config.clone();
            let host = thread::spawn(move || {
                let accept = || {
                    let (tcp, _) = listener.accept().unwrap();
                    tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                    BufReader::new(rustls::StreamOwned::new(
                        rustls::ServerConnection::new(config.clone()).unwrap(),
                        tcp,
                    ))
                };
                let reply = |socket: &mut BufReader<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>,
                             endpoint: &str,
                             request_policy: &str,
                             headers: &str,
                             body: &str| {
                    let mut line = String::new();
                    assert_ne!(socket.read_line(&mut line).unwrap(), 0);
                    assert!(line.starts_with(&format!("GET /{endpoint}?")), "{line:?}");
                    let mut policy_seen = false;
                    loop {
                        line.clear();
                        assert_ne!(socket.read_line(&mut line).unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                        policy_seen |= line == format!("Connection: {request_policy}\r\n");
                    }
                    assert!(policy_seen);
                    let stream = socket.get_mut();
                    assert_eq!(stream.conn.handshake_kind(), Some(rustls::HandshakeKind::Full));
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{headers}\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                    stream.flush().unwrap();
                };

                let offer = if supports_keep_alive {
                    "X-Hestia-Read-Keep-Alive: 1\r\n"
                } else {
                    ""
                };
                let mut listing = accept();
                reply(
                    &mut listing,
                    "applist",
                    "close",
                    offer,
                    "<root status_code=\"200\"><App><AppTitle>Test</AppTitle><ID>1</ID></App></root>",
                );
                drop(listing);
                let mut artwork = accept();
                if supports_keep_alive {
                    reply(
                        &mut artwork,
                        "serverinfo",
                        "keep-alive",
                        "Connection: keep-alive\r\nX-Hestia-Read-Keep-Alive: 1\r\n",
                        "<root status_code=\"200\"/>",
                    );
                    reply(
                        &mut artwork,
                        "appasset",
                        "keep-alive",
                        "Connection: keep-alive\r\n",
                        "first",
                    );
                    reply(
                        &mut artwork,
                        "appasset",
                        "keep-alive",
                        "Connection: close\r\n",
                        "second",
                    );
                } else {
                    reply(&mut artwork, "serverinfo", "close", "", "<root status_code=\"200\"/>");
                    drop(artwork);
                    let mut artwork = accept();
                    reply(&mut artwork, "appasset", "close", "", "first");
                    drop(artwork);
                    let mut second = accept();
                    reply(&mut second, "appasset", "close", "", "second");
                }
            });
            let mut client = NvHttpClient::new("127.0.0.1", DEFAULT_HTTP_PORT, identity.clone())
                .with_https_port(port)
                .with_server_cert(Some(identity.cert_der().to_vec()));
            assert_eq!(client.app_list().unwrap()[0].id, 1);
            client.server_info().unwrap();
            assert_eq!(client.box_art(1).unwrap(), b"first");
            assert_eq!(client.box_art(2).unwrap(), b"second");
            host.join().unwrap();
        }
    }

    #[test]
    fn readiness_probes_reuse_a_socket_and_redial_after_the_peer_closes() {
        use std::io::{BufRead, Write};
        use std::net::TcpListener;
        use std::thread;

        let identity = Arc::new(ClientIdentity::generate().unwrap());
        let provider = tls::client_config(&identity, identity.cert_der())
            .unwrap()
            .crypto_provider()
            .clone();
        let server_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(identity.cert_der().to_vec())],
                rustls::pki_types::PrivatePkcs8KeyDer::from(identity.key_der().to_vec()).into(),
            )
            .unwrap();
        let server_config = Arc::new(server_config);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let accept = || {
                let (tcp, _) = listener.accept().unwrap();
                tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                BufReader::new(rustls::StreamOwned::new(
                    rustls::ServerConnection::new(server_config.clone()).unwrap(),
                    tcp,
                ))
            };
            let respond = |socket: &mut BufReader<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>,
                           path: &str,
                           connection: &str,
                           body: &str,
                           keep: bool| {
                let mut line = String::new();
                socket.read_line(&mut line).unwrap();
                assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
                let mut seen_connection = false;
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    seen_connection |= line == format!("Connection: {connection}\r\n");
                }
                assert!(seen_connection);
                let policy = if keep { "keep-alive" } else { "close" };
                let stream = socket.get_mut();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: {policy}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                stream.flush().unwrap();
            };
            let mut first = accept();
            respond(&mut first, "/api/hestia/v1/capabilities", "keep-alive", "first", true);
            respond(&mut first, "/api/hestia/v1/diagnostics", "keep-alive", "reused", true);
            drop(first);

            let mut second = accept();
            respond(&mut second, "/api/hestia/v1/diagnostics", "keep-alive", "fresh", true);
            let mut mutation = accept();
            respond(&mut mutation, "/launch", "close", "single", false);
        });

        let client = NvHttpClient::new("127.0.0.1", port - 1, identity.clone())
            .with_server_cert(Some(identity.cert_der().to_vec()));
        let timeout = Duration::from_secs(3);
        let capabilities = Request::get("/api/hestia/v1/capabilities");
        let diagnostics = Request::get("/api/hestia/v1/diagnostics");
        assert_eq!(client.https_api_probe(&capabilities, timeout).unwrap().body, b"first");
        assert_eq!(client.https_api_probe(&diagnostics, timeout).unwrap().body, b"reused");
        assert_eq!(client.https_api_probe(&diagnostics, timeout).unwrap().body, b"fresh");
        assert_eq!(
            client.https_api_probe(&Request::get("/launch"), timeout).unwrap().body,
            b"single"
        );
        server.join().unwrap();
    }

    #[test]
    fn browser_media_offer_requires_an_opted_in_paired_launch_or_resume() {
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let identity = Arc::new(ClientIdentity::generate().unwrap());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(identity.cert_der().to_vec())],
                PrivatePkcs8KeyDer::from(identity.key_der().to_vec()).into(),
            )
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut key = [0x43; 65];
        key[0] = 4;
        let ticket = "01".repeat(16);
        let pin = "9e".repeat(32);
        let client = NvHttpClient::new("127.0.0.1", DEFAULT_HTTP_PORT, identity.clone())
            .with_https_port(address.port())
            .with_server_cert(Some(identity.cert_der().to_vec()));
        let host_ticket = ticket.clone();
        let host_pin = pin.clone();
        let host = std::thread::spawn(move || {
            let config = Arc::new(server_config);
            let websocket = "<hestiaBrowserWebSocketUrl>wss://fallback.example:8443/hestia/browser/control</hestiaBrowserWebSocketUrl>";
            let malformed =
                "<hestiaBrowserWebSocketUrl>ws://fallback.example/hestia/browser/control</hestiaBrowserWebSocketUrl>";
            let duplicate = format!("{websocket}{websocket}");
            for (verb, requested, gamepad, result, certificate, extra) in [
                ("launch", true, true, "1", Some(host_pin.as_str()), websocket),
                ("resume", true, true, "1", Some(host_pin.as_str()), malformed),
                ("resume", true, true, "1", Some(host_pin.as_str()), duplicate.as_str()),
                ("resume", true, true, "1", Some(host_pin.as_str()), ""),
                ("launch", false, false, "1", Some(host_pin.as_str()), websocket),
                ("resume", true, false, "1", Some("invalid"), websocket),
                ("resume", true, false, "1", None, websocket),
                ("launch", true, false, "0", Some(host_pin.as_str()), websocket),
            ] {
                let (socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let connection = rustls::ServerConnection::new(config.clone()).unwrap();
                let mut stream = rustls::StreamOwned::new(connection, socket);
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("GET /{verb}?")));
                assert_eq!(line.contains("hestiaBrowserWebTransportKey="), requested);
                assert_eq!(line.contains("hestiaBrowserWebTransportInput=1"), gamepad);
                if requested {
                    assert!(line.contains(&format!("hestiaBrowserWebTransportKey={}", hex::encode(&key))));
                }
                assert!(!line.contains("hestiaWebTransportMedia="));
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }

                let flag = if verb == "launch" { "gamesession" } else { "resume" };
                let mut body = format!(
                    "<root status_code=\"200\"><{flag}>{result}</{flag}><sessionUrl0>rtsp://localhost:48010</sessionUrl0>"
                );
                if let Some(certificate) = certificate {
                    body.push_str(&format!(
                        "<hestiaBrowserWebTransportPort>47990</hestiaBrowserWebTransportPort>\
                         <hestiaBrowserWebTransportTicket>{host_ticket}</hestiaBrowserWebTransportTicket>\
                         <hestiaBrowserWebTransportCertificateSha256>{certificate}</hestiaBrowserWebTransportCertificateSha256>"
                    ));
                }
                body.push_str(extra);
                body.push_str("</root>");
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                stream.flush().unwrap();
            }
        });

        let mut request = LaunchRequest::new(1, 1920, 1080, 60);
        request.media_mirror = MediaMirrorRequest::BrowserGamepad(key);
        for (response, expected_url) in [
            (
                client.launch(&request).unwrap(),
                Some("wss://fallback.example:8443/hestia/browser/control"),
            ),
            (client.resume(&request).unwrap(), None),
            (client.resume(&request).unwrap(), None),
            (client.resume(&request).unwrap(), None),
        ] {
            let offer = response.browser_media.unwrap();
            assert_eq!(offer.media.endpoint, "127.0.0.1:47990".parse().unwrap());
            assert_eq!(offer.media.ticket, [1; 16]);
            assert_eq!(offer.certificate_sha256, [0x9e; 32]);
            assert_eq!(offer.websocket_url.as_ref().map(|url| url.as_str()), expected_url);
            assert!(!format!("{offer:?}").contains(&ticket));
            assert!(response.webtransport_media.is_none());
        }
        request.media_mirror = MediaMirrorRequest::Off;
        assert!(client.launch(&request).unwrap().browser_media.is_none());
        request.media_mirror = MediaMirrorRequest::Browser(key);
        assert!(client.resume(&request).unwrap().browser_media.is_none());
        let ordinary = client.resume(&request).unwrap();
        assert!(ordinary.browser_media.is_none());
        assert_eq!(ordinary.session_url, "rtsp://localhost:48010");
        assert!(client.launch(&request).unwrap().browser_media.is_none());
        host.join().unwrap();
    }

    #[test]
    fn a_host_that_refuses_hdr_says_so_itself() {
        let status = |response| verify_status(&xml::parse(response).unwrap()).unwrap_err();
        let refused = status(r#"<root status_code="503" hdr_fallback="sdr" status_message="8-bit screen"/>"#);
        assert!(matches!(&refused, NvHttpError::HdrRefused(why) if why == "8-bit screen"));
        for other in [
            r#"<root status_code="503" status_message="8-bit screen"/>"#,
            r#"<root status_code="503" hdr_fallback="" status_message="8-bit screen"/>"#,
            r#"<root status_code="403" hdr_fallback="sdr"/>"#,
        ] {
            assert!(matches!(status(other), NvHttpError::Host { .. }), "{other}");
        }
    }

    #[test]
    fn status_codes() {
        let ok = xml::parse("<root status_code=\"200\"/>").unwrap();
        assert!(verify_status(&ok).is_ok());
        let unauthorized = xml::parse("<root status_code=\"401\" status_message=\"no\"/>").unwrap();
        let err = verify_status(&unauthorized).unwrap_err();
        assert!(err.is_unauthorized());
        let weird = xml::parse("<root status_code=\"4294967295\"/>").unwrap();
        assert!(matches!(verify_status(&weird), Err(NvHttpError::Host { code: -1, .. })));
    }
}
