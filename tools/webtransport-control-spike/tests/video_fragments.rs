use hestia_webtransport::media::{
    MAX_DATAGRAM_BYTES, MAX_FRAME_BYTES, VideoFrame, VideoFrameAssembler, frame_datagrams,
};

#[test]
fn reassembles_reordered_frames_and_ignores_duplicate_fragments() {
    let first = (0..5000).map(|index| (index % 251) as u8).collect::<Vec<_>>();
    let second = vec![3; 30];
    let packets = frame_datagrams(0, 0, &first).unwrap().collect::<Vec<_>>();
    assert!(packets.len() > 1);
    let mut receiver = VideoFrameAssembler::default();

    receiver
        .insert(&frame_datagrams(1, 17001, &second).unwrap().next().unwrap())
        .unwrap();
    assert!(receiver.take_next().is_none());
    for packet in packets.iter().rev().take(packets.len() - 1) {
        assert!(packet.len() <= MAX_DATAGRAM_BYTES);
        receiver.insert(packet).unwrap();
        receiver.insert(packet).unwrap();
    }
    assert!(receiver.take_next().is_none());
    receiver.insert(&packets[0]).unwrap();
    assert_eq!(
        receiver.take_next(),
        Some(VideoFrame {
            number: 0,
            timestamp_us: 0,
            bytes: first
        })
    );
    assert_eq!(
        receiver.take_next(),
        Some(VideoFrame {
            number: 1,
            timestamp_us: 17001,
            bytes: second
        })
    );
    receiver.insert(&packets[0]).unwrap();
    assert!(receiver.take_next().is_none());
}

#[test]
fn rejects_invalid_fragments_with_bounded_receive_state() {
    let mut receiver = VideoFrameAssembler::default();
    let packet = frame_datagrams(0, 0, &[1; 5000]).unwrap().next().unwrap();
    assert!(receiver.insert(&packet[..11]).is_err());
    assert!(receiver.insert(&packet[..100]).is_err());

    let mut oversized = packet.clone();
    oversized[9..13].copy_from_slice(&((MAX_FRAME_BYTES + 1) as u32).to_le_bytes());
    assert!(receiver.insert(&oversized).is_err());

    let too_far = frame_datagrams(4, 4_u64 * 17001, &[1]).unwrap().next().unwrap();
    assert!(receiver.insert(&too_far).is_err());

    receiver.insert(&packet).unwrap();
    let mut conflict = packet;
    *conflict.last_mut().unwrap() ^= 0xff;
    assert!(receiver.insert(&conflict).is_err());
    assert!(receiver.take_next().is_none());
}

#[test]
fn skips_an_incomplete_frame_and_resumes_only_at_a_complete_keyframe() {
    let is_keyframe = |frame: &[u8]| frame[0] == 0;
    let mut receiver = VideoFrameAssembler::default();
    let packets = frame_datagrams(0, 0, &[0; 5000])
        .unwrap()
        .collect::<Vec<_>>();
    for packet in packets.iter().skip(1) {
        receiver.insert_recovering(packet).unwrap();
    }
    for index in 1..8 {
        for packet in frame_datagrams(index, u64::from(index) * 17001, &[1; 40]).unwrap() {
            let new_gap = receiver.insert_recovering(&packet).unwrap();
            assert_eq!(new_gap, index == 4);
        }
        assert!(receiver.take_next_recovering(is_keyframe).is_none());
    }
    receiver.insert_recovering(&packets[0]).unwrap();
    assert!(receiver.take_next_recovering(is_keyframe).is_none());
    let packets = frame_datagrams(8, 8_u64 * 17001, &[0; 5000])
        .unwrap()
        .collect::<Vec<_>>();
    for packet in packets.iter().skip(1) {
        receiver.insert_recovering(packet).unwrap();
        assert!(receiver.take_next_recovering(is_keyframe).is_none());
    }
    receiver.insert_recovering(&packets[0]).unwrap();
    assert_eq!(
        receiver.take_next_recovering(is_keyframe),
        Some(VideoFrame {
            number: 8,
            timestamp_us: 8 * 17001,
            bytes: vec![0; 5000]
        })
    );
    for packet in frame_datagrams(9, 9_u64 * 17001, &[1; 40]).unwrap() {
        receiver.insert_recovering(&packet).unwrap();
    }
    assert_eq!(
        receiver.take_next_recovering(is_keyframe),
        Some(VideoFrame {
            number: 9,
            timestamp_us: 9 * 17001,
            bytes: vec![1; 40]
        })
    );
}

#[test]
fn opus_packets_and_video_fragments_have_distinct_wire_types() {
    use hestia_webtransport::media::{opus_datagram, parse_opus_datagram};

    let opus = vec![0xf8, 0xb4, 0xb0];
    let packet = opus_datagram(42, 840001, &opus).unwrap();
    assert_eq!(parse_opus_datagram(&packet).unwrap(), (42, 840001, opus.as_slice()));
    assert!(VideoFrameAssembler::default().insert(&packet).is_err());

    let video = frame_datagrams(0, 0, &[1; 30]).unwrap().next().unwrap();
    assert!(parse_opus_datagram(&video).is_err());
    assert!(opus_datagram(0, 0, &[]).is_err());
    assert!(opus_datagram(0, 0, &vec![0; MAX_DATAGRAM_BYTES]).is_err());
    assert!(parse_opus_datagram(&packet[..5]).is_err());
}

#[test]
fn opus_reordering_preserves_packet_sequence_and_bounds_missing_intervals() {
    use hestia_webtransport::media::{AudioPlayout, OpusReorderBuffer};

    let mut buffer = OpusReorderBuffer::default();
    assert!(!buffer.insert(1, 20_000, b"second").unwrap());
    assert!(buffer.take_next().is_none());
    assert!(buffer.insert(0, 0, b"first").unwrap());
    for (expected, payload) in [(0, b"first".as_slice()), (1, b"second".as_slice())] {
        let Some(AudioPlayout::Opus {
            sequence,
            timestamp_us,
            packet,
        }) = buffer.take_next()
        else {
            panic!("expected the reordered Opus packet");
        };
        assert_eq!(sequence, expected);
        assert_eq!(timestamp_us, u64::from(expected) * 20_000);
        assert_eq!(packet, payload);
    }

    buffer.insert(4, 4_u64 * 20_000, b"late in the window").unwrap();
    assert!(buffer.take_next().is_none());
    buffer.insert(5, 5_u64 * 20_000, b"past gap 2").unwrap();
    assert!(matches!(buffer.take_next(), Some(AudioPlayout::Gap { sequence: 2 })));
    assert!(buffer.take_next().is_none());
    buffer.insert(6, 6_u64 * 20_000, b"past gap 3").unwrap();
    assert!(matches!(buffer.take_next(), Some(AudioPlayout::Gap { sequence: 3 })));
    assert!(!buffer.insert(3, 3_u64 * 20_000, b"too late").unwrap());
    for expected in 4..=6 {
        assert!(matches!(buffer.take_next(), Some(AudioPlayout::Opus { sequence, .. }) if sequence == expected));
    }
    assert!(buffer.take_next().is_none());
    assert!(
        buffer
            .insert(15, 15_u64 * 20_000, b"outside the receive window")
            .is_err()
    );
}

#[test]
fn opus_end_only_releases_the_missing_tail_in_its_bounded_window() {
    use hestia_webtransport::media::{AudioPlayout, OpusReorderBuffer};

    let mut buffer = OpusReorderBuffer::default();
    buffer.insert(0, 0, b"encoded").unwrap();
    assert!(matches!(
        buffer.take_next(),
        Some(AudioPlayout::Opus { sequence: 0, .. })
    ));
    assert!(buffer.take_next().is_none());
    assert!(buffer.finish(10).is_err());
    buffer.finish(3).unwrap();
    assert!(buffer.finish(4).is_err());
    assert!(buffer.insert(3, 3_u64 * 20_000, b"beyond end").is_err());
    assert!(matches!(buffer.take_next(), Some(AudioPlayout::Gap { sequence: 1 })));
    assert!(matches!(buffer.take_next(), Some(AudioPlayout::Gap { sequence: 2 })));
    assert!(buffer.take_next().is_none());
}

#[test]
fn rejects_a_conflicting_media_timestamp() {
    use hestia_webtransport::media::MAX_MEDIA_TIMESTAMP_US;

    let bytes = [0; 4000];
    let first = frame_datagrams(0, 123, &bytes).unwrap().next().unwrap();
    let second = frame_datagrams(0, 456, &bytes).unwrap().nth(1).unwrap();
    let mut receiver = VideoFrameAssembler::default();
    receiver.insert(&first).unwrap();
    assert!(receiver.insert(&second).is_err());
    assert!(frame_datagrams(0, MAX_MEDIA_TIMESTAMP_US + 1, &bytes).is_err());

    let mut audio = hestia_webtransport::media::OpusReorderBuffer::default();
    audio.insert(0, 123, b"opus").unwrap();
    assert!(audio.insert(0, 124, b"opus").is_err());
}
