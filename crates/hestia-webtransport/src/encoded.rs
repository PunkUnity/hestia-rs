//! Handoff from a session's encoder threads to its WebTransport sender.

use std::future::{Future, poll_fn};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use web_transport::quinn::Session;

use crate::gamepad::{GamepadInput, GamepadOffer};
use crate::media::{
    MAX_DATAGRAM_BYTES, MAX_FRAME_BYTES, MAX_MEDIA_TIMESTAMP_US, MAX_OPUS_PACKET_BYTES, VIDEO_REPAIR_DATAGRAM,
    frame_packets, opus_datagram,
};

// Bound audio and video independently so a queue of large video frames
// cannot prevent the producer from handing off an audio packet.
pub(crate) const ACTIVE_AUTH_INTERVAL: Duration = Duration::from_millis(250);
const LIVE_VIDEO_MAX_AGE: Duration = Duration::from_millis(100);
const LIVE_OPUS_MAX_AGE: Duration = Duration::from_millis(60);

#[derive(Clone, Copy)]
pub(crate) struct DatagramDeadlines {
    video: Duration,
    opus: Duration,
}

pub(crate) const LIVE_DATAGRAM_DEADLINES: DatagramDeadlines = DatagramDeadlines {
    video: LIVE_VIDEO_MAX_AGE,
    opus: LIVE_OPUS_MAX_AGE,
};
const RELIABLE_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const SENDER_KEYFRAME_INTERVAL: Duration = Duration::from_millis(250);
const VIDEO_QUEUE_CAPACITY: usize = 4;
const AUDIO_QUEUE_CAPACITY: usize = 8;
const LIVE_VIDEO_DATAGRAM_BURST: usize = 8;

struct Packet {
    sequence: u32,
    timestamp_us: u64,
    payload: Box<dyn AsRef<[u8]> + Send>,
    queued_at: Instant,
}

/// Timing samples cover complete units handed to the media transport. A snapshot taken
/// during a send can include queued units that have yet to finish.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct TrackSenderStats {
    pub queued: u64,
    pub rejected_full: u64,
    pub submitted: u64,
    pub waited_datagrams: u64,
    pub queue_total_us: u64,
    pub queue_max_us: u64,
    pub submission_total_us: u64,
    pub submission_max_us: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct MediaSenderStats {
    pub video: TrackSenderStats,
    pub opus: TrackSenderStats,
}

#[derive(Default)]
struct TrackCounters {
    queued: AtomicU64,
    rejected_full: AtomicU64,
    submitted: AtomicU64,
    waited_datagrams: AtomicU64,
    queue_total_us: AtomicU64,
    queue_max_us: AtomicU64,
    submission_total_us: AtomicU64,
    submission_max_us: AtomicU64,
}

impl TrackCounters {
    fn record_submission(&self, queue: Duration, submission: Duration) {
        let queue_us = queue.as_micros().try_into().unwrap_or(u64::MAX);
        let submission_us = submission.as_micros().try_into().unwrap_or(u64::MAX);
        self.queue_total_us.fetch_add(queue_us, Ordering::Relaxed);
        self.queue_max_us.fetch_max(queue_us, Ordering::Relaxed);
        self.submission_total_us.fetch_add(submission_us, Ordering::Relaxed);
        self.submission_max_us.fetch_max(submission_us, Ordering::Relaxed);
        self.submitted.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> TrackSenderStats {
        TrackSenderStats {
            queued: self.queued.load(Ordering::Relaxed),
            rejected_full: self.rejected_full.load(Ordering::Relaxed),
            submitted: self.submitted.load(Ordering::Relaxed),
            waited_datagrams: self.waited_datagrams.load(Ordering::Relaxed),
            queue_total_us: self.queue_total_us.load(Ordering::Relaxed),
            queue_max_us: self.queue_max_us.load(Ordering::Relaxed),
            submission_total_us: self.submission_total_us.load(Ordering::Relaxed),
            submission_max_us: self.submission_max_us.load(Ordering::Relaxed),
        }
    }
}

#[derive(Default)]
struct MediaCounters {
    expired_video_units: AtomicU64,
    expired_opus_units: AtomicU64,
    video: TrackCounters,
    opus: TrackCounters,
}

/// A producer can decide how to recover from a full queue without waiting on
/// the network. Sequence numbering stays with each media producer.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum EnqueueError {
    #[error("encoded media packet is invalid")]
    Invalid,
    #[error("encoded media queue is full")]
    Full,
    #[error("encoded media receiver is closed")]
    Closed,
}

#[derive(Clone)]
pub struct EncodedSource {
    video: mpsc::Sender<Packet>,
    opus: mpsc::Sender<Packet>,
    keyframe_requested: Arc<AtomicBool>,
    gamepad: GamepadOffer,
    counters: Arc<MediaCounters>,
}

pub struct EncodedSender {
    video: mpsc::Receiver<Packet>,
    opus: mpsc::Receiver<Packet>,
    keyframe_requested: Arc<AtomicBool>,
    gamepad: GamepadOffer,
    counters: Arc<MediaCounters>,
}

pub fn encoded_channel() -> (EncodedSource, EncodedSender) {
    let (video, video_rx) = mpsc::channel(VIDEO_QUEUE_CAPACITY);
    let (opus, opus_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
    let keyframe_requested = Arc::new(AtomicBool::new(false));
    let counters = Arc::new(MediaCounters::default());
    let gamepad = GamepadOffer::default();
    (
        EncodedSource {
            video,
            opus,
            keyframe_requested: keyframe_requested.clone(),
            gamepad: gamepad.clone(),
            counters: counters.clone(),
        },
        EncodedSender {
            video: video_rx,
            opus: opus_rx,
            keyframe_requested,
            gamepad,
            counters,
        },
    )
}

#[derive(Clone, Copy)]
pub(crate) enum Track {
    Video,
    Opus,
}

impl EncodedSource {
    /// Opt this launch into one gamepad stream. The host owns the consumer
    /// and decides whether to apply each state through its input routing.
    pub fn enable_gamepad(&self) -> Option<GamepadInput> {
        GamepadInput::open(&self.gamepad)
    }

    /// Read per-track sender counters. Fields can advance independently
    /// while the encoder and network threads are active.
    pub fn sender_stats(&self) -> MediaSenderStats {
        MediaSenderStats {
            video: self.counters.video.snapshot(),
            opus: self.counters.opus.snapshot(),
        }
    }

    /// Count accepted video units abandoned at their queue deadline.
    pub fn expired_video_units(&self) -> u64 {
        self.counters.expired_video_units.load(Ordering::Relaxed)
    }

    /// Count live Opus packets abandoned before admission to the transport.
    pub fn expired_opus_units(&self) -> u64 {
        self.counters.expired_opus_units.load(Ordering::Relaxed)
    }

    /// Consume the pending request once on the encoder side.
    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe_requested.load(Ordering::Relaxed)
            && !self.video.is_closed()
            && self.keyframe_requested.swap(false, Ordering::Relaxed)
    }

    /// Transfer ownership of a video access unit. The payload is dropped on
    /// failure or after sending, and is never copied into the queue.
    pub fn try_video(
        &self,
        sequence: u32,
        timestamp_us: u64,
        payload: impl AsRef<[u8]> + Send + 'static,
    ) -> Result<(), EnqueueError> {
        self.try_enqueue(Track::Video, sequence, timestamp_us, payload.as_ref().len(), || payload)
    }

    /// Transfer ownership of an Opus packet under the same rules as video.
    pub fn try_opus(
        &self,
        sequence: u32,
        timestamp_us: u64,
        payload: impl AsRef<[u8]> + Send + 'static,
    ) -> Result<(), EnqueueError> {
        self.try_enqueue(Track::Opus, sequence, timestamp_us, payload.as_ref().len(), || payload)
    }

    /// Take ownership only after the queue reserves a slot. A foreign
    /// producer retains ownership when admission fails.
    pub(crate) fn try_enqueue<P: AsRef<[u8]> + Send + 'static>(
        &self,
        track: Track,
        sequence: u32,
        timestamp_us: u64,
        size: usize,
        payload: impl FnOnce() -> P,
    ) -> Result<(), EnqueueError> {
        let (queue, maximum_bytes, counters) = match track {
            Track::Video => (&self.video, MAX_FRAME_BYTES, &self.counters.video),
            Track::Opus => (&self.opus, MAX_OPUS_PACKET_BYTES, &self.counters.opus),
        };
        if timestamp_us > MAX_MEDIA_TIMESTAMP_US || !(1..=maximum_bytes).contains(&size) {
            return Err(EnqueueError::Invalid);
        }
        let permit = queue.try_reserve().map_err(|error| match error {
            mpsc::error::TrySendError::Full(()) => {
                counters.rejected_full.fetch_add(1, Ordering::Relaxed);
                EnqueueError::Full
            }
            mpsc::error::TrySendError::Closed(()) => EnqueueError::Closed,
        })?;
        let payload = Box::new(payload());
        counters.queued.fetch_add(1, Ordering::Relaxed);
        permit.send(Packet {
            sequence,
            timestamp_us,
            payload,
            queued_at: Instant::now(),
        });
        Ok(())
    }
}

#[derive(Default)]
struct VideoRecovery {
    next_sequence: Option<u32>,
    last_request: Option<Instant>,
    // A loss during the cooldown is retried when video continues.
    pending: bool,
}

impl VideoRecovery {
    fn observe(&mut self, sequence: u32, now: Instant, requested: &AtomicBool) {
        self.pending |= self
            .next_sequence
            .replace(sequence.wrapping_add(1))
            .is_some_and(|next| next != sequence);
        self.request_if_due(now, requested);
    }

    fn note_loss(&mut self, now: Instant, requested: &AtomicBool) {
        self.pending = true;
        self.request_if_due(now, requested);
    }

    fn request_if_due(&mut self, now: Instant, requested: &AtomicBool) {
        if self.pending
            && self
                .last_request
                .is_none_or(|last| now.duration_since(last) >= SENDER_KEYFRAME_INTERVAL)
        {
            self.pending = false;
            self.last_request = Some(now);
            requested.store(true, Ordering::Relaxed);
        }
    }
}

/// The ordered byte stream used for one reliable media track.
pub trait ReliableMediaStream {
    fn write_all(&mut self, bytes: &[u8]) -> impl Future<Output = io::Result<()>> + Send;
}

impl EncodedSender {
    /// Drain the existing bounded queues to separate ordered media streams.
    ///
    /// Video records that expire before writing are discarded. A write failure
    /// ends both tracks because an interrupted record may be incomplete. The
    /// caller closes the streams or session on error.
    pub async fn send_reliable(
        mut self,
        video: &mut impl ReliableMediaStream,
        opus: &mut impl ReliableMediaStream,
        allowed: impl Fn() -> bool + Sync,
    ) -> io::Result<MediaSenderStats> {
        if !allowed() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "media authorization ended",
            ));
        }
        self.keyframe_requested.store(true, Ordering::Relaxed);
        let check_policy = async {
            let mut checks = tokio::time::interval(ACTIVE_AUTH_INTERVAL);
            loop {
                checks.tick().await;
                if !allowed() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "media authorization ended",
                    ));
                }
            }
        };
        let tracks = async {
            tokio::try_join!(
                send_reliable_track(
                    &mut self.video,
                    video,
                    Track::Video,
                    &self.counters,
                    &self.keyframe_requested,
                    &allowed,
                ),
                send_reliable_track(
                    &mut self.opus,
                    opus,
                    Track::Opus,
                    &self.counters,
                    &self.keyframe_requested,
                    &allowed,
                ),
            )
            .map(|_| ())
        };
        tokio::select! {
            biased;
            result = check_policy => result,
            result = tracks => result,
        }?;
        Ok(MediaSenderStats {
            video: self.counters.video.snapshot(),
            opus: self.counters.opus.snapshot(),
        })
    }

    pub(crate) fn gamepad_offer(&self) -> GamepadOffer {
        self.gamepad.clone()
    }

    pub(crate) fn keyframe_request_flag(&self) -> Arc<AtomicBool> {
        self.keyframe_requested.clone()
    }

    /// Drain both tracks on the established session. Closing the producer
    /// drains its accepted packets. A send failure drops both queues.
    pub async fn send(self, session: &Session) -> crate::Result<()> {
        self.send_checked(session, false, None, || true).await
    }

    pub(crate) async fn send_checked(
        mut self,
        session: &Session,
        repair: bool,
        deadlines: Option<DatagramDeadlines>,
        allowed: impl Fn() -> bool,
    ) -> crate::Result<()> {
        if session.max_datagram_size() < MAX_DATAGRAM_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "encoded sender requires 1100-byte datagrams",
            )
            .into());
        }
        let video = async {
            let mut recovery = VideoRecovery::default();
            while let Some(packet) = self.video.recv().await {
                let start = Instant::now();
                // The encoder owns the sequence. A skipped number can mean its
                // queue rejected a frame before the datagram sender saw it.
                recovery.observe(packet.sequence, start, &self.keyframe_requested);
                let queued_at = packet.queued_at;
                let deadline = deadlines.map(|limits| queued_at + limits.video);
                let allowed = &allowed;
                let counters = &self.counters.video;
                let submit = async move {
                    let fragments = frame_packets(
                        packet.sequence,
                        packet.timestamp_us,
                        packet.payload.as_ref().as_ref(),
                        repair,
                    )?;
                    send_video_datagrams(fragments, deadline, |fragment, best_effort| {
                        send_checked_datagram(session, fragment, best_effort, allowed, counters)
                    })
                    .await
                };
                if submit_before_deadline(deadline, submit).await? == Some(true) {
                    self.counters
                        .video
                        .record_submission(start - queued_at, start.elapsed());
                    continue;
                }

                self.counters.expired_video_units.fetch_add(1, Ordering::Relaxed);
                recovery.note_loss(Instant::now(), &self.keyframe_requested);
            }
            crate::Result::Ok(())
        };
        let opus = async {
            while let Some(packet) = self.opus.recv().await {
                let start = Instant::now();
                let datagram = opus_datagram(packet.sequence, packet.timestamp_us, packet.payload.as_ref().as_ref())?;
                let deadline = deadlines.map(|limits| packet.queued_at + limits.opus);
                let sent = send_checked_datagram(session, datagram, false, &allowed, &self.counters.opus);
                if submit_before_deadline(deadline, sent).await?.is_some() {
                    self.counters
                        .opus
                        .record_submission(start - packet.queued_at, start.elapsed());
                } else {
                    self.counters.expired_opus_units.fetch_add(1, Ordering::Relaxed);
                }
            }
            crate::Result::Ok(())
        };
        tokio::select! {
            biased;
            result = async { tokio::try_join!(video, opus).map(|_| ()) } => result,
            error = session.closed() => Err(web_transport::Error::from(error).into()),
        }
    }
}

async fn send_reliable_track(
    queue: &mut mpsc::Receiver<Packet>,
    stream: &mut impl ReliableMediaStream,
    track: Track,
    counters: &MediaCounters,
    keyframe_requested: &AtomicBool,
    allowed: &(impl Fn() -> bool + Sync),
) -> io::Result<()> {
    let (tag, counters_track) = match track {
        Track::Video => (b'V', &counters.video),
        Track::Opus => (b'A', &counters.opus),
    };
    let mut recovery = VideoRecovery::default();
    tokio::time::timeout(RELIABLE_WRITE_TIMEOUT, stream.write_all(&[tag])).await??;

    while let Some(packet) = queue.recv().await {
        let started = Instant::now();
        let age = started - packet.queued_at;
        if matches!(track, Track::Video) {
            recovery.observe(packet.sequence, started, keyframe_requested);
            if age >= LIVE_VIDEO_MAX_AGE {
                counters.expired_video_units.fetch_add(1, Ordering::Relaxed);
                recovery.note_loss(started, keyframe_requested);
                continue;
            }
        }
        if !allowed() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "media authorization ended",
            ));
        }

        // One complete access unit per record. All integers are big-endian.
        let payload = packet.payload.as_ref().as_ref();
        let size = u32::try_from(payload.len()).map_err(io::Error::other)?;
        let mut header = [0u8; 16];
        header[..4].copy_from_slice(&size.to_be_bytes());
        header[4..8].copy_from_slice(&packet.sequence.to_be_bytes());
        header[8..].copy_from_slice(&packet.timestamp_us.to_be_bytes());
        tokio::time::timeout(RELIABLE_WRITE_TIMEOUT, async {
            match track {
                Track::Video => {
                    stream.write_all(&header).await?;
                    stream.write_all(payload).await
                }
                Track::Opus => {
                    // Keep the header and the small Opus payload in one QMux
                    // write. Copying a large video access unit would be costly.
                    let mut record = [0; 16 + MAX_OPUS_PACKET_BYTES];
                    let record = &mut record[..header.len() + payload.len()];
                    let (record_header, record_payload) = record.split_at_mut(header.len());
                    record_header.copy_from_slice(&header);
                    record_payload.copy_from_slice(payload);
                    stream.write_all(record).await
                }
            }
        })
        .await??;
        counters_track.record_submission(age, started.elapsed());
    }
    Ok(())
}

async fn send_video_datagrams<F: Future<Output = crate::Result<()>>>(
    fragments: impl Iterator<Item = Vec<u8>>,
    deadline: Option<Instant>,
    mut send: impl FnMut(Vec<u8>, bool) -> F,
) -> crate::Result<bool> {
    for (index, fragment) in fragments.enumerate() {
        if deadline.is_some() && index != 0 && index.is_multiple_of(LIVE_VIDEO_DATAGRAM_BURST) {
            // A ready QUIC send can otherwise fill its queue in one poll.
            // Yield to the Opus future before submitting the next video burst.
            tokio::task::yield_now().await;
        }
        let best_effort = fragment[0] == VIDEO_REPAIR_DATAGRAM;
        if deadline.is_some_and(|expire| Instant::now() >= expire) {
            if best_effort {
                continue;
            }
            return Ok(false);
        }
        send(fragment, best_effort).await?;
    }
    Ok(true)
}

async fn submit_before_deadline<T>(
    deadline: Option<Instant>,
    submit: impl Future<Output = crate::Result<T>>,
) -> crate::Result<Option<T>> {
    let Some(deadline) = deadline else {
        return submit.await.map(Some);
    };
    if Instant::now() >= deadline {
        return Ok(None);
    }
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline.into()) => Ok(None),
        result = submit => result.map(Some),
    }
}

async fn send_checked_datagram(
    session: &Session,
    data: Vec<u8>,
    best_effort: bool,
    allowed: &impl Fn() -> bool,
    counters: &TrackCounters,
) -> crate::Result<()> {
    let send = session.send_datagram_wait(data.into());
    tokio::pin!(send);
    let mut waited = false;
    // Recheck after backpressure wakes the sender as well as before its first poll.
    poll_fn(|cx| {
        if !allowed() {
            return Poll::Ready(Err(io::Error::from(io::ErrorKind::PermissionDenied).into()));
        }
        let result = send.as_mut().poll(cx);
        if result.is_pending() && best_effort {
            return Poll::Ready(Ok(()));
        }
        if result.is_pending() && !waited {
            counters.waited_datagrams.fetch_add(1, Ordering::Relaxed);
            waited = true;
        }
        result.map(|result| result.map_err(|error| web_transport::Error::from(error).into()))
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn datagram_deadline_skips_expired_work_and_cancels_a_blocked_send() {
        let expired = Some(Instant::now() - Duration::from_millis(1));
        let never_send = async { panic!("an expired datagram must not be submitted") };
        assert_eq!(submit_before_deadline::<()>(expired, never_send).await.unwrap(), None);

        let deadline = Some(Instant::now() + LIVE_OPUS_MAX_AGE);
        let blocked = std::future::pending::<crate::Result<()>>();
        assert_eq!(submit_before_deadline(deadline, blocked).await.unwrap(), None);
        let next_deadline = Some(Instant::now() + Duration::from_secs(1));
        assert_eq!(
            submit_before_deadline(next_deadline, async { Ok(42) }).await.unwrap(),
            Some(42)
        );
    }

    #[tokio::test]
    async fn live_video_gives_opus_a_turn_during_an_immediately_ready_burst() {
        let submitted = std::cell::Cell::new(0);
        let total = 3 * LIVE_VIDEO_DATAGRAM_BURST;
        let fragments = std::iter::repeat_with(|| vec![crate::media::VIDEO_DATAGRAM]).take(total);
        let deadline = Some(Instant::now() + Duration::from_secs(1));
        let video = send_video_datagrams(fragments, deadline, |_, _| {
            submitted.set(submitted.get() + 1);
            std::future::ready(Ok(()))
        });
        let opus = async { submitted.get() };
        let (completed, video_before_opus) = tokio::join!(biased; video, opus);
        assert!(completed.unwrap());
        assert_eq!(video_before_opus, LIVE_VIDEO_DATAGRAM_BURST);
        assert_eq!(submitted.get(), total);
    }

    #[test]
    fn video_recovery_detects_gaps_without_treating_wrap_as_loss() {
        let mut recovery = VideoRecovery::default();
        let requested = AtomicBool::new(false);
        let now = Instant::now();

        recovery.observe(u32::MAX, now, &requested);
        recovery.observe(0, now, &requested);
        assert!(!requested.load(Ordering::Relaxed));

        recovery.observe(2, now, &requested);
        assert!(requested.swap(false, Ordering::Relaxed));

        let soon = now + Duration::from_millis(100);
        recovery.observe(4, soon, &requested);
        recovery.note_loss(soon, &requested);
        assert!(!requested.load(Ordering::Relaxed));

        recovery.observe(6, now + SENDER_KEYFRAME_INTERVAL, &requested);
        assert!(requested.load(Ordering::Relaxed));
    }

    #[test]
    fn video_recovery_requests_one_deferred_keyframe_after_the_cooldown() {
        let mut recovery = VideoRecovery::default();
        let requested = AtomicBool::new(false);
        let now = Instant::now();

        recovery.observe(10, now, &requested);
        recovery.observe(12, now, &requested);
        assert!(requested.swap(false, Ordering::Relaxed));

        let during_cooldown = now + Duration::from_millis(100);
        recovery.observe(14, during_cooldown, &requested);
        recovery.note_loss(during_cooldown, &requested);
        recovery.observe(15, during_cooldown, &requested);
        assert!(!requested.load(Ordering::Relaxed));

        let after_cooldown = now + SENDER_KEYFRAME_INTERVAL;
        recovery.observe(16, after_cooldown, &requested);
        assert!(requested.swap(false, Ordering::Relaxed));
        recovery.observe(17, after_cooldown + SENDER_KEYFRAME_INTERVAL, &requested);
        assert!(!requested.load(Ordering::Relaxed));
    }

    struct TrackedPayload {
        bytes: Vec<u8>,
        drops: Arc<AtomicUsize>,
    }

    impl AsRef<[u8]> for TrackedPayload {
        fn as_ref(&self) -> &[u8] {
            &self.bytes
        }
    }

    impl Drop for TrackedPayload {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[derive(Default)]
    struct TestStream {
        bytes: Vec<u8>,
        writes: Vec<usize>,
        stall_payload: bool,
    }

    impl ReliableMediaStream for TestStream {
        async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
            if self.stall_payload && self.bytes.len() == 17 {
                std::future::pending::<()>().await;
            }
            self.bytes.extend_from_slice(bytes);
            self.writes.push(bytes.len());
            Ok(())
        }
    }

    #[tokio::test]
    async fn reliable_tracks_preserve_sequences_timestamps_and_payloads() {
        let (source, sender) = encoded_channel();
        assert_eq!(source.try_video(17, 37_001, vec![1, 2, 3]), Ok(()));
        assert_eq!(source.try_opus(25, 53_007, vec![4, 5]), Ok(()));
        drop(source);

        let mut video = TestStream::default();
        let mut opus = TestStream::default();
        let counters = sender.send_reliable(&mut video, &mut opus, || true).await.unwrap();
        assert_eq!(
            video.bytes,
            [
                b"V".as_slice(),
                &3u32.to_be_bytes(),
                &17u32.to_be_bytes(),
                &37_001u64.to_be_bytes(),
                &[1, 2, 3]
            ]
            .concat()
        );
        assert_eq!(
            opus.bytes,
            [
                b"A".as_slice(),
                &2u32.to_be_bytes(),
                &25u32.to_be_bytes(),
                &53_007u64.to_be_bytes(),
                &[4, 5]
            ]
            .concat()
        );
        assert_eq!(video.writes, [1, 16, 3]);
        assert_eq!(opus.writes, [1, 18]);
        assert_eq!(counters.video.submitted, 1);
        assert_eq!(counters.opus.submitted, 1);
    }

    #[tokio::test]
    async fn reliable_video_drops_an_expired_packet_before_writing_its_header() {
        let (source, mut sender) = encoded_channel();
        source.try_video(0, 0, vec![1, 2, 3]).unwrap();
        let mut queued = sender.video.try_recv().unwrap();
        queued.queued_at -= LIVE_VIDEO_MAX_AGE;
        source.video.try_send(queued).ok().unwrap();
        let counters = source.counters.clone();
        drop(source);

        let mut video = TestStream::default();
        let mut opus = TestStream::default();
        let sent = sender.send_reliable(&mut video, &mut opus, || true).await.unwrap();
        assert_eq!(video.bytes, b"V");
        assert_eq!(sent.video.submitted, 0);
        assert_eq!(counters.expired_video_units.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn reliable_write_deadline_aborts_after_a_partial_record() {
        let (source, sender) = encoded_channel();
        source.try_video(0, 0, vec![1, 2, 3]).unwrap();
        drop(source);

        let mut video = TestStream {
            stall_payload: true,
            ..TestStream::default()
        };
        let mut opus = TestStream::default();
        let error = sender.send_reliable(&mut video, &mut opus, || true).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(video.bytes.len(), 17);
    }

    #[test]
    fn full_video_queue_keeps_audio_admission_and_does_not_copy() {
        let (source, mut sender) = encoded_channel();
        let drops = Arc::new(AtomicUsize::new(0));
        let payload = || TrackedPayload {
            bytes: vec![40, 50, 60],
            drops: drops.clone(),
        };
        let first = payload();
        let first_address = first.bytes.as_ptr();
        assert_eq!(source.try_video(0, 0, first), Ok(()));
        for number in 1..VIDEO_QUEUE_CAPACITY as u32 {
            assert_eq!(source.try_video(number, u64::from(number), payload()), Ok(()));
        }
        assert_eq!(
            source.try_video(VIDEO_QUEUE_CAPACITY as u32, 9, payload()),
            Err(EnqueueError::Full)
        );
        assert_eq!(source.try_opus(0, 0, payload()), Ok(()));
        assert_eq!(
            source.sender_stats(),
            MediaSenderStats {
                video: TrackSenderStats {
                    queued: VIDEO_QUEUE_CAPACITY as u64,
                    rejected_full: 1,
                    ..TrackSenderStats::default()
                },
                opus: TrackSenderStats {
                    queued: 1,
                    ..TrackSenderStats::default()
                },
            }
        );
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        let packet = sender.video.try_recv().unwrap();
        assert_eq!(packet.payload.as_ref().as_ref().as_ptr(), first_address);
        drop(packet);
        drop(sender);
        assert_eq!(source.try_opus(1, 5_000, payload()), Err(EnqueueError::Closed));
        assert_eq!(drops.load(Ordering::Relaxed), VIDEO_QUEUE_CAPACITY + 3);
    }

    #[test]
    fn sender_snapshot_summarizes_complete_submissions() {
        let counters = TrackCounters::default();
        counters.record_submission(Duration::from_micros(400), Duration::from_micros(800));
        counters.record_submission(Duration::from_micros(600), Duration::from_micros(100));
        assert_eq!(
            counters.snapshot(),
            TrackSenderStats {
                submitted: 2,
                queue_total_us: 1_000,
                queue_max_us: 600,
                submission_total_us: 900,
                submission_max_us: 800,
                ..TrackSenderStats::default()
            }
        );
    }

    #[test]
    fn invalid_packets_do_not_consume_queue_capacity() {
        let (source, _sender) = encoded_channel();
        assert_eq!(source.try_video(0, 0, []), Err(EnqueueError::Invalid));
        assert_eq!(
            source.try_opus(0, 0, [1; MAX_OPUS_PACKET_BYTES + 1]),
            Err(EnqueueError::Invalid)
        );
        assert_eq!(
            source.try_opus(0, MAX_MEDIA_TIMESTAMP_US + 1, [2]),
            Err(EnqueueError::Invalid)
        );
        for number in 0..AUDIO_QUEUE_CAPACITY as u32 {
            assert_eq!(source.try_opus(number, u64::from(number) * 5_000, [3]), Ok(()));
        }
        assert_eq!(
            source.try_opus(AUDIO_QUEUE_CAPACITY as u32, 40_000, [4]),
            Err(EnqueueError::Full)
        );
    }
}
