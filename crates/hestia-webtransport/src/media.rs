//! Bounded media datagrams for the WebTransport prototype.

use std::collections::BTreeMap;
use std::io::{Error, ErrorKind, Result};

pub const VIDEO_DATAGRAM: u8 = 1;
pub const OPUS_DATAGRAM: u8 = 2;
pub const VIDEO_REPAIR_DATAGRAM: u8 = 3;
const HEADER_BYTES: usize = 21;
const AUDIO_HEADER_BYTES: usize = 13;
pub const MAX_DATAGRAM_BYTES: usize = 1100;
pub const MAX_OPUS_PACKET_BYTES: usize = MAX_DATAGRAM_BYTES - AUDIO_HEADER_BYTES;
const FRAGMENT_BYTES: usize = MAX_DATAGRAM_BYTES - HEADER_BYTES;
const REPAIR_GROUP_FRAGMENTS: usize = 8;
const REPAIR_GROUP_BYTES: usize = REPAIR_GROUP_FRAGMENTS * FRAGMENT_BYTES;
pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
const FRAME_WINDOW: u32 = 4;
/// Session-relative microseconds fit exactly in the browser's number type.
pub const MAX_MEDIA_TIMESTAMP_US: u64 = (1 << 53) - 1;

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorKind::InvalidData, message)
}

/// Frames are numbered from zero in each session. Each datagram carries a
/// packet kind, little-endian frame number, byte offset, total frame size,
/// session-relative source timestamp in microseconds, and payload.
pub fn frame_datagrams(
    frame_number: u32,
    timestamp_us: u64,
    frame: &[u8],
) -> Result<impl Iterator<Item = Vec<u8>> + '_> {
    frame_packets(frame_number, timestamp_us, frame, false)
}

/// Add one XOR repair shard for each group of up to eight data fragments. The
/// groups are interleaved, with their repair shards last. A group with only one
/// fragment sends only the original fragment.
pub fn frame_datagrams_with_repair(
    frame_number: u32,
    timestamp_us: u64,
    frame: &[u8],
) -> Result<impl Iterator<Item = Vec<u8>> + '_> {
    frame_packets(frame_number, timestamp_us, frame, true)
}

pub(crate) fn frame_packets(
    frame_number: u32,
    timestamp_us: u64,
    frame: &[u8],
    repair: bool,
) -> Result<impl Iterator<Item = Vec<u8>> + '_> {
    let timestamp_us = check_timestamp(timestamp_us)?;
    if frame.is_empty() || frame.len() > MAX_FRAME_BYTES {
        return Err(invalid("invalid WebTransport video frame size"));
    }
    let packet = move |kind, offset: usize, payload: &[u8]| {
        let mut packet = Vec::with_capacity(HEADER_BYTES + payload.len());
        packet.push(kind);
        packet.extend_from_slice(&frame_number.to_le_bytes());
        packet.extend_from_slice(&(offset as u32).to_le_bytes());
        packet.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        packet.extend_from_slice(&timestamp_us.to_le_bytes());
        packet.extend_from_slice(payload);
        packet
    };
    // With repair, take one fragment from each group in turn, so that packets
    // lost together belong to different groups. Receivers accept any order.
    let fragments = frame.len().div_ceil(FRAGMENT_BYTES);
    let step = if repair { REPAIR_GROUP_FRAGMENTS } else { 1 };
    let data = (0..step)
        .flat_map(move |first| (first..fragments).step_by(step))
        .map(move |index| {
            let start = index * FRAGMENT_BYTES;
            let end = (start + FRAGMENT_BYTES).min(frame.len());
            packet(VIDEO_DATAGRAM, start, &frame[start..end])
        });
    let parity = frame
        .chunks(REPAIR_GROUP_BYTES)
        .enumerate()
        .filter(move |(_, group)| repair && group.len() > FRAGMENT_BYTES)
        .map(move |(index, group)| {
            let mut payload = [0; FRAGMENT_BYTES];
            for fragment in group.chunks(FRAGMENT_BYTES) {
                xor_fragment(&mut payload, fragment);
            }
            packet(VIDEO_REPAIR_DATAGRAM, index * REPAIR_GROUP_BYTES, &payload)
        });
    Ok(data.chain(parity))
}

fn xor_fragment(target: &mut [u8], source: &[u8]) {
    for (value, &byte) in target.iter_mut().zip(source) {
        *value ^= byte;
    }
}

struct PartialFrame {
    timestamp_us: u64,
    bytes: Vec<u8>,
    present: Vec<bool>,
    repair: BTreeMap<usize, Vec<u8>>,
    missing: usize,
}

impl PartialFrame {
    fn new(size: usize, timestamp_us: u64) -> Self {
        let fragments = size.div_ceil(FRAGMENT_BYTES);
        Self {
            timestamp_us,
            bytes: vec![0; size],
            present: vec![false; fragments],
            repair: BTreeMap::new(),
            missing: fragments,
        }
    }

    fn repair_group(&mut self, group: usize) -> bool {
        if !self.repair.contains_key(&group) {
            return false;
        }
        let first = group * REPAIR_GROUP_FRAGMENTS;
        let end = (first + REPAIR_GROUP_FRAGMENTS).min(self.present.len());
        let mut missing = (first..end).filter(|&index| !self.present[index]);
        let Some(index) = missing.next() else {
            self.repair.remove(&group);
            return false;
        };
        if missing.next().is_some() {
            return false;
        }
        let mut recovered = self.repair.remove(&group).unwrap();
        for present in first..end {
            if present != index {
                let start = present * FRAGMENT_BYTES;
                let end = (start + FRAGMENT_BYTES).min(self.bytes.len());
                xor_fragment(&mut recovered, &self.bytes[start..end]);
            }
        }
        let start = index * FRAGMENT_BYTES;
        let len = (self.bytes.len() - start).min(FRAGMENT_BYTES);
        if recovered[len..].iter().any(|&byte| byte != 0) {
            return false;
        }
        self.bytes[start..start + len].copy_from_slice(&recovered[..len]);
        self.present[index] = true;
        self.missing -= 1;
        true
    }
}

struct Fragment<'a> {
    repair: bool,
    frame_number: u32,
    timestamp_us: u64,
    offset: usize,
    total: usize,
    payload: &'a [u8],
}

impl<'a> Fragment<'a> {
    fn parse(packet: &'a [u8]) -> Result<Self> {
        let Some((header, payload)) = packet.split_at_checked(HEADER_BYTES) else {
            return Err(invalid("short WebTransport video header"));
        };
        let repair = match header[0] {
            VIDEO_DATAGRAM => false,
            VIDEO_REPAIR_DATAGRAM => true,
            _ => return Err(invalid("expected a WebTransport video datagram")),
        };
        let frame_number = u32::from_le_bytes(header[1..5].try_into().unwrap());
        let offset = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
        let total = u32::from_le_bytes(header[9..13].try_into().unwrap()) as usize;
        let timestamp_us = check_timestamp(u64::from_le_bytes(header[13..21].try_into().unwrap()))?;
        if total == 0 || total > MAX_FRAME_BYTES || offset >= total || offset % FRAGMENT_BYTES != 0 {
            return Err(invalid("invalid WebTransport video fragment offset or frame size"));
        }
        if repair {
            if offset % REPAIR_GROUP_BYTES != 0 || total - offset <= FRAGMENT_BYTES || payload.len() != FRAGMENT_BYTES {
                return Err(invalid("invalid WebTransport video repair shard"));
            }
        } else if payload.len() != (total - offset).min(FRAGMENT_BYTES) {
            return Err(invalid("invalid WebTransport video fragment size"));
        }
        Ok(Self {
            repair,
            frame_number,
            timestamp_us,
            offset,
            total,
            payload,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub number: u32,
    pub timestamp_us: u64,
    pub bytes: Vec<u8>,
}

/// Retains at most four frames. A receiver can require every frame or resume
/// at the next complete keyframe when media moves past the receive window.
#[derive(Default)]
pub struct VideoFrameAssembler {
    next: u64,
    partial: BTreeMap<u32, PartialFrame>,
    awaiting_keyframe: bool,
    repaired_fragments: u64,
    last_reordered: Option<u32>,
}

impl VideoFrameAssembler {
    /// Join a running stream and emit its first complete keyframe.
    pub fn waiting_for_keyframe() -> Self {
        Self {
            awaiting_keyframe: true,
            ..Self::default()
        }
    }

    pub fn needs_keyframe(&self) -> bool {
        self.awaiting_keyframe
    }

    /// The next picture, when a later one has begun to arrive before it is
    /// complete. It may be lost or only reordered.
    pub fn late_picture(&self) -> Option<u32> {
        let next = u32::try_from(self.next).ok()?;
        let later = *self.partial.last_key_value()?.0 > next;
        let complete = self.partial.get(&next).is_some_and(|frame| frame.missing == 0);
        (later && !complete && !self.awaiting_keyframe).then_some(next)
    }

    /// Every picture before this one was taken or won't play any more.
    pub fn next_picture(&self) -> u64 {
        self.next
    }

    /// The last late picture that was complete after all.
    pub fn last_reordered(&self) -> Option<u32> {
        self.last_reordered
    }

    pub fn repaired_fragments(&self) -> u64 {
        self.repaired_fragments
    }

    pub fn insert(&mut self, packet: &[u8]) -> Result<()> {
        let fragment = Fragment::parse(packet)?;
        let number = u64::from(fragment.frame_number);
        if number >= self.next + u64::from(FRAME_WINDOW) {
            return Err(invalid("WebTransport video fragment is outside the receive window"));
        }
        self.insert_fragment(fragment)
    }

    /// Return true when a gap begins so a sender can be asked for one keyframe.
    pub fn insert_recovering(&mut self, packet: &[u8]) -> Result<bool> {
        let fragment = Fragment::parse(packet)?;
        let number = u64::from(fragment.frame_number);
        let new_gap = number >= self.next + u64::from(FRAME_WINDOW) && !self.awaiting_keyframe;
        if number >= self.next + u64::from(FRAME_WINDOW) {
            self.next = number - u64::from(FRAME_WINDOW) + 1;
            self.partial.retain(|&frame, _| u64::from(frame) >= self.next);
            self.awaiting_keyframe = true;
        }
        self.insert_fragment(fragment)?;
        Ok(new_gap)
    }

    fn insert_fragment(&mut self, fragment: Fragment<'_>) -> Result<()> {
        let late = self.late_picture();
        let Fragment {
            repair,
            frame_number,
            timestamp_us,
            offset,
            total,
            payload,
        } = fragment;
        if u64::from(frame_number) < self.next {
            return Ok(());
        }

        let frame = self
            .partial
            .entry(frame_number)
            .or_insert_with(|| PartialFrame::new(total, timestamp_us));
        if frame.bytes.len() != total {
            return Err(invalid("conflicting WebTransport video frame sizes"));
        }
        if frame.timestamp_us != timestamp_us {
            return Err(invalid("conflicting WebTransport video timestamps"));
        }
        let group = offset / REPAIR_GROUP_BYTES;
        if repair {
            match frame.repair.entry(group) {
                std::collections::btree_map::Entry::Occupied(entry) if entry.get() != payload => {
                    return Err(invalid("conflicting WebTransport video repair shard"));
                }
                std::collections::btree_map::Entry::Occupied(_) => return Ok(()),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(payload.to_vec());
                }
            }
        } else {
            let fragment_index = offset / FRAGMENT_BYTES;
            let bytes = &mut frame.bytes[offset..offset + payload.len()];
            if frame.present[fragment_index] {
                return if bytes == payload {
                    Ok(())
                } else {
                    Err(invalid("conflicting WebTransport video fragment"))
                };
            }
            bytes.copy_from_slice(payload);
            frame.present[fragment_index] = true;
            frame.missing -= 1;
        }
        self.repaired_fragments += u64::from(frame.repair_group(group));
        if frame.missing == 0 && late == Some(frame_number) {
            self.last_reordered = late;
        }
        Ok(())
    }

    pub fn take_next_recovering(&mut self, is_keyframe: impl Fn(&[u8]) -> bool) -> Option<VideoFrame> {
        // A keyframe also needs none of the pictures missing before it.
        if self.awaiting_keyframe || self.late_picture().is_some() {
            let keyframe = self
                .partial
                .iter()
                .find(|(_, frame)| frame.missing == 0 && is_keyframe(&frame.bytes));
            if let Some((&keyframe, _)) = keyframe {
                self.next = u64::from(keyframe);
                self.partial.retain(|&frame, _| frame >= keyframe);
                self.awaiting_keyframe = false;
            }
        }
        if self.awaiting_keyframe { None } else { self.take_next() }
    }

    pub fn take_next(&mut self) -> Option<VideoFrame> {
        let next = u32::try_from(self.next).ok()?;
        let entry = self.partial.first_entry()?;
        if *entry.key() != next || entry.get().missing != 0 {
            return None;
        }
        self.next += 1;
        let frame = entry.remove();
        Some(VideoFrame {
            number: next,
            timestamp_us: frame.timestamp_us,
            bytes: frame.bytes,
        })
    }
}

/// Audio packets carry a kind byte, a little-endian sequence and source timestamp, and one Opus packet.
/// The session establishes the audio format and packet duration.
pub fn opus_datagram(sequence: u32, timestamp_us: u64, opus: &[u8]) -> Result<Vec<u8>> {
    let timestamp_us = check_timestamp(timestamp_us)?;
    if opus.is_empty() || opus.len() > MAX_OPUS_PACKET_BYTES {
        return Err(invalid("invalid WebTransport Opus packet size"));
    }
    let mut datagram = Vec::with_capacity(AUDIO_HEADER_BYTES + opus.len());
    datagram.push(OPUS_DATAGRAM);
    datagram.extend_from_slice(&sequence.to_le_bytes());
    datagram.extend_from_slice(&timestamp_us.to_le_bytes());
    datagram.extend_from_slice(opus);
    Ok(datagram)
}

pub fn parse_opus_datagram(datagram: &[u8]) -> Result<(u32, u64, &[u8])> {
    if !(AUDIO_HEADER_BYTES + 1..=MAX_DATAGRAM_BYTES).contains(&datagram.len()) || datagram[0] != OPUS_DATAGRAM {
        return Err(invalid("invalid WebTransport Opus datagram"));
    }
    let sequence = u32::from_le_bytes(datagram[1..5].try_into().unwrap());
    let timestamp_us = check_timestamp(u64::from_le_bytes(datagram[5..AUDIO_HEADER_BYTES].try_into().unwrap()))?;
    Ok((sequence, timestamp_us, &datagram[AUDIO_HEADER_BYTES..]))
}

const OPUS_REORDER_DISTANCE: u64 = 3;
const OPUS_RECEIVE_WINDOW: u64 = 8;

/// One interval of the audio clock. A gap advances that clock by exactly the
/// same packet duration as coded audio.
pub enum AudioPlayout {
    Opus {
        sequence: u32,
        timestamp_us: u64,
        packet: Vec<u8>,
    },
    Gap {
        sequence: u32,
    },
}

/// Bounded reorder buffer for the fixed-duration Opus prototype. Once the
/// highest observed sequence is three packet intervals ahead, a missing
/// interval is released as a gap. Call finish after the stream's tail deadline.
#[derive(Default)]
pub struct OpusReorderBuffer {
    next: u64,
    highest: Option<u32>,
    end: Option<u32>,
    packets: BTreeMap<u32, (u64, Vec<u8>)>,
    live: bool,
}

impl OpusReorderBuffer {
    /// Join live audio at its first packet. A jump beyond the receive window
    /// starts a new run at the received sequence and source timestamp.
    pub fn for_live_stream() -> Self {
        Self {
            live: true,
            ..Self::default()
        }
    }

    /// Insert one packet. Returns true if a previously unseen packet arrived
    /// behind a higher sequence number.
    pub fn insert(&mut self, sequence: u32, timestamp_us: u64, packet: &[u8]) -> Result<bool> {
        let timestamp_us = check_timestamp(timestamp_us)?;
        let number = u64::from(sequence);
        if number < self.next {
            return Ok(false);
        }
        if self.end.is_some_and(|end| sequence >= end) {
            return Err(invalid("Opus packet is after the stream end"));
        }
        let outside_window = number >= self.next + OPUS_RECEIVE_WINDOW;
        if outside_window && (!self.live || self.end.is_some()) {
            return Err(invalid("Opus packet is outside the receive window"));
        }
        if packet.is_empty() || packet.len() > MAX_OPUS_PACKET_BYTES {
            return Err(invalid("invalid WebTransport Opus packet size"));
        }
        if self.live && (self.highest.is_none() || outside_window) {
            self.next = number;
            self.highest = None;
            self.packets.clear();
        }
        if let Some(existing) = self.packets.get(&sequence) {
            if existing.0 != timestamp_us || existing.1 != packet {
                return Err(invalid("conflicting WebTransport Opus packet"));
            }
            return Ok(false);
        }

        let reordered = self.highest.is_some_and(|highest| sequence < highest);
        self.highest = self.highest.max(Some(sequence));
        self.packets.insert(sequence, (timestamp_us, packet.to_vec()));
        Ok(reordered)
    }

    /// After the tail deadline, release missing intervals through the sender's
    /// exclusive final sequence. Reject endpoints outside the current window.
    pub fn finish(&mut self, end: u32) -> Result<()> {
        let number = u64::from(end);
        if number < self.next
            || number > self.next + OPUS_RECEIVE_WINDOW
            || self.highest.is_some_and(|highest| highest >= end)
            || self.end.is_some_and(|previous| previous != end)
        {
            return Err(invalid("invalid WebTransport Opus stream end"));
        }
        self.end = Some(end);
        Ok(())
    }

    pub fn take_next(&mut self) -> Option<AudioPlayout> {
        let sequence = u32::try_from(self.next).ok()?;
        let interval = if let Some((timestamp_us, packet)) = self.packets.remove(&sequence) {
            AudioPlayout::Opus {
                sequence,
                timestamp_us,
                packet,
            }
        } else if self
            .highest
            .is_some_and(|highest| u64::from(highest) >= self.next + OPUS_REORDER_DISTANCE)
            || self.end.is_some_and(|end| sequence < end)
        {
            AudioPlayout::Gap { sequence }
        } else {
            return None;
        };
        self.next += 1;
        Some(interval)
    }
}

fn check_timestamp(timestamp_us: u64) -> Result<u64> {
    if timestamp_us > MAX_MEDIA_TIMESTAMP_US {
        Err(invalid("WebTransport media timestamp exceeds the supported range"))
    } else {
        Ok(timestamp_us)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_video_waits_for_a_complete_keyframe_even_at_a_small_offset() {
        let mut receiver = VideoFrameAssembler::waiting_for_keyframe();
        let is_keyframe = |bytes: &[u8]| bytes[0] == 5;
        // A missing sequence at join should not leave a small-offset
        // keyframe waiting behind the normal receive window.
        for packet in frame_datagrams(1, 16_667, &[1]).unwrap() {
            receiver.insert_recovering(&packet).unwrap();
        }
        assert!(receiver.take_next_recovering(is_keyframe).is_none());
        let frame = vec![5; 1800];
        {
            let mut fragments = frame_datagrams(2, 33_333, &frame).unwrap();
            receiver.insert_recovering(&fragments.next().unwrap()).unwrap();
            assert!(receiver.take_next_recovering(is_keyframe).is_none());
            receiver.insert_recovering(&fragments.next().unwrap()).unwrap();
        }
        assert_eq!(
            receiver.take_next_recovering(is_keyframe),
            Some(VideoFrame {
                number: 2,
                timestamp_us: 33_333,
                bytes: frame,
            })
        );
    }

    #[test]
    fn a_keyframe_plays_without_the_pictures_missing_before_it() {
        let mut receiver = VideoFrameAssembler::default();
        let mut arrive = |number, picture: &[u8]| {
            for packet in frame_datagrams(number, u64::from(number), picture).unwrap() {
                assert!(!receiver.insert_recovering(&packet).unwrap());
            }
            let played = std::iter::from_fn(|| receiver.take_next_recovering(|bytes| bytes[0] == 5));
            let played: Vec<_> = played.map(|frame| frame.number).collect();
            (played, receiver.late_picture())
        };
        assert_eq!(arrive(0, &[5]), (vec![0], None));
        // Picture 1 is late, then complete. Picture 3 is lost.
        assert_eq!(arrive(2, &[1]), (vec![], Some(1)));
        assert_eq!(arrive(1, &[1]), (vec![1, 2], None));
        assert_eq!(arrive(4, &[1]), (vec![], Some(3)));
        assert_eq!(arrive(5, &[5]), (vec![5], None));
        assert_eq!(arrive(3, &[1]), (vec![], None));
        assert_eq!(arrive(6, &[1]), (vec![6], None));
        assert_eq!(receiver.last_reordered(), Some(1));
    }

    #[test]
    fn video_repair_recovers_one_missing_fragment_per_group_including_the_tail() {
        let picture: Vec<u8> = (0..REPAIR_GROUP_BYTES + FRAGMENT_BYTES + 13)
            .map(|index| (index % 251) as u8)
            .collect();
        let packets: Vec<_> = frame_datagrams_with_repair(0, 123, &picture).unwrap().collect();
        let mut assembler = VideoFrameAssembler::default();
        let last_data = (0..packets.len())
            .filter(|&index| packets[index][0] == VIDEO_DATAGRAM)
            .max_by_key(|&index| Fragment::parse(&packets[index]).unwrap().offset)
            .unwrap();
        for (index, packet) in packets.iter().enumerate().rev() {
            if index != 0 && index != last_data {
                assembler.insert(packet).unwrap();
            }
        }
        assert_eq!(assembler.repaired_fragments(), 2);
        assert_eq!(
            assembler.take_next(),
            Some(VideoFrame {
                number: 0,
                timestamp_us: 123,
                bytes: picture
            })
        );
    }

    #[test]
    fn video_repair_recovers_packets_lost_in_a_row() {
        // A short last group can bring two packets of a group one closer.
        for (fragments, burst) in [(24, 3), (40, 5), (41, 5), (97, 12), (100, 12)] {
            let picture: Vec<u8> = (0..fragments * FRAGMENT_BYTES)
                .map(|index| (index % 251) as u8)
                .collect();
            let packets: Vec<_> = frame_datagrams_with_repair(0, 0, &picture).unwrap().collect();
            // A last fragment alone in its group has no repair shard.
            let alone = (fragments % REPAIR_GROUP_FRAGMENTS == 1).then_some((fragments - 1) * FRAGMENT_BYTES);
            for first in 0..=packets.len() - burst {
                let lost = first..first + burst;
                let mut assembler = VideoFrameAssembler::default();
                for (index, packet) in packets.iter().enumerate() {
                    let offset = Fragment::parse(packet).unwrap().offset;
                    if !lost.contains(&index) || alone == Some(offset) {
                        assembler.insert(packet).unwrap();
                    }
                }
                let received = assembler.take_next().map(|frame| frame.bytes);
                assert!(received.as_ref() == Some(&picture), "{fragments} fragments, {lost:?}");
            }
        }
    }

    #[test]
    fn video_repair_waits_for_original_data_when_two_fragments_in_a_group_are_missing() {
        let picture: Vec<u8> = (0..3 * FRAGMENT_BYTES).map(|index| (index % 251) as u8).collect();
        let packets: Vec<_> = frame_datagrams_with_repair(0, 0, &picture).unwrap().collect();
        let mut assembler = VideoFrameAssembler::default();
        for packet in packets.iter().skip(2) {
            assembler.insert(packet).unwrap();
        }
        assert!(assembler.take_next().is_none());
        assert_eq!(assembler.repaired_fragments(), 0);

        assembler.insert(&packets[0]).unwrap();
        assert_eq!(assembler.repaired_fragments(), 1);
        assert_eq!(assembler.take_next().unwrap().bytes, picture);
    }

    #[test]
    fn live_opus_anchors_at_join_and_reanchors_after_a_large_gap() {
        let mut receiver = OpusReorderBuffer::for_live_stream();
        assert!(!receiver.insert(500, 2_500_000, &[4]).unwrap());
        assert!(matches!(
            receiver.take_next(),
            Some(AudioPlayout::Opus {
                sequence: 500,
                timestamp_us: 2_500_000,
                ..
            })
        ));
        assert!(!receiver.insert(502, 2_510_000, &[6]).unwrap());
        assert!(receiver.take_next().is_none());
        assert!(receiver.insert(501, 2_505_000, &[5]).unwrap());
        for expected in [501, 502] {
            assert!(matches!(receiver.take_next(), Some(AudioPlayout::Opus { sequence, .. }) if sequence == expected));
        }

        receiver.insert(504, 2_520_000, &[8]).unwrap();
        assert!(receiver.insert(800, 4_000_000, &[]).is_err());
        assert!(receiver.insert(503, 2_515_000, &[7]).unwrap());
        for expected in [503, 504] {
            assert!(matches!(receiver.take_next(), Some(AudioPlayout::Opus { sequence, .. }) if sequence == expected));
        }
        receiver.insert(800, 4_000_000, &[9]).unwrap();
        assert!(matches!(
            receiver.take_next(),
            Some(AudioPlayout::Opus {
                sequence: 800,
                timestamp_us: 4_000_000,
                ..
            })
        ));
        assert!(receiver.take_next().is_none());
    }
}
