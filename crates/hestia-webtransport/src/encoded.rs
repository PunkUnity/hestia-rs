//! Handoff from a session's encoder threads to its WebTransport sender.

use std::future::{Future, poll_fn};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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
pub(crate) const LIVE_VIDEO_MAX_AGE: Duration = Duration::from_millis(100);
/// The same limit on the reliable route. TCP takes the data in bursts, so a
/// picture can wait longer although the link is fast enough.
const RELIABLE_VIDEO_MAX_AGE: Duration = Duration::from_millis(500);
const RELIABLE_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const EXPIRY_KEYFRAME_INTERVAL: Duration = Duration::from_millis(250);
/// The same interval when nothing has arrived from the receiver since the last
/// request. The new keyframe would expire like the last one.
const SILENT_KEYFRAME_INTERVAL: Duration = Duration::from_secs(1);
/// Extra time to hand off each byte of a picture, so a large keyframe can
/// finish on any link that carries about 3 Mbps of video.
const VIDEO_TIME_PER_BYTE: Duration = Duration::from_nanos(2_600);
/// 800 Mbps, the pace of GameStream video. On a fast link Quinn's window allows
/// bursts that overflow the queue in front of a gigabit port.
const VIDEO_PACE_PER_BYTE: Duration = Duration::from_nanos(10);
/// The resolution of Tokio's timers.
const TIMER_STEP: Duration = Duration::from_millis(1);
/// Holds the pictures encoded while a large keyframe is sent. They depend on
/// it, so losing one would cost another keyframe.
const VIDEO_QUEUE_CAPACITY: usize = 128;
/// 160 ms of 5 ms packets. After a short hiccup the host's sound comes in one
/// burst, which GameStream sends whole.
const AUDIO_QUEUE_CAPACITY: usize = 32;

struct Packet {
    sequence: u32,
    timestamp_us: u64,
    payload: Box<dyn AsRef<[u8]> + Send>,
    /// `None` when the format is not recognised.
    keyframe: Option<bool>,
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
    newest_keyframe: Arc<AtomicU32>,
    keyframe_requested: Arc<AtomicBool>,
    gamepad: GamepadOffer,
    counters: Arc<MediaCounters>,
}

pub struct EncodedSender {
    video: mpsc::Receiver<Packet>,
    opus: mpsc::Receiver<Packet>,
    /// Sequence of the last keyframe put in the video queue.
    newest_keyframe: Arc<AtomicU32>,
    keyframe_requested: Arc<AtomicBool>,
    gamepad: GamepadOffer,
    counters: Arc<MediaCounters>,
}

pub fn encoded_channel() -> (EncodedSource, EncodedSender) {
    let (video, video_rx) = mpsc::channel(VIDEO_QUEUE_CAPACITY);
    let (opus, opus_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
    let newest_keyframe = Arc::new(AtomicU32::new(0));
    let keyframe_requested = Arc::new(AtomicBool::new(false));
    let counters = Arc::new(MediaCounters::default());
    let gamepad = GamepadOffer::default();
    (
        EncodedSource {
            video,
            opus,
            newest_keyframe: newest_keyframe.clone(),
            keyframe_requested: keyframe_requested.clone(),
            gamepad: gamepad.clone(),
            counters: counters.clone(),
        },
        EncodedSender {
            video: video_rx,
            opus: opus_rx,
            newest_keyframe,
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

    /// Count accepted video units abandoned at their deadline, or because the
    /// client could not decode them after an earlier loss.
    pub fn expired_video_units(&self) -> u64 {
        self.counters.expired_video_units.load(Ordering::Relaxed)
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
        let size = payload.as_ref().len();
        self.try_enqueue(Track::Video, None, sequence, timestamp_us, size, || payload)
    }

    /// Transfer ownership of an Opus packet under the same rules as video.
    pub fn try_opus(
        &self,
        sequence: u32,
        timestamp_us: u64,
        payload: impl AsRef<[u8]> + Send + 'static,
    ) -> Result<(), EnqueueError> {
        let size = payload.as_ref().len();
        self.try_enqueue(Track::Opus, None, sequence, timestamp_us, size, || payload)
    }

    /// Take ownership only after the queue reserves a slot. A foreign
    /// producer retains ownership when admission fails. A video producer that
    /// does not know whether the picture is a keyframe passes `None`.
    pub(crate) fn try_enqueue<P: AsRef<[u8]> + Send + 'static>(
        &self,
        track: Track,
        keyframe: Option<bool>,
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
        let keyframe = match track {
            Track::Video => keyframe.or_else(|| h264_keyframe((*payload).as_ref())),
            Track::Opus => None,
        };
        if keyframe == Some(true) {
            self.newest_keyframe.store(sequence, Ordering::Relaxed);
        }
        counters.queued.fetch_add(1, Ordering::Relaxed);
        permit.send(Packet {
            sequence,
            timestamp_us,
            payload,
            keyframe,
            queued_at: Instant::now(),
        });
        Ok(())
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
        self.send_checked(session, false, None, &KeyframeInFlight::default(), || true)
            .await
    }

    pub(crate) async fn send_checked(
        mut self,
        session: &Session,
        repair: bool,
        video_max_age: Option<Duration>,
        keyframe_in_flight: &KeyframeInFlight,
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
            let mut last_keyframe_request = None;
            let mut next_sequence = None;
            let mut lost = false;
            let mut catch_up = Duration::ZERO;
            let mut pace = VideoPace(Instant::now());
            while let Some(packet) = self.video.recv().await {
                let start = Instant::now();
                let queued_at = packet.queued_at;
                let is_keyframe = packet.keyframe == Some(true);
                let size = packet.payload.as_ref().as_ref().len();
                // A picture the full queue refused also breaks the chain.
                lost |= next_sequence.is_some_and(|expected| expected != packet.sequence);
                next_sequence = Some(packet.sequence.wrapping_add(1));
                let newest_keyframe = self.newest_keyframe.load(Ordering::Relaxed);
                let keyframe_waiting = newest_keyframe.wrapping_sub(packet.sequence) as i32 > 0;

                let allowance = catch_up.max(VIDEO_TIME_PER_BYTE * size as u32);
                let late = video_max_age.is_some_and(|age| {
                    let limit = if keyframe_waiting { age } else { age + allowance };
                    start >= queued_at + limit
                });
                // A keyframe can wait behind a large picture. It still gets the
                // time it needs, because its replacement would start over.
                let from = if is_keyframe { start } else { queued_at };
                let deadline = video_max_age.map(|age| from + age + allowance);
                let allowed = &allowed;
                let counters = &self.counters.video;
                let pace = &mut pace;
                let submit = async move {
                    let fragments = frame_packets(
                        packet.sequence,
                        packet.timestamp_us,
                        packet.payload.as_ref().as_ref(),
                        repair,
                    )?;
                    for fragment in fragments {
                        if deadline.is_some_and(|expire| Instant::now() >= expire) {
                            if fragment[0] == VIDEO_REPAIR_DATAGRAM {
                                continue;
                            }
                            return crate::Result::Ok(false);
                        }
                        if let Some(at) = pace.wait_until(Instant::now()) {
                            tokio::time::sleep_until(at.into()).await;
                        }
                        pace.sent(fragment.len(), Instant::now());
                        send_checked_datagram(session, fragment, allowed, counters).await?;
                    }
                    Ok(true)
                };
                let submitted = if late || (lost && packet.keyframe == Some(false)) {
                    false
                } else if let Some(deadline) = deadline {
                    if is_keyframe {
                        keyframe_in_flight.set(Some(deadline));
                    }
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(deadline.into()) => false,
                        result = submit => result?,
                    }
                } else {
                    submit.await?
                };
                let now = Instant::now();
                if is_keyframe {
                    // Any request that arrives within a round trip was sent before the keyframe got there.
                    keyframe_in_flight.set(submitted.then(|| now + session.rtt()));
                }
                if submitted {
                    self.counters.video.record_submission(start - queued_at, now - start);
                    lost &= !is_keyframe;
                    // The pictures behind a large one start late. Allow them its
                    // delay, but no more, until they have caught up.
                    let age = now - queued_at;
                    catch_up = match video_max_age {
                        Some(max_age) if age > max_age => allowance.min(age),
                        _ => Duration::ZERO,
                    };
                    continue;
                }

                lost = true;
                self.counters.expired_video_units.fetch_add(1, Ordering::Relaxed);
                let received = quinn::Connection::stats(session).udp_rx.datagrams;
                if !keyframe_waiting
                    && last_keyframe_request.is_none_or(|(last, received_then)| {
                        // On a longer path the answer can still be on its way.
                        let silent = received == received_then && session.rtt() < EXPIRY_KEYFRAME_INTERVAL;
                        let interval = if silent {
                            SILENT_KEYFRAME_INTERVAL
                        } else {
                            EXPIRY_KEYFRAME_INTERVAL
                        };
                        now.duration_since(last) >= interval
                    })
                {
                    self.keyframe_requested.store(true, Ordering::Relaxed);
                    last_keyframe_request = Some((now, received));
                }
            }
            crate::Result::Ok(())
        };
        let opus = async {
            while let Some(packet) = self.opus.recv().await {
                let start = Instant::now();
                let datagram = opus_datagram(packet.sequence, packet.timestamp_us, packet.payload.as_ref().as_ref())?;
                send_checked_datagram(session, datagram, &allowed, &self.counters.opus).await?;
                self.counters
                    .opus
                    .record_submission(start - packet.queued_at, start.elapsed());
            }
            crate::Result::Ok(())
        };
        tokio::select! {
            biased;
            // Both wait for room in the same transport buffer. Audio goes first.
            result = async { tokio::try_join!(biased; opus, video).map(|_| ()) } => result,
            error = session.closed() => Err(web_transport::Error::from(error).into()),
        }
    }
}

/// When the fragments sent so far have left at the video pace.
struct VideoPace(Instant);

impl VideoPace {
    /// Let one timer step leave at once. More can overflow a small switch queue.
    fn wait_until(&self, now: Instant) -> Option<Instant> {
        (self.0 > now + TIMER_STEP).then(|| self.0 - TIMER_STEP)
    }

    fn sent(&mut self, bytes: usize, now: Instant) {
        self.0 = self.0.max(now) + VIDEO_PACE_PER_BYTE * bytes as u32;
    }
}

/// Until when the keyframe being sent answers the receiver's requests. A receiver
/// on a slow link repeats its request while a large keyframe is still arriving.
#[derive(Default)]
pub(crate) struct KeyframeInFlight(Mutex<Option<Instant>>);

impl KeyframeInFlight {
    fn set(&self, until: Option<Instant>) {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = until;
    }

    pub(crate) fn answers_request_at(&self, now: Instant) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some_and(|until| now < until)
    }
}

/// Whether an H.264 picture is a keyframe, by the same rule as the receivers.
/// `None` for other formats. Their pictures are sent until they expire.
fn h264_keyframe(picture: &[u8]) -> Option<bool> {
    if !picture.starts_with(&[0, 0, 1]) && !picture.starts_with(&[0, 0, 0, 1]) {
        return None;
    }
    // Parameter sets and the first slice are at the start.
    picture[..picture.len().min(4096)]
        .windows(4)
        .filter(|bytes| bytes.starts_with(&[0, 0, 1]))
        .find_map(|bytes| match bytes[3] & 0x1f {
            5 | 7 => Some(true),
            1 => Some(false),
            _ => None,
        })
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
    let mut last_keyframe_request = None;
    let mut next_video_sequence = None;
    let mut needs_keyframe = false;
    let mut catch_up = Duration::ZERO;
    tokio::time::timeout(RELIABLE_WRITE_TIMEOUT, stream.write_all(&[tag])).await??;

    while let Some(packet) = queue.recv().await {
        let started = Instant::now();
        let age = started - packet.queued_at;
        let payload = packet.payload.as_ref().as_ref();
        // A large picture and those behind it get more time, as on the QUIC route.
        let allowance = catch_up.max(VIDEO_TIME_PER_BYTE * payload.len() as u32);
        if matches!(track, Track::Video) {
            let expired = age >= RELIABLE_VIDEO_MAX_AGE + allowance;
            let gap = next_video_sequence.is_some_and(|expected| expected != packet.sequence);
            next_video_sequence = Some(packet.sequence.wrapping_add(1));
            needs_keyframe |= expired || gap;
            // A loss during the cooldown is requested when the cooldown ends.
            // The WebSocket client cannot ask for a keyframe itself.
            if needs_keyframe
                && last_keyframe_request.is_none_or(|last| started.duration_since(last) >= EXPIRY_KEYFRAME_INTERVAL)
            {
                keyframe_requested.store(true, Ordering::Relaxed);
                last_keyframe_request = Some(started);
                needs_keyframe = false;
            }
            if expired {
                counters.expired_video_units.fetch_add(1, Ordering::Relaxed);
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
                // The WebSocket route sends each write as its own message. Join
                // the small Opus packet to its header, but do not copy video.
                Track::Opus => stream.write_all(&[&header[..], payload].concat()).await,
            }
        })
        .await??;
        counters_track.record_submission(age, started.elapsed());
        let age = packet.queued_at.elapsed();
        catch_up = if age > RELIABLE_VIDEO_MAX_AGE {
            allowance.min(age)
        } else {
            Duration::ZERO
        };
    }
    Ok(())
}

async fn send_checked_datagram(
    session: &Session,
    data: Vec<u8>,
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
        time_per_byte: Duration,
    }

    impl ReliableMediaStream for TestStream {
        async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
            if self.stall_payload && self.bytes.len() == 17 {
                std::future::pending::<()>().await;
            }
            if !self.time_per_byte.is_zero() {
                tokio::time::sleep(self.time_per_byte * bytes.len() as u32).await;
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
        queued.queued_at -= RELIABLE_VIDEO_MAX_AGE + VIDEO_TIME_PER_BYTE * 3;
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
    async fn reliable_video_keeps_a_packet_that_waited_for_the_tcp_buffer() {
        let (source, mut sender) = encoded_channel();
        source.try_video(0, 0, vec![1, 2, 3]).unwrap();
        let mut queued = sender.video.try_recv().unwrap();
        queued.queued_at -= Duration::from_millis(300);
        source.video.try_send(queued).ok().unwrap();
        drop(source);

        let (mut video, mut opus) = (TestStream::default(), TestStream::default());
        let sent = sender.send_reliable(&mut video, &mut opus, || true).await.unwrap();
        assert_eq!(sent.video.submitted, 1);
    }

    #[tokio::test]
    async fn pictures_behind_a_large_reliable_keyframe_are_sent() {
        let (source, sender) = encoded_channel();
        let producer = async move {
            let mut keyframes = 0;
            for sequence in 0..60 {
                let keyframe = source.take_keyframe_request();
                keyframes += usize::from(keyframe);
                let picture = vec![1; if keyframe { 300_000 } else { 1_000 }];
                source.try_video(sequence, 0, picture).unwrap();
                tokio::time::sleep(Duration::from_millis(17)).await;
            }
            keyframes
        };
        // The keyframe takes 660 ms.
        let mut video = TestStream {
            time_per_byte: Duration::from_nanos(2_200),
            ..TestStream::default()
        };
        let mut opus = TestStream::default();
        let (keyframes, sent) = tokio::join!(producer, sender.send_reliable(&mut video, &mut opus, || true));
        assert_eq!((keyframes, sent.unwrap().video.submitted), (1, 60));
    }

    #[tokio::test]
    async fn reliable_video_loss_during_the_cooldown_still_requests_a_keyframe() {
        let (source, sender) = encoded_channel();
        let producer = async move {
            let send = async |sequence| {
                source.try_video(sequence, 0, [1]).unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                source.take_keyframe_request()
            };
            assert!(send(0).await, "requested on attach");
            assert!(send(2).await, "requested after the first gap");
            let during_cooldown = send(4).await;
            tokio::time::sleep(EXPIRY_KEYFRAME_INTERVAL).await;
            let after_cooldown = send(5).await;
            assert!(during_cooldown || after_cooldown);
        };
        let (mut video, mut opus) = (TestStream::default(), TestStream::default());
        let ((), sent) = tokio::join!(producer, sender.send_reliable(&mut video, &mut opus, || true));
        sent.unwrap();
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
    fn a_burst_of_audio_after_a_hiccup_is_queued_whole() {
        let (source, _sender) = encoded_channel();
        for number in 0..20 {
            assert_eq!(source.try_opus(number, 5_000 * u64::from(number), [1]), Ok(()));
        }
    }

    #[test]
    fn a_large_picture_leaves_at_the_video_pace() {
        let start = Instant::now();
        let mut pace = VideoPace(start);
        let mut now = start;
        for _ in 0..1_000 {
            if let Some(at) = pace.wait_until(now) {
                // Timers can be late by one step.
                now = at + TIMER_STEP;
            }
            pace.sent(1_000, now);
            // 100 KB take a millisecond.
            assert!(pace.0 <= now + TIMER_STEP + Duration::from_micros(10));
        }
        assert_eq!(pace.0, start + Duration::from_millis(10));

        // An idle sender does not save up a larger burst.
        now += Duration::from_secs(1);
        pace.sent(1_000, now);
        assert_eq!(pace.0, now + Duration::from_micros(10));
    }

    #[test]
    fn only_h264_pictures_are_told_apart() {
        const SPS: [u8; 6] = [0, 0, 0, 1, 0x67, 0x64];
        const SEI: [u8; 6] = [0, 0, 1, 0x06, 5, 1];
        assert_eq!(h264_keyframe(&[&SPS[..], &[0, 0, 1, 0x65, 9]].concat()), Some(true));
        assert_eq!(h264_keyframe(&[&SEI[..], &[0, 0, 1, 0x41, 9]].concat()), Some(false));
        // An HEVC keyframe slice and dependent slice, an AV1 temporal unit and a short payload.
        for other in [
            &[0, 0, 0, 1, 0x26, 1][..],
            &[0, 0, 0, 1, 0x02, 1],
            &[0x12, 0, 0x0a, 1],
            &[1],
        ] {
            assert_eq!(h264_keyframe(other), None);
        }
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
