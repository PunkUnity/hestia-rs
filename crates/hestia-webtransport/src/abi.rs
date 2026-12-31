//! Blocking C ABI for owning a native WebTransport listener from Hermes.

use std::ffi::{CStr, c_char, c_void};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::ptr::NonNull;
use std::slice;
use std::sync::Arc;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::{self, JoinHandle};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::sync::oneshot;

use crate::browser_auth::{CERTIFICATE_HASH_LEN, PUBLIC_KEY_LEN};
use crate::browser_listener::{BrowserListener, BrowserOrigin};
use crate::encoded::{EncodedSource, EnqueueError, MediaSenderStats, Track};
use crate::gamepad::{GamepadEvent, GamepadInput, GamepadState};
use crate::native::Listener;
use crate::offer::{BrowserMediaOffers, MAX_CERTIFICATE_BYTES, MediaOffers};
use crate::{MEDIA_TICKET_BYTES, MediaTicket};

const OK: u32 = 0;
const INVALID_ARGUMENT: u32 = 1;
const INVALID_IDENTITY: u32 = 2;
const BIND_FAILED: u32 = 3;
const THREAD_FAILED: u32 = 4;
const MEDIA_QUEUE_FULL: u32 = 5;
const MEDIA_SOURCE_CLOSED: u32 = 6;
const MEDIA_OWNER_DENIED: u32 = 7;
const WEBSOCKET_UNAVAILABLE: u32 = 8;
const MAX_PEM: usize = 1024 * 1024;

// What a host submits. These are not the datagram kinds of the wire format.
pub const VIDEO: u8 = 1;
pub const OPUS: u8 = 2;
pub const VIDEO_KEYFRAME: u8 = 3;
pub const VIDEO_DELTA: u8 = 4;

pub type Authorize = extern "C" fn(*const u8, usize, *const c_char, usize) -> u8;

#[repr(C)]
pub struct Options {
    pub bind_ip: *const c_char,
    pub port: u16,
    pub certificate_pem: *const u8,
    pub certificate_len: usize,
    pub private_key_pem: *const u8,
    pub private_key_len: usize,
    pub authorize: Option<Authorize>,
}

pub struct Handle {
    offers: Arc<MediaOffers>,
    authorize: Authorize,
    worker: ListenerWorker,
}

struct ListenerWorker {
    shutdown: oneshot::Sender<()>,
    thread: JoinHandle<()>,
}

impl ListenerWorker {
    fn stop(self) {
        let _ = self.shutdown.send(());
        let _ = self.thread.join();
    }
}

fn start_thread<T: Send + 'static, F: Future<Output = ()>>(
    name: &str,
    run: impl FnOnce(SyncSender<Result<T, u32>>, oneshot::Receiver<()>) -> F + Send + 'static,
) -> Result<(ListenerWorker, T), u32> {
    let (ready, started) = sync_channel(1);
    let (shutdown, stopped) = oneshot::channel();
    let thread = thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                let _ = ready.send(Err(THREAD_FAILED));
                return;
            };
            runtime.block_on(run(ready, stopped));
        })
        .map_err(|_| THREAD_FAILED)?;
    match started.recv() {
        Ok(Ok(output)) => Ok((ListenerWorker { shutdown, thread }, output)),
        error => {
            let _ = thread.join();
            Err(error.ok().and_then(Result::err).unwrap_or(THREAD_FAILED))
        }
    }
}

fn start_worker(
    local: SocketAddr,
    certificate: Vec<CertificateDer<'static>>,
    private_key: PrivateKeyDer<'static>,
    authorize: Authorize,
) -> Result<(Handle, u16), u32> {
    let (worker, (port, offers)) = start_thread("hermes-webtransport", move |ready, stopped| async move {
        let listener = Listener::bind(local, certificate, private_key, move |certificate, endpoint| {
            let peer = endpoint.map(|address| address.to_string());
            let (peer, peer_len) = peer
                .as_deref()
                .map_or((std::ptr::null(), 0), |peer| (peer.as_ptr().cast(), peer.len()));
            authorize(certificate.as_ptr(), certificate.len(), peer, peer_len) == 1
        });
        let Ok(listener) = listener else {
            let _ = ready.send(Err(BIND_FAILED));
            return;
        };
        let Ok(address) = listener.local_addr() else {
            let _ = ready.send(Err(BIND_FAILED));
            return;
        };
        if ready.send(Ok((address.port(), listener.media_offers()))).is_ok() {
            listener
                .run(async {
                    let _ = stopped.await;
                })
                .await;
        }
    })?;
    Ok((
        Handle {
            offers,
            authorize,
            worker,
        },
        port,
    ))
}

fn parse_identity(cert: &[u8], key: &[u8]) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), u32> {
    let certificate = CertificateDer::pem_slice_iter(cert)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| INVALID_IDENTITY)?;
    if certificate.is_empty() {
        return Err(INVALID_IDENTITY);
    }
    let private_key = PrivateKeyDer::from_pem_slice(key).map_err(|_| INVALID_IDENTITY)?;
    Ok((certificate, private_key))
}

/// Create the native listener and report the port actually bound.
///
/// # Safety
///
/// Options and the certificate, key and NUL-terminated IP string it references
/// must be live through the call. The output pointers must be valid, writable,
/// and disjoint. The callback must remain callable until stop returns, never
/// unwind or call start/stop, and borrow rather than retain the supplied buffers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_start(
    options: *const Options,
    handle: *mut *mut Handle,
    bound_port: *mut u16,
) -> u32 {
    if options.is_null()
        || !options.is_aligned()
        || handle.is_null()
        || !handle.is_aligned()
        || bound_port.is_null()
        || !bound_port.is_aligned()
    {
        return INVALID_ARGUMENT;
    }
    // SAFETY: The caller provides a live, aligned Options through return.
    let options = unsafe { &*options };
    let Some(authorize) = options.authorize else {
        return INVALID_ARGUMENT;
    };
    if options.bind_ip.is_null()
        || options.certificate_pem.is_null()
        || options.private_key_pem.is_null()
        || !(1..=MAX_PEM).contains(&options.certificate_len)
        || !(1..=MAX_PEM).contains(&options.private_key_len)
    {
        return INVALID_ARGUMENT;
    }
    // SAFETY: These bounded, nonnull buffers and the NUL-terminated string are
    // caller-owned for the duration of this call.
    let (bind, cert, key) = unsafe {
        (
            CStr::from_ptr(options.bind_ip),
            slice::from_raw_parts(options.certificate_pem, options.certificate_len),
            slice::from_raw_parts(options.private_key_pem, options.private_key_len),
        )
    };
    let Some(ip) = bind.to_str().ok().and_then(|ip| ip.parse::<IpAddr>().ok()) else {
        return INVALID_ARGUMENT;
    };
    let (certificate, private_key) = match parse_identity(cert, key) {
        Ok(identity) => identity,
        Err(status) => return status,
    };
    match start_worker(SocketAddr::new(ip, options.port), certificate, private_key, authorize) {
        Ok((listener, port)) => {
            // SAFETY: Both output locations are valid and disjoint by contract.
            unsafe {
                handle.write(Box::into_raw(Box::new(listener)));
                bound_port.write(port);
            }
            OK
        }
        Err(status) => status,
    }
}

/// Shut down the listener and wait for its callback thread to exit.
///
/// # Safety
///
/// A non-null handle must have come from a successful start and be consumed
/// exactly once. This function must be called from outside the callback thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_stop(handle: *mut Handle) {
    if handle.is_null() {
        return;
    }
    // SAFETY: The caller transfers ownership of the original allocation once.
    let handle = unsafe { Box::from_raw(handle) };
    handle.worker.stop();
}

#[repr(C)]
pub struct BrowserOptions {
    pub bind_ip: *const c_char,
    pub port: u16,
    pub certificate_pem: *const u8,
    pub certificate_len: usize,
    pub private_key_pem: *const u8,
    pub private_key_len: usize,
    pub origin: *const c_char,
    pub authorize: Option<Authorize>,
}

pub struct BrowserHandle {
    worker: ListenerWorker,
    offers: Arc<BrowserMediaOffers>,
}

#[repr(C)]
pub struct BrowserWebSocketOptions {
    pub url: *const c_char,
    pub certificate_pem: *const u8,
    pub certificate_len: usize,
    pub private_key_pem: *const u8,
    pub private_key_len: usize,
}

#[cfg(feature = "browser-websocket")]
struct WebSocketSettings {
    port: u16,
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

#[cfg(not(feature = "browser-websocket"))]
struct WebSocketSettings;

#[cfg(feature = "browser-websocket")]
impl WebSocketSettings {
    /// The caller keeps the option struct, its NUL-terminated URL, and its
    /// bounded PEM buffers alive for this call.
    unsafe fn parse(options: &BrowserWebSocketOptions) -> Result<Self, u32> {
        use hestia_nvhttp::launch::parse_browser_websocket_url;

        if options.url.is_null()
            || options.certificate_pem.is_null()
            || options.private_key_pem.is_null()
            || !(1..=MAX_PEM).contains(&options.certificate_len)
            || !(1..=MAX_PEM).contains(&options.private_key_len)
        {
            return Err(INVALID_ARGUMENT);
        }
        // SAFETY: The C caller supplies an actual C string through return.
        let url = unsafe { CStr::from_ptr(options.url) };
        let port = url
            .to_str()
            .ok()
            .and_then(parse_browser_websocket_url)
            .and_then(|url| url.port_or_known_default())
            .ok_or(INVALID_ARGUMENT)?;
        // SAFETY: The caller supplies both bounded readable buffers through return.
        let (certificate, key) = unsafe {
            (
                slice::from_raw_parts(options.certificate_pem, options.certificate_len),
                slice::from_raw_parts(options.private_key_pem, options.private_key_len),
            )
        };
        let (certificates, key) = parse_identity(certificate, key)?;
        Ok(Self {
            port,
            certificates,
            key,
        })
    }
}

#[repr(C)]
pub struct BrowserEndpoint {
    pub port: u16,
    pub certificate_hash: [u8; CERTIFICATE_HASH_LEN],
}

/// Start the dedicated browser listener and report its bound port and TLS pin.
///
/// # Safety
///
/// Inputs (including the NUL-terminated IP and origin strings) must be valid
/// through return. Outputs must be aligned, writable, and disjoint from each
/// other and the inputs. The callback must remain callable until stop returns,
/// never unwind or call start/stop, and only borrow the provided key and address.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_browser_start(
    options: *const BrowserOptions,
    handle: *mut *mut BrowserHandle,
    endpoint: *mut BrowserEndpoint,
) -> u32 {
    // SAFETY: The original entry point carries the same pointer contracts.
    unsafe { start_browser(options, handle, endpoint, None, None) }
}

/// Start browser WebTransport with an optional browser-trusted WSS endpoint.
/// A WSS failure is reported separately and still permits QUIC to start.
///
/// # Safety
///
/// The existing browser start pointer and callback contracts also apply here.
/// The fallback options and PEM buffers must be live through return.
/// The fallback status slot must be aligned, writable, and disjoint.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_browser_start_with_websocket(
    options: *const BrowserOptions,
    websocket: *const BrowserWebSocketOptions,
    handle: *mut *mut BrowserHandle,
    endpoint: *mut BrowserEndpoint,
    websocket_status: *mut u32,
) -> u32 {
    if websocket.is_null() || !websocket.is_aligned() || websocket_status.is_null() || !websocket_status.is_aligned() {
        return INVALID_ARGUMENT;
    }
    #[cfg(feature = "browser-websocket")]
    // SAFETY: The fallback options and their data remain live through return.
    let settings = unsafe { WebSocketSettings::parse(&*websocket) };
    #[cfg(not(feature = "browser-websocket"))]
    let settings = Err(WEBSOCKET_UNAVAILABLE);
    // SAFETY: This entry point carries the original browser start contracts
    // and adds the disjoint, writable websocket status slot.
    unsafe { start_browser(options, handle, endpoint, Some(settings), Some(websocket_status)) }
}

unsafe fn start_browser(
    options: *const BrowserOptions,
    handle: *mut *mut BrowserHandle,
    endpoint: *mut BrowserEndpoint,
    websocket: Option<Result<WebSocketSettings, u32>>,
    websocket_status: Option<*mut u32>,
) -> u32 {
    if options.is_null()
        || !options.is_aligned()
        || handle.is_null()
        || !handle.is_aligned()
        || endpoint.is_null()
        || !endpoint.is_aligned()
    {
        return INVALID_ARGUMENT;
    }
    // SAFETY: The caller provides a live, aligned BrowserOptions through return.
    let options = unsafe { &*options };
    let Some(authorize) = options.authorize else {
        return INVALID_ARGUMENT;
    };
    if options.bind_ip.is_null()
        || options.origin.is_null()
        || options.certificate_pem.is_null()
        || options.private_key_pem.is_null()
        || !(1..=MAX_PEM).contains(&options.certificate_len)
        || !(1..=MAX_PEM).contains(&options.private_key_len)
    {
        return INVALID_ARGUMENT;
    }
    // SAFETY: The caller keeps these bounded buffers and strings live through return.
    let (bind, origin, cert, key) = unsafe {
        (
            CStr::from_ptr(options.bind_ip),
            CStr::from_ptr(options.origin),
            slice::from_raw_parts(options.certificate_pem, options.certificate_len),
            slice::from_raw_parts(options.private_key_pem, options.private_key_len),
        )
    };
    let Some(ip) = bind.to_str().ok().and_then(|value| value.parse::<IpAddr>().ok()) else {
        return INVALID_ARGUMENT;
    };
    let Some(origin) = origin.to_str().ok().and_then(|value| BrowserOrigin::parse(value).ok()) else {
        return INVALID_ARGUMENT;
    };
    let (certificate, private_key) = match parse_identity(cert, key) {
        Ok(identity) => identity,
        Err(status) => return status,
    };
    let Ok([certificate]) = <[CertificateDer<'static>; 1]>::try_from(certificate) else {
        return INVALID_IDENTITY;
    };
    let local = SocketAddr::new(ip, options.port);
    let result = start_thread("hermes-webtransport-browser", move |ready, stopped| async move {
        let Ok(listener) = BrowserListener::bind(local, certificate, private_key) else {
            let _ = ready.send(Err(BIND_FAILED));
            return;
        };
        let Ok(address) = listener.local_addr() else {
            let _ = ready.send(Err(BIND_FAILED));
            return;
        };
        let bound = BrowserEndpoint {
            port: address.port(),
            certificate_hash: listener.certificate_hash(),
        };
        let fallback_status = websocket
            .as_ref()
            .and_then(|result| result.as_ref().err().copied())
            .unwrap_or(WEBSOCKET_UNAVAILABLE);
        #[cfg(feature = "browser-websocket")]
        let (fallback, fallback_status) = if let Some(Ok(websocket)) = websocket {
            match crate::browser_websocket::BrowserWebSocketListener::bind(
                SocketAddr::new(ip, websocket.port),
                websocket.certificates,
                websocket.key,
            ) {
                Ok(websocket) => (Some(websocket), OK),
                Err(error) if error.is::<rustls::Error>() => (None, INVALID_IDENTITY),
                Err(_) => (None, BIND_FAILED),
            }
        } else {
            (None, fallback_status)
        };

        if ready
            .send(Ok((bound, listener.media_offers(), fallback_status)))
            .is_ok()
        {
            let policy = move |key: &[u8; PUBLIC_KEY_LEN], address: SocketAddr| {
                let peer = address.to_string();
                authorize(key.as_ptr(), key.len(), peer.as_ptr().cast(), peer.len()) == 1
            };
            let shutdown = async {
                let _ = stopped.await;
            };
            #[cfg(feature = "browser-websocket")]
            if let Some(websocket) = fallback {
                listener.run_with_websocket(websocket, origin, policy, shutdown).await;
                return;
            }
            listener.run(origin, policy, shutdown).await;
        }
    });
    match result {
        Ok((worker, (bound, offers, fallback_status))) => {
            // SAFETY: Output locations are valid and disjoint by contract.
            unsafe {
                handle.write(Box::into_raw(Box::new(BrowserHandle { worker, offers })));
                endpoint.write(bound);
                if let Some(websocket_status) = websocket_status {
                    websocket_status.write(fallback_status);
                }
            }
            OK
        }
        Err(status) => status,
    }
}

/// Stop the dedicated browser listener and wait for its callbacks to finish.
///
/// # Safety
///
/// A non-null handle must have come from a successful browser start and be
/// consumed exactly once, from outside the callback thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_browser_stop(handle: *mut BrowserHandle) {
    if handle.is_null() {
        return;
    }
    // SAFETY: The caller transfers the original allocation exactly once.
    let handle = unsafe { Box::from_raw(handle) };
    handle.worker.stop();
}

/// Ticket storage shared with the host's authenticated launch response.
#[repr(C)]
pub struct LaunchTicket {
    pub bytes: [u8; MEDIA_TICKET_BYTES],
}

/// Prepare a media source for the authenticated launch owner. The caller
/// must verify the launch permissions before passing the owner's leaf DER.
///
/// # Safety
///
/// The handle and certificate must be live through return. Ticket and source
/// must be writable and disjoint from each other and the inputs. The caller
/// must serialize against listener shutdown.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_prepare_media(
    handle: *const Handle,
    certificate: *const u8,
    certificate_len: usize,
    ticket: *mut LaunchTicket,
    source: *mut *mut EncodedSource,
) -> u32 {
    if handle.is_null()
        || !handle.is_aligned()
        || certificate.is_null()
        || !(1..=MAX_CERTIFICATE_BYTES).contains(&certificate_len)
        || ticket.is_null()
        || !ticket.is_aligned()
        || source.is_null()
        || !source.is_aligned()
    {
        return INVALID_ARGUMENT;
    }
    // SAFETY: The caller holds the handle and the complete certificate buffer live.
    let (handle, certificate) = unsafe { (&*handle, slice::from_raw_parts(certificate, certificate_len)) };
    if (handle.authorize)(certificate.as_ptr(), certificate.len(), std::ptr::null(), 0) != 1 {
        return MEDIA_OWNER_DENIED;
    }
    // SAFETY: The caller supplied both writable, disjoint output slots.
    unsafe { write_media_offer(handle.offers.prepare(certificate), ticket, source) }
}

/// Prepare a media source for an operator-approved browser launch.
///
/// # Safety
///
/// The host must authorize the launch and supply the enrolled browser's key.
/// The handle and key must remain live through return. The output slots must
/// be valid, aligned, writable and disjoint. Serialize against listener stop.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_browser_prepare_media(
    handle: *const BrowserHandle,
    public_key: *const u8,
    public_key_len: usize,
    ticket: *mut LaunchTicket,
    source: *mut *mut EncodedSource,
) -> u32 {
    if handle.is_null()
        || !handle.is_aligned()
        || public_key.is_null()
        || public_key_len != PUBLIC_KEY_LEN
        || ticket.is_null()
        || !ticket.is_aligned()
        || source.is_null()
        || !source.is_aligned()
    {
        return INVALID_ARGUMENT;
    }
    // SAFETY: The caller holds the handle and complete fixed-length key live.
    let (handle, public_key) = unsafe { (&*handle, &*public_key.cast::<[u8; PUBLIC_KEY_LEN]>()) };
    if public_key[0] != 0x04 {
        return INVALID_ARGUMENT;
    }
    // SAFETY: The caller supplied both writable, disjoint output slots.
    unsafe { write_media_offer(handle.offers.prepare_browser(public_key), ticket, source) }
}

unsafe fn write_media_offer(
    offer: std::io::Result<(MediaTicket, EncodedSource)>,
    ticket: *mut LaunchTicket,
    source: *mut *mut EncodedSource,
) -> u32 {
    match offer {
        Ok((offer, media)) => {
            // SAFETY: The caller supplied both writable, disjoint output slots.
            unsafe {
                ticket.write(LaunchTicket {
                    bytes: offer.to_bytes(),
                });
                source.write(Box::into_raw(Box::new(media)));
            }
            OK
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => MEDIA_QUEUE_FULL,
        Err(_) => MEDIA_SOURCE_CLOSED,
    }
}

/// Cancel an unclaimed ticket. A return value of 1 means an offer was removed.
///
/// # Safety
///
/// Non-null pointers must be aligned and live through this call. The caller
/// must serialize against listener shutdown.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_cancel_media(handle: *const Handle, ticket: *const LaunchTicket) -> u8 {
    if handle.is_null() || !handle.is_aligned() || ticket.is_null() || !ticket.is_aligned() {
        return 0;
    }
    // SAFETY: Both inputs are caller-owned and live through return.
    let (handle, ticket) = unsafe { (&*handle, &*ticket) };
    u8::from(handle.offers.cancel(MediaTicket::from_bytes(ticket.bytes)))
}

/// Cancel a pending offer on the dedicated browser listener.
///
/// # Safety
///
/// Non-null inputs must be aligned and live through return. Serialize against
/// listener stop.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_browser_cancel_media(
    handle: *const BrowserHandle,
    ticket: *const LaunchTicket,
) -> u8 {
    if handle.is_null() || !handle.is_aligned() || ticket.is_null() || !ticket.is_aligned() {
        return 0;
    }
    // SAFETY: Both inputs are caller-owned and live through return.
    let (handle, ticket) = unsafe { (&*handle, &*ticket) };
    u8::from(handle.offers.cancel(MediaTicket::from_bytes(ticket.bytes)))
}

/// Release ownership of a source. In-flight accepted media can still drain
/// if a receiver has claimed the offer.
///
/// # Safety
///
/// A non-null source must have come from a successful prepare and be consumed
/// exactly once. No other call may be using this source concurrently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_release_source(source: *mut EncodedSource) {
    if !source.is_null() {
        // SAFETY: The caller transfers unique ownership of the original allocation.
        drop(unsafe { Box::from_raw(source) });
    }
}

/// Take a pending keyframe request from the encoder's source.
///
/// # Safety
///
/// A non-null source must point to a live, aligned EncodedSource during the
/// call. The caller must serialize source release against this operation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_take_keyframe_request(source: *const EncodedSource) -> u8 {
    if source.is_null() || !source.is_aligned() {
        return 0;
    }
    // SAFETY: The caller keeps the live source until the operation returns.
    u8::from(unsafe { &*source }.take_keyframe_request())
}

#[repr(C)]
pub struct GamepadSnapshot {
    pub buttons: u16,
    pub triggers: [u8; 2],
    pub sticks: [i16; 4],
}

/// Opt this source into one gamepad consumer. Null means unavailable.
///
/// # Safety
/// A non-null source must be live and aligned through this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_enable_gamepad(source: *const EncodedSource) -> *mut GamepadInput {
    if source.is_null() || !source.is_aligned() {
        return std::ptr::null_mut();
    }
    // SAFETY: The caller keeps the source live through this call.
    unsafe { &*source }
        .enable_gamepad()
        .map_or(std::ptr::null_mut(), |input| Box::into_raw(Box::new(input)))
}

/// Poll the consumer, returning 0 for idle, 1 for a state, 2 for a
/// controller disconnect or 3 when the input stream ends.
///
/// # Safety
/// A non-null consumer must be live, aligned and exclusively accessed for
/// the duration of the call. A non-null output must be writable, aligned
/// and disjoint from the consumer. Output is written only for a state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_poll_gamepad(
    input: *mut GamepadInput,
    snapshot: *mut GamepadSnapshot,
) -> u8 {
    if input.is_null() || !input.is_aligned() || snapshot.is_null() || !snapshot.is_aligned() {
        return 0;
    }
    // SAFETY: The caller provides unique access to the live consumer.
    match unsafe { &mut *input }.poll() {
        Some(GamepadEvent::State(Some(GamepadState {
            buttons,
            triggers,
            sticks,
        }))) => {
            // SAFETY: The caller supplies an exclusive, writable output slot.
            unsafe {
                snapshot.write(GamepadSnapshot {
                    buttons,
                    triggers,
                    sticks,
                })
            };
            1
        }
        Some(GamepadEvent::State(None)) => 2,
        Some(GamepadEvent::Ended) => 3,
        None => 0,
    }
}

/// Close the gamepad consumer and discard its queued states.
///
/// # Safety
/// A non-null consumer must have come from enable_gamepad. Consume it
/// exactly once and serialize consumption against polling.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_release_gamepad(input: *mut GamepadInput) {
    if !input.is_null() {
        // SAFETY: The caller hands back the original, uniquely owned allocation.
        drop(unsafe { Box::from_raw(input) });
    }
}

/// Sample the live source and sender counters without waiting for the network.
///
/// # Safety
///
/// The source and disjoint output must be live and aligned throughout the
/// call. Serialize source release against this operation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_get_sender_stats(
    source: *const EncodedSource,
    stats: *mut MediaSenderStats,
) -> u32 {
    if source.is_null() || !source.is_aligned() || stats.is_null() || !stats.is_aligned() {
        return INVALID_ARGUMENT;
    }
    // SAFETY: The caller guarantees live storage and an exclusive output slot.
    unsafe { stats.write((&*source).sender_stats()) };
    OK
}

pub type ReleaseMedia = extern "C" fn(*mut c_void);

#[repr(C)]
pub struct MediaBuffer {
    pub data: *const u8,
    pub len: usize,
    pub context: *mut c_void,
    pub release: Option<ReleaseMedia>,
}

struct ForeignMedia {
    data: NonNull<u8>,
    len: usize,
    context: *mut c_void,
    release: ReleaseMedia,
}

// SAFETY: The ABI requires immutable data and a context and release callback
// that can be moved to the sending thread and released on either thread.
unsafe impl Send for ForeignMedia {}

impl AsRef<[u8]> for ForeignMedia {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: An accepted buffer guarantees read access until release.
        unsafe { slice::from_raw_parts(self.data.as_ptr(), self.len) }
    }
}

impl Drop for ForeignMedia {
    fn drop(&mut self) {
        (self.release)(self.context);
    }
}

/// Submit a source-relative video or Opus packet to an established source.
/// Success transfers ownership and schedules exactly one release. An error
/// leaves ownership with the caller and no release occurs.
/// `VIDEO` recognises H.264 keyframes only. `VIDEO_KEYFRAME` and `VIDEO_DELTA`
/// state what the picture is, in any format.
///
/// # Safety
///
/// The source must be a live, aligned EncodedSource and the buffer a live,
/// aligned descriptor until the call returns. The descriptor must be stored
/// separately from the payload. Data must be readable across threads and
/// immutable from entry through release. The callback and its context must
/// be callable from any thread without unwinding. The callback can run before
/// submit returns, so the caller must wait for an error before reusing data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hestia_webtransport_submit_media(
    source: *const EncodedSource,
    kind: u8,
    sequence: u32,
    timestamp_us: u64,
    buffer: *const MediaBuffer,
) -> u32 {
    let (track, keyframe) = match kind {
        VIDEO => (Track::Video, None),
        VIDEO_KEYFRAME => (Track::Video, Some(true)),
        VIDEO_DELTA => (Track::Video, Some(false)),
        OPUS => (Track::Opus, None),
        _ => return INVALID_ARGUMENT,
    };
    if source.is_null() || !source.is_aligned() || buffer.is_null() || !buffer.is_aligned() {
        return INVALID_ARGUMENT;
    }
    // SAFETY: Both pointers are valid and live through the call by contract.
    let (source, buffer) = unsafe { (&*source, &*buffer) };
    let (Some(data), Some(release)) = (NonNull::new(buffer.data.cast_mut()), buffer.release) else {
        return INVALID_ARGUMENT;
    };
    let len = buffer.len;
    let context = buffer.context;
    match source.try_enqueue(track, keyframe, sequence, timestamp_us, len, || ForeignMedia {
        data,
        len,
        context,
        release,
    }) {
        Ok(()) => OK,
        Err(EnqueueError::Invalid) => INVALID_ARGUMENT,
        Err(EnqueueError::Full) => MEDIA_QUEUE_FULL,
        Err(EnqueueError::Closed) => MEDIA_SOURCE_CLOSED,
    }
}

#[cfg(test)]
mod media_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::encoded::encoded_channel;

    struct Owner {
        bytes: [u8; 4],
        released: Arc<AtomicUsize>,
    }

    extern "C" fn release(context: *mut c_void) {
        // SAFETY: The descriptor's context is the original Box, released once.
        let owner = unsafe { Box::from_raw(context.cast::<Owner>()) };
        owner.released.fetch_add(1, Ordering::Relaxed);
    }

    #[test]
    fn foreign_ownership_transfers_only_when_admitted() {
        let (source, sender) = encoded_channel();
        let released = Arc::new(AtomicUsize::new(0));
        let allocations = AtomicUsize::new(0);
        let submit = |kind| {
            allocations.fetch_add(1, Ordering::Relaxed);
            let owner = Box::new(Owner {
                bytes: [4, 5, 6, 7],
                released: released.clone(),
            });
            let mut descriptor = MediaBuffer {
                data: owner.bytes.as_ptr(),
                len: owner.bytes.len(),
                context: std::ptr::null_mut(),
                release: Some(release),
            };
            descriptor.context = Box::into_raw(owner).cast();
            // SAFETY: Both references stay live and the owner keeps data live and immutable.
            let status = unsafe { hestia_webtransport_submit_media(&source, kind, 0, 5_000, &descriptor) };
            (status, descriptor.context)
        };

        for kind in [0, 5] {
            let (invalid, invalid_context) = submit(kind);
            assert_eq!(invalid, INVALID_ARGUMENT);
            release(invalid_context);
        }
        assert_eq!(released.load(Ordering::Relaxed), 2);
        assert_eq!(submit(VIDEO_KEYFRAME).0, OK);
        assert_eq!(submit(VIDEO_DELTA).0, OK);
        let full_context = loop {
            let (status, context) = submit(VIDEO);
            if status == MEDIA_QUEUE_FULL {
                break context;
            }
            assert_eq!(status, OK);
            assert!(allocations.load(Ordering::Relaxed) < 1_000);
        };
        assert_eq!(released.load(Ordering::Relaxed), 2);
        release(full_context);
        assert_eq!(submit(OPUS).0, OK);
        std::thread::spawn(move || drop(sender)).join().unwrap();
        let (closed, closed_context) = submit(OPUS);
        assert_eq!(closed, MEDIA_SOURCE_CLOSED);
        assert_eq!(
            released.load(Ordering::Relaxed) + 1,
            allocations.load(Ordering::Relaxed)
        );
        release(closed_context);
        assert_eq!(released.load(Ordering::Relaxed), allocations.load(Ordering::Relaxed));
    }
}
