//! Loopback-only fixture for the WASM status client.

use std::error::Error;
use std::fmt::Write;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use hestia_webtransport::browser_auth::{CERTIFICATE_HASH_LEN, PUBLIC_KEY_LEN, server::accept};
use hestia_webtransport::browser_listener::{BROWSER_CONTROL_PATH, BrowserListener, BrowserOrigin};
use hestia_webtransport::serve_status;
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::PrivatePkcs8KeyDer;
use time::OffsetDateTime;
use web_transport::quinn::ServerBuilder;
use webtransport_control_spike::browser_auth_fixture::receive;

fn hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(result, "{byte:02x}").expect("writing to a string succeeds");
    }
    result
}

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

fn read_registration() -> Result<(String, [u8; PUBLIC_KEY_LEN])> {
    // The loopback runner supplies the origin and its one approved key.
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let (origin, key_hex) = line.trim().split_once(' ').ok_or("expected an origin and a key")?;
    let port: u16 = origin
        .strip_prefix("http://127.0.0.1:")
        .ok_or("expected a loopback HTTP origin")?
        .parse()?;
    if port == 0 || key_hex.len() != PUBLIC_KEY_LEN * 2 || !key_hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("expected a loopback port and an uncompressed P-256 public key".into());
    }
    let mut bytes = [0; PUBLIC_KEY_LEN];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key_hex[index * 2..index * 2 + 2], 16)?;
    }
    Ok((origin.to_owned(), bytes))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    use webtransport_control_spike::browser_media_fixture::{
        FixtureCodec, START, START_WITH_FEEDBACK, read_h264, read_ivf, read_opus_fixture, send_audio, send_frames,
    };

    let mut args = std::env::args_os().skip(1);
    let raw_media = args.next().map(std::fs::read).transpose()?;
    let mut codec = FixtureCodec::Vp8;
    let mut drop_keyframe = false;
    let mut raw_audio = None;
    let mut audio_offset_ms = None;
    let mut audio_packet_ms = None;
    let mut audio_faults = false;
    let mut drop_audio_tail = false;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--h264") => codec = FixtureCodec::H264,
            Some("--drop-keyframe") if !drop_keyframe => drop_keyframe = true,
            Some("--audio-faults") if !audio_faults => audio_faults = true,
            Some("--drop-audio-tail") if !drop_audio_tail => drop_audio_tail = true,
            Some("--audio-offset-ms") if audio_offset_ms.is_none() => {
                let value = args.next().ok_or("missing audio source offset")?;
                let value: u64 = value.to_str().ok_or("invalid audio source offset")?.parse()?;
                if value > 1000 {
                    return Err("fixture audio offset must be at most 1000 ms".into());
                }
                audio_offset_ms = Some(value);
            }
            Some("--audio-packet-ms") if audio_packet_ms.is_none() => {
                audio_packet_ms = Some(match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
                    Some("5") => 5,
                    Some("20") => 20,
                    _ => return Err("fixture audio packet duration must be 5 or 20 ms".into()),
                });
            }
            Some("--audio-packets") if raw_audio.is_none() => {
                raw_audio = Some(std::fs::read(args.next().ok_or("missing audio packet file")?)?);
            }
            _ => {
                return Err(
                    "usage: browser-status-fixture [VIDEO [--h264] [--drop-keyframe] [--audio-packets FILE [--audio-packet-ms 5|20] [--audio-offset-ms MS] [--audio-faults] [--drop-audio-tail]]]"
                        .into(),
                );
            }
        }
    }
    let media = raw_media
        .as_deref()
        .map(|file| match codec {
            FixtureCodec::Vp8 => read_ivf(file),
            FixtureCodec::H264 => read_h264(file),
        })
        .transpose()?;
    let audio = raw_audio.as_deref().map(read_opus_fixture).transpose()?;
    if (audio_faults || drop_audio_tail || audio_offset_ms.is_some() || audio_packet_ms.is_some()) && audio.is_none() {
        return Err("audio options require an audio packet fixture".into());
    }
    let now = OffsetDateTime::now_utc();
    let mut params = CertificateParams::new(vec!["127.0.0.1".into()])?;
    params.not_before = now - time::Duration::minutes(1);
    params.not_after = now + time::Duration::hours(1);
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let certificate = params.self_signed(&key)?;
    let hash: [u8; CERTIFICATE_HASH_LEN] = digest(&SHA256, certificate.der()).as_ref().try_into()?;

    let local = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let private_key = PrivatePkcs8KeyDer::from(key.serialize_der());
    let Some(frames) = media else {
        let listener = BrowserListener::bind(local, certificate.der().clone(), private_key.into())?;
        println!(
            "https://{}{BROWSER_CONTROL_PATH} {}",
            listener.local_addr()?,
            hex(&listener.certificate_hash())
        );
        let (origin, public_key) = read_registration()?;
        let stop = tokio::task::spawn_blocking(|| io::stdin().read_line(&mut String::new()));
        listener
            .run(
                BrowserOrigin::parse(&origin)?,
                move |candidate, peer| candidate == &public_key && peer.ip().is_loopback(),
                async {
                    let _ = stop.await;
                },
            )
            .await;
        return Ok(());
    };
    let mut server = ServerBuilder::new()
        .with_addr(local)
        .with_certificate(vec![certificate.der().clone()], private_key.into())?;

    let mut nonce = [0; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "failed to generate fixture nonce")?;
    let path = format!("/hestia/control/{}", hex(&nonce));
    println!("https://{}{path} {}", server.local_addr()?, hex(&hash));

    let (origin, public_key) = read_registration()?;
    let authorize =
        |key: &[u8; PUBLIC_KEY_LEN], endpoint: SocketAddr| key == &public_key && endpoint.ip().is_loopback();
    let run = async {
        while let Some(request) = server.accept().await {
            let Ok(Some(peer)) = accept(request, &path, &origin, &hash, authorize).await else {
                continue;
            };
            let session = peer.session();
            serve_status(session, || peer.is_authorized(authorize)).await?;
            let stream = session.accept_uni().await?;
            let start = receive::<{ START.len() }>(stream).await?;
            let allow_feedback = &start == START_WITH_FEEDBACK;
            if &start != START && !allow_feedback {
                return Err("invalid media fixture start request".into());
            }
            let media_start = tokio::time::Instant::now();
            let video = send_frames(session, &frames, codec, media_start, drop_keyframe, allow_feedback);
            if let Some(packets) = &audio {
                tokio::try_join!(
                    video,
                    send_audio(
                        session,
                        packets,
                        media_start,
                        audio_offset_ms.unwrap_or(0) * 1000,
                        Duration::from_millis(audio_packet_ms.unwrap_or(20)),
                        audio_faults,
                        drop_audio_tail
                    )
                )?;
            } else {
                video.await?;
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), session.closed()).await;
            return Ok(());
        }
        Err("fixture listener closed".into())
    };
    tokio::time::timeout(Duration::from_secs(30), run).await?
}
