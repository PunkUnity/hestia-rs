use std::f32::consts::TAU;
use std::time::Duration;

use hestia_webtransport::encoded::encoded_channel;
use hestia_webtransport::media::{AudioPlayout, OPUS_DATAGRAM, OpusReorderBuffer, parse_opus_datagram};
use opus::{Application, Bitrate, MSDecoder, MSEncoder};
use tokio::time::{sleep, timeout};
use webtransport_control_spike::browser_auth_fixture::{receive, send};
use webtransport_control_spike::browser_media_fixture::AUDIO_END_TAG;

mod support;

use support::{Result, connect_local, submit_media};
use web_transport::Session;
const PACKETS: u32 = 20;
const RATE: u32 = 48_000;
const CHANNELS: usize = 2;

fn encode_tone(samples_per_channel: usize) -> Result<Vec<Vec<u8>>> {
    let mut encoder = MSEncoder::new(RATE, 1, 1, &[0, 1], Application::LowDelay)?;
    encoder.set_bitrate(Bitrate::Bits(96_000))?;
    encoder.set_vbr(false)?;
    let mut packets = Vec::new();
    for index in 0..PACKETS {
        let mut samples = vec![0.0; samples_per_channel * CHANNELS];
        for (frame, stereo) in samples.chunks_exact_mut(CHANNELS).enumerate() {
            let sample_number = index as usize * samples_per_channel + frame;
            stereo.fill(0.12 * (TAU * 440.0 * sample_number as f32 / RATE as f32).sin());
        }
        let mut compressed = vec![0; 1000];
        let length = encoder.encode_float(&samples, &mut compressed)?;
        compressed.truncate(length);
        packets.push(compressed);
    }
    Ok(packets)
}

async fn send_faults(
    session: web_transport::quinn::Session,
    mut packets: Vec<Vec<u8>>,
    packet_duration: Duration,
) -> Result<()> {
    let (source, sender) = encoded_channel();
    let produce = async move {
        let mut pacing = tokio::time::interval(packet_duration);
        for index in 0..PACKETS {
            pacing.tick().await;
            let sequence = match index {
                2 => 3,
                3 => 2,
                8 | 9 | 18 | 19 => continue,
                other => other,
            };
            let timestamp_us = u64::from(sequence) * packet_duration.as_micros() as u64;
            submit_media(
                &source,
                OPUS_DATAGRAM,
                sequence,
                timestamp_us,
                std::mem::take(&mut packets[sequence as usize]),
            )?;
        }
        Result::Ok(())
    };
    let transmit = async { Ok(sender.send(&session).await?) };
    tokio::try_join!(produce, transmit)?;
    let session = Session::from(session);
    let mut end = Vec::from(AUDIO_END_TAG.as_slice());
    end.extend_from_slice(&PACKETS.to_le_bytes());
    send(session.open_uni().await?, &end).await?;
    let _ = timeout(Duration::from_secs(1), session.closed()).await;
    Ok(())
}

async fn decode_audio(session: &Session, packet_duration: Duration, samples_per_channel: usize) -> Result<()> {
    let mut buffer = OpusReorderBuffer::default();
    let mut decoder = MSDecoder::new(RATE, 1, 1, &[0, 1])?;
    let mut decoded = vec![0.0; samples_per_channel * CHANNELS];
    let mut rendered = 0;
    let mut concealed = Vec::new();
    let mut reordered = 0;
    let end = async {
        let record = receive::<8>(session.accept_uni().await?).await?;
        assert!(record.starts_with(AUDIO_END_TAG));
        sleep(Duration::from_millis(60)).await;
        Result::Ok(u32::from_le_bytes(record[4..].try_into().unwrap()))
    };
    tokio::pin!(end);

    let mut finishing = true;
    while finishing {
        tokio::select! {
            biased;
            data = session.recv_datagram() => {
                let data = data?;
                let (sequence, timestamp_us, packet) = parse_opus_datagram(&data)?;
                reordered += usize::from(buffer.insert(sequence, timestamp_us, packet)?);
            }
            final_sequence = &mut end => {
                buffer.finish(final_sequence?)?;
                finishing = false;
            }
        }
        while let Some(interval) = buffer.take_next() {
            let (sequence, packet) = match interval {
                AudioPlayout::Opus {
                    sequence,
                    timestamp_us,
                    packet,
                } => {
                    assert_eq!(timestamp_us, u64::from(sequence) * packet_duration.as_micros() as u64);
                    (sequence, packet)
                }
                AudioPlayout::Gap { sequence } => {
                    concealed.push(sequence);
                    (sequence, Vec::new())
                }
            };
            assert_eq!(sequence as usize, rendered / samples_per_channel);
            assert_eq!(decoder.decode_float(&packet, &mut decoded, false)?, samples_per_channel);
            assert!(decoded.iter().all(|sample| sample.is_finite()));
            if packet.is_empty() {
                let mean_square = decoded.iter().map(|sample| sample * sample).sum::<f32>() / decoded.len() as f32;
                assert!(
                    mean_square > 1e-6,
                    "non-silent PLC expected at audio interval {sequence}"
                );
            }
            rendered += samples_per_channel;
        }
    }
    assert_eq!(concealed, [8, 9, 18, 19]);
    assert_eq!(rendered, PACKETS as usize * samples_per_channel);
    assert!(reordered >= 1);
    Ok(())
}

async fn verify_opus_loss(packet_ms: u64) -> Result<()> {
    let packet_duration = Duration::from_millis(packet_ms);
    let samples_per_channel = (u64::from(RATE) * packet_ms / 1000) as usize;
    timeout(Duration::from_secs(10), async {
        let packets = encode_tone(samples_per_channel)?;
        let (_client, session, task) =
            connect_local(move |session| async move { send_faults(session, packets, packet_duration).await }).await?;
        decode_audio(&session, packet_duration, samples_per_channel).await?;
        session.close(0, "test complete");
        task.await??;
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn native_opus_conceals_interior_and_tail_loss_over_webtransport() -> Result<()> {
    verify_opus_loss(20).await
}

#[tokio::test]
async fn native_opus_conceals_loss_at_hermes_stereo_packet_duration() -> Result<()> {
    verify_opus_loss(5).await
}
