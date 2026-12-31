//! Native Quinn endpoints for the paired WebTransport status service.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hestia_crypto::ClientIdentity;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Endpoint, Incoming};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};
use tokio::task::JoinSet;
use tokio::time::timeout;
use web_transport::quinn::{self as transport, http::StatusCode};
use web_transport::{Client, Session};

mod keyframe;
mod receiver;

pub use keyframe::KeyframeRequests;

use crate::encoded::{ACTIVE_AUTH_INTERVAL, EncodedSender, KeyframeInFlight, LIVE_VIDEO_MAX_AGE};
use crate::offer::MediaOffers;
use crate::{DENIED, MEDIA_KEYFRAME, MediaTicket, READY, STATUS, UNSUPPORTED, media_claim, read_message, send_message};

pub const CONTROL_PATH: &str = "/hestia/control";
const DEADLINE: Duration = Duration::from_secs(10);
const CLOSE_GRACE: Duration = Duration::from_secs(2);
const MAX_SESSIONS: usize = 16;
/// Datagrams leave this buffer in order, so audio waits behind the video in it.
/// One paced burst is enough to keep a fast link busy, and lasts 26 ms at 5 Mbps.
const DATAGRAM_SEND_BUFFER: usize = 16 * 1024;
/// Asked for by the client, as for GameStream video. A large picture arrives in one burst.
const CLIENT_RECEIVE_BUFFER: usize = 8 << 20;
/// A handshake packet is sent again after three times this value. Quinn's
/// default resends after one second, later than a client waits to attach.
const INITIAL_RTT: Duration = Duration::from_millis(100);
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(250);
/// What the host enforces. It is shorter because a request can travel faster
/// than the one before it, and the client repeats an ignored one only later.
const MIN_KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(200);

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
type PairingCheck = dyn Fn(&[u8], Option<SocketAddr>) -> bool + Send + Sync;

pub fn paired_client(local: SocketAddr, identity: &ClientIdentity, host_pin: &[u8]) -> Result<Client> {
    Ok(quinn_client(local, identity, host_pin)?.into())
}

fn quinn_client(local: SocketAddr, identity: &ClientIdentity, host_pin: &[u8]) -> Result<transport::Client> {
    let mut tls = (*hestia_nvhttp::tls::client_config(identity, host_pin)?).clone();
    tls.alpn_protocols = vec![transport::ALPN.as_bytes().to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    let mut transport = quinn::TransportConfig::default();
    transport.initial_rtt(INITIAL_RTT);
    config.transport_config(Arc::new(transport));
    let endpoint = Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        client_socket(local)?,
        quinn::default_runtime().ok_or("no async runtime found")?,
    )?;
    Ok(transport::Client::new(endpoint, config))
}

fn client_socket(local: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    let socket = socket2::Socket::new(socket2::Domain::for_address(local), socket2::Type::DGRAM, None)?;
    if local.is_ipv6() {
        // Reach mapped IPv4 addresses where the system allows it.
        let _ = socket.set_only_v6(false);
    }
    match socket
        .set_recv_buffer_size(CLIENT_RECEIVE_BUFFER)
        .and_then(|()| socket.recv_buffer_size())
    {
        // Linux grants up to net.core.rmem_max and reports twice the usable size.
        Ok(granted) => log::info!(
            "WebTransport receive buffer: {} KiB, asked for {} KiB",
            granted / 1024,
            CLIENT_RECEIVE_BUFFER / 1024
        ),
        Err(error) => log::warn!("could not enlarge the WebTransport receive buffer: {error}"),
    }
    socket.bind(&local.into())?;
    Ok(socket.into())
}

/// Connect to the UDP endpoint authorized by the host's paired HTTPS response.
pub async fn connect_paired(client: &hestia_nvhttp::NvHttpClient, endpoint: SocketAddr) -> Result<Session> {
    Ok(connect_paired_with_path(client, endpoint).await?.0)
}

/// [`connect_paired`], with what QUIC measures on the way to the host.
pub async fn connect_paired_with_path(
    client: &hestia_nvhttp::NvHttpClient,
    endpoint: SocketAddr,
) -> Result<(Session, NetworkPath)> {
    let (transport, url) = paired_connection(client, endpoint)?;
    let session = transport.connect(url).await?;
    let path = NetworkPath((*session).clone());
    Ok((session.into(), path))
}

/// The network path of a connection, as text for the log. A receiver sends
/// little but acknowledgements, so what it lost and its congestion window say
/// nothing about the media.
pub struct NetworkPath(quinn::Connection);

impl fmt::Display for NetworkPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stats = self.0.stats();
        let (path, ms) = (stats.path, |time: Duration| time.as_secs_f64() * 1000.0);
        write!(
            f,
            "RTT {:.1} ms (lowest {:.1}), {} UDP packets received; sending side: {} packets, {} lost, \
             congestion window {} bytes, MTU {}; ",
            ms(path.rtt),
            ms(path.min_rtt),
            stats.udp_rx.datagrams,
            path.sent_packets,
            path.lost_packets,
            path.cwnd,
            path.current_mtu
        )?;
        match self.0.close_reason() {
            None | Some(quinn::ConnectionError::LocallyClosed) => f.write_str("closed by this side"),
            // The peer repeats a reason that this side gave.
            Some(quinn::ConnectionError::ApplicationClosed(close)) => {
                write!(f, "closed: {}", String::from_utf8_lossy(&close.reason).escape_debug())
            }
            Some(reason) => write!(f, "{reason}"),
        }
    }
}

pub(crate) fn paired_connection(
    client: &hestia_nvhttp::NvHttpClient,
    endpoint: SocketAddr,
) -> Result<(transport::Client, url::Url)> {
    let pin = client.server_cert().ok_or("host has no paired certificate")?;
    if let SocketAddr::V6(address) = endpoint
        && address.scope_id() != 0
    {
        return Err("the URL library does not support scoped IPv6 addresses".into());
    }
    let local = match endpoint {
        SocketAddr::V4(_) => SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0)),
    };
    let transport = quinn_client(local, client.identity(), pin)?;
    let url = format!("https://{endpoint}{CONTROL_PATH}").parse()?;
    Ok((transport, url))
}

struct LiveClientVerifier {
    provider: Arc<CryptoProvider>,
    authorize: Arc<PairingCheck>,
}

impl fmt::Debug for LiveClientVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LiveClientVerifier")
    }
}

impl ClientCertVerifier for LiveClientVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        if !(self.authorize)(end_entity.as_ref(), None) {
            return Err(CertificateError::ApplicationVerificationFailure.into());
        }
        // The registry pins the leaf. Rustls still validates the certificate and
        // the handshake signature. Recheck the exact leaf and route at dispatch.
        let mut roots = rustls::RootCertStore::empty();
        roots.add(end_entity.clone().into_owned())?;
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots), self.provider.clone())
            .build()
            .map_err(|_| CertificateError::ApplicationVerificationFailure)?
            .verify_client_cert(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, signed, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, signed, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// A bound endpoint for native control and explicitly offered media.
pub struct Listener {
    endpoint: Endpoint,
    authorize: Arc<PairingCheck>,
    offers: Arc<MediaOffers>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.offers.close();
    }
}

impl Listener {
    /// The callback consults the current pairing registry. A missing peer
    /// address requests a certificate-only lookup during the TLS handshake.
    /// It can run before the peer proves key possession. With a peer address,
    /// also enforce the authenticated client's current network policy.
    pub fn bind(
        local: SocketAddr,
        certificate: Vec<CertificateDer<'static>>,
        private_key: PrivateKeyDer<'static>,
        authorize: impl Fn(&[u8], Option<SocketAddr>) -> bool + Send + Sync + 'static,
    ) -> Result<Self> {
        let authorize: Arc<PairingCheck> = Arc::new(authorize);
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = LiveClientVerifier {
            provider: provider.clone(),
            authorize: authorize.clone(),
        };
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(Arc::new(verifier))
            .with_single_cert(certificate, private_key)?;
        tls.alpn_protocols = vec![transport::ALPN.as_bytes().to_vec()];
        tls.send_tls13_tickets = 0;
        let config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        let endpoint = bind_endpoint(local, config)?;
        Ok(Self {
            endpoint,
            authorize,
            offers: Arc::new(MediaOffers::new()),
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Prepare per-launch offers from the host thread. Only paired sessions
    /// matching the launch certificate can claim an offer.
    pub fn media_offers(&self) -> Arc<MediaOffers> {
        self.offers.clone()
    }

    /// Run on the host runtime until shutdown. Handshakes count toward the
    /// session limit and both negotiation and individual reads have deadlines.
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        tokio::pin!(shutdown);
        let mut sessions = JoinSet::new();
        let mut reap_offers = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                _ = sessions.join_next(), if !sessions.is_empty() => {}
                _ = reap_offers.tick() => self.offers.expire(Instant::now()),
                incoming = self.endpoint.accept() => {
                    let Some(incoming) = incoming else { break };
                    if sessions.len() >= MAX_SESSIONS {
                        incoming.refuse();
                        continue;
                    }
                    let authorize = self.authorize.clone();
                    let offers = self.offers.clone();
                    sessions.spawn(async move {
                        let _ = run_session(incoming, authorize, offers).await;
                    });
                }
            }
        }
        self.offers.close();
        self.endpoint.close(0u32.into(), b"listener stopped");
        sessions.shutdown().await;
        let _ = timeout(CLOSE_GRACE, self.endpoint.wait_idle()).await;
    }
}

pub(crate) fn bind_endpoint(local: SocketAddr, mut config: quinn::ServerConfig) -> std::io::Result<Endpoint> {
    let mut transport = quinn::TransportConfig::default();
    transport.datagram_send_buffer_size(DATAGRAM_SEND_BUFFER);
    transport.initial_rtt(INITIAL_RTT);
    config.transport_config(Arc::new(transport));
    if local.is_ipv6() && local.ip().is_unspecified() {
        // Hermes uses the IPv6 wildcard for its dual-stack mode. Enable
        // mapped IPv4 explicitly so it also works with bindv6only set.
        let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, None)?;
        socket.set_only_v6(false)?;
        socket.set_nonblocking(true)?;
        socket.bind(&local.into())?;
        Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(config),
            socket.into(),
            Arc::new(quinn::TokioRuntime),
        )
    } else {
        Endpoint::server(config, local)
    }
}

async fn run_session(incoming: Incoming, authorize: Arc<PairingCheck>, offers: Arc<MediaOffers>) -> Result<()> {
    let negotiate = async {
        let conn = incoming.await?;
        Ok::<_, Box<dyn Error + Send + Sync>>(transport::Request::accept(conn).await?)
    };
    let request = timeout(DEADLINE, negotiate).await??;
    let connection = request.conn().clone();
    let certificates = connection
        .peer_identity()
        .and_then(|identity| identity.downcast::<Vec<CertificateDer<'static>>>().ok())
        .ok_or("missing peer certificate")?;
    let certificate = certificates.first().ok_or("empty peer certificate chain")?;
    let authorized = || authorize(certificate.as_ref(), Some(connection.remote_address()));
    if !authorized() {
        timeout(DEADLINE, request.reject(StatusCode::FORBIDDEN)).await??;
        return Ok(());
    }
    if request.url.path() != CONTROL_PATH {
        timeout(DEADLINE, request.reject(StatusCode::NOT_FOUND)).await??;
        return Ok(());
    }
    let native = timeout(DEADLINE, request.ok()).await??;
    let session = Session::from(native.clone());
    loop {
        let (send, message) = match timeout(DEADLINE, async {
            let (send, recv) = session.accept_bi().await?;
            Ok::<_, crate::Error>((send, read_message(recv).await?))
        })
        .await
        {
            Ok(Ok(request)) => request,
            _ => break,
        };
        let (response, sender) = if !authorized() {
            (DENIED, None)
        } else if message == STATUS {
            (READY, None)
        } else if let Some((ticket, repair)) = media_claim(&message) {
            let sender = <[u8; crate::MEDIA_TICKET_BYTES]>::try_from(ticket)
                .ok()
                .and_then(|ticket| offers.claim(MediaTicket::from_bytes(ticket), certificate.as_ref()));
            (
                if sender.is_some() { READY } else { DENIED },
                sender.map(|sender| (sender, repair)),
            )
        } else {
            (UNSUPPORTED, None)
        };
        timeout(DEADLINE, send_message(send, response)).await??;
        if let Some((sender, repair)) = sender {
            return send_authorized_media(sender, repair, &native, &connection, |peer| {
                authorize(certificate.as_ref(), Some(peer))
            })
            .await;
        }
    }
    session.close(0, "status session ended");
    Ok(())
}

pub(crate) async fn send_authorized_media(
    sender: EncodedSender,
    repair: bool,
    native: &transport::Session,
    connection: &quinn::Connection,
    authorize: impl Fn(SocketAddr) -> bool,
) -> Result<()> {
    let last_check = Mutex::new(None);
    let check = |refresh: bool| {
        let current_peer = connection.remote_address();
        let now = Instant::now();
        let mut last_check = last_check.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !refresh
            && let Some((peer, at, allowed)) = *last_check
            && peer == current_peer
            && now.duration_since(at) < ACTIVE_AUTH_INTERVAL
        {
            return allowed;
        }
        let allowed = authorize(current_peer);
        *last_check = Some((current_peer, now, allowed));
        allowed
    };
    let check_policy = async {
        let mut checks = tokio::time::interval(ACTIVE_AUTH_INTERVAL);
        loop {
            checks.tick().await;
            if !check(true) {
                break;
            }
        }
    };
    if !check(true) {
        native.close(1, b"media authorization ended");
        return Ok(());
    }
    // A claimed mirror can begin between keyframes.
    let keyframe_requested = sender.keyframe_request_flag();
    keyframe_requested.store(true, Ordering::Relaxed);
    let keyframe_in_flight = KeyframeInFlight::default();
    let feedback_session = Session::from(native.clone());
    let input = crate::gamepad::serve(&feedback_session, sender.gamepad_offer(), || check(true));
    let feedback = async {
        let mut last_request = Instant::now();
        while let Ok(stream) = feedback_session.accept_uni().await {
            tokio::task::yield_now().await;
            let message = timeout(DEADLINE, read_message(stream)).await;
            if !matches!(message, Ok(Ok(ref bytes)) if bytes == MEDIA_KEYFRAME) {
                continue;
            }
            let now = Instant::now();
            if now.duration_since(last_request) < MIN_KEYFRAME_REQUEST_INTERVAL
                || keyframe_in_flight.answers_request_at(now)
            {
                continue;
            }
            if !check(true) {
                return;
            }
            keyframe_requested.store(true, Ordering::Relaxed);
            last_request = now;
        }
    };
    tokio::select! {
        biased;
        _ = check_policy => {
            native.close(1, b"media authorization ended");
            Ok(())
        }
        result = sender.send_checked(native, repair, Some(LIVE_VIDEO_MAX_AGE), &keyframe_in_flight, || check(false)) => {
            match result {
                Err(crate::Error::Message(error)) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    native.close(1, b"media authorization ended");
                    Ok(())
                }
                result => {
                    native.close(0, b"media source ended");
                    Ok(result?)
                }
            }
        }
        _ = input => {
            native.close(1, b"media input transport ended");
            Ok(())
        }
        _ = feedback => {
            native.close(1, b"media feedback ended");
            Ok(())
        }
        // Otherwise expiring pictures keep requesting keyframes until the idle timeout.
        _ = receiver::silent(connection) => {
            native.close(1, b"media receiver stopped responding");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_enlarges_its_receive_buffer() {
        let local = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
        let receive_buffer = |socket: &std::net::UdpSocket| socket2::SockRef::from(socket).recv_buffer_size().unwrap();
        let default = std::net::UdpSocket::bind(local).unwrap();
        assert!(receive_buffer(&client_socket(local).unwrap()) > receive_buffer(&default));
    }

    #[tokio::test]
    async fn the_path_says_how_the_connection_ended() {
        let host = ClientIdentity::generate().unwrap();
        let client = Arc::new(ClientIdentity::generate().unwrap());
        let listener = Listener::bind(
            (std::net::Ipv4Addr::LOCALHOST, 0).into(),
            vec![CertificateDer::from(host.cert_der().to_vec())],
            PrivateKeyDer::try_from(host.key_der().to_vec()).unwrap(),
            |_, _| true,
        )
        .unwrap();
        let endpoint = listener.local_addr().unwrap();
        let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
        let running = tokio::spawn(listener.run(async {
            let _ = stopping.await;
        }));
        let client =
            hestia_nvhttp::NvHttpClient::new("127.0.0.1", 0, client).with_server_cert(Some(host.cert_der().to_vec()));

        let (session, path) = connect_paired_with_path(&client, endpoint).await.unwrap();
        drop(session);
        let text = path.to_string();
        assert!(
            text.starts_with("RTT ") && text.ends_with("closed by this side"),
            "{text}"
        );

        let (session, path) = connect_paired_with_path(&client, endpoint).await.unwrap();
        stop.send(()).unwrap();
        session.closed().await;
        let text = path.to_string();
        assert!(text.ends_with("closed: listener stopped"), "{text}");
        running.await.unwrap();
    }

    #[tokio::test]
    async fn a_keyframe_request_that_travels_faster_than_the_last_one_counts() {
        let host = ClientIdentity::generate().unwrap();
        let client = ClientIdentity::generate().unwrap();
        let listener = Listener::bind(
            (std::net::Ipv4Addr::LOCALHOST, 0).into(),
            vec![CertificateDer::from(host.cert_der().to_vec())],
            PrivateKeyDer::try_from(host.key_der().to_vec()).unwrap(),
            |_, _| true,
        )
        .unwrap();
        let url = format!("https://{}{CONTROL_PATH}", listener.local_addr().unwrap());
        let (ticket, source) = listener.media_offers().prepare(client.cert_der()).unwrap();
        let running = tokio::spawn(listener.run(std::future::pending()));
        let local = (std::net::Ipv4Addr::LOCALHOST, 0).into();
        let session = paired_client(local, &client, host.cert_der())
            .unwrap()
            .connect(url.parse().unwrap())
            .await
            .unwrap();
        assert!(crate::attach_media_with_video_repair(&session, ticket).await.unwrap());
        assert!(source.take_keyframe_request());

        // The client waits 250 ms. The first request took 25 ms longer.
        tokio::time::sleep(Duration::from_millis(300)).await;
        for wait in [0, 225] {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            crate::request_keyframe(&session).await.unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert!(source.take_keyframe_request(), "after {wait} ms");
        }
        running.abort();
    }
}
