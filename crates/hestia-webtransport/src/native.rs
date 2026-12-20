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

pub use keyframe::KeyframeRequests;

use crate::encoded::{ACTIVE_AUTH_INTERVAL, EncodedSender, LIVE_DATAGRAM_DEADLINES};
use crate::offer::MediaOffers;
use crate::{DENIED, MEDIA_KEYFRAME, MediaTicket, READY, STATUS, UNSUPPORTED, media_claim, read_message, send_message};

pub const CONTROL_PATH: &str = "/hestia/control";
const DEADLINE: Duration = Duration::from_secs(10);
const CLOSE_GRACE: Duration = Duration::from_secs(2);
const MAX_SESSIONS: usize = 16;
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(250);

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
type PairingCheck = dyn Fn(&[u8], Option<SocketAddr>) -> bool + Send + Sync;

pub fn paired_client(local: SocketAddr, identity: &ClientIdentity, host_pin: &[u8]) -> Result<Client> {
    let mut tls = (*hestia_nvhttp::tls::client_config(identity, host_pin)?).clone();
    tls.alpn_protocols = vec![transport::ALPN.as_bytes().to_vec()];
    let config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    Ok(transport::Client::new(Endpoint::client(local)?, config).into())
}

/// Connect to the UDP endpoint authorized by the host's paired HTTPS response.
pub async fn connect_paired(client: &hestia_nvhttp::NvHttpClient, endpoint: SocketAddr) -> Result<Session> {
    let (transport, url) = paired_connection(client, endpoint)?;
    Ok(transport.connect(url).await?)
}

pub(crate) fn paired_connection(
    client: &hestia_nvhttp::NvHttpClient,
    endpoint: SocketAddr,
) -> Result<(Client, url::Url)> {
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
    let transport = paired_client(local, client.identity(), pin)?;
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

pub(crate) fn bind_endpoint(local: SocketAddr, config: quinn::ServerConfig) -> std::io::Result<Endpoint> {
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
            if now.duration_since(last_request) < KEYFRAME_REQUEST_INTERVAL {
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
        result = sender.send_checked(native, repair, Some(LIVE_DATAGRAM_DEADLINES), || check(false)) => {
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
    }
}
