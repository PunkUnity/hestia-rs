//! The control stream: an ENet connection carrying (AES-GCM encrypted)
//! control messages in both directions — start packets, periodic pings, IDR
//! requests and input from us; termination, rumble and HDR state from the host.
//! Port of moonlight-common-c `ControlStream.c` (7.1.431+ encrypted path).

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use hestia_crypto::stream::{gcm_decrypt, gcm_encrypt};
use log::{debug, info, warn};

use crate::enet::{self, Delivery, EnetClient, Event};
use crate::input::{EncodedInput, MotionSensor};
use crate::sink::{HdrStaticMetadata, MediaOffer, PausedTracks};

/// Channels (one per input class keeps them from blocking each other).
pub const CHANNEL_GENERIC: u8 = 0x00;
pub const CHANNEL_URGENT: u8 = 0x01;
pub const CHANNEL_KEYBOARD: u8 = 0x02;
pub const CHANNEL_MOUSE: u8 = 0x03;
pub const CHANNEL_PEN: u8 = 0x04;
pub const CHANNEL_TOUCH: u8 = 0x05;
pub const CHANNEL_GAMEPAD_BASE: u8 = 0x10;
pub const CHANNEL_SENSOR_BASE: u8 = 0x20;
pub const CHANNEL_COUNT: usize = 0x30;

// Message types (Gen 7, encrypted control stream).
pub const PT_REQUEST_IDR: u16 = 0x0302; // also "START A"
pub const PT_START_B: u16 = 0x0307;
pub const PT_INVALIDATE_REF_FRAMES: u16 = 0x0301;
pub const PT_PERIODIC_PING: u16 = 0x0200;
pub const PT_INPUT: u16 = 0x0206;
pub const PT_RUMBLE: u16 = 0x010b;
pub const PT_TERMINATION: u16 = 0x0109;
pub const PT_HDR_MODE: u16 = 0x010e;
pub const PT_RUMBLE_TRIGGERS: u16 = 0x5500;
pub const PT_SET_MOTION: u16 = 0x5501;
/// Host cursor state (cursor mode): position and visibility of the host's
/// cursor, published by the host's cursor watcher.
pub const PT_CURSOR_STATE: u16 = 0x5506;
pub const PT_LOSS_STATS: u16 = 0x0201;
/// Adaptive bitrate: the client's recommended wire rate in kbps, little-endian
/// u32. The host applies it by rebuilding the encoder (a keyframe follows);
/// see [`crate::bitrate`]. Sent reliably — a lost recommendation would leave
/// the client's model of the rate and the host's actual rate diverged until
/// the next change.
pub const PT_BITRATE: u16 = 0x5507;
/// Which GameStream tracks the host pauses while another route plays them, in
/// one byte. Only for a host that said it can.
const PT_MEDIA_PAUSE: u16 = 0x5508;
/// Asks for a new offer of the other route, whose ticket works only once. A
/// host that can't make one doesn't answer.
pub(crate) const PT_MEDIA_OFFER_REQUEST: u16 = 0x5509;
pub(crate) const PT_MEDIA_OFFER: u16 = 0x550a;
const PT_FRAME_FEC_STATUS: u16 = 0x5502;
const PT_ENCRYPTED: u16 = 0x0001;
/// Input-latency measurement (chain-audit P8): the client timestamps this
/// request with its own monotonic clock; the host bounces the bytes back
/// verbatim as PT_INPUT_ECHO_REPLY, so the round trip needs no clock sync.
pub const PT_INPUT_ECHO: u16 = 0x5504;
const PT_INPUT_ECHO_REPLY: u16 = 0x5505;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_millis(100);
const TAG_LEN: usize = 16;

/// Termination code the host sends for a normal "app closed" shutdown.
pub const TERMINATION_GRACEFUL: u32 = 0x8003_0023;

#[derive(Debug, Clone, PartialEq)]
pub enum ControlEvent {
    /// The host ended the stream; `code` is its HRESULT-style reason.
    Terminated {
        code: u32,
    },
    Rumble {
        controller: u16,
        low: u16,
        high: u16,
    },
    TriggerRumble {
        controller: u16,
        left: u16,
        right: u16,
    },
    /// The host wants a controller's motion sensor `hz` times a second
    /// (0: no more).
    MotionRate {
        controller: u16,
        sensor: MotionSensor,
        hz: u16,
    },
    HdrMode {
        enabled: bool,
        metadata: Option<HdrStaticMetadata>,
    },
    /// The host bounced our input-echo packet back: one input-direction round
    /// trip in microseconds (chain-audit P8 instrumentation).
    InputRtt {
        rtt_us: u64,
    },
    /// The host published its cursor's position and visibility (cursor mode).
    /// `x`, `y` are pixels of the captured output; `width`, `height` are that
    /// output's dimensions, so the app can normalize the position against the
    /// very frame it shows. `position_valid` false means the position fields
    /// carry no meaning (the cursor is off-screen or unpositioned).
    CursorState {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        visible: bool,
        position_valid: bool,
    },
    /// The answer to a request for a new offer of the other media route.
    MediaOffer(MediaOffer),
    /// The ENet connection dropped without a termination message.
    ConnectionLost,
    /// The socket failed on this device, for example because Android blocks
    /// the network of an app in the background.
    SocketFailed(String),
}

struct Inner {
    enet: EnetClient,
    key: [u8; 16],
    encrypted: bool,
    next_seq: u32,
    /// START A/B went out; pings wait for it (hosts expect START first).
    started: bool,
}

impl Inner {
    fn send(&mut self, ptype: u16, payload: &[u8], channel: u8, delivery: Delivery) -> io::Result<()> {
        let packet = if self.encrypted {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            seal(&self.key, seq, ptype, payload)
        } else {
            let mut p = Vec::with_capacity(2 + payload.len());
            p.extend_from_slice(&ptype.to_le_bytes());
            p.extend_from_slice(payload);
            p
        };
        self.enet.send(channel, &packet, delivery)
    }
}

fn control_iv(seq: u32, origin: u8) -> [u8; 12] {
    let mut iv = [0u8; 12];
    iv[..4].copy_from_slice(&seq.to_le_bytes());
    iv[10] = origin;
    iv[11] = b'C';
    iv
}

/// `[type=1 LE][length LE][seq LE][tag][AES-GCM(type LE, len LE, payload)]`
pub fn seal(key: &[u8; 16], seq: u32, ptype: u16, payload: &[u8]) -> Vec<u8> {
    let mut plain = Vec::with_capacity(4 + payload.len());
    plain.extend_from_slice(&ptype.to_le_bytes());
    plain.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    plain.extend_from_slice(payload);
    let (cipher, tag) = gcm_encrypt(key, &control_iv(seq, b'C'), &plain);
    let length = (4 + TAG_LEN + cipher.len()) as u16;
    let mut out = Vec::with_capacity(8 + TAG_LEN + cipher.len());
    out.extend_from_slice(&PT_ENCRYPTED.to_le_bytes());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&tag);
    out.extend_from_slice(&cipher);
    out
}

/// Decrypts a host message; returns `(type, payload)`.
pub fn open(key: &[u8; 16], data: &[u8], origin: u8) -> Option<(u16, Vec<u8>)> {
    if data.len() < 8 + TAG_LEN + 4 || u16::from_le_bytes([data[0], data[1]]) != PT_ENCRYPTED {
        return None;
    }
    let length = u16::from_le_bytes([data[2], data[3]]) as usize;
    if length < 4 + TAG_LEN + 4 || data.len() < 4 + length {
        return None;
    }
    let seq = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let tag = &data[8..8 + TAG_LEN];
    let cipher = &data[8 + TAG_LEN..4 + length];
    let plain = gcm_decrypt(key, &control_iv(seq, origin), cipher, tag)?;
    let ptype = u16::from_le_bytes([plain[0], plain[1]]);
    Some((ptype, plain[4..].to_vec()))
}

pub struct ControlStream {
    inner: Arc<Mutex<Inner>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl ControlStream {
    /// Connects to the host's control port. `connect_data` is the
    /// `X-SS-Connect-Data` value from RTSP SETUP.
    pub fn connect(remote: SocketAddr, connect_data: u32, key: [u8; 16], encrypted: bool) -> io::Result<Self> {
        Self::connect_from(remote, None, connect_data, key, encrypted)
    }

    pub(crate) fn connect_from(
        remote: SocketAddr,
        local: Option<SocketAddr>,
        connect_data: u32,
        key: [u8; 16],
        encrypted: bool,
    ) -> io::Result<Self> {
        let local = local.map(|local| crate::rtsp::media_source(local, remote));
        let enet = EnetClient::connect_from(remote, local, CHANNEL_COUNT, connect_data, CONNECT_TIMEOUT)?;
        info!("control stream connected to {remote}");
        // Input travels on this socket: ahead of bulk traffic on the LAN.
        // Marked here, not in enet.rs, which stays free of this crate for
        // tools/enet-interop.
        match enet
            .socket_handle()
            .and_then(|socket| crate::qos::mark_interactive(&socket, &remote))
        {
            Ok(true) => info!("control: packets marked for interactive traffic (DSCP EF)"),
            Ok(false) => {}
            Err(e) => info!("control: packets not marked for interactive traffic: {e}"),
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                enet,
                key,
                encrypted,
                next_seq: 0,
                started: false,
            })),
            stop: Arc::new(AtomicBool::new(false)),
            threads: Vec::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn send(&self, ptype: u16, payload: &[u8], channel: u8, delivery: Delivery) -> io::Result<()> {
        self.lock().send(ptype, payload, channel, delivery)
    }

    /// START A + START B; the host begins streaming after these. Sent under
    /// one lock, so no ping slips in between.
    pub fn start(&self) -> io::Result<()> {
        let mut inner = self.lock();
        inner.send(PT_REQUEST_IDR, &[0, 0], CHANNEL_GENERIC, Delivery::Reliable)?;
        inner.send(PT_START_B, &[0], CHANNEL_GENERIC, Delivery::Reliable)?;
        inner.started = true;
        Ok(())
    }

    pub fn request_idr(&self) -> io::Result<()> {
        debug!("requesting IDR frame");
        self.send(PT_REQUEST_IDR, &[0, 0], CHANNEL_URGENT, Delivery::Reliable)
    }

    /// Sends an already-encoded input packet (see [`crate::input`]).
    pub fn send_input(&self, input: &EncodedInput) -> io::Result<()> {
        self.send(PT_INPUT, &input.bytes, input.channel, input.delivery)
    }

    pub(crate) fn report_fec(&self, status: crate::video::FrameFecStatus) -> io::Result<()> {
        self.send(PT_FRAME_FEC_STATUS, &status.0, CHANNEL_GENERIC, Delivery::Unsequenced)
    }

    /// Builds an SS_LOSS_STATS payload: four 32-bit fields (count, interval in
    /// ms, reserved, last good frame), in the order the host copies them
    /// straight out of the payload.
    pub fn loss_stats_payload(count: u32, interval_ms: u32, last_good_frame: u32) -> [u8; 16] {
        let mut p = [0u8; 16];
        p[..4].copy_from_slice(&count.to_le_bytes());
        p[4..8].copy_from_slice(&interval_ms.to_le_bytes());
        p[12..].copy_from_slice(&last_good_frame.to_le_bytes());
        p
    }

    /// Tells the host what we lost over the last interval.
    ///
    /// FEC status reports only cover blocks we saw a packet of. A frame our
    /// socket overflowed never arrives at all, so nothing is reported for it
    /// and the host reads a clean link. This is the one signal it gets for
    /// that case. Hermes writes it to its log and nothing more.
    pub fn report_loss_stats(&self, count: u32, interval_ms: u32, last_good_frame: u32) -> io::Result<()> {
        let payload = Self::loss_stats_payload(count, interval_ms, last_good_frame);
        self.send(PT_LOSS_STATS, &payload, CHANNEL_GENERIC, Delivery::Unsequenced)
    }

    /// Builds a PT_BITRATE payload: the recommended wire rate, little-endian
    /// u32 kbps — the order the host copies straight out of the payload.
    pub fn bitrate_payload(kbps: u32) -> [u8; 4] {
        kbps.to_le_bytes()
    }

    /// Recommends a video rate to the host (adaptive bitrate). The host clamps
    /// it to its own ceiling and rebuilds the encoder with it; a keyframe
    /// follows so the client resyncs at the new rate.
    pub fn report_bitrate(&self, kbps: u32) -> io::Result<()> {
        let payload = Self::bitrate_payload(kbps);
        self.send(PT_BITRATE, &payload, CHANNEL_GENERIC, Delivery::Reliable)
    }

    /// Pauses these GameStream tracks and has the host send the others again.
    pub fn pause_media(&self, tracks: PausedTracks) -> io::Result<()> {
        debug!("GameStream copy paused: {tracks:?}");
        self.send(PT_MEDIA_PAUSE, &[tracks.byte()], CHANNEL_URGENT, Delivery::Reliable)
    }

    pub fn request_media_offer(&self) -> io::Result<()> {
        debug!("asking for a WebTransport ticket");
        self.send(PT_MEDIA_OFFER_REQUEST, &[], CHANNEL_URGENT, Delivery::Reliable)
    }

    pub fn round_trip(&self) -> (u32, u32) {
        self.lock().enet.round_trip()
    }

    /// See [`EnetClient::measured_round_trip`].
    pub fn measured_round_trip(&self) -> Option<(u32, u32)> {
        self.lock().enet.measured_round_trip()
    }

    /// Starts the receive and ping threads. Host events go to `events`.
    pub fn run(&mut self, events: Sender<ControlEvent>) -> io::Result<()> {
        self.run_with_events(move |event| {
            let _ = events.send(event);
        })
    }

    pub(super) fn run_with_events(&mut self, emit: impl Fn(ControlEvent) + Send + 'static) -> io::Result<()> {
        let socket = self.lock().enet.socket_handle()?;

        // Receive / retransmit loop.
        {
            let inner = self.inner.clone();
            let stop = self.stop.clone();
            self.threads.push(
                std::thread::Builder::new()
                    .name("hestia-control-rx".into())
                    .spawn(move || {
                        crate::thread_priority::raise_current(
                            "hestia-control-rx",
                            crate::thread_priority::Role::Interactive,
                        );
                        while !stop.load(Ordering::Relaxed) {
                            let (polled, deadline) = {
                                let mut guard = inner.lock().unwrap_or_else(|p| p.into_inner());
                                let polled = guard.enet.poll();
                                let deadline = guard.enet.next_deadline();
                                let key = guard.key;
                                let encrypted = guard.encrypted;
                                (polled.map(|e| (e, key, encrypted)), deadline)
                            };
                            match polled {
                                Ok((evs, key, encrypted)) => {
                                    for ev in evs {
                                        if !handle_event(ev, &key, encrypted, &emit) {
                                            stop.store(true, Ordering::Relaxed);
                                        }
                                    }
                                }
                                // A signal (e.g. Android freezing the app): try again.
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                                Err(e) => {
                                    warn!("control socket failed: {e}");
                                    emit(ControlEvent::SocketFailed(e.to_string()));
                                    break;
                                }
                            }
                            let _ = enet::wait_readable(&socket, deadline);
                        }
                    })?,
            );
        }

        // Periodic ping; the host drops the session without it. Also carries the
        // input-echo measurement (chain-audit P8): about once a second we send a
        // timestamped echo packet whose 8 bytes the host bounces back verbatim,
        // giving the input-direction round trip without any clock synchronization.
        {
            let inner = self.inner.clone();
            let stop = self.stop.clone();
            self.threads.push(
                std::thread::Builder::new()
                    .name("hestia-control-ping".into())
                    .spawn(move || {
                        let mut payload = [0u8; 8];
                        payload[..4].copy_from_slice(&4u32.to_le_bytes());
                        let mut since_echo = 0u32;
                        while !stop.load(Ordering::Relaxed) {
                            let mut guard = inner.lock().unwrap_or_else(|p| p.into_inner());
                            if guard.started {
                                let result =
                                    guard.send(PT_PERIODIC_PING, &payload, CHANNEL_GENERIC, Delivery::Reliable);
                                if let Err(e) = result {
                                    debug!("control ping failed: {e}");
                                }
                                since_echo += 1;
                                if since_echo >= 10 {
                                    since_echo = 0;
                                    let ts = echo_epoch().elapsed().as_micros() as u64;
                                    let echo_payload = ts.to_le_bytes();
                                    if let Err(e) =
                                        guard.send(PT_INPUT_ECHO, &echo_payload, CHANNEL_GENERIC, Delivery::Reliable)
                                    {
                                        debug!("input echo failed: {e}");
                                    }
                                }
                            }
                            drop(guard);
                            std::thread::park_timeout(PING_INTERVAL);
                        }
                    })?,
            );
        }
        Ok(())
    }

    /// Makes every send fail with "permission denied".
    #[cfg(test)]
    pub(crate) fn block_socket(&self) {
        self.lock().enet.block_socket();
    }

    /// Disconnects gracefully and joins the threads.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        crate::join_all(&mut self.threads);
        self.lock().enet.disconnect(Duration::from_millis(500));
    }
}

impl Drop for ControlStream {
    fn drop(&mut self) {
        if !self.stop.load(Ordering::Relaxed) || !self.threads.is_empty() {
            self.shutdown();
        }
    }
}

/// Returns false when the stream is over.
fn handle_event(ev: Event, key: &[u8; 16], encrypted: bool, emit: &impl Fn(ControlEvent)) -> bool {
    match ev {
        Event::Receive { data, .. } => {
            let message = if encrypted {
                open(key, &data, b'H')
            } else if data.len() >= 2 {
                Some((u16::from_le_bytes([data[0], data[1]]), data[2..].to_vec()))
            } else {
                None
            };
            let Some((ptype, payload)) = message else {
                debug!("dropping undecodable control message ({} bytes)", data.len());
                return true;
            };
            match parse_host_message(ptype, &payload) {
                Some(event) => {
                    let terminated = matches!(event, ControlEvent::Terminated { .. });
                    emit(event);
                    !terminated
                }
                None => true,
            }
        }
        Event::Disconnected { .. } | Event::TimedOut => {
            emit(ControlEvent::ConnectionLost);
            false
        }
        Event::Connected => true,
    }
}

fn le16(p: &[u8], at: usize) -> u16 {
    p.get(at..at + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]))
}

pub fn parse_host_message(ptype: u16, payload: &[u8]) -> Option<ControlEvent> {
    match ptype {
        PT_TERMINATION => {
            let code = if payload.len() >= 4 {
                u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
            } else {
                le16(payload, 0) as u32
            };
            Some(ControlEvent::Terminated { code })
        }
        PT_RUMBLE => Some(ControlEvent::Rumble {
            controller: le16(payload, 4),
            low: le16(payload, 6),
            high: le16(payload, 8),
        }),
        PT_RUMBLE_TRIGGERS => Some(ControlEvent::TriggerRumble {
            controller: le16(payload, 0),
            left: le16(payload, 2),
            right: le16(payload, 4),
        }),
        PT_SET_MOTION => Some(ControlEvent::MotionRate {
            controller: le16(payload, 0),
            hz: le16(payload, 2),
            sensor: MotionSensor::from_wire(*payload.get(4)?)?,
        }),
        PT_HDR_MODE => {
            let (&mode, fields) = payload.split_first()?;
            let enabled = mode != 0;
            let metadata = if enabled {
                fields
                    .first_chunk::<24>()
                    .filter(|fields| fields.iter().any(|&byte| byte != 0))
                    .map(|fields| HdrStaticMetadata(*fields))
            } else {
                None
            };
            Some(ControlEvent::HdrMode { enabled, metadata })
        }
        PT_MEDIA_OFFER => {
            let (port, rest) = payload.split_first_chunk()?;
            let (longest_gap_ms, rest) = rest.split_first_chunk()?;
            let port = u16::from_le_bytes(*port);
            (port != 0).then_some(ControlEvent::MediaOffer(MediaOffer {
                port,
                longest_gap: Duration::from_millis(u32::from_le_bytes(*longest_gap_ms).into()),
                ticket: *rest.first_chunk()?,
            }))
        }
        PT_INPUT_ECHO_REPLY => {
            // The host echoed our own send-time bytes verbatim. The round trip is
            // computed here against the same monotonic reference the sender uses,
            // so no host/client clock synchronization is involved.
            let echoed = payload.first_chunk::<8>()?;
            let sent_us = u64::from_le_bytes(*echoed);
            let now_us = echo_epoch().elapsed().as_micros() as u64;
            Some(ControlEvent::InputRtt {
                rtt_us: now_us.saturating_sub(sent_us),
            })
        }
        PT_CURSOR_STATE => {
            // x i32, y i32, width u32, height u32, visible u8, position_valid
            // u8 — padding-free, mirroring the host's control_cursor_state_t.
            if payload.len() < 18 {
                return None;
            }
            Some(ControlEvent::CursorState {
                x: i32::from_le_bytes(payload[0..4].try_into().unwrap()),
                y: i32::from_le_bytes(payload[4..8].try_into().unwrap()),
                width: u32::from_le_bytes(payload[8..12].try_into().unwrap()),
                height: u32::from_le_bytes(payload[12..16].try_into().unwrap()),
                visible: payload[16] != 0,
                position_valid: payload[17] != 0,
            })
        }
        _ => None,
    }
}

/// Monotonic reference for input-echo timestamps. Both the sender and the RTT
/// computation take `elapsed()` from this same Instant, so the echoed value can
/// be subtracted locally — the host never sees or interprets the clock.
fn echo_epoch() -> std::time::Instant {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *EPOCH.get_or_init(std::time::Instant::now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_asks_for_motion() {
        let request = |kind| parse_host_message(PT_SET_MOTION, &[3, 0, 100, 0, kind]);
        for sensor in MotionSensor::ALL {
            assert_eq!(
                request(sensor as u8),
                Some(ControlEvent::MotionRate {
                    controller: 3,
                    sensor,
                    hz: 100
                })
            );
        }
        assert_eq!(request(7), None);
        assert_eq!(parse_host_message(PT_SET_MOTION, &[3, 0, 100, 0]), None);
    }

    #[test]
    fn seal_layout() {
        let key = [9u8; 16];
        let packet = seal(&key, 5, PT_START_B, &[0]);
        assert_eq!(&packet[0..2], &[1, 0]);
        // length = seq(4) + tag(16) + encrypted (4 header + 1 payload)
        assert_eq!(u16::from_le_bytes([packet[2], packet[3]]), 25);
        assert_eq!(&packet[4..8], &5u32.to_le_bytes());
        assert_eq!(packet.len(), 4 + 25);
        // We can open our own message when pretending to be the host.
        let (ptype, payload) = open(&key, &packet, b'C').unwrap();
        assert_eq!((ptype, payload), (PT_START_B, vec![0]));
        // ...but not with the host-origin IV.
        assert!(open(&key, &packet, b'H').is_none());
    }

    #[test]
    fn loss_stats_field_order() {
        // The host copies four 32-bit fields straight out of the payload:
        // count, interval, reserved, last good frame.
        let p = ControlStream::loss_stats_payload(3, 1004, 0x0102_0304);
        assert_eq!(&p[..4], &3u32.to_le_bytes());
        assert_eq!(&p[4..8], &1004u32.to_le_bytes());
        assert_eq!(&p[8..12], &[0, 0, 0, 0]);
        assert_eq!(&p[12..], &0x0102_0304u32.to_le_bytes());
    }

    #[test]
    fn bitrate_payload_field_order() {
        // The host copies one 32-bit field straight out of the payload: the
        // recommended rate in kbps, little-endian.
        let p = ControlStream::bitrate_payload(14_600);
        assert_eq!(&p[..], &14_600u32.to_le_bytes());
    }

    #[test]
    fn host_messages() {
        assert_eq!(
            parse_host_message(PT_TERMINATION, &0x8003_0023u32.to_be_bytes()),
            Some(ControlEvent::Terminated {
                code: TERMINATION_GRACEFUL
            })
        );
        let mut rumble = vec![0u8; 4];
        rumble.extend_from_slice(&[1, 0, 0x34, 0x12, 0xff, 0xff]);
        assert_eq!(
            parse_host_message(PT_RUMBLE, &rumble),
            Some(ControlEvent::Rumble {
                controller: 1,
                low: 0x1234,
                high: 0xffff
            })
        );
        assert_eq!(
            parse_host_message(PT_HDR_MODE, &[1]),
            Some(ControlEvent::HdrMode {
                enabled: true,
                metadata: None
            })
        );
        assert_eq!(parse_host_message(0x9999, &[]), None);
    }

    #[test]
    fn reads_sunshine_hdr_fields_without_optional_full_frame_luminance() {
        let metadata = HdrStaticMetadata([
            0x98, 0x08, 0x34, 0x12, 0x88, 0x13, 0x01, 0x01, 0x33, 0x01, 0x14, 0x22, 0x10, 0x01, 0x00, 0x22, 0xe8, 0x03,
            0x05, 0x00, 0x20, 0x03, 0x90, 0x01,
        ]);
        let mut payload = vec![1];
        payload.extend(metadata.0);
        payload.extend(100u16.to_le_bytes()); // Optional display full-frame luminance.
        for len in [25, 27] {
            assert_eq!(
                parse_host_message(PT_HDR_MODE, &payload[..len]),
                Some(ControlEvent::HdrMode {
                    enabled: true,
                    metadata: Some(metadata)
                })
            );
        }
        assert_eq!(
            parse_host_message(PT_HDR_MODE, &payload[..24]),
            Some(ControlEvent::HdrMode {
                enabled: true,
                metadata: None
            })
        );
        payload[0] = 0;
        assert_eq!(
            parse_host_message(PT_HDR_MODE, &payload),
            Some(ControlEvent::HdrMode {
                enabled: false,
                metadata: None
            })
        );
        assert_eq!(parse_host_message(PT_HDR_MODE, &[]), None);
    }

    #[test]
    fn a_media_offer_is_a_port_a_gap_and_a_ticket() {
        let mut payload = vec![0x83, 0xbb, 0xe8, 0x03, 0, 0];
        payload.extend([0xab; 16]);
        let offer = MediaOffer {
            port: 48003,
            longest_gap: Duration::from_secs(1),
            ticket: [0xab; 16],
        };
        assert_eq!(
            parse_host_message(PT_MEDIA_OFFER, &payload),
            Some(ControlEvent::MediaOffer(offer))
        );
        assert!(!format!("{offer:?}").contains("171"), "{offer:?}");
        assert_eq!(parse_host_message(PT_MEDIA_OFFER, &payload[..21]), None);
        payload[..2].fill(0);
        assert_eq!(parse_host_message(PT_MEDIA_OFFER, &payload), None);
    }
}
