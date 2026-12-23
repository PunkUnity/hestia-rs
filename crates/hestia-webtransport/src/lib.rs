//! Shared status exchange over native or browser WebTransport.

use std::io;
use web_transport::{RecvStream, SendStream, Session};
pub mod browser_auth;
#[cfg(not(target_arch = "wasm32"))]
pub mod browser_listener;
#[cfg(all(not(target_arch = "wasm32"), feature = "browser-websocket"))]
pub mod browser_websocket;
pub mod gamepad;
pub mod media;
#[cfg(not(target_arch = "wasm32"))]
pub mod native;
#[cfg(not(target_arch = "wasm32"))]
pub mod status;

#[cfg(all(not(target_arch = "wasm32"), feature = "hermes-abi"))]
pub mod abi;
#[cfg(not(target_arch = "wasm32"))]
pub mod encoded;
#[cfg(not(target_arch = "wasm32"))]
pub mod offer;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Transport(#[from] web_transport::Error),
    #[error(transparent)]
    Message(#[from] io::Error),
}

type Result<T> = std::result::Result<T, Error>;

const STATUS: &[u8] = b"HESTIA/2 STATUS";
const MEDIA_ATTACH: &[u8] = b"HESTIA/2 MEDIA ";
const MEDIA_ATTACH_WITH_REPAIR: &[u8] = b"HESTIA/2 MEDIA-FEC ";
const MEDIA_KEYFRAME: &[u8] = b"HESTIA/2 KEYFRAME";
pub const MEDIA_TICKET_BYTES: usize = 16;
const READY: &[u8] = b"READY";
const DENIED: &[u8] = b"DENIED";
const UNSUPPORTED: &[u8] = b"UNSUPPORTED";
const MAX_MESSAGE: usize = 64;

/// An opaque, single-use identifier for an authenticated launch's media.
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub struct MediaTicket([u8; MEDIA_TICKET_BYTES]);

impl MediaTicket {
    pub fn from_bytes(bytes: [u8; MEDIA_TICKET_BYTES]) -> Self {
        Self(bytes)
    }

    pub fn to_bytes(self) -> [u8; MEDIA_TICKET_BYTES] {
        self.0
    }
}

async fn send_message(mut stream: SendStream, message: &[u8]) -> Result<()> {
    write_message(&mut stream, message).await?;
    stream.finish()?;
    Ok(())
}

async fn write_message(stream: &mut SendStream, mut message: &[u8]) -> Result<()> {
    while !message.is_empty() {
        let written = stream.write(message).await?;
        if written == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero).into());
        }
        message = &message[written..];
    }
    Ok(())
}

async fn read_message(stream: RecvStream) -> Result<Vec<u8>> {
    read_bounded_message(stream, MAX_MESSAGE).await
}

async fn read_bounded_message(mut stream: RecvStream, limit: usize) -> Result<Vec<u8>> {
    let mut message = Vec::new();
    while let Some(chunk) = stream.read(limit - message.len() + 1).await? {
        if chunk.len() > limit - message.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "control message too long").into());
        }
        message.extend_from_slice(&chunk);
    }
    Ok(message)
}

pub async fn probe(session: &Session) -> Result<bool> {
    exchange_status(session, STATUS).await
}

/// Claim the media offered to this authenticated session. A denied claim
/// does not turn the connection into a media session.
pub async fn attach_media(session: &Session, ticket: MediaTicket) -> Result<bool> {
    let request = [MEDIA_ATTACH, &ticket.to_bytes()].concat();
    exchange_status(session, &request).await
}

/// Ask for video repair on this media claim. Older listeners leave the
/// ticket available and answer UNSUPPORTED, so retry with the original request.
/// A denial remains terminal for this claim.
pub async fn attach_media_with_video_repair(session: &Session, ticket: MediaTicket) -> Result<bool> {
    let request = [MEDIA_ATTACH_WITH_REPAIR, &ticket.to_bytes()].concat();
    let reply = exchange_message(session, &request).await?;
    if reply == UNSUPPORTED {
        return attach_media(session, ticket).await;
    }
    read_status(&reply)
}

/// Identify a media claim, returning the ticket bytes and the video repair request.
#[cfg(not(target_arch = "wasm32"))]
pub fn media_claim(message: &[u8]) -> Option<(&[u8], bool)> {
    if let Some(ticket) = message.strip_prefix(MEDIA_ATTACH_WITH_REPAIR) {
        Some((ticket, true))
    } else {
        message.strip_prefix(MEDIA_ATTACH).map(|ticket| (ticket, false))
    }
}

/// Ask the peer for a keyframe after claiming this session's media.
pub async fn request_keyframe(session: &Session) -> Result<()> {
    send_message(session.open_uni().await?, MEDIA_KEYFRAME).await
}

async fn exchange_status(session: &Session, request: &[u8]) -> Result<bool> {
    read_status(&exchange_message(session, request).await?)
}

async fn exchange_message(session: &Session, request: &[u8]) -> Result<Vec<u8>> {
    let (send, recv) = session.open_bi().await?;
    send_message(send, request).await?;
    read_message(recv).await
}

fn read_status(response: &[u8]) -> Result<bool> {
    match response {
        READY => Ok(true),
        DENIED => Ok(false),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected control response").into()),
    }
}

pub async fn serve_status(session: &Session, is_paired: impl FnOnce() -> bool) -> Result<()> {
    let (send, recv) = session.accept_bi().await?;
    let message = read_message(recv).await?;
    send_message(send, status_response(&message, is_paired())).await
}

/// Reply to a bounded Hestia status request after checking pairing.
pub fn status_response(message: &[u8], is_paired: bool) -> &'static [u8] {
    if !is_paired {
        DENIED
    } else if message == STATUS {
        READY
    } else {
        UNSUPPORTED
    }
}
