#![cfg(not(target_arch = "wasm32"))]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hestia_crypto::ClientIdentity;
use hestia_webtransport::gamepad::{GamepadEvent, GamepadState, open_gamepad};
use hestia_webtransport::media::parse_opus_datagram;
use hestia_webtransport::native::{CONTROL_PATH, Listener, paired_client};
use hestia_webtransport::{attach_media, probe};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::sync::oneshot;
use web_transport::Session;

#[tokio::test]
async fn only_the_launch_owner_can_claim_live_media() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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
        assert!(!attach_media(&foreign_session, ticket).await?);
        assert!(probe(&foreign_session).await?);

        let control = connect(client.clone(), label.clone()).await?;
        assert!(!attach_media(&control, cancelled).await?);
        assert!(probe(&control).await?);

        let owner_session = connect(client, label.clone()).await?;
        assert!(attach_media(&owner_session, ticket).await?);
        assert!(!attach_media(&control, ticket).await?);
        source.try_opus(0, 5_000, [1, 2, 3])?;
        let payload = owner_session.recv_datagram().await?;
        assert_eq!(parse_opus_datagram(&payload)?, (0, 5_000, &[1, 2, 3][..]));
        assert!(
            tokio::time::timeout(Duration::from_millis(30), foreign_session.recv_datagram())
                .await
                .is_err()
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
        assert!(source.try_opus(1, 10_000, [4]).is_err());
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
