use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};

use ring::digest::{SHA256, digest};
use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::task::JoinHandle;
use web_transport::{Client, ClientBuilder, Session};
use webtransport_control_spike::browser_auth_fixture::{receive, send};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub async fn connect_local<F>(
    run: impl FnOnce(web_transport::quinn::Session) -> F + Send + 'static,
) -> Result<(Client, Session, JoinHandle<Result<()>>)>
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let now = time::OffsetDateTime::now_utc();
    let mut params = rcgen::CertificateParams::new(vec!["127.0.0.1".into()])?;
    params.not_before = now - time::Duration::minutes(1);
    params.not_after = now + time::Duration::hours(1);
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let cert = params.self_signed(&key)?;
    let pinned_hash = digest(&SHA256, cert.der()).as_ref().to_vec();

    let mut server = web_transport::quinn::ServerBuilder::new()
        .with_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .with_certificate(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )?;
    let local = server.local_addr()?;
    let task = tokio::spawn(async move {
        let request = server.accept().await.ok_or("missing WebTransport session")?;
        assert_eq!(request.url.path(), "/native-media-test");
        let native = request.ok().await?;
        let session = Session::from(native.clone());
        assert_eq!(receive::<5>(session.accept_uni().await?).await?, *b"READY");
        run(native).await
    });

    let client = ClientBuilder::new().with_server_certificate_hashes(vec![pinned_hash])?;
    let session = client
        .connect(format!("https://{local}/native-media-test").parse()?)
        .await?;
    send(session.open_uni().await?, b"READY").await?;
    Ok((client, session, task))
}

/// Pass the source allocation through the same ownership ABI as a host encoder.
pub fn submit_media(
    source: &hestia_webtransport::encoded::EncodedSource,
    kind: u8,
    sequence: u32,
    timestamp_us: u64,
    bytes: Vec<u8>,
) -> Result<()> {
    use hestia_webtransport::abi::{MediaBuffer, hestia_webtransport_submit_media};
    use std::ffi::c_void;

    extern "C" fn release(context: *mut c_void) {
        // SAFETY: This is the unique original owner created below.
        drop(unsafe { Box::from_raw(context.cast::<Vec<u8>>()) });
    }

    let buffer = MediaBuffer {
        data: bytes.as_ptr(),
        len: bytes.len(),
        context: Box::into_raw(Box::new(bytes)).cast(),
        release: Some(release),
    };
    // SAFETY: The source and descriptor are live and data stays immutable until release.
    let status = unsafe { hestia_webtransport_submit_media(source, kind, sequence, timestamp_us, &buffer) };
    if status == 0 {
        Ok(())
    } else {
        release(buffer.context);
        Err(format!("host media submission failed with status {status}").into())
    }
}
