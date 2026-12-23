//! Dedicated, opt-in listener for approved browser clients.

use std::error::Error;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::{Endpoint, Incoming, crypto::rustls::QuicServerConfig};
use ring::digest::{SHA256, digest};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::{task::JoinSet, time::timeout};
use url::{Host, Url};
use web_transport::quinn::{ALPN, Request};

use crate::browser_auth::{CERTIFICATE_HASH_LEN, PUBLIC_KEY_LEN, server::accept};
use crate::native::{bind_endpoint, send_authorized_media};
use crate::offer::BrowserMediaOffers;
use crate::{
    DENIED, MEDIA_TICKET_BYTES, MediaTicket, READY, STATUS, UNSUPPORTED, media_claim, read_message, send_message,
};

pub use hestia_nvhttp::launch::BROWSER_CONTROL_PATH;
const MAX_SESSIONS: usize = 16;
const CONNECT_DEADLINE: Duration = Duration::from_secs(2);
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);
const CLOSE_GRACE: Duration = Duration::from_millis(500);

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
pub(crate) type KeyPolicy = dyn Fn(&[u8; PUBLIC_KEY_LEN], SocketAddr) -> bool + Send + Sync;

/// The exact origin serialized by the browser's Origin header.
#[derive(Clone)]
pub struct BrowserOrigin(pub(crate) String);

impl BrowserOrigin {
    /// Accept HTTPS origins and HTTP only on loopback for local use.
    pub fn parse(origin: &str) -> Result<Self> {
        let url = Url::parse(origin)?;
        let loopback = match url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            Some(Host::Domain(host)) => host == "localhost",
            None => false,
        };
        if (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.origin().ascii_serialization() == origin
        {
            return Ok(Self(origin.to_owned()));
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected one canonical HTTPS or loopback origin",
        )
        .into())
    }
}

pub struct BrowserListener {
    endpoint: Endpoint,
    certificate_hash: [u8; CERTIFICATE_HASH_LEN],
    offers: Arc<BrowserMediaOffers>,
}

impl Drop for BrowserListener {
    fn drop(&mut self) {
        self.offers.close();
    }
}

impl BrowserListener {
    /// Bind with a dedicated short-lived browser TLS identity supplied by the caller.
    pub fn bind(
        local: SocketAddr,
        certificate: CertificateDer<'static>,
        private_key: PrivateKeyDer<'static>,
    ) -> Result<Self> {
        Self::bind_with_transport(local, certificate, private_key, quinn::TransportConfig::default())
    }

    /// Bind with caller-supplied QUIC transport settings.
    pub fn bind_with_transport(
        local: SocketAddr,
        certificate: CertificateDer<'static>,
        private_key: PrivateKeyDer<'static>,
        transport: quinn::TransportConfig,
    ) -> Result<Self> {
        let certificate_hash = digest(&SHA256, certificate.as_ref()).as_ref().try_into()?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(vec![certificate], private_key)?;
        tls.alpn_protocols = vec![ALPN.as_bytes().to_vec()];
        tls.send_tls13_tickets = 0;
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        config.transport_config(Arc::new(transport));
        Ok(Self {
            endpoint: bind_endpoint(local, config)?,
            certificate_hash,
            offers: Arc::new(BrowserMediaOffers::new()),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    pub fn certificate_hash(&self) -> [u8; CERTIFICATE_HASH_LEN] {
        self.certificate_hash
    }

    /// Create launch offers bound to the approved browser public key.
    pub fn media_offers(&self) -> Arc<BrowserMediaOffers> {
        self.offers.clone()
    }

    /// Run QUIC and its reliable fallback under one shutdown and key policy.
    /// The TCP listener uses the same single-use tickets as the UDP listener.
    #[cfg(feature = "browser-websocket")]
    pub async fn run_with_websocket(
        self,
        websocket: crate::browser_websocket::BrowserWebSocketListener,
        origin: BrowserOrigin,
        authorize: impl Fn(&[u8; PUBLIC_KEY_LEN], SocketAddr) -> bool + Send + Sync + 'static,
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<()> {
        let authorize = Arc::new(authorize);
        let authorize_websocket = authorize.clone();
        let (stop_quic, quic_stopped) = tokio::sync::oneshot::channel();
        let (stop_websocket, websocket_stopped) = tokio::sync::oneshot::channel();
        let websocket = websocket.run(
            origin.clone(),
            self.certificate_hash(),
            self.media_offers(),
            move |key, address| authorize_websocket(key, address),
            async {
                let _ = websocket_stopped.await;
            },
        );
        let quic = self.run(origin, move |key, address| authorize(key, address), async {
            let _ = quic_stopped.await;
        });
        tokio::pin!(quic, websocket, shutdown);
        tokio::select! {
            biased;
            _ = &mut shutdown => {
                let _ = stop_websocket.send(());
                let _ = stop_quic.send(());
                let ((), result) = tokio::join!(quic, websocket);
                result
            }
            _ = &mut quic => {
                let _ = stop_websocket.send(());
                websocket.await
            }
            result = &mut websocket => {
                // Continue serving the primary endpoint when TCP accept fails.
                tokio::select! {
                    _ = &mut shutdown => { let _ = stop_quic.send(()); quic.await; }
                    _ = &mut quic => {}
                }
                result
            }
        }
    }

    /// Serve status and explicitly offered media over WebTransport. Consult the
    /// live registry for control requests and while sending media.
    pub async fn run(
        self,
        origin: BrowserOrigin,
        authorize: impl Fn(&[u8; PUBLIC_KEY_LEN], SocketAddr) -> bool + Send + Sync + 'static,
        shutdown: impl Future<Output = ()>,
    ) {
        let origin = Arc::new(origin);
        let authorize: Arc<KeyPolicy> = Arc::new(authorize);
        let mut sessions = JoinSet::new();
        let mut reap_offers = tokio::time::interval(Duration::from_secs(1));
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => break,
                _ = sessions.join_next(), if !sessions.is_empty() => {}
                _ = reap_offers.tick() => self.offers.expire(Instant::now()),
                incoming = self.endpoint.accept() => {
                    let Some(incoming) = incoming else { break };
                    if sessions.len() >= MAX_SESSIONS {
                        incoming.refuse();
                        continue;
                    }
                    let origin = origin.clone();
                    let authorize = authorize.clone();
                    let certificate_hash = self.certificate_hash;
                    let offers = self.offers.clone();
                    sessions.spawn(async move {
                        let _ = run_session(incoming, origin, authorize, certificate_hash, offers).await;
                    });
                }
            }
        }
        self.offers.close();
        self.endpoint.close(0u32.into(), b"browser listener stopped");
        sessions.shutdown().await;
        let _ = timeout(CLOSE_GRACE, self.endpoint.wait_idle()).await;
    }
}

async fn run_session(
    incoming: Incoming,
    origin: Arc<BrowserOrigin>,
    authorize: Arc<KeyPolicy>,
    certificate_hash: [u8; CERTIFICATE_HASH_LEN],
    offers: Arc<BrowserMediaOffers>,
) -> Result<()> {
    let request = timeout(CONNECT_DEADLINE, async {
        Ok::<_, Box<dyn Error + Send + Sync>>(Request::accept(incoming.await?).await?)
    })
    .await??;
    let Some(peer) = accept(request, BROWSER_CONTROL_PATH, &origin.0, &certificate_hash, &*authorize).await? else {
        return Ok(());
    };
    let session = peer.session();
    loop {
        let (send, message) = match timeout(REQUEST_DEADLINE, async {
            let (send, recv) = session.accept_bi().await?;
            Ok::<_, crate::Error>((send, read_message(recv).await?))
        })
        .await
        {
            Ok(Ok(request)) => request,
            _ => break,
        };
        let allowed = peer.is_authorized(&*authorize);
        let (response, sender) = if !allowed {
            (DENIED, None)
        } else if message == STATUS {
            (READY, None)
        } else if let Some((ticket, repair)) = media_claim(&message) {
            let sender = <[u8; MEDIA_TICKET_BYTES]>::try_from(ticket).ok().and_then(|ticket| {
                offers.claim_browser(MediaTicket::from_bytes(ticket), &peer.key, |key| {
                    authorize(key, peer.connection.remote_address())
                })
            });
            (
                if sender.is_some() { READY } else { DENIED },
                sender.map(|sender| (sender, repair)),
            )
        } else {
            (UNSUPPORTED, None)
        };
        timeout(REQUEST_DEADLINE, send_message(send, response)).await??;
        if let Some((sender, repair)) = sender {
            return send_authorized_media(sender, repair, &peer.native, &peer.connection, |address| {
                authorize(peer.key.as_bytes(), address)
            })
            .await;
        }
        if !allowed {
            let _ = timeout(CLOSE_GRACE, session.closed()).await;
            break;
        }
    }
    session.close(0, "browser status session ended");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_explicit_secure_and_loopback_origins() {
        for origin in ["https://client.example", "http://127.0.0.1:5173", "http://[::1]:5173"] {
            assert!(BrowserOrigin::parse(origin).is_ok(), "{origin}");
        }
        for origin in [
            "http://client.example",
            "https://client.example/",
            "https://client.example/path",
            "null",
            "*",
        ] {
            assert!(BrowserOrigin::parse(origin).is_err(), "{origin}");
        }
    }
}
