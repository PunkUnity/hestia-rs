#![cfg(not(target_arch = "wasm32"))]

use std::ffi::c_char;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::ptr::{null, null_mut};
use std::slice;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hestia_crypto::ClientIdentity;
use hestia_webtransport::abi::{
    Handle, LaunchTicket, MediaBuffer, Options, hestia_webtransport_cancel_media, hestia_webtransport_prepare_media,
    hestia_webtransport_release_source, hestia_webtransport_start, hestia_webtransport_stop,
    hestia_webtransport_submit_media,
};
use hestia_webtransport::encoded::EncodedSource;
use hestia_webtransport::media::{OPUS_DATAGRAM, parse_opus_datagram};
use hestia_webtransport::native::{CONTROL_PATH, paired_client};
use hestia_webtransport::{MediaTicket, attach_media, probe};

static CERTIFICATE: OnceLock<Vec<u8>> = OnceLock::new();
static ALLOW_PEER: AtomicBool = AtomicBool::new(true);

extern "C" fn authorize(certificate: *const u8, certificate_len: usize, peer: *const c_char, peer_len: usize) -> u8 {
    // SAFETY: The ABI passes a nonempty DER buffer for this callback only.
    let certificate = unsafe { slice::from_raw_parts(certificate, certificate_len) };
    if CERTIFICATE
        .get()
        .is_none_or(|expected| expected.as_slice() != certificate)
    {
        return 0;
    }
    if peer.is_null() {
        return u8::from(peer_len == 0);
    }
    // SAFETY: The ABI passes the peer bytes for the duration of this callback.
    let peer = unsafe { slice::from_raw_parts(peer.cast::<u8>(), peer_len) };
    let address = std::str::from_utf8(peer)
        .ok()
        .and_then(|peer| peer.parse::<SocketAddr>().ok());
    u8::from(
        address.is_some_and(|address| address.ip().to_canonical().is_loopback()) && ALLOW_PEER.load(Ordering::Acquire),
    )
}

struct RunningListener(*mut Handle);

impl Drop for RunningListener {
    fn drop(&mut self) {
        // SAFETY: This guard owns the unique listener handle.
        unsafe { hestia_webtransport_stop(self.0) };
    }
}

struct OwnedSource(*mut EncodedSource);

impl Drop for OwnedSource {
    fn drop(&mut self) {
        // SAFETY: The test owns the source and submits on this thread only.
        unsafe { hestia_webtransport_release_source(self.0) };
    }
}

extern "C" fn release_test_media(_: *mut std::ffi::c_void) {}

#[tokio::test(flavor = "current_thread")]
async fn abi_reports_bind_failures_and_runs_until_stopped() {
    let host = ClientIdentity::generate().unwrap();
    let player = ClientIdentity::generate().unwrap();
    CERTIFICATE.set(player.cert_der().to_vec()).unwrap();
    let certificate = host.cert_pem();
    let key = host.key_pem();
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut options = Options {
        bind_ip: c"::".as_ptr(),
        port: socket.local_addr().unwrap().port(),
        certificate_pem: certificate.as_ptr(),
        certificate_len: certificate.len(),
        private_key_pem: key.as_ptr(),
        private_key_len: key.len(),
        authorize: Some(authorize),
    };
    let mut handle = null_mut();
    let mut port = 999;
    // SAFETY: Options and both disjoint outputs remain live. Null is rejected.
    assert_eq!(unsafe { hestia_webtransport_start(null(), &mut handle, &mut port) }, 1);
    // SAFETY: Options and all referenced buffers remain valid through the call.
    assert_eq!(
        unsafe { hestia_webtransport_start(&options, &mut handle, &mut port) },
        3
    );
    assert!(handle.is_null());
    assert_eq!(port, 999);
    drop(socket);

    options.port = 0;
    // SAFETY: Options and all referenced buffers remain valid through the call.
    assert_eq!(
        unsafe { hestia_webtransport_start(&options, &mut handle, &mut port) },
        0
    );
    assert!(!handle.is_null());
    let listener = RunningListener(handle);
    drop(certificate);
    drop(key);
    let mut ticket = LaunchTicket { bytes: [255; 16] };
    let mut source = null_mut();
    let unknown = b"unpaired certificate";
    // SAFETY: The caller owns the live listener and the disjoint output slots.
    assert_eq!(
        unsafe {
            hestia_webtransport_prepare_media(listener.0, unknown.as_ptr(), unknown.len(), &mut ticket, &mut source)
        },
        7
    );
    assert_eq!(ticket.bytes, [255; 16]);
    assert!(source.is_null());

    let cert = player.cert_der();
    // SAFETY: The fixture uses its verified launch owner's leaf certificate.
    assert_eq!(
        unsafe { hestia_webtransport_prepare_media(listener.0, cert.as_ptr(), cert.len(), &mut ticket, &mut source) },
        0
    );
    let cancelled_source = OwnedSource(source);
    // SAFETY: The handle and ticket are live through return.
    assert_eq!(unsafe { hestia_webtransport_cancel_media(listener.0, &ticket) }, 1);
    let cancelled_ticket = MediaTicket::from_bytes(ticket.bytes);
    // SAFETY: The caller supplies writable output slots and holds the listener live.
    assert_eq!(
        unsafe { hestia_webtransport_prepare_media(listener.0, cert.as_ptr(), cert.len(), &mut ticket, &mut source) },
        0
    );
    let source = OwnedSource(source);
    static PAYLOAD: [u8; 3] = [47, 48, 49];
    let buffer = MediaBuffer {
        data: PAYLOAD.as_ptr(),
        len: PAYLOAD.len(),
        context: null_mut(),
        release: Some(release_test_media),
    };
    // SAFETY: Immutable static data stays valid and its release is a no-op.
    assert_eq!(
        unsafe { hestia_webtransport_submit_media(cancelled_source.0, OPUS_DATAGRAM, 0, 0, &buffer) },
        6
    );
    let media_ticket = MediaTicket::from_bytes(ticket.bytes);

    tokio::time::timeout(Duration::from_secs(10), async {
        let local = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0);
        let client = paired_client(local, &player, host.cert_der()).unwrap();
        let url: url::Url = format!("https://127.0.0.1:{port}{CONTROL_PATH}").parse().unwrap();
        let session = client.connect(url.clone()).await.unwrap();
        assert!(!attach_media(&session, cancelled_ticket).await.unwrap());
        assert!(probe(&session).await.unwrap());
        let media = client.connect(url).await.unwrap();
        assert!(attach_media(&media, media_ticket).await.unwrap());
        // SAFETY: The caller holds the source live and transfers immutable static data.
        assert_eq!(
            unsafe { hestia_webtransport_submit_media(source.0, OPUS_DATAGRAM, 0, 5_000, &buffer) },
            0
        );
        let datagram = media.recv_datagram().await.unwrap();
        assert_eq!(parse_opus_datagram(&datagram).unwrap(), (0, 5_000, &PAYLOAD[..]));
        ALLOW_PEER.store(false, Ordering::Release);
        assert!(!probe(&session).await.unwrap());
        session.close(0, "ABI test complete");
    })
    .await
    .unwrap();

    let started = Instant::now();
    drop(listener);
    // SAFETY: The source remains owned and valid after the listener exits.
    assert_eq!(
        unsafe { hestia_webtransport_submit_media(source.0, OPUS_DATAGRAM, 1, 10_000, &buffer) },
        6
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    let _rebound = UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
}
