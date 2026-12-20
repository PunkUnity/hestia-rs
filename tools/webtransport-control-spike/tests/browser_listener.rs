#![cfg(not(target_arch = "wasm32"))]

use std::ffi::c_char;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::ptr::null_mut;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use hestia_webtransport::abi::{
    BrowserEndpoint, BrowserHandle, BrowserOptions, GamepadSnapshot, LaunchTicket,
    hestia_webtransport_browser_cancel_media, hestia_webtransport_browser_prepare_media,
    hestia_webtransport_browser_start, hestia_webtransport_browser_stop, hestia_webtransport_enable_gamepad,
    hestia_webtransport_get_sender_stats, hestia_webtransport_poll_gamepad, hestia_webtransport_release_gamepad,
    hestia_webtransport_release_source, hestia_webtransport_take_keyframe_request,
};
use hestia_webtransport::browser_auth::{CERTIFICATE_HASH_LEN, PUBLIC_KEY_LEN, begin, respond};
use hestia_webtransport::browser_listener::{BROWSER_CONTROL_PATH, BrowserListener, BrowserOrigin};
use hestia_webtransport::encoded::{EncodedSource, MediaSenderStats, TrackSenderStats};
use hestia_webtransport::gamepad::{GamepadEvent, GamepadInput, GamepadState, open_gamepad};
use hestia_webtransport::media::{OPUS_DATAGRAM, VIDEO_DATAGRAM, VideoFrameAssembler, parse_opus_datagram};
use hestia_webtransport::{MEDIA_TICKET_BYTES, MediaTicket, attach_media, probe, request_keyframe};
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use ring::digest::{SHA256, digest};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use rustls::pki_types::PrivatePkcs8KeyDer;
use time::OffsetDateTime;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use web_transport::Session;
use web_transport::quinn::{
    Client, ClientBuilder,
    http::{HeaderValue, header::ORIGIN},
    proto::ConnectRequest,
};

#[path = "support/udp_delay.rs"]
mod udp_delay;

const ORIGIN_URL: &str = "https://client.example";
const PIN_LEN: usize = CERTIFICATE_HASH_LEN;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn tls_identity() -> Result<(rcgen::Certificate, KeyPair)> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let now = OffsetDateTime::now_utc();
    let mut params = CertificateParams::new(vec!["127.0.0.1".to_owned()])?;
    params.not_before = now - time::Duration::minutes(1);
    params.not_after = now + time::Duration::hours(1);
    Ok((params.self_signed(&key)?, key))
}

fn bind(local: SocketAddr) -> Result<BrowserListener> {
    let (cert, key) = tls_identity()?;
    BrowserListener::bind(
        local,
        cert.der().clone(),
        PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
    )
}

fn browser_key() -> EcdsaKeyPair {
    let random = SystemRandom::new();
    let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, key.as_ref(), &random).unwrap()
}

fn client(pin: [u8; PIN_LEN]) -> Result<Client> {
    Ok(ClientBuilder::new().with_server_certificate_hashes(vec![pin.to_vec()])?)
}

fn request(local: SocketAddr, origin: &'static str) -> ConnectRequest {
    let url: url::Url = format!("https://{local}{BROWSER_CONTROL_PATH}").parse().unwrap();
    ConnectRequest::new(url).with_header(ORIGIN, HeaderValue::from_static(origin))
}

fn spawn(
    listener: BrowserListener,
    key: [u8; PUBLIC_KEY_LEN],
    allowed: Arc<AtomicBool>,
) -> Result<(oneshot::Sender<()>, JoinHandle<()>)> {
    let origin = BrowserOrigin::parse(ORIGIN_URL)?;
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(listener.run(
        origin,
        move |presented, address| {
            allowed.load(Ordering::Acquire) && *presented == key && address.ip().to_canonical().is_loopback()
        },
        async move {
            let _ = stopped.await;
        },
    ));
    Ok((stop, task))
}

async fn wait_for_keyframe_request(mut take: impl FnMut() -> bool) {
    while !take() {
        sleep(Duration::from_millis(5)).await;
    }
}

async fn prove(session: &Session, key: &EcdsaKeyPair, pin: &[u8; PIN_LEN]) -> Result<()> {
    let key_bytes = key.public_key().as_ref().try_into()?;
    let (outgoing, challenge) = begin(session, key_bytes, pin).await?;
    let signature = key.sign(&SystemRandom::new(), &challenge).unwrap();
    respond(outgoing, signature.as_ref().try_into()?).await?;
    Ok(())
}

#[tokio::test]
async fn browser_listener_rechecks_approval_and_rebinds_with_a_new_pin() -> Result<()> {
    timeout(Duration::from_secs(12), async {
        let key = browser_key();
        let key_bytes = key.public_key().as_ref().try_into()?;
        let allowed = Arc::new(AtomicBool::new(true));
        let listener = bind((Ipv4Addr::LOCALHOST, 0).into())?;
        let address = listener.local_addr()?;
        assert!(bind(address).is_err());
        let pin = listener.certificate_hash();
        let old_client = client(pin)?;
        let (stop, task) = spawn(listener, key_bytes, allowed.clone())?;

        assert!(
            old_client
                .connect(request(address, "https://other.example"))
                .await
                .is_err()
        );
        let request = request(address, ORIGIN_URL);
        let peer = Session::from(old_client.connect(request.clone()).await?);
        prove(&peer, &key, &pin).await?;
        assert!(probe(&peer).await?);
        allowed.store(false, Ordering::Release);
        assert!(!probe(&peer).await?);
        drop(peer);

        allowed.store(true, Ordering::Release);
        let peer = Session::from(old_client.connect(request.clone()).await?);
        prove(&peer, &key, &pin).await?;
        assert!(probe(&peer).await?);
        stop.send(()).unwrap();
        task.await?;
        let _ = peer.closed().await;
        drop(peer);

        // Quinn releases the UDP socket on its endpoint driver after the
        // final handle drops. Hermes also joins that driver's runtime.
        let listener = timeout(Duration::from_secs(1), async {
            loop {
                match bind(address) {
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse) =>
                    {
                        sleep(Duration::from_millis(10)).await;
                    }
                    result => break result,
                }
            }
        })
        .await??;
        let pin_again = listener.certificate_hash();
        assert_ne!(pin_again, pin);
        let (stop, task) = spawn(listener, key_bytes, allowed)?;
        assert!(old_client.connect(request.clone()).await.is_err());
        let new_client = client(pin_again)?;
        let peer = Session::from(new_client.connect(request).await?);
        prove(&peer, &key, &pin_again).await?;
        assert!(probe(&peer).await?);
        stop.send(()).unwrap();
        task.await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn incomplete_browser_proofs_count_toward_the_session_limit_and_expire() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let key = browser_key();
        let listener = bind((Ipv4Addr::LOCALHOST, 0).into())?;
        let request = request(listener.local_addr()?, ORIGIN_URL);
        let pin = listener.certificate_hash();
        let client = client(pin)?;
        let (stop, task) = spawn(
            listener,
            key.public_key().as_ref().try_into()?,
            Arc::new(AtomicBool::new(true)),
        )?;
        let mut pending = Vec::new();
        for _ in 0..16 {
            pending.push(client.connect(request.clone()).await?);
        }
        assert!(client.connect(request.clone()).await.is_err());
        for peer in &pending {
            let _ = peer.closed().await;
        }
        let peer = Session::from(client.connect(request).await?);
        prove(&peer, &key, &pin).await?;
        assert!(probe(&peer).await?);
        stop.send(()).unwrap();
        task.await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn browser_media_requires_the_launch_key_and_stops_on_revocation() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let owner = browser_key();
        let other = browser_key();
        let owner_key: [u8; PUBLIC_KEY_LEN] = owner.public_key().as_ref().try_into()?;
        let other_key: [u8; PUBLIC_KEY_LEN] = other.public_key().as_ref().try_into()?;
        let listener = bind((Ipv4Addr::LOCALHOST, 0).into())?;
        let request = request(listener.local_addr()?, ORIGIN_URL);
        let pin = listener.certificate_hash();
        let offers = listener.media_offers();
        let (ticket, source) = offers.prepare_browser(&owner_key)?;
        let approved = Arc::new(AtomicBool::new(true));
        let approval = approved.clone();
        let (stop, stopping) = oneshot::channel();
        let server = tokio::spawn(listener.run(
            BrowserOrigin::parse(ORIGIN_URL)?,
            move |key, peer| {
                peer.ip().is_loopback()
                    && (*key == other_key || (*key == owner_key && approval.load(Ordering::Acquire)))
            },
            async move {
                let _ = stopping.await;
            },
        ));
        let client = client(pin)?;
        let second_browser = Session::from(client.connect(request.clone()).await?);
        prove(&second_browser, &other, &pin).await?;
        assert!(probe(&second_browser).await?);
        assert!(!attach_media(&second_browser, ticket).await?);
        request_keyframe(&second_browser).await?;
        assert!(probe(&second_browser).await?);
        assert!(!source.take_keyframe_request());

        let owner_session = Session::from(client.connect(request.clone()).await?);
        prove(&owner_session, &owner, &pin).await?;
        assert!(attach_media(&owner_session, ticket).await?);
        timeout(
            Duration::from_secs(1),
            wait_for_keyframe_request(|| source.take_keyframe_request()),
        )
        .await?;
        assert!(!source.take_keyframe_request());
        request_keyframe(&owner_session).await?;
        assert!(
            timeout(
                Duration::from_millis(80),
                wait_for_keyframe_request(|| source.take_keyframe_request())
            )
            .await
            .is_err()
        );
        sleep(Duration::from_millis(250)).await;
        request_keyframe(&owner_session).await?;
        timeout(
            Duration::from_secs(1),
            wait_for_keyframe_request(|| source.take_keyframe_request()),
        )
        .await?;
        assert!(!source.take_keyframe_request());

        let repeat = Session::from(client.connect(request).await?);
        prove(&repeat, &owner, &pin).await?;
        assert!(!attach_media(&repeat, ticket).await?);
        assert!(probe(&repeat).await?);

        let payload = vec![0x35; 1_800];
        source.try_video(0, 10_000, payload.clone())?;
        source.try_opus(0, 11_000, [1, 2, 3])?;
        let mut assembly = VideoFrameAssembler::default();
        let mut video = None;
        let mut heard_opus = false;
        while video.is_none() || !heard_opus {
            let data = owner_session.recv_datagram().await?;
            match data.first() {
                Some(&OPUS_DATAGRAM) => {
                    assert_eq!(parse_opus_datagram(&data)?, (0, 11_000, [1, 2, 3].as_slice()));
                    heard_opus = true;
                }
                Some(&VIDEO_DATAGRAM) => {
                    assembly.insert(&data)?;
                    video = assembly.take_next();
                }
                _ => panic!("unexpected media datagram"),
            }
        }
        let video = video.unwrap();
        assert_eq!(video.timestamp_us, 10_000);
        assert_eq!(video.bytes, payload);
        sleep(Duration::from_millis(300)).await;
        approved.store(false, Ordering::Release);
        let _ = request_keyframe(&owner_session).await;
        let _ = owner_session.closed().await;
        assert!(!source.take_keyframe_request());
        assert!(probe(&second_browser).await?);
        stop.send(()).unwrap();
        server.await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    Ok(())
}

static ABI_KEY: OnceLock<[u8; PUBLIC_KEY_LEN]> = OnceLock::new();

extern "C" fn authorize_browser(key: *const u8, key_len: usize, peer: *const c_char, peer_len: usize) -> u8 {
    if key.is_null() || key_len != PUBLIC_KEY_LEN || peer.is_null() || peer_len == 0 {
        return 0;
    }
    // SAFETY: The callback borrows these two buffers through return.
    let (key, peer) = unsafe {
        (
            slice::from_raw_parts(key, key_len),
            slice::from_raw_parts(peer.cast::<u8>(), peer_len),
        )
    };
    let peer = std::str::from_utf8(peer)
        .ok()
        .and_then(|p| p.parse::<SocketAddr>().ok());
    u8::from(ABI_KEY.get().is_some_and(|approved| key == approved) && peer.is_some_and(|p| p.ip().is_loopback()))
}

struct AbiListener(*mut BrowserHandle);

impl Drop for AbiListener {
    fn drop(&mut self) {
        // SAFETY: This guard owns the unique browser listener handle.
        unsafe { hestia_webtransport_browser_stop(self.0) };
    }
}

struct AbiSource(*mut EncodedSource);

impl Drop for AbiSource {
    fn drop(&mut self) {
        // SAFETY: This guard owns the original source handle.
        unsafe { hestia_webtransport_release_source(self.0) };
    }
}

struct AbiGamepad(*mut GamepadInput);

impl Drop for AbiGamepad {
    fn drop(&mut self) {
        // SAFETY: The guard owns the consumer and serializes polling and release.
        unsafe { hestia_webtransport_release_gamepad(self.0) };
    }
}

#[tokio::test]
async fn browser_c_abi_publishes_bound_endpoint_and_borrows_callback_data() -> Result<()> {
    let proof_key = browser_key();
    ABI_KEY.set(proof_key.public_key().as_ref().try_into()?).unwrap();
    let (leaf, tls_key) = tls_identity()?;
    let cert = leaf.pem();
    let key = tls_key.serialize_pem();
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let mut options = BrowserOptions {
        bind_ip: c"127.0.0.1".as_ptr(),
        port: socket.local_addr()?.port(),
        certificate_pem: cert.as_ptr(),
        certificate_len: cert.len(),
        private_key_pem: key.as_ptr(),
        private_key_len: key.len(),
        origin: c"*".as_ptr(),
        authorize: Some(authorize_browser),
    };
    let mut bound = BrowserEndpoint {
        port: 13,
        certificate_hash: [0; PIN_LEN],
    };
    let mut handle = null_mut();
    // SAFETY: All input buffers and disjoint output locations stay live.
    assert_eq!(
        unsafe { hestia_webtransport_browser_start(&options, &mut handle, &mut bound) },
        1
    );
    options.origin = c"https://client.example".as_ptr();
    // SAFETY: All input buffers and disjoint output locations stay live.
    assert_eq!(
        unsafe { hestia_webtransport_browser_start(&options, &mut handle, &mut bound) },
        3
    );
    assert!(handle.is_null());
    assert_eq!(bound.port, 13);
    assert_eq!(bound.certificate_hash, [0; PIN_LEN]);
    drop(socket);
    // SAFETY: All input buffers and disjoint output locations stay live.
    assert_eq!(
        unsafe { hestia_webtransport_browser_start(&options, &mut handle, &mut bound) },
        0
    );
    let listener = AbiListener(handle);
    let mut cancelled = LaunchTicket {
        bytes: [0; MEDIA_TICKET_BYTES],
    };
    let mut cancelled_source = null_mut();
    let key_bytes = proof_key.public_key().as_ref();
    // SAFETY: The handle, key and disjoint output slots stay live through start.
    assert_eq!(
        unsafe {
            hestia_webtransport_browser_prepare_media(
                handle,
                key_bytes.as_ptr(),
                key_bytes.len(),
                &mut cancelled,
                &mut cancelled_source,
            )
        },
        0
    );
    let cancelled_source = AbiSource(cancelled_source);
    // SAFETY: Both input pointers are live, and stop has not been called.
    assert_eq!(
        unsafe { hestia_webtransport_browser_cancel_media(handle, &cancelled) },
        1
    );
    drop(cancelled_source);
    let mut offer = LaunchTicket {
        bytes: [0; MEDIA_TICKET_BYTES],
    };
    let mut source = null_mut();
    // SAFETY: The handle, key and disjoint output slots stay live through start.
    assert_eq!(
        unsafe {
            hestia_webtransport_browser_prepare_media(
                handle,
                key_bytes.as_ptr(),
                key_bytes.len(),
                &mut offer,
                &mut source,
            )
        },
        0
    );
    let source = AbiSource(source);
    // SAFETY: The guard keeps the source live across each call.
    let gamepad = AbiGamepad(unsafe { hestia_webtransport_enable_gamepad(source.0) });
    assert!(!gamepad.0.is_null());
    // SAFETY: The guard keeps the source live and the launch already owns a consumer.
    assert!(unsafe { hestia_webtransport_enable_gamepad(source.0) }.is_null());
    drop(cert);
    drop(key);
    assert_eq!(
        bound.certificate_hash.as_slice(),
        digest(&SHA256, leaf.der().as_ref()).as_ref()
    );
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, bound.port));
    timeout(Duration::from_secs(5), async {
        let client = client(bound.certificate_hash)?;
        let peer = Session::from(client.connect(request(address, ORIGIN_URL)).await?);
        prove(&peer, &proof_key, &bound.certificate_hash).await?;
        assert!(probe(&peer).await?);
        assert!(!attach_media(&peer, MediaTicket::from_bytes(cancelled.bytes)).await?);
        assert!(attach_media(&peer, MediaTicket::from_bytes(offer.bytes)).await?);
        timeout(
            Duration::from_secs(1),
            wait_for_keyframe_request(|| {
                // SAFETY: The guard owns this source through the call.
                unsafe { hestia_webtransport_take_keyframe_request(source.0) != 0 }
            }),
        )
        .await?;
        // SAFETY: The guard owns this source through the call.
        assert_eq!(unsafe { hestia_webtransport_take_keyframe_request(source.0) }, 0);
        // SAFETY: A null pointer is accepted as an inactive source.
        assert_eq!(
            unsafe { hestia_webtransport_take_keyframe_request(std::ptr::null()) },
            0
        );
        // SAFETY: The guard owns this source and keeps it live through the call.
        unsafe { &*source.0 }.try_opus(1, 2, [42])?;
        assert_eq!(
            parse_opus_datagram(&peer.recv_datagram().await?)?,
            (1, 2, [42].as_slice())
        );
        let mut controller = open_gamepad(&peer).await?.unwrap();
        let pressed = GamepadState {
            buttons: 0x2000,
            triggers: [11, 222],
            sticks: [1, -2, 3, -4],
        };
        controller.update(Some(pressed)).await?;
        let mut snapshot = GamepadSnapshot {
            buttons: 0,
            triggers: [0; 2],
            sticks: [0; 4],
        };
        let mut next_gamepad_event = || {
            // SAFETY: The consumer guard and disjoint output remain live and exclusively accessed.
            unsafe { hestia_webtransport_poll_gamepad(gamepad.0, &mut snapshot) }
        };
        timeout(Duration::from_secs(1), async {
            loop {
                match next_gamepad_event() {
                    0 => sleep(Duration::from_millis(5)).await,
                    1 => break,
                    event => panic!("unexpected gamepad event {event}"),
                }
            }
        })
        .await?;
        assert_eq!(snapshot.buttons, pressed.buttons);
        assert_eq!(snapshot.triggers, pressed.triggers);
        assert_eq!(snapshot.sticks, pressed.sticks);
        controller.finish()?;
        timeout(Duration::from_secs(1), async {
            loop {
                // SAFETY: The consumer guard and disjoint output remain live and exclusively accessed.
                match unsafe { hestia_webtransport_poll_gamepad(gamepad.0, &mut snapshot) } {
                    0 => sleep(Duration::from_millis(5)).await,
                    3 => break,
                    event => panic!("unexpected gamepad event {event}"),
                }
            }
        })
        .await?;
        drop(gamepad);
        let mut stats = MediaSenderStats::default();
        timeout(Duration::from_secs(1), async {
            loop {
                // SAFETY: The source guard and disjoint output remain live.
                assert_eq!(unsafe { hestia_webtransport_get_sender_stats(source.0, &mut stats) }, 0);
                if stats.opus.submitted == 1 {
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        assert_eq!(stats.video, TrackSenderStats::default());
        assert_eq!(stats.opus.queued, 1);
        assert_eq!(stats.opus.rejected_full, 0);
        assert!(stats.opus.waited_datagrams <= 1);
        // SAFETY: A null input is accepted and leaves the disjoint output alone.
        assert_eq!(
            unsafe { hestia_webtransport_get_sender_stats(std::ptr::null(), &mut stats) },
            1
        );
        assert_eq!(stats.opus.submitted, 1);
        drop(source);
        drop(listener);
        let _ = peer.closed().await;
        assert!(UdpSocket::bind(address).is_ok());
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn browser_gamepad_preserves_order_and_requires_an_enabled_offer() -> Result<()> {
    async fn next(input: &mut GamepadInput) -> GamepadEvent {
        loop {
            if let Some(event) = input.poll() {
                return event;
            }
            sleep(Duration::from_millis(5)).await;
        }
    }

    timeout(Duration::from_secs(8), async {
        let key = browser_key();
        let key_bytes = key.public_key().as_ref().try_into()?;
        let listener = bind((Ipv4Addr::LOCALHOST, 0).into())?;
        let request = request(listener.local_addr()?, ORIGIN_URL);
        let pin = listener.certificate_hash();
        let offers = listener.media_offers();
        let (ticket, source) = offers.prepare_browser(&key_bytes)?;
        let mut input = source.enable_gamepad().unwrap();
        assert!(source.enable_gamepad().is_none());
        let (media_only, media_source) = offers.prepare_browser(&key_bytes)?;
        let (stop, server) = spawn(listener, key_bytes, Arc::new(AtomicBool::new(true)))?;
        let client = client(pin)?;

        let session = Session::from(client.connect(request.clone()).await?);
        prove(&session, &key, &pin).await?;
        assert!(attach_media(&session, media_only).await?);
        assert!(open_gamepad(&session).await?.is_none());
        media_source.try_opus(0, 5_000, [1, 2])?;
        assert_eq!(
            parse_opus_datagram(&session.recv_datagram().await?)?,
            (0, 5_000, &[1, 2][..])
        );

        let session = Session::from(client.connect(request).await?);
        prove(&session, &key, &pin).await?;
        assert!(attach_media(&session, ticket).await?);
        let mut writer = open_gamepad(&session).await?.unwrap();
        let pressed = GamepadState {
            buttons: 0x1000,
            triggers: [0, u8::MAX],
            sticks: [i16::MIN, 10, -4, i16::MAX],
        };
        let neutral = GamepadState::default();
        writer.update(Some(pressed)).await?;
        writer.update(Some(neutral)).await?;
        writer.update(None).await?;
        for state in [Some(pressed), Some(neutral), None] {
            assert_eq!(next(&mut input).await, GamepadEvent::State(state));
        }
        writer.finish()?;
        assert_eq!(next(&mut input).await, GamepadEvent::Ended);
        assert_eq!(input.poll(), None);
        assert!(open_gamepad(&session).await?.is_none());

        source.try_opus(0, 5_000, [3, 4])?;
        assert_eq!(
            parse_opus_datagram(&session.recv_datagram().await?)?,
            (0, 5_000, &[3, 4][..])
        );
        stop.send(()).unwrap();
        server.await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "measures timing on the current test environment"]
async fn gamepad_timing_with_and_without_media() -> Result<()> {
    // Hermes polls at 4 ms. Keep input timestamps and host observations
    // on the same monotonic clock to avoid clock synchronization error.
    const POLL_PERIOD: Duration = Duration::from_millis(4);
    const UPDATE_PERIOD: Duration = Duration::from_micros(8_333);
    const UPDATES: i16 = 120;

    async fn sample(with_media: bool, delay: Duration, downlink_mbps: u32, bbr: bool) -> Result<()> {
        let key = browser_key();
        let key_bytes = key.public_key().as_ref().try_into()?;
        use web_transport::quinn::quinn::{TransportConfig, congestion::BbrConfig};

        let mut transport = TransportConfig::default();
        if bbr {
            transport.congestion_controller_factory(Arc::new(BbrConfig::default()));
        }
        let (cert, key_pair) = tls_identity()?;
        let listener = BrowserListener::bind_with_transport(
            (Ipv4Addr::LOCALHOST, 0).into(),
            cert.der().clone(),
            PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into(),
            transport,
        )?;
        let local = listener.local_addr()?;
        let relay = if delay.is_zero() {
            None
        } else {
            Some(udp_delay::Relay::start(local, delay, downlink_mbps).await?)
        };
        let request = request(relay.as_ref().map_or(local, |relay| relay.endpoint), ORIGIN_URL);
        let pin = listener.certificate_hash();
        let (ticket, source) = listener.media_offers().prepare_browser(&key_bytes)?;
        let mut input = source.enable_gamepad().ok_or("controller queue is unavailable")?;
        let (stop, server) = spawn(listener, key_bytes, Arc::new(AtomicBool::new(true)))?;
        let client = client(pin)?;
        let session = Session::from(client.connect(request).await?);
        prove(&session, &key, &pin).await?;
        assert!(hestia_webtransport::attach_media_with_video_repair(&session, ticket).await?);
        let mut writer = open_gamepad(&session).await?.ok_or("controller stream was denied")?;
        let sent = (0..UPDATES)
            .map(|_| OnceLock::new())
            .collect::<Vec<OnceLock<Instant>>>();

        let send_input = async {
            sleep(Duration::from_millis(150)).await;
            let mut ticks = tokio::time::interval(UPDATE_PERIOD);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            for i in 0..UPDATES {
                ticks.tick().await;
                sent[i as usize].set(Instant::now()).unwrap();
                let state = GamepadState {
                    sticks: [i, 0, 0, 0],
                    ..GamepadState::default()
                };
                writer.update(Some(state)).await?;
            }
            Result::Ok(())
        };
        let poll_input = async {
            let mut ticks = tokio::time::interval(POLL_PERIOD);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut delays = Vec::with_capacity(UPDATES as usize);
            while delays.len() < UPDATES as usize {
                ticks.tick().await;
                while let Some(event) = input.poll() {
                    let GamepadEvent::State(Some(state)) = event else {
                        return Err("controller ended during timing sample".into());
                    };
                    assert_eq!(state.sticks[0] as usize, delays.len());
                    let started = sent[delays.len()].get().ok_or("controller state was not timed")?;
                    delays.push(started.elapsed());
                }
            }
            Result::Ok(delays)
        };
        let (finished, mut done) = oneshot::channel();
        let send_media = async {
            if !with_media {
                return Ok(());
            }
            let finished = &mut done;
            let video = async {
                let mut ticks = tokio::time::interval(Duration::from_micros(16_667));
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                for sequence in 0.. {
                    ticks.tick().await;
                    let _ = source.try_video(sequence, u64::from(sequence) * 16_667, vec![0x42; 48_000]);
                }
            };
            let opus = async {
                let mut ticks = tokio::time::interval(Duration::from_millis(5));
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                for sequence in 0.. {
                    ticks.tick().await;
                    let _ = source.try_opus(sequence, u64::from(sequence) * 5_000, [0x42; 320]);
                }
            };
            tokio::select! {
                _ = finished => (),
                _ = video => (),
                _ = opus => (),
            }
            Result::Ok(())
        };
        let mut video_datagrams = 0;
        let mut video_units = 0;
        let mut assembler = VideoFrameAssembler::default();
        let mut opus_datagrams = 0;
        let receive_media = async {
            loop {
                let datagram = match session.recv_datagram().await {
                    Ok(datagram) => datagram,
                    Err(error) => return Result::Err(error.into()),
                };
                match datagram.first() {
                    Some(&VIDEO_DATAGRAM | &hestia_webtransport::media::VIDEO_REPAIR_DATAGRAM) => {
                        if datagram[0] == VIDEO_DATAGRAM {
                            video_datagrams += 1;
                        }
                        if let Err(error) = assembler.insert_recovering(&datagram) {
                            return Result::Err(error.into());
                        }
                        while assembler.take_next_recovering(|_| true).is_some() {
                            video_units += 1;
                        }
                    }
                    Some(&OPUS_DATAGRAM) => opus_datagrams += 1,
                    _ => (),
                }
            }
        };
        let timing = async {
            let ((), delays) = tokio::try_join!(send_input, poll_input)?;
            let _ = finished.send(());
            Result::Ok(delays)
        };
        let mut delays = timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = async { tokio::try_join!(timing, send_media).map(|(delays, ())| delays) } => result,
                result = receive_media, if with_media => {
                    result?;
                    Err("media observation ended before controller sampling finished".into())
                }
            }
        })
        .await??;
        assert_eq!(delays.len(), UPDATES as usize);
        if with_media {
            assert!(video_datagrams > 0 && opus_datagrams > 0);
        }
        delays.sort_unstable();
        assert!(delays[0] >= delay);
        let ms = |p: usize| delays[(p * delays.len()).div_ceil(100) - 1].as_secs_f64() * 1_000.0;
        writer.finish()?;
        session.close(0, "timing sample complete");
        let _ = stop.send(());
        server.await?;
        let dropped = if let Some(relay) = relay {
            relay.finish().await?
        } else {
            0
        };
        let controller = if bbr { "bbr" } else { "cubic" };
        println!(
            "controller={controller} downlink_mbps={downlink_mbps} downlink_dropped={dropped} video_units={video_units} one_way_ms={} media={with_media} updates={} video_datagrams={video_datagrams} opus_datagrams={opus_datagrams} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} max_ms={:.3}",
            delay.as_millis(),
            delays.len(),
            ms(50),
            ms(95),
            ms(99),
            ms(100)
        );
        Ok(())
    }

    for delay in [Duration::ZERO, Duration::from_millis(50)] {
        timeout(Duration::from_secs(10), sample(false, delay, 0, false)).await??;
        timeout(Duration::from_secs(10), sample(true, delay, 0, false)).await??;
    }
    for bbr in [false, true] {
        timeout(
            Duration::from_secs(10),
            sample(true, Duration::from_millis(50), 12, bbr),
        )
        .await??;
    }
    Ok(())
}
