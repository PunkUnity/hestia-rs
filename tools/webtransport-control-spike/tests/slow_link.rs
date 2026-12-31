//! Live media from a host thread through a rate-limited UDP relay.
#![cfg(not(target_arch = "wasm32"))]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hestia_crypto::ClientIdentity;
use hestia_webtransport::attach_media_with_video_repair;
use hestia_webtransport::encoded::EncodedSource;
use hestia_webtransport::media::{
    OPUS_DATAGRAM, VideoFrameAssembler, frame_datagrams_with_repair, parse_opus_datagram,
};
use hestia_webtransport::native::{CONTROL_PATH, KeyframeRequests, Listener, paired_client};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use web_transport::Session;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const LOCAL: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
const ONE_WAY_DELAY: Duration = Duration::from_millis(10);
/// The longest queue at the bottleneck, as in a router with a short buffer.
const LINK_QUEUE: Duration = Duration::from_millis(60);
const PICTURE_INTERVAL: Duration = Duration::from_nanos(16_666_667);
const AUDIO_INTERVAL: Duration = Duration::from_millis(5);
const RUN_ON: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
struct Scenario {
    link_mbps: f64,
    video_mbps: f64,
    keyframe_bytes: usize,
    length: Duration,
}

#[derive(Debug, Default)]
struct Report {
    pictures_sent: usize,
    keyframes_sent: usize,
    packets_sent: usize,
    /// Capture to complete arrival, for pictures the decoder can show.
    picture_age: Vec<Duration>,
    audio_delay: Vec<Duration>,
}

fn quantile(values: &[Duration], quantile: f64) -> Duration {
    let mut values = values.to_vec();
    values.sort();
    let index = (values.len() as f64 * quantile) as usize;
    values
        .get(index.min(values.len().saturating_sub(1)))
        .copied()
        .unwrap_or(Duration::MAX)
}

fn picture(keyframe: bool, size: usize) -> Vec<u8> {
    let slice: &[u8] = if keyframe {
        &[0, 0, 0, 1, 0x67, 0x64, 0, 0x1f, 0, 0, 0, 1, 0x65]
    } else {
        &[0, 0, 0, 1, 0x41]
    };
    let mut bytes = vec![0xff; size.max(slice.len())];
    bytes[..slice.len()].copy_from_slice(slice);
    bytes
}

fn is_keyframe(bytes: &[u8]) -> bool {
    bytes[4] == 0x67
}

/// Encode at a fixed bitrate and answer each keyframe request with the next picture.
fn produce(source: &EncodedSource, scenario: Scenario, epoch: Instant) -> Report {
    let mut report = Report::default();
    let delta_bytes = (scenario.video_mbps * 1e6 / 8.0 * PICTURE_INTERVAL.as_secs_f64()) as usize;
    let start = epoch.elapsed();
    let (mut picture_at, mut audio_at) = (start, start);
    while epoch.elapsed() - start < scenario.length {
        let due = picture_at.min(audio_at);
        std::thread::sleep(due.saturating_sub(epoch.elapsed()));
        let timestamp = epoch.elapsed().as_micros() as u64;
        if due == audio_at {
            let _ = source.try_opus(report.packets_sent as u32, timestamp, [7; 160]);
            report.packets_sent += 1;
            audio_at += AUDIO_INTERVAL;
        } else {
            let keyframe = source.take_keyframe_request();
            let size = if keyframe { scenario.keyframe_bytes } else { delta_bytes };
            let _ = source.try_video(report.pictures_sent as u32, timestamp, picture(keyframe, size));
            report.pictures_sent += 1;
            report.keyframes_sent += usize::from(keyframe);
            picture_at += PICTURE_INTERVAL;
        }
    }
    report
}

/// Forward one client's packets. Those toward the client share a bottleneck
/// that drops what its queue cannot hold. An outage drops all packets.
async fn relay(client_side: UdpSocket, host: SocketAddr, mbps: f64, outage: Arc<AtomicBool>) -> std::io::Result<()> {
    let host_side = UdpSocket::bind(LOCAL).await?;
    host_side.connect(host).await?;
    let (down, mut down_rx) = mpsc::unbounded_channel::<(Instant, SocketAddr, Vec<u8>)>();
    let (up, mut up_rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let receive = async {
        let (mut from_client, mut from_host) = (vec![0; 65_536], vec![0; 65_536]);
        let mut client = None;
        let mut free_at = Instant::now();
        while !down.is_closed() {
            tokio::select! {
                received = client_side.recv_from(&mut from_client) => {
                    let (size, address) = received?;
                    client = Some(address);
                    if outage.load(Ordering::Relaxed) {
                        continue;
                    }
                    let _ = up.send((Instant::now() + ONE_WAY_DELAY, from_client[..size].to_vec()));
                }
                received = host_side.recv(&mut from_host) => {
                    let size = received?;
                    let now = Instant::now();
                    let start = free_at.max(now);
                    let Some(client) = client.filter(|_| start - now <= LINK_QUEUE && !outage.load(Ordering::Relaxed)) else { continue };
                    // The IPv4 and UDP headers use the link too.
                    free_at = start + Duration::from_secs_f64((size + 28) as f64 * 8.0 / (mbps * 1e6));
                    let _ = down.send((free_at + ONE_WAY_DELAY, client, from_host[..size].to_vec()));
                }
            }
        }
        std::io::Result::Ok(())
    };
    let deliver_down = async {
        while let Some((at, client, packet)) = down_rx.recv().await {
            tokio::time::sleep_until(at.into()).await;
            client_side.send_to(&packet, client).await?;
        }
        std::io::Result::Ok(())
    };
    let deliver_up = async {
        while let Some((at, packet)) = up_rx.recv().await {
            tokio::time::sleep_until(at.into()).await;
            host_side.send(&packet).await?;
        }
        std::io::Result::Ok(())
    };
    tokio::try_join!(receive, deliver_down, deliver_up).map(|_| ())
}

/// Run a future on a thread of its own, as the host does, until the sender is dropped.
fn on_own_thread<F: Future<Output = ()>>(
    run: impl FnOnce(oneshot::Receiver<()>) -> F + Send + 'static,
) -> oneshot::Sender<()> {
    let (stop, stopped) = oneshot::channel();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run(stopped));
    });
    stop
}

/// Claim a media offer from a host, through a relay if the link has a limit.
/// Dropping the first value stops the host.
async fn attach(link_mbps: Option<f64>) -> Result<([Option<oneshot::Sender<()>>; 2], EncodedSource, Session)> {
    attach_with_outage(link_mbps, Arc::default()).await
}

async fn attach_with_outage(
    link_mbps: Option<f64>,
    outage: Arc<AtomicBool>,
) -> Result<([Option<oneshot::Sender<()>>; 2], EncodedSource, Session)> {
    let host = ClientIdentity::generate()?;
    let owner = ClientIdentity::generate()?;
    let (certificate, key) = (host.cert_der().to_vec(), host.key_der().to_vec());
    let (ready, started) = oneshot::channel();
    let listener = on_own_thread(move |stopped| async move {
        let key = PrivateKeyDer::try_from(key).unwrap();
        let listener = Listener::bind(LOCAL, vec![CertificateDer::from(certificate)], key, |_, _| true).unwrap();
        let _ = ready.send((listener.local_addr().unwrap(), listener.media_offers()));
        listener
            .run(async {
                let _ = stopped.await;
            })
            .await;
    });
    let (mut address, offers) = started.await?;
    let mut link = None;
    if let Some(mbps) = link_mbps {
        let (ready, started) = oneshot::channel();
        link = Some(on_own_thread(move |stopped| async move {
            let socket = UdpSocket::bind(LOCAL).await.unwrap();
            let _ = ready.send(socket.local_addr().unwrap());
            tokio::select! {
                result = relay(socket, address, mbps, outage) => result.unwrap(),
                _ = stopped => {}
            }
        }));
        address = started.await?;
    }
    let (ticket, source) = offers.prepare(owner.cert_der())?;
    let session: Session = paired_client(LOCAL, &owner, host.cert_der())?
        .connect(format!("https://{address}{CONTROL_PATH}").parse()?)
        .await?;
    assert!(attach_media_with_video_repair(&session, ticket).await?);
    Ok(([Some(listener), link], source, session))
}

async fn stream(scenario: Scenario) -> Result<Report> {
    let (_host, source, session) = attach(Some(scenario.link_mbps)).await?;
    let epoch = Instant::now();
    let producer = std::thread::spawn(move || {
        let report = produce(&source, scenario, epoch);
        // Keep the session open while the last packets arrive.
        std::thread::sleep(RUN_ON);
        report
    });
    let mut assembler = VideoFrameAssembler::waiting_for_keyframe();
    let mut requests = KeyframeRequests::after_attach();
    let (mut picture_age, mut audio_delay) = (Vec::new(), Vec::new());
    let end = tokio::time::sleep(scenario.length + RUN_ON / 2);
    tokio::pin!(end);
    loop {
        requests.set_needed(assembler.needs_keyframe());
        let packet = tokio::select! {
            _ = &mut end => break,
            _ = requests.advance(&session) => continue,
            packet = session.recv_datagram() => packet?,
        };
        let now = epoch.elapsed();
        let age = |timestamp_us| now.saturating_sub(Duration::from_micros(timestamp_us));
        if packet[0] == OPUS_DATAGRAM {
            audio_delay.push(age(parse_opus_datagram(&packet)?.1));
            continue;
        }
        assembler.insert_recovering(&packet)?;
        while let Some(frame) = assembler.take_next_recovering(is_keyframe) {
            picture_age.push(age(frame.timestamp_us));
        }
    }
    let sent = producer.join().map_err(|_| "the encoder thread panicked")?;
    Ok(Report {
        picture_age,
        audio_delay,
        ..sent
    })
}

#[tokio::test]
async fn a_large_keyframe_on_a_slow_link_arrives_without_delaying_audio() -> Result<()> {
    let report = stream(Scenario {
        link_mbps: 10.0,
        video_mbps: 6.0,
        keyframe_bytes: 600_000,
        length: Duration::from_secs(5),
    })
    .await?;
    let audio = quantile(&report.audio_delay, 0.95);
    let summary = format!(
        "audio p95 {audio:?}, {} of {} packets, {} of {} pictures, {} keyframes",
        report.audio_delay.len(),
        report.packets_sent,
        report.picture_age.len(),
        report.pictures_sent,
        report.keyframes_sent
    );
    println!("{summary}");
    // The link itself holds up to 70 ms.
    assert!(audio < Duration::from_millis(250), "{summary}");
    assert!(report.audio_delay.len() * 10 > report.packets_sent * 9, "{summary}");
    assert!(report.picture_age.len() * 3 > report.pictures_sent, "{summary}");
    assert!(report.keyframes_sent <= 8, "{summary}");
    Ok(())
}

#[tokio::test]
async fn pictures_after_a_loss_wait_for_the_next_keyframe() -> Result<()> {
    let (_host, source, session) = attach(None).await?;
    assert!(source.take_keyframe_request());
    // The queue refused picture 2.
    for (number, keyframe) in [(0, true), (1, false), (3, false), (4, false)] {
        source.try_video(number, u64::from(number), picture(keyframe, 40))?;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while !source.take_keyframe_request() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    source.try_video(5, 5, picture(true, 40))?;
    source.try_video(6, 6, picture(false, 40))?;
    let mut numbers = Vec::new();
    while numbers.last() != Some(&6) {
        let packet = tokio::time::timeout(Duration::from_secs(2), session.recv_datagram()).await??;
        numbers.push(u32::from_le_bytes(packet[1..5].try_into()?));
    }
    assert_eq!(numbers, [0, 1, 5, 6]);
    Ok(())
}

#[tokio::test]
async fn pictures_larger_than_the_send_buffer_keep_their_repair_packets() -> Result<()> {
    // The queue at the bottleneck holds all of the pictures, so it drops nothing.
    let (_host, source, session) = attach(Some(20.0)).await?;
    let bytes = picture(true, 40_000);
    let expected = 3 * frame_datagrams_with_repair(0, 0, &bytes)?.count();
    for number in 0..3 {
        source.try_video(number, 0, bytes.clone())?;
    }
    for received in 0..expected {
        let packet = tokio::time::timeout(Duration::from_secs(2), session.recv_datagram()).await;
        packet.map_err(|_| format!("{received} of {expected} packets arrived"))??;
    }
    Ok(())
}

#[tokio::test]
async fn an_outage_costs_few_keyframes_and_ends_with_a_new_one() -> Result<()> {
    let outage = Arc::new(AtomicBool::new(false));
    let (_host, source, session) = attach_with_outage(Some(50.0), outage.clone()).await?;
    let epoch = Instant::now();
    let (keyframes, mut taken) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for number in 0..270 {
            let keyframe = source.take_keyframe_request();
            let size = if keyframe { 60_000 } else { 20_000 };
            if keyframe {
                let _ = keyframes.send(epoch.elapsed());
            }
            let _ = source.try_video(number, u64::from(number), picture(keyframe, size));
            std::thread::sleep(PICTURE_INTERVAL);
        }
    });
    // The sender must recover alone, because this receiver requests nothing.
    let mut first_after = None;
    let mut assembler = VideoFrameAssembler::waiting_for_keyframe();
    let receive = async {
        loop {
            let packet = session.recv_datagram().await?;
            assembler.insert_recovering(&packet)?;
            while let Some(frame) = assembler.take_next_recovering(is_keyframe) {
                let now = epoch.elapsed();
                if now > Duration::from_millis(2_100) && first_after.is_none() {
                    first_after = Some(now);
                }
            }
        }
    };
    let timeline = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        outage.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        outage.store(false, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        Result::Ok(())
    };
    tokio::select! {
        result = receive => result,
        result = timeline => result,
    }?;
    let mut requests = Vec::new();
    while let Ok(request) = taken.try_recv() {
        requests.push(request);
    }
    println!("keyframes {requests:?}, first picture after the outage {first_after:?}");
    let during = |at: &&Duration| (Duration::from_millis(500)..Duration::from_secs(2)).contains(*at);
    assert!(requests.iter().filter(during).count() <= 2, "{requests:?}");
    assert!(first_after.is_some(), "{requests:?}");
    Ok(())
}
