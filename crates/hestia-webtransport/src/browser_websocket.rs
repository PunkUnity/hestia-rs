//! Opt-in, reliable fallback for the authenticated browser control and media route.

use std::error::Error;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use qmux::{Config, Error as QmuxError, Transport, Version};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async_with_config,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
        http::{HeaderValue, StatusCode, header::SEC_WEBSOCKET_PROTOCOL},
        protocol::WebSocketConfig,
    },
};
use web_transport_trait::{RecvStream, SendStream, Session};

use crate::browser_auth::{
    CERTIFICATE_HASH_LEN, PUBLIC_KEY_LEN, SIGNATURE_LEN,
    server::{BrowserChallenge, VerifiedBrowserKey, origin_allowed},
};
use crate::browser_listener::{BROWSER_CONTROL_PATH, BrowserOrigin, KeyPolicy};
use crate::encoded::{EncodedSender, ReliableMediaStream};
use crate::offer::BrowserMediaOffers;
use crate::{DENIED, MAX_MESSAGE, MEDIA_TICKET_BYTES, MediaTicket, READY, UNSUPPORTED, media_claim, status_response};

pub const BROWSER_WEBSOCKET_PROTOCOL: &str = "webtransport.hestia-v2";
const APPLICATION_PROTOCOL: &str = "hestia-v2";
const MAX_SESSIONS: usize = 16;
const MAX_WEBSOCKET_MESSAGE: usize = 8192;
const MAX_INBOUND_MESSAGES: usize = 256;
const MAX_INBOUND_BYTES: usize = 64 * 1024;
const CONNECT_DEADLINE: Duration = Duration::from_secs(3);
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);
const CLOSE_GRACE: Duration = Duration::from_millis(500);
const WRITE_DEADLINE: Duration = Duration::from_millis(500);

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub struct BrowserWebSocketListener {
    listener: TcpListener,
    tls: TlsAcceptor,
}

impl BrowserWebSocketListener {
    /// Use the hostname's browser-trusted TLS identity. The QUIC certificate
    /// hash is supplied separately and binds the shared browser proof.
    pub fn bind(
        address: SocketAddr,
        certificates: Vec<CertificateDer<'static>>,
        private_key: PrivateKeyDer<'static>,
    ) -> Result<Self> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(certificates, private_key)?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        config.send_tls13_tickets = 0;

        let socket = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP))?;
        if address.is_ipv6() && address.ip().is_unspecified() {
            socket.set_only_v6(false)?;
        }
        #[cfg(unix)]
        // Rebind after certificate renewal even with recently closed TCP sessions.
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&address.into())?;
        socket.listen(MAX_SESSIONS as i32)?;
        Ok(Self {
            listener: TcpListener::from_std(socket.into())?,
            tls: Arc::new(config).into(),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Use the same origin, live key policy, and offer registry as QUIC. The
    /// caller owns the registry and keeps it alive through listener shutdown.
    pub async fn run(
        self,
        origin: BrowserOrigin,
        browser_pin: [u8; CERTIFICATE_HASH_LEN],
        offers: Arc<BrowserMediaOffers>,
        authorize: impl Fn(&[u8; PUBLIC_KEY_LEN], SocketAddr) -> bool + Send + Sync + 'static,
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<()> {
        let authorize: Arc<KeyPolicy> = Arc::new(authorize);
        let mut sessions = JoinSet::new();
        tokio::pin!(shutdown);
        let result = loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => break Ok(()),
                _ = sessions.join_next(), if !sessions.is_empty() => {}
                accepted = self.listener.accept() => {
                    let (socket, peer) = match accepted {
                        Ok(accepted) => accepted,
                        Err(error) => break Err(error),
                    };
                    if sessions.len() >= MAX_SESSIONS {
                        continue;
                    }
                    let tls = self.tls.clone();
                    let origin = origin.clone();
                    let offers = offers.clone();
                    let authorize = authorize.clone();
                    sessions.spawn(async move {
                        let _ = run_session(socket, peer, tls, origin, browser_pin, offers, authorize).await;
                    });
                }
            }
        };
        sessions.shutdown().await;
        result
    }
}

async fn run_session(
    socket: TcpStream,
    address: SocketAddr,
    tls: TlsAcceptor,
    origin: BrowserOrigin,
    browser_pin: [u8; CERTIFICATE_HASH_LEN],
    offers: Arc<BrowserMediaOffers>,
    authorize: Arc<KeyPolicy>,
) -> Result<()> {
    socket.set_nodelay(true)?;
    let socket = timeout(CONNECT_DEADLINE, async {
        let socket = tls.accept(socket).await?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WEBSOCKET_MESSAGE))
            .max_frame_size(Some(MAX_WEBSOCKET_MESSAGE));
        let callback = |request: &Request, response| select_protocol(request, response, &origin);
        Ok::<_, Box<dyn Error + Send + Sync>>(accept_hdr_async_with_config(socket, callback, Some(config)).await?)
    })
    .await??;
    let session = ClosingSession(qmux::Session::accept(
        BoundedWebSocket {
            socket,
            received_messages: 0,
            received_bytes: 0,
        },
        Config::new(Version::WebTransport, Some(APPLICATION_PROTOCOL.to_owned())),
    ));
    let session = &session.0;
    let key = timeout(CONNECT_DEADLINE, verify_key(session, &browser_pin)).await??;
    loop {
        let (send, message) = timeout(REQUEST_DEADLINE, async {
            let (send, receive) = session.accept_bi().await?;
            Ok::<_, Box<dyn Error + Send + Sync>>((send, read_bounded(receive, MAX_MESSAGE).await?))
        })
        .await??;
        let key = key.as_ref().filter(|key| authorize(key.as_bytes(), address));
        let (response, sender) = match key {
            Some(key) => claim_or_status(&message, key, &offers, |key| authorize(key, address)),
            None => (DENIED, None),
        };
        timeout(REQUEST_DEADLINE, write_response(send, response)).await??;
        if let (Some(sender), Some(key)) = (sender, key) {
            let media = send_media(session, sender, || authorize(key.as_bytes(), address));
            tokio::select! {
                biased;
                _ = session.closed() => return Ok(()),
                result = media => result?,
            }
        }
        if key.is_none() {
            let _ = timeout(CLOSE_GRACE, session.closed()).await;
            return Ok(());
        }
    }
}

fn claim_or_status(
    message: &[u8],
    key: &VerifiedBrowserKey,
    offers: &BrowserMediaOffers,
    authorize: impl FnOnce(&[u8; PUBLIC_KEY_LEN]) -> bool,
) -> (&'static [u8], Option<EncodedSender>) {
    let Some((ticket, repair)) = media_claim(message) else {
        return (status_response(message, true), None);
    };
    let Ok(ticket) = <[u8; MEDIA_TICKET_BYTES]>::try_from(ticket) else {
        return (DENIED, None);
    };
    if repair {
        return (UNSUPPORTED, None);
    }
    let sender = offers.claim_browser(MediaTicket::from_bytes(ticket), key, authorize);
    (if sender.is_some() { READY } else { DENIED }, sender)
}

async fn verify_key(
    session: &qmux::Session,
    browser_pin: &[u8; CERTIFICATE_HASH_LEN],
) -> Result<Option<VerifiedBrowserKey>> {
    let key = read_bounded(session.accept_uni().await?, PUBLIC_KEY_LEN).await?;
    let Ok(key) = <[u8; PUBLIC_KEY_LEN]>::try_from(key) else {
        return Ok(None);
    };
    let challenge = BrowserChallenge::issue(browser_pin)?;
    let (send, receive) = session.open_bi().await?;
    write_response(send, challenge.as_bytes()).await?;
    let signature = read_bounded(receive, SIGNATURE_LEN).await?;
    Ok(challenge.verify_key(&key, &signature))
}

async fn read_bounded(mut stream: qmux::RecvStream, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = vec![0; limit + 1];
    let mut length = 0;
    while let Some(read) = stream.read(&mut bytes[length..]).await? {
        length += read;
        if length > limit {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "browser control message too long").into());
        }
    }
    bytes.truncate(length);
    Ok(bytes)
}

async fn write_response(mut stream: qmux::SendStream, message: &[u8]) -> Result<()> {
    stream.write_all(message).await?;
    stream.finish()?;
    Ok(())
}

async fn send_media(session: &qmux::Session, sender: EncodedSender, authorize: impl Fn() -> bool + Sync) -> Result<()> {
    let (video, opus) = timeout(REQUEST_DEADLINE, async {
        Ok::<_, QmuxError>((session.open_uni().await?, session.open_uni().await?))
    })
    .await??;
    let mut video = MediaStream(video);
    let mut opus = MediaStream(opus);
    sender.send_reliable(&mut video, &mut opus, authorize).await?;
    video.0.finish()?;
    opus.0.finish()?;
    Ok(())
}

#[allow(clippy::result_large_err)]
fn select_protocol(
    request: &Request,
    mut response: Response,
    origin: &BrowserOrigin,
) -> std::result::Result<Response, ErrorResponse> {
    let status = if request.uri().path_and_query().map(|uri| uri.as_str()) != Some(BROWSER_CONTROL_PATH) {
        Some(StatusCode::NOT_FOUND)
    } else if !origin_allowed(request.headers(), &origin.0) {
        Some(StatusCode::FORBIDDEN)
    } else if !request
        .headers()
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim() == BROWSER_WEBSOCKET_PROTOCOL)
    {
        Some(StatusCode::BAD_REQUEST)
    } else {
        None
    };
    if let Some(status) = status {
        let mut rejection = ErrorResponse::new(None);
        *rejection.status_mut() = status;
        return Err(rejection);
    }
    response.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static(BROWSER_WEBSOCKET_PROTOCOL),
    );
    Ok(response)
}

struct MediaStream(qmux::SendStream);

impl ReliableMediaStream for MediaStream {
    async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.0.write_all(bytes).await.map_err(io::Error::other)
    }
}

struct ClosingSession(qmux::Session);

impl Drop for ClosingSession {
    fn drop(&mut self) {
        self.0.close(0, "browser fallback ended");
    }
}

/// The legacy wire format has no stream-level receive credit. Bound total
/// client traffic before handing it to QMux. This route accepts control only.
struct BoundedWebSocket {
    socket: WebSocketStream<TlsStream<TcpStream>>,
    received_messages: usize,
    received_bytes: usize,
}

impl Transport for BoundedWebSocket {
    async fn send(&mut self, data: Bytes) -> std::result::Result<(), QmuxError> {
        timeout(WRITE_DEADLINE, self.socket.send(Message::Binary(data)))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
            .map_err(|error| io::Error::other(error).into())
    }

    async fn recv(&mut self) -> std::result::Result<Bytes, QmuxError> {
        while let Some(message) = self.socket.next().await {
            let message = message.map_err(io::Error::other)?;
            self.received_messages += 1;
            self.received_bytes += message.len();
            if self.received_messages > MAX_INBOUND_MESSAGES || self.received_bytes > MAX_INBOUND_BYTES {
                return Err(QmuxError::FlowControlError);
            }
            match message {
                Message::Binary(data) => return Ok(data),
                Message::Ping(_) => {
                    timeout(WRITE_DEADLINE, self.socket.flush())
                        .await
                        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
                        .map_err(io::Error::other)?;
                }
                Message::Pong(_) => {}
                Message::Close(_) => break,
                _ => return Err(QmuxError::InvalidFrameType(0)),
            }
        }
        Err(QmuxError::Closed)
    }

    async fn close(&mut self) -> std::result::Result<(), QmuxError> {
        timeout(CLOSE_GRACE, self.socket.close(None))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
            .map_err(|error| io::Error::other(error).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::http::header::ORIGIN;

    #[test]
    fn upgrade_requires_exact_path_origin_and_protocol() {
        let origin = BrowserOrigin::parse("https://client.example").unwrap();
        let mut request = Request::builder()
            .uri(BROWSER_CONTROL_PATH)
            .header(ORIGIN, "https://client.example")
            .header(SEC_WEBSOCKET_PROTOCOL, "webtransport.other, webtransport.hestia-v2")
            .body(())
            .unwrap();
        let response = select_protocol(&request, Response::new(()), &origin).unwrap();
        assert_eq!(
            response.headers().get(SEC_WEBSOCKET_PROTOCOL).unwrap(),
            BROWSER_WEBSOCKET_PROTOCOL
        );

        *request.uri_mut() = format!("{BROWSER_CONTROL_PATH}?x=1").parse().unwrap();
        assert_eq!(
            select_protocol(&request, Response::new(()), &origin)
                .unwrap_err()
                .status(),
            StatusCode::NOT_FOUND
        );

        *request.uri_mut() = BROWSER_CONTROL_PATH.parse().unwrap();
        request
            .headers_mut()
            .append(ORIGIN, HeaderValue::from_static("https://client.example"));
        assert_eq!(
            select_protocol(&request, Response::new(()), &origin)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        request
            .headers_mut()
            .insert(ORIGIN, HeaderValue::from_static("https://client.example"));
        request
            .headers_mut()
            .insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("webtransport.other"));
        assert_eq!(
            select_protocol(&request, Response::new(()), &origin)
                .unwrap_err()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
}
