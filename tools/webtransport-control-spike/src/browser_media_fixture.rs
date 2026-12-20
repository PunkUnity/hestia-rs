//! Sample parsing and pacing for the browser playback fixture.

pub const FRAME_COUNT: usize = 120;
pub const FPS: u32 = 60;
pub const START: &[u8; 6] = b"MEDIA\0";
pub const START_WITH_FEEDBACK: &[u8; 6] = b"MEDIA\x01";
pub const REQUEST_KEYFRAME: &[u8; 8] = b"KEYFRAME";

#[derive(Clone, Copy)]
pub enum FixtureCodec {
    Vp8,
    H264,
}

impl FixtureCodec {
    pub fn is_keyframe(self, data: &[u8]) -> bool {
        match self {
            Self::Vp8 => data.first().is_some_and(|byte| byte & 1 == 0),
            Self::H264 => annex_b_headers(data)
                .find_map(|(_, kind)| match kind {
                    1 => Some(false),
                    5 => Some(true),
                    _ => None,
                })
                .unwrap_or(false),
        }
    }
}

fn annex_b_headers(data: &[u8]) -> impl Iterator<Item = (usize, u8)> + '_ {
    data.windows(4).enumerate().filter_map(|(offset, bytes)| {
        if bytes[..3] != [0, 0, 1] {
            return None;
        }
        let start = offset - usize::from(offset > 0 && data[offset - 1] == 0);
        Some((start, bytes[3] & 0x1f))
    })
}

#[cfg(not(target_arch = "wasm32"))]
const DROPPED_KEYFRAME: usize = 30;

#[cfg(not(target_arch = "wasm32"))]
pub struct SampleFrame<'a> {
    pub timestamp_us: u64,
    pub data: &'a [u8],
}

#[cfg(not(target_arch = "wasm32"))]
pub fn read_ivf(mut file: &[u8]) -> std::io::Result<Vec<SampleFrame<'_>>> {
    use std::io::{Error, ErrorKind};

    let invalid = || Error::new(ErrorKind::InvalidData, "expected IVF with 120 VP8 frames at 60 fps");
    let Some((header, tail)) = file.split_at_checked(32) else {
        return Err(invalid());
    };
    if &header[..8] != b"DKIF\0\0\x20\0"
        || &header[8..12] != b"VP80"
        || u32::from_le_bytes(header[16..20].try_into().unwrap()) != FPS
        || u32::from_le_bytes(header[20..24].try_into().unwrap()) != 1
    {
        return Err(invalid());
    }
    file = tail;
    let mut frames: Vec<SampleFrame<'_>> = Vec::with_capacity(FRAME_COUNT);
    while !file.is_empty() && frames.len() < FRAME_COUNT {
        let (frame_header, rest) = file.split_at_checked(12).ok_or_else(invalid)?;
        let length = u32::from_le_bytes(frame_header[..4].try_into().unwrap()) as usize;
        let (frame, remaining) = rest.split_at_checked(length).ok_or_else(invalid)?;
        if frame.is_empty() || frame.len() > hestia_webtransport::media::MAX_FRAME_BYTES {
            return Err(invalid());
        }
        let ticks = u64::from_le_bytes(frame_header[4..12].try_into().unwrap());
        let timestamp_us = ticks.checked_mul(1_000_000).ok_or_else(invalid)? / u64::from(FPS);
        if timestamp_us > hestia_webtransport::media::MAX_MEDIA_TIMESTAMP_US
            || frames
                .last()
                .is_some_and(|previous| previous.timestamp_us >= timestamp_us)
        {
            return Err(invalid());
        }
        frames.push(SampleFrame {
            timestamp_us,
            data: frame,
        });
        file = remaining;
    }
    if frames.len() == FRAME_COUNT && file.is_empty() {
        Ok(frames)
    } else {
        Err(invalid())
    }
}

/// Read a constant-rate, low-delay Annex B fixture with one AUD per access unit.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_h264(file: &[u8]) -> std::io::Result<Vec<SampleFrame<'_>>> {
    use hestia_webtransport::media::MAX_FRAME_BYTES;
    use std::io::{Error, ErrorKind};

    let invalid = || {
        Error::new(
            ErrorKind::InvalidData,
            "expected 120 Annex B H.264 access units with AUDs",
        )
    };
    let mut offsets: Vec<_> = annex_b_headers(file)
        .filter_map(|(offset, kind)| (kind == 9).then_some(offset))
        .take(FRAME_COUNT + 1)
        .collect();
    if offsets.len() != FRAME_COUNT || offsets[0] != 0 {
        return Err(invalid());
    }
    offsets.push(file.len());
    let mut frames = Vec::with_capacity(FRAME_COUNT);
    for (index, bounds) in offsets.windows(2).enumerate() {
        let data = &file[bounds[0]..bounds[1]];
        if data.len() > MAX_FRAME_BYTES || !annex_b_headers(data).any(|(_, kind)| matches!(kind, 1 | 5)) {
            return Err(invalid());
        }
        frames.push(SampleFrame {
            timestamp_us: index as u64 * 1_000_000 / u64::from(FPS),
            data,
        });
    }
    if !FixtureCodec::H264.is_keyframe(frames[0].data) {
        return Err(invalid());
    }
    Ok(frames)
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn send_frames(
    session: &web_transport::Session,
    frames: &[SampleFrame<'_>],
    codec: FixtureCodec,
    started: tokio::time::Instant,
    drop_keyframe: bool,
    allow_feedback: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use hestia_webtransport::media::{MAX_DATAGRAM_BYTES, frame_datagrams};

    if session.max_datagram_size().await < MAX_DATAGRAM_BYTES {
        return Err("fixture requires 1100-byte WebTransport datagrams".into());
    }
    if drop_keyframe {
        let frame = &frames[DROPPED_KEYFRAME];
        if !codec.is_keyframe(frame.data)
            || frame_datagrams(DROPPED_KEYFRAME as u32, frame.timestamp_us, frame.data)?.count() < 2
        {
            return Err("recovery test requires a fragmented keyframe at index 30".into());
        }
    }
    let mut control = allow_feedback;
    let request = async {
        let stream = session.accept_uni().await?;
        let message = crate::browser_auth_fixture::receive::<{ REQUEST_KEYFRAME.len() }>(stream).await?;
        if &message != REQUEST_KEYFRAME {
            return Err("invalid media fixture feedback".into());
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    tokio::pin!(request);
    let mut started = started;
    let mut source_origin = 0;
    let mut index = 0;
    while let Some(frame) = frames.get(index) {
        let micros = frame.timestamp_us - source_origin;
        let next_send = tokio::time::sleep_until(started + std::time::Duration::from_micros(micros));
        tokio::select! {
            result = &mut request, if control => {
                result?;
                control = false;
                let after_loss = index.max(DROPPED_KEYFRAME + 1);
                index = frames.iter().enumerate().skip(after_loss)
                    .find(|(_, frame)| codec.is_keyframe(frame.data))
                    .map(|(number, _)| number)
                    .ok_or("no subsequent keyframe in the fixture")?;
                // The source is prerecorded. A live encoder would produce a
                // new keyframe at the current source timestamp.
                source_origin = frames[index].timestamp_us;
                started = tokio::time::Instant::now();
                continue;
            }
            _ = next_send => {}
        }
        let packets = frame_datagrams(index as u32, frame.timestamp_us, frame.data)?;
        let skip = usize::from(drop_keyframe && index == DROPPED_KEYFRAME);
        for packet in packets.skip(skip) {
            session.send_datagram(packet.into()).await?;
        }
        index += 1;
    }
    Ok(())
}

pub const AUDIO_PACKET_COUNT: usize = 100;
pub const AUDIO_END_TAG: &[u8; 4] = b"AEND";

#[cfg(not(target_arch = "wasm32"))]
pub fn read_opus_fixture(mut file: &[u8]) -> std::io::Result<Vec<&[u8]>> {
    use hestia_webtransport::media::MAX_OPUS_PACKET_BYTES;
    use std::io::{Error, ErrorKind};

    let invalid = || Error::new(ErrorKind::InvalidData, "expected 100 length-prefixed Opus packets");
    let mut packets = Vec::with_capacity(AUDIO_PACKET_COUNT);
    for _ in 0..AUDIO_PACKET_COUNT {
        let (header, rest) = file.split_at_checked(2).ok_or_else(invalid)?;
        let length = u16::from_le_bytes(header.try_into().unwrap()) as usize;
        let (packet, remaining) = rest.split_at_checked(length).ok_or_else(invalid)?;
        if packet.is_empty() || packet.len() > MAX_OPUS_PACKET_BYTES {
            return Err(invalid());
        }
        packets.push(packet);
        file = remaining;
    }
    if !file.is_empty() {
        return Err(invalid());
    }
    Ok(packets)
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn send_audio(
    session: &web_transport::Session,
    packets: &[&[u8]],
    started: tokio::time::Instant,
    offset_us: u64,
    packet_duration: std::time::Duration,
    inject_faults: bool,
    drop_tail: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut pacing = tokio::time::interval_at(started + std::time::Duration::from_micros(offset_us), packet_duration);
    pacing.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let packet_us = packet_duration.as_micros() as u64;
    for index in 0..packets.len() {
        pacing.tick().await;
        if drop_tail && index >= packets.len() - 2 {
            continue;
        }
        let sequence = match (inject_faults, index) {
            (true, 24) => 25,
            (true, 25) => 24,
            (true, 51 | 52) => continue,
            _ => index,
        };
        let timestamp_us = offset_us + sequence as u64 * packet_us;
        let datagram = hestia_webtransport::media::opus_datagram(sequence as u32, timestamp_us, packets[sequence])?;
        session.send_datagram(datagram.into()).await?;
    }
    let mut end = Vec::with_capacity(8);
    end.extend_from_slice(AUDIO_END_TAG);
    end.extend_from_slice(&(packets.len() as u32).to_le_bytes());
    crate::browser_auth_fixture::send(session.open_uni().await?, &end).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_fixture_preserves_access_units_and_idr_flags() {
        let idr = [0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x65, 0x80];
        let delta = [0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x41, 0x80];
        let mut file = idr.to_vec();
        for _ in 1..FRAME_COUNT {
            file.extend_from_slice(&delta);
        }
        let frames = read_h264(&file).unwrap();
        assert_eq!(frames.len(), FRAME_COUNT);
        assert_eq!(frames[0].data, idr);
        assert!(FixtureCodec::H264.is_keyframe(frames[0].data));
        assert_eq!(frames[1].data, delta);
        assert!(!FixtureCodec::H264.is_keyframe(frames[1].data));
        assert_eq!(frames[119].timestamp_us, 1_983_333);
        file.extend_from_slice(&delta);
        assert!(read_h264(&file).is_err());
    }

    #[test]
    fn h264_keyframes_require_an_idr_slice() {
        assert!(!FixtureCodec::H264.is_keyframe(&[0, 0, 0, 1, 0x67, 0x42]));
        assert!(!FixtureCodec::H264.is_keyframe(&[0, 0, 1, 0x41, 0x80]));
        assert!(FixtureCodec::H264.is_keyframe(&[0, 0, 1, 0x65, 0x80]));
    }
}
