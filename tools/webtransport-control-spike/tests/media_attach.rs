#![cfg(not(target_arch = "wasm32"))]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hestia_crypto::ClientIdentity;
use hestia_webtransport::gamepad::{GamepadEvent, GamepadState, open_gamepad};
use hestia_webtransport::media::{VIDEO_DATAGRAM, VideoFrame, VideoFrameAssembler, parse_opus_datagram};
use hestia_webtransport::native::{CONTROL_PATH, Listener, paired_client};
use hestia_webtransport::{MEDIA_TICKET_BYTES, MediaTicket, attach_media, attach_media_with_video_repair, probe};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::sync::oneshot;
use web_transport::Session;
use webtransport_control_spike::browser_auth_fixture::{receive, send};

mod support;

use support::{Result, connect_local, submit_media};

#[tokio::test]
async fn only_the_launch_owner_can_claim_live_media() -> Result<()> {
    let host = ClientIdentity::generate()?;
    let owner = ClientIdentity::generate()?;
    let other = ClientIdentity::generate()?;
    let unknown = ClientIdentity::generate()?;
    let local = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let owner_cert = owner.cert_der().to_vec();
    let other_cert = other.cert_der().to_vec();
    let owner_route_allowed = Arc::new(AtomicBool::new(true));
    let allow_route = owner_route_allowed.clone();
    let listener = Listener::bind(
        local,
        vec![CertificateDer::from(host.cert_der().to_vec())],
        PrivateKeyDer::try_from(host.key_der().to_vec())?,
        move |certificate, endpoint| {
            (certificate == other_cert
                || certificate == owner_cert && (endpoint.is_none() || allow_route.load(Ordering::Acquire)))
                && endpoint.is_none_or(|address| address.ip().is_loopback())
        },
    )?;
    let offers = listener.media_offers();
    let (ticket, source) = offers.prepare(owner.cert_der())?;
    let mut input = source.enable_gamepad().unwrap();
    let (cancelled, cancelled_source) = offers.prepare(owner.cert_der())?;
    assert!(offers.cancel(cancelled));
    assert!(cancelled_source.try_opus(0, 0, [9]).is_err());
    let label = format!("https://{}{CONTROL_PATH}", listener.local_addr()?);
    let (stop, stopping) = oneshot::channel();
    let server = tokio::spawn(listener.run(async {
        let _ = stopping.await;
    }));

    tokio::time::timeout(Duration::from_secs(8), async {
        let client = paired_client(local, &owner, host.cert_der())?;
        let other_client = paired_client(local, &other, host.cert_der())?;
        let unpaired_client = paired_client(local, &unknown, host.cert_der())?;
        let connect = |client: web_transport::Client, url: String| async move {
            let session: Session = client.connect(url.parse()?).await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(session)
        };
        assert!(connect(unpaired_client, label.clone()).await.is_err());
        let foreign_session = connect(other_client, label.clone()).await?;
        assert!(probe(&foreign_session).await?);
        assert!(!attach_media_with_video_repair(&foreign_session, ticket).await?);
        assert!(probe(&foreign_session).await?);

        let control = connect(client.clone(), label.clone()).await?;
        assert!(!attach_media(&control, cancelled).await?);
        assert!(probe(&control).await?);

        let owner_session = connect(client, label.clone()).await?;
        // The encoder can produce audio while the claim is still pending.
        source.try_opus(0, 0, [9])?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(attach_media_with_video_repair(&owner_session, ticket).await?);
        assert!(!attach_media(&control, ticket).await?);
        source.try_opus(1, 5_000, [1, 2, 3])?;
        let payload = owner_session.recv_datagram().await?;
        assert_eq!(parse_opus_datagram(&payload)?, (1, 5_000, &[1, 2, 3][..]));
        assert_eq!(source.expired_opus_units(), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), foreign_session.recv_datagram())
                .await
                .is_err()
        );

        let expected: Vec<u8> = (0..5_000).map(|index| (index % 251) as u8).collect();
        submit_media(&source, VIDEO_DATAGRAM, 0, 8_000, expected.clone())?;
        let mut assembler = VideoFrameAssembler::default();
        let mut erased = false;
        let decoded = loop {
            let fragment = owner_session.recv_datagram().await?;
            if fragment.first() == Some(&VIDEO_DATAGRAM) && !erased {
                erased = true;
                continue;
            }
            assembler.insert(&fragment)?;
            if let Some(frame) = assembler.take_next() {
                break frame;
            }
        };
        assert!(erased);
        assert_eq!(assembler.repaired_fragments(), 1);
        assert_eq!(
            decoded,
            VideoFrame {
                number: 0,
                timestamp_us: 8_000,
                bytes: expected
            }
        );

        let mut controller = open_gamepad(&owner_session).await?.unwrap();
        let held = GamepadState {
            buttons: 0x1000,
            ..GamepadState::default()
        };
        controller.update(Some(held)).await?;
        let received = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Some(event) = input.poll() {
                    break event;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        assert_eq!(received, GamepadEvent::State(Some(held)));
        owner_route_allowed.store(false, Ordering::Release);
        let _closed = tokio::time::timeout(Duration::from_secs(1), owner_session.closed()).await?;
        assert_eq!(input.poll(), Some(GamepadEvent::Ended));
        assert_eq!(input.poll(), None);
        assert!(source.try_opus(2, 10_000, [4]).is_err());
        assert!(!probe(&control).await?);
        assert!(probe(&foreign_session).await?);
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;

    stop.send(()).unwrap();
    server.await?;
    assert!(offers.prepare(owner.cert_der()).is_err());
    Ok(())
}

#[tokio::test]
async fn retries_the_original_media_claim_on_an_older_listener() -> Result<()> {
    const ORIGINAL: &[u8] = b"HESTIA/2 MEDIA ";
    const REPAIR: &[u8] = b"HESTIA/2 MEDIA-FEC ";
    const TICKET: [u8; MEDIA_TICKET_BYTES] = [5; MEDIA_TICKET_BYTES];
    let (_client, session, server) = connect_local(|native| async move {
        let session = Session::from(native);
        let (response, request) = session.accept_bi().await?;
        assert_eq!(
            &receive::<{ REPAIR.len() + MEDIA_TICKET_BYTES }>(request).await?[..],
            [REPAIR, &TICKET].concat()
        );
        send(response, b"UNSUPPORTED").await?;
        let (response, request) = session.accept_bi().await?;
        assert_eq!(
            &receive::<{ ORIGINAL.len() + MEDIA_TICKET_BYTES }>(request).await?[..],
            [ORIGINAL, &TICKET].concat()
        );
        send(response, b"READY").await?;
        session.closed().await;
        Ok(())
    })
    .await?;
    let claimed = tokio::time::timeout(
        Duration::from_secs(2),
        attach_media_with_video_repair(&session, MediaTicket::from_bytes(TICKET)),
    )
    .await??;
    assert!(claimed);
    session.close(0, "legacy media claim accepted");
    server.await??;
    Ok(())
}
