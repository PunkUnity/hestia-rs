use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hestia_webtransport::abi::{VIDEO, VIDEO_DELTA, VIDEO_KEYFRAME};
use hestia_webtransport::encoded::encoded_channel;
use hestia_webtransport::media::{VIDEO_DATAGRAM, VideoFrameAssembler};
use webtransport_control_spike::browser_auth_fixture::{receive, send};
use webtransport_control_spike::browser_media_fixture::{FRAME_COUNT, read_ivf};

mod support;

use support::{Result, connect_local, submit_media};

fn decoded_hashes(input: Vec<u8>) -> Result<Vec<String>> {
    let mut ffmpeg = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "ivf",
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-f",
            "framemd5",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = ffmpeg.stdin.take().ok_or("missing FFmpeg input pipe")?;
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = ffmpeg.wait_with_output()?;
    writer.join().map_err(|_| "FFmpeg input writer panicked")??;
    if !output.status.success() {
        return Err(format!("FFmpeg decode failed: {}", output.status).into());
    }
    let report = String::from_utf8(output.stdout)?;
    report
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(|line| {
            let (_, hash) = line.rsplit_once(',').ok_or("missing FFmpeg frame hash")?;
            Ok(hash.trim().to_owned())
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires FFmpeg and HESTIA_WT_VIDEO_FIXTURE"]
async fn native_video_reassembles_and_decodes_the_browser_fixture() -> Result<()> {
    let source = std::env::var_os("HESTIA_WT_VIDEO_FIXTURE").ok_or("set HESTIA_WT_VIDEO_FIXTURE to a 120-frame IVF")?;
    let input = std::fs::read(source)?;
    let expected = decoded_hashes(input.clone())?;
    assert_eq!(expected.len(), FRAME_COUNT);

    let source_bytes = input.clone();
    let (_client, session, sender) = connect_local(move |session| async move {
        let source = read_ivf(&source_bytes)?;
        let (input, sender) = encoded_channel();
        let produce = async move {
            let mut previous_timestamp_us = 0;
            for (number, frame) in source.iter().enumerate() {
                // Replay the source intervals without bursting a backlog after a wakeup runs late.
                tokio::time::sleep(Duration::from_micros(frame.timestamp_us - previous_timestamp_us)).await;
                previous_timestamp_us = frame.timestamp_us;
                submit_media(
                    &input,
                    VIDEO_DATAGRAM,
                    number as u32,
                    frame.timestamp_us,
                    frame.data.to_vec(),
                )?;
            }
            Result::Ok(())
        };
        let transmit = async { Ok(sender.send(&session).await?) };
        tokio::try_join!(produce, transmit)?;
        let session = web_transport::Session::from(session);
        send(session.open_uni().await?, b"DONE").await?;
        let _ = tokio::time::timeout(Duration::from_secs(1), session.closed()).await;
        Ok(())
    })
    .await?;

    let started = Instant::now();
    let mut first = None;
    let mut received = 0;
    let mut reassembled = input[..32].to_vec();
    let mut assembler = VideoFrameAssembler::default();
    tokio::time::timeout(Duration::from_secs(8), async {
        while received < FRAME_COUNT {
            let datagram = session.recv_datagram().await?;
            assembler.insert(&datagram)?;
            while let Some(frame) = assembler.take_next() {
                assert_eq!(frame.number as usize, received);
                first.get_or_insert_with(|| started.elapsed());
                reassembled.extend_from_slice(&(frame.bytes.len() as u32).to_le_bytes());
                let ticks = (frame.timestamp_us * 60 + 500_000) / 1_000_000;
                reassembled.extend_from_slice(&ticks.to_le_bytes());
                reassembled.extend_from_slice(&frame.bytes);
                received += 1;
            }
        }
        Result::Ok(())
    })
    .await??;
    let transport = started.elapsed();
    let finished = tokio::time::timeout(Duration::from_secs(1), session.accept_uni()).await??;
    assert_eq!(receive::<4>(finished).await?, *b"DONE");
    session.close(0, "test complete");
    sender.await??;

    assert!(
        reassembled == input,
        "native reassembly changed the encoded frames or source timestamps"
    );
    let decode_started = Instant::now();
    let actual = decoded_hashes(reassembled)?;
    let decode_time = decode_started.elapsed();
    assert_eq!(actual, expected, "native decoded frames differ after WebTransport");
    println!(
        "{received} native decoded frames matched; first completed frame {:.1} ms, reception {:.1} ms, offline decode {:.1} ms",
        first.ok_or("no completed frames")?.as_secs_f64() * 1000.0,
        transport.as_secs_f64() * 1000.0,
        decode_time.as_secs_f64() * 1000.0,
    );
    Ok(())
}

#[tokio::test]
async fn pictures_marked_by_the_host_wait_for_a_keyframe_after_a_loss() -> Result<()> {
    // The sender cannot tell the pictures of this HEVC stream apart by itself.
    for (keyframe_kind, delta_kind, expected) in [
        (VIDEO, VIDEO, &[0, 1, 3, 4, 5, 6][..]),
        (VIDEO_KEYFRAME, VIDEO_DELTA, &[0, 1, 5, 6]),
    ] {
        let (_client, session, sender) = connect_local(move |session| async move {
            let (input, sender) = encoded_channel();
            let (key, delta) = ((keyframe_kind, 0x26), (delta_kind, 0x02));
            // The queue refused picture 2.
            for (number, (kind, slice)) in [(0, key), (1, delta), (3, delta), (4, delta), (5, key), (6, delta)] {
                submit_media(&input, kind, number, number.into(), vec![0, 0, 0, 1, slice, 1])?;
            }
            drop(input);
            sender.send(&session).await?;
            session.closed().await;
            Ok(())
        })
        .await?;
        let mut numbers = Vec::new();
        while numbers.last() != Some(&6) {
            let packet = tokio::time::timeout(Duration::from_secs(2), session.recv_datagram()).await??;
            numbers.push(u32::from_le_bytes(packet[1..5].try_into()?));
        }
        assert_eq!(numbers, expected);
        session.close(0, "test complete");
        sender.await??;
    }
    Ok(())
}
