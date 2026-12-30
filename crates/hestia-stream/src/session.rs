//! Brings the pieces up in moonlight-common-c's order — RTSP handshake,
//! control stream connect + START, video, audio, input — and supervises them.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use log::{info, warn};

use crate::audio::{AudioConfig, AudioCounters, AudioReceiver};
use crate::bitrate;
use crate::control::{ControlEvent, ControlStream, TERMINATION_GRACEFUL};
use crate::input::{self, InputEvent};
use crate::microphone::MicrophoneSender;
use crate::rtsp::{self, HandshakeConfig, Negotiated};
use crate::sdp;
use crate::sink::{AudioSink, HdrMetadataSource, MediaOfferAnswer, MediaOfferRequester, MediaPause, VideoSink};
use crate::video::{RoundTrip, VideoConfig, VideoCounters, VideoFeedback, VideoReceiver};
use crate::{APP_CLOSED, SessionListener, StreamConfig, StreamError, StreamEvent, StreamStage, StreamStats};

enum SessionFeedback {
    Control(ControlEvent),
    Video(VideoFeedback),
    Stop,
}

const STATS_INTERVAL: Duration = Duration::from_secs(1);

pub struct StreamSession {
    negotiated: Negotiated,
    control: Arc<ControlStream>,
    video: Option<VideoReceiver>,
    audio: Option<AudioReceiver>,
    microphone: Option<Arc<MicrophoneSender>>,
    stop: Arc<AtomicBool>,
    feedback: Sender<SessionFeedback>,
    supervisor: Option<JoinHandle<()>>,
}

impl StreamSession {
    pub fn start(
        config: StreamConfig,
        mut video_sink: Box<dyn VideoSink>,
        audio_sink: Box<dyn AudioSink>,
        listener: Arc<dyn SessionListener>,
    ) -> Result<Self, StreamError> {
        let stage = |s: StreamStage| listener.on_event(StreamEvent::StageStarting(s));
        let fail = |s: StreamStage, e: String| {
            listener.on_event(StreamEvent::StageFailed(s, e.clone()));
            e
        };

        stage(StreamStage::Rtsp);
        let offer = HandshakeConfig {
            session_url: config.session_url.clone(),
            server_codec_modes: config.server_codec_modes,
            remote_input_key: config.remote_input_key,
            width: config.width,
            height: config.height,
            fps: config.fps,
            bitrate_kbps: config.bitrate_kbps,
            metered_cap_kbps: config.metered_cap_kbps,
            packet_size: config.packet_size,
            formats: config.video_formats.clone(),
            hdr10plus_codecs: config.hdr10plus_codecs.clone(),
            media_encryption: config.media_encryption,
            hevc_dolby_vision: config.hevc_dolby_vision,
            hdr_game_peak_nits: config.hdr_game_peak_nits,
            audio_channels: config.audio_channels,
            audio_channel_mask: config.audio_channel_mask,
            microphone: config.microphone,
            streaming_remotely: config.streaming_remotely,
            cursor_mode: config.cursor_mode,
        };
        let negotiated = rtsp::handshake_with_decoder(
            &offer,
            |format, dolby| video_sink.prepare_format(format, config.width, config.height, config.fps, dolby),
            &|| listener.wanted(),
        )
        .map_err(|e| StreamError::Rtsp(fail(StreamStage::Rtsp, e.to_string())))?;

        stage(StreamStage::Control);
        let encrypted_control = negotiated.encryption_enabled & sdp::SS_ENC_CONTROL_V2 != 0;
        let mut control = ControlStream::connect_from(
            negotiated.endpoint(negotiated.control_port),
            negotiated.local,
            negotiated.control_connect_data,
            config.remote_input_key,
            encrypted_control,
        )
        .map_err(|e| StreamError::Io(fail(StreamStage::Control, format!("control stream: {e}"))))?;
        let (feedback, events) = mpsc::channel();
        let control_feedback = feedback.clone();
        let hdr_metadata = negotiated.video_format.ten_bit.then(HdrMetadataSource::default);
        if let Some(source) = &hdr_metadata {
            video_sink.attach_hdr_metadata(source.clone());
        }
        let media_offer = MediaOfferAnswer::default();
        let answer = Arc::clone(&media_offer);
        control
            .run_with_events(move |event| {
                if let ControlEvent::MediaOffer(offer) = &event {
                    *answer.lock().unwrap_or_else(|p| p.into_inner()) = Some(*offer);
                }
                if let (Some(source), ControlEvent::HdrMode { enabled, metadata }) = (&hdr_metadata, &event) {
                    *source.lock().unwrap_or_else(|p| p.into_inner()) = crate::sink::HostHdr {
                        enabled: Some(*enabled),
                        metadata: *metadata,
                    };
                }
                let _ = control_feedback.send(SessionFeedback::Control(event));
            })
            .map_err(|e| StreamError::Io(fail(StreamStage::Control, e.to_string())))?;
        control
            .start()
            .map_err(|e| StreamError::Io(fail(StreamStage::Control, format!("START: {e}"))))?;
        let control = Arc::new(control);

        let audio_paused = Arc::new(AtomicBool::new(false));
        if encrypted_control {
            // Not kept alive by the sink: the connection ends with its last handle.
            let control = Arc::downgrade(&control);
            let asking = control.clone();
            video_sink.attach_media_offers(MediaOfferRequester::new(media_offer, move || {
                if let Some(control) = asking.upgrade()
                    && let Err(e) = control.request_media_offer()
                {
                    warn!("could not ask for a new media offer: {e}");
                }
            }));
            let audio_paused = audio_paused.clone();
            video_sink.attach_media_pause(MediaPause::new(move |tracks| {
                audio_paused.store(tracks.audio, Ordering::Relaxed);
                if let Some(control) = control.upgrade()
                    && let Err(e) = control.pause_media(tracks)
                {
                    warn!("could not pause or resume the GameStream copy: {e}");
                }
            }));
        }

        stage(StreamStage::Video);
        let announced_packet_size = if negotiated.encryption_enabled & sdp::SS_ENC_VIDEO != 0 {
            negotiated.packet_size - sdp::ENC_VIDEO_HEADER_LEN
        } else {
            negotiated.packet_size
        };
        let video_feedback = feedback.clone();
        let queued_fec_reports = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let queued_fec = queued_fec_reports.clone();
        let round_trip = Arc::new(RoundTrip::default());
        let other_route = video_sink.other_route();
        let video = VideoReceiver::start_with_events(
            VideoConfig {
                report_fec: negotiated.supports_fec_status,
                remote: negotiated.endpoint(negotiated.video_port),
                local: negotiated.local,
                ping_payload: negotiated.video_ping_payload,
                packet_size: announced_packet_size,
                format: negotiated.video_format,
                hdr10plus: negotiated.hdr10plus,
                hevc_dolby_vision: negotiated.hevc_dolby_vision,
                width: config.width,
                height: config.height,
                fps: config.fps,
                decrypt_key: (negotiated.encryption_enabled & sdp::SS_ENC_VIDEO != 0)
                    .then_some(config.remote_input_key),
                round_trip: round_trip.clone(),
                show_through_loss: config.show_video_through_loss,
            },
            video_sink,
            move |event| {
                // Only this video receiver enqueues block reports. Limit diagnostic traffic
                // while keeping IDR requests and session events independent of that budget.
                if matches!(event, VideoFeedback::FecStatus(_)) {
                    if queued_fec.load(Ordering::Relaxed) >= 16 {
                        return;
                    }
                    queued_fec.fetch_add(1, Ordering::Relaxed);
                }
                let _ = video_feedback.send(SessionFeedback::Video(event));
            },
        )
        .map_err(|e| StreamError::Io(fail(StreamStage::Video, e.to_string())))?;

        stage(StreamStage::Audio);
        let audio = match AudioReceiver::start(
            AudioConfig {
                remote: negotiated.endpoint(negotiated.audio_port),
                local: negotiated.local,
                ping_payload: negotiated.audio_ping_payload,
                format: negotiated.audio_format,
                decrypt: negotiated
                    .audio_encrypted
                    .then_some((config.remote_input_key, config.remote_input_key_id)),
                paused: audio_paused,
            },
            audio_sink,
        ) {
            Ok(a) => Some(a),
            Err(e) => {
                // Audio failing shouldn't kill an otherwise working stream.
                warn!("audio disabled: {e}");
                listener.on_event(StreamEvent::StageFailed(StreamStage::Audio, e.to_string()));
                None
            }
        };

        let microphone = negotiated.microphone_port.and_then(|port| {
            MicrophoneSender::new(
                negotiated.endpoint(port),
                negotiated.local,
                config.remote_input_key,
                config.remote_input_key_id,
            )
            .map(Arc::new)
            .map_err(|e| warn!("microphone disabled: {e}"))
            .ok()
        });

        stage(StreamStage::Input);
        // Wiggle the mouse to wake the host display, like Moonlight does.
        for (dx, dy) in [(1, 1), (-1, -1)] {
            for p in input::encode(&InputEvent::MouseMove { dx, dy }) {
                let _ = control.send_input(&p);
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        // Adaptive bitrate: the settings' zero means adaptive. The controller
        // starts at the same band value the announce asked the host for, so
        // the first recommendation continues from there instead of restarting.
        // A metered cap pulls that start and the ceiling down together.
        // A codec without a band (PyroWave) gets no controller: its session
        // stays on the host's own default rate.
        let adaptive_bitrate = if config.bitrate_kbps == 0 {
            bitrate::BitrateController::new(
                &negotiated.video_format,
                config.width,
                config.height,
                config.fps,
                config.metered_cap_kbps,
            )
        } else {
            None
        };
        // The stats target in fixed mode: the configured rate. Adaptive
        // sessions report the controller's current value instead; a band-less
        // codec in adaptive mode reports nothing (the host's default, which
        // the client never learns).
        let launch_target_kbps = if config.bitrate_kbps > 0 {
            Some(config.bitrate_kbps)
        } else {
            None
        };
        // The connection has just measured it, so a keyframe lost in the first
        // second is asked for again at this link's pace too.
        if let Some((rtt, variance)) = control.measured_round_trip() {
            round_trip.set(rtt, variance);
        }
        let supervisor = {
            let control = control.clone();
            let stop = stop.clone();
            let listener = listener.clone();
            let counters = video.counters.clone();
            std::thread::Builder::new()
                .name("hestia-session".into())
                .spawn(move || {
                    let mut last_loss_sent = None;
                    let mut last_lost_reported = 0u64;
                    let mut last_recovered_reported = 0u64;
                    // Frames and packets seen at the last stats tick — the
                    // stall gate's comparison point (see the adaptive-bitrate
                    // block).
                    let mut last_frames_seen = counters.frames.load(Ordering::Relaxed);
                    let mut last_packets_seen = counters.packets.load(Ordering::Relaxed);
                    let mut bitrate_controller = adaptive_bitrate;
                    let mut last_stats = Instant::now();
                    // Latest input-echo round trip (chain-audit P8), microseconds.
                    // Updated from the control-event arm below, read on the stats tick.
                    let mut input_rtt_us = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let wait = STATS_INTERVAL.saturating_sub(last_stats.elapsed());
                        let event = events.recv_timeout(wait);
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let dropped = matches!(
                            event,
                            Ok(SessionFeedback::Video(VideoFeedback::VideoStalled)
                                | SessionFeedback::Control(ControlEvent::ConnectionLost))
                        );
                        let (reason, graceful) = match event {
                            // The video loop keeps one IDR request in flight.
                            Ok(SessionFeedback::Video(VideoFeedback::NeedIdr { loss_detected_at })) => {
                                if let Err(e) = control.request_idr() {
                                    counters.recovery.send_errors.fetch_add(1, Ordering::Relaxed);
                                    warn!("could not request a video keyframe: {e}");
                                } else if let Some(loss) = loss_detected_at
                                    && Some(loss) != last_loss_sent
                                {
                                    last_loss_sent = Some(loss);
                                    let us = loss.elapsed().as_micros() as u64;
                                    counters.recovery.loss_to_send_us.fetch_add(us, Ordering::Relaxed);
                                    counters.recovery.max_loss_to_send_us.fetch_max(us, Ordering::Relaxed);
                                    counters.recovery.loss_sends.fetch_add(1, Ordering::Relaxed);
                                }
                                (None, false)
                            }
                            Ok(SessionFeedback::Video(VideoFeedback::FecStatus(status))) => {
                                queued_fec_reports.fetch_sub(1, Ordering::Relaxed);
                                if control.report_fec(status).is_ok() {
                                    counters.fec_reports_sent.fetch_add(1, Ordering::Relaxed);
                                }
                                (None, false)
                            }
                            Ok(SessionFeedback::Video(VideoFeedback::FirstFrame)) => {
                                listener.on_event(StreamEvent::FirstFrame);
                                (None, false)
                            }
                            Ok(SessionFeedback::Video(VideoFeedback::DolbyVisionMetadata)) => {
                                listener.on_event(StreamEvent::DolbyVisionMetadata);
                                (None, false)
                            }
                            Ok(SessionFeedback::Video(VideoFeedback::Hdr10PlusMetadata)) => {
                                listener.on_event(StreamEvent::Hdr10PlusMetadata);
                                (None, false)
                            }
                            Ok(SessionFeedback::Video(VideoFeedback::NoVideo)) => {
                                (Some("no video received from the host".into()), false)
                            }
                            Ok(SessionFeedback::Video(VideoFeedback::VideoStalled)) => {
                                (Some("video stopped arriving from the host".into()), false)
                            }
                            Ok(SessionFeedback::Video(VideoFeedback::SocketFailed(e))) => {
                                (Some(format!("video socket failed: {e}")), false)
                            }
                            Ok(SessionFeedback::Video(VideoFeedback::SinkFailed(reason))) => (Some(reason), false),
                            Ok(SessionFeedback::Control(ControlEvent::Terminated { code })) => {
                                let graceful = code == TERMINATION_GRACEFUL || code == 0;
                                info!("host ended the stream (code {code:#x})");
                                let reason = if graceful {
                                    APP_CLOSED.into()
                                } else {
                                    format!("the host ended the stream (error {code:#010x})")
                                };
                                (Some(reason), graceful)
                            }
                            Ok(SessionFeedback::Control(ControlEvent::ConnectionLost)) => {
                                (Some("lost the connection to the host".into()), false)
                            }
                            Ok(SessionFeedback::Control(ControlEvent::SocketFailed(e))) => {
                                (Some(format!("control socket failed: {e}")), false)
                            }
                            Ok(SessionFeedback::Control(ControlEvent::Rumble { controller, low, high })) => {
                                listener.on_event(StreamEvent::Rumble {
                                    gamepad: controller as u8,
                                    low,
                                    high,
                                });
                                (None, false)
                            }
                            Ok(SessionFeedback::Control(ControlEvent::MotionRate { controller, sensor, hz })) => {
                                listener.on_event(StreamEvent::MotionRate {
                                    gamepad: controller as u8,
                                    sensor,
                                    hz,
                                });
                                (None, false)
                            }
                            Ok(SessionFeedback::Control(ControlEvent::HdrMode { enabled, .. })) => {
                                listener.on_event(StreamEvent::HdrMode(enabled));
                                (None, false)
                            }
                            Ok(SessionFeedback::Control(ControlEvent::InputRtt { rtt_us })) => {
                                input_rtt_us = rtt_us;
                                (None, false)
                            }
                            Ok(SessionFeedback::Control(ControlEvent::CursorState {
                                x,
                                y,
                                width,
                                height,
                                visible,
                                position_valid,
                            })) => {
                                listener.on_event(StreamEvent::CursorState {
                                    x,
                                    y,
                                    width,
                                    height,
                                    visible,
                                    position_valid,
                                });
                                (None, false)
                            }
                            Ok(SessionFeedback::Control(
                                ControlEvent::TriggerRumble { .. } | ControlEvent::MediaOffer(_),
                            ))
                            | Err(RecvTimeoutError::Timeout) => (None, false),
                            Ok(SessionFeedback::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                        };
                        if let Some(reason) = reason {
                            listener.on_event(StreamEvent::Terminated {
                                reason,
                                graceful,
                                dropped,
                            });
                            return;
                        }
                        if last_stats.elapsed() >= STATS_INTERVAL {
                            // While the other route plays, losses here do not touch the picture.
                            let other_route_played = other_route
                                .as_ref()
                                .and_then(|other| other.last_picture())
                                .is_some_and(|at| at > last_stats);
                            let interval_ms = last_stats.elapsed().as_millis() as u32;
                            last_stats = Instant::now();
                            // FEC status reports say nothing about frames that
                            // never reached us at all, which is what a socket
                            // overflow looks like. Report what we counted lost,
                            // scaled to packets by what a frame costs us on
                            // average. Hermes only logs it; its parity follows
                            // the FEC status reports.
                            let frames = counters.frames.load(Ordering::Relaxed);
                            let lost = counters.lost_frames.load(Ordering::Relaxed);
                            let lost_delta = lost.wrapping_sub(last_lost_reported);
                            last_lost_reported = lost;
                            let packets = counters.packets.load(Ordering::Relaxed);
                            let per_frame = if frames > 0 { packets / frames.max(1) } else { 0 };
                            if lost_delta > 0 && !other_route_played {
                                let count = lost_delta.saturating_mul(per_frame.max(1)) as u32;
                                if let Err(e) = control.report_loss_stats(
                                    count,
                                    interval_ms,
                                    counters.last_good_frame.load(Ordering::Relaxed),
                                ) {
                                    warn!("could not report video loss: {e}");
                                } else {
                                    counters.loss_stats_sent.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            // The video loop times keyframe requests from it.
                            if let Some((rtt, variance)) = control.measured_round_trip() {
                                round_trip.set(rtt, variance);
                            }
                            let (rtt, rtt_var) = control.round_trip();
                            // Adaptive bitrate: steer from this tick's link
                            // measurements. The controller owns the rate model;
                            // a change goes to the host (which rebuilds the
                            // encoder and resyncs with a keyframe) and into the
                            // report as a flight-recorder entry.
                            //
                            // Stream-stall gate: a second in which no packet
                            // arrived describes a pipeline that is not
                            // producing — a network outage, a host pause, a
                            // still desktop, an encoder-restart gap — rather
                            // than the link. Hold the tick instead: stale or
                            // artifact measurements must not drift the baseline
                            // or steer the rate. Packets without a single
                            // frame to show are the opposite, a link that
                            // cannot carry the rate, and count as loss.
                            let frames_now = counters.frames.load(Ordering::Relaxed);
                            let frames_delta = frames_now.wrapping_sub(last_frames_seen);
                            last_frames_seen = frames_now;
                            let packets_delta = packets.wrapping_sub(last_packets_seen);
                            last_packets_seen = packets;
                            if let Some(controller) = bitrate_controller.as_mut() {
                                let recovered = counters.recovered.load(Ordering::Relaxed);
                                let recovered_delta = recovered.wrapping_sub(last_recovered_reported);
                                last_recovered_reported = recovered;
                                let sample = bitrate::BitrateSample {
                                    rtt_ms: rtt,
                                    rtt_variance_ms: rtt_var,
                                    lost_frames_delta: lost_delta,
                                    recovered_packets_delta: recovered_delta,
                                };
                                if let Some(change) = sample
                                    .for_second(frames_delta, packets_delta)
                                    .filter(|_| !other_route_played)
                                    .and_then(|sample| controller.tick(&sample))
                                {
                                    info!(
                                        "adaptive bitrate: {} -> {} kbps ({}, rtt {} ms)",
                                        change.from_kbps,
                                        change.to_kbps,
                                        change.trigger.as_str(),
                                        change.rtt_ms
                                    );
                                    if let Err(e) = control.report_bitrate(change.to_kbps) {
                                        warn!("could not send the recommended bitrate: {e}");
                                    }
                                    listener.on_event(StreamEvent::BitrateAdaptation {
                                        from_kbps: change.from_kbps,
                                        to_kbps: change.to_kbps,
                                        trigger: change.trigger.as_str(),
                                        rtt_ms: change.rtt_ms,
                                    });
                                }
                            }
                            listener.on_event(StreamEvent::Stats(StreamStats {
                                frames: counters.frames.load(Ordering::Relaxed),
                                packets: counters.packets.load(Ordering::Relaxed),
                                bytes: counters.bytes.load(Ordering::Relaxed),
                                recovered_packets: counters.recovered.load(Ordering::Relaxed),
                                lost_frames: counters.lost_frames.load(Ordering::Relaxed),
                                dropped_waiting_idr: counters.dropped_waiting_idr.load(Ordering::Relaxed),
                                idr_requests: counters.recovery.requests(),
                                rtt_ms: rtt,
                                rtt_variance_ms: rtt_var,
                                input_rtt_us,
                                host_latency_us: counters.host_latency_us.load(Ordering::Relaxed),
                                host_latency_frames: counters.host_latency_frames.load(Ordering::Relaxed),
                                target_kbps: bitrate_controller
                                    .as_ref()
                                    .map(|controller| controller.current_kbps())
                                    .or(launch_target_kbps),
                            }));
                        }
                    }
                })
                .map_err(|e| StreamError::Io(e.to_string()))?
        };

        listener.on_event(StreamEvent::Connected);
        Ok(Self {
            negotiated,
            control,
            video: Some(video),
            audio,
            microphone,
            stop,
            feedback,
            supervisor: Some(supervisor),
        })
    }

    pub fn negotiated(&self) -> &Negotiated {
        &self.negotiated
    }

    pub fn video_counters(&self) -> Option<Arc<VideoCounters>> {
        self.video.as_ref().map(|video| video.counters.clone())
    }

    pub fn audio_counters(&self) -> Option<Arc<AudioCounters>> {
        self.audio.as_ref().map(|audio| audio.counters.clone())
    }

    /// Where to send this device's microphone; `None` if the configuration
    /// did not ask for it or the host does not take it.
    pub fn microphone(&self) -> Option<Arc<MicrophoneSender>> {
        self.microphone.clone()
    }

    pub fn send_input(&self, event: &InputEvent) {
        for p in input::encode_for_host(event, self.negotiated.controller_protocol) {
            if let Err(e) = self.control.send_input(&p) {
                warn!("input send failed: {e}");
                break;
            }
        }
    }

    pub fn request_keyframe(&self) {
        let _ = self.control.request_idr();
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(s) = self.supervisor.take() {
            let _ = self.feedback.send(SessionFeedback::Stop);
            let _ = s.join();
        }
        if let Some(v) = self.video.take() {
            v.stop();
        }
        if let Some(a) = self.audio.take() {
            a.stop();
        }
        // The control stream disconnects when its last handle drops.
    }
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_route::OtherRoute;
    use crate::mock_host::MockHost;
    use crate::sink::{AudioFormat, EncodedFrame, SubmitResult, VideoCodec, VideoFormat};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    struct Collect(Arc<Mutex<Vec<EncodedFrame>>>);
    impl VideoSink for Collect {
        fn setup(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
            Ok(())
        }
        fn submit(&mut self, frame: EncodedFrame) -> SubmitResult {
            self.0.lock().unwrap().push(frame);
            SubmitResult::Ok
        }
    }
    struct NoAudio;
    impl AudioSink for NoAudio {
        fn setup(&mut self, _: &AudioFormat) -> Result<(), String> {
            Ok(())
        }
        fn submit(&mut self, _: &[u8]) {}
    }
    struct Events(Mutex<Vec<StreamEvent>>);
    impl SessionListener for Events {
        fn on_event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn frame(i: usize, len: usize) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, if i == 0 { 0x65 } else { 0x41 }];
        v.extend((0..len).map(|b| ((b * 13 + i) as u8) | 1));
        v
    }

    fn test_config(host: &MockHost, key: [u8; 16]) -> StreamConfig {
        StreamConfig {
            session_url: crate::SessionUrl::parse(&format!("rtsp://{}", host.rtsp_addr), "localhost").unwrap(),
            server_codec_modes: 1,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 10_000,
            metered_cap_kbps: 0,
            packet_size: 1392,
            video_formats: vec![VideoFormat {
                codec: VideoCodec::H264,
                ten_bit: false,
                yuv444: false,
            }],
            hdr10plus_codecs: Vec::new(),
            media_encryption: crate::MediaEncryptionPolicy::Automatic,
            hevc_dolby_vision: false,
            hdr_game_peak_nits: None,
            audio_channels: 2,
            audio_channel_mask: 3,
            microphone: false,
            remote_input_key: key,
            remote_input_key_id: 7,
            streaming_remotely: false,
            show_video_through_loss: false,
            cursor_mode: false,
        }
    }

    #[test]
    fn host_hdr_mode_reaches_only_a_ten_bit_sink() {
        struct HdrSink(Arc<Mutex<Option<HdrMetadataSource>>>);

        impl VideoSink for HdrSink {
            fn attach_hdr_metadata(&mut self, source: HdrMetadataSource) {
                *self.0.lock().unwrap() = Some(source);
            }

            fn setup(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
                Ok(())
            }

            fn submit(&mut self, _: EncodedFrame) -> SubmitResult {
                SubmitResult::Ok
            }
        }

        let key = [0x31; 16];
        let metadata = crate::sink::HdrStaticMetadata([42; 24]);
        for (ten_bit, enabled) in [(true, true), (true, false), (false, true)] {
            let host = MockHost::start_hdr(key, (enabled, metadata.0));
            let mut config = test_config(&host, key);
            if ten_bit {
                config.server_codec_modes = 0x200; // HEVC Main 10.
                config.video_formats[0].codec = VideoCodec::Hevc;
                config.video_formats[0].ten_bit = true;
            }
            let sink_metadata = Arc::new(Mutex::new(None));
            let events = Arc::new(Events(Mutex::new(Vec::new())));
            let _session = StreamSession::start(
                config,
                Box::new(HdrSink(sink_metadata.clone())),
                Box::new(NoAudio),
                events.clone(),
            )
            .expect("session starts");
            let deadline = Instant::now() + Duration::from_secs(3);
            while !events
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|event| matches!(event, StreamEvent::HdrMode(on) if *on == enabled))
            {
                assert!(Instant::now() < deadline, "host HDR mode event missing");
                std::thread::sleep(Duration::from_millis(10));
            }
            let source = sink_metadata.lock().unwrap().clone();
            assert_eq!(
                source.map(|source| *source.lock().unwrap()),
                ten_bit.then_some(crate::sink::HostHdr {
                    enabled: Some(enabled),
                    metadata: enabled.then_some(metadata)
                })
            );
        }
    }

    #[test]
    fn end_to_end_against_mock_host() {
        assert_mock_route(std::net::Ipv4Addr::LOCALHOST.into());
    }

    #[test]
    fn end_to_end_against_ipv6_mock_host() {
        use std::net::{Ipv6Addr, TcpListener};
        if TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
            assert_mock_route(Ipv6Addr::LOCALHOST.into());
        }
    }

    #[test]
    fn a_stream_ends_without_waiting_for_the_next_ping() {
        let key = [0x42u8; 16];
        let mut slowest = Duration::ZERO;
        for i in 0..3 {
            let host = MockHost::stall_video(key, vec![frame(0, 300)], 1392);
            let events = Arc::new(Events(Mutex::new(Vec::new())));
            let video = Box::new(Collect(Default::default()));
            let session = StreamSession::start(test_config(&host, key), video, Box::new(NoAudio), events).unwrap();
            // At different times between two pings.
            std::thread::sleep(Duration::from_millis(20 + 130 * i));
            let started = std::time::Instant::now();
            session.stop();
            slowest = slowest.max(started.elapsed());
        }
        assert!(slowest < Duration::from_millis(300), "{slowest:?}");
    }

    fn assert_mock_route(addr: std::net::IpAddr) {
        let key = [0x42u8; 16];
        let frames: Vec<Vec<u8>> = (0..5).map(|i| frame(i, 3000 + i * 2500)).collect();
        let host = MockHost::start_on(addr, key, frames.clone(), 1392);
        let got = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Events(Mutex::new(Vec::new())));
        let session = StreamSession::start(
            test_config(&host, key),
            Box::new(Collect(got.clone())),
            Box::new(NoAudio),
            events.clone(),
        )
        .expect("session starts");
        assert_eq!(session.negotiated().remote.ip(), addr);
        assert_eq!(session.negotiated().local.unwrap().ip(), addr);
        session.send_input(&InputEvent::Key {
            key: 0x41,
            pressed: true,
            modifiers: Default::default(),
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if events
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, StreamEvent::Terminated { .. }))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        session.stop();

        let evs = events.0.lock().unwrap().clone();
        assert!(evs.contains(&StreamEvent::Connected), "{evs:?}");
        assert!(evs.contains(&StreamEvent::FirstFrame), "{evs:?}");
        assert!(
            evs.iter().any(|e| matches!(
                e,
                StreamEvent::Terminated {
                    graceful: true,
                    dropped: false,
                    ..
                }
            )),
            "{evs:?}"
        );
        let received = got.lock().unwrap();
        assert_eq!(received.len(), frames.len(), "every frame recovered through FEC");
        for (r, f) in received.iter().zip(&frames) {
            assert_eq!(&r.data, f);
        }
        assert!(received[0].keyframe);

        let announce = host.announce.lock().unwrap().clone().expect("ANNOUNCE received");
        assert!(announce.contains("a=x-nv-video[0].clientViewportWd:1280 \r\n"));
        assert!(announce.contains("a=x-ss-general.encryptionEnabled:1 \r\n"));
        let messages = host.control_messages.lock().unwrap();
        let types: Vec<u16> = messages.iter().map(|(t, _)| *t).collect();
        assert_eq!(
            &types[..2],
            &[crate::control::PT_REQUEST_IDR, crate::control::PT_START_B],
            "START A/B first"
        );
        assert!(types.contains(&crate::control::PT_PERIODIC_PING));
        let reports: Vec<_> = messages.iter().filter(|(ty, _)| *ty == 0x5502).collect();
        assert_eq!(reports.len(), frames.len());
        for (index, (_, payload)) in reports.iter().enumerate() {
            assert_eq!(payload.len(), 21);
            assert_eq!(u32::from_be_bytes(payload[..4].try_into().unwrap()), index as u32 + 1);
            assert_eq!(
                u16::from_be_bytes(payload[10..12].try_into().unwrap()),
                u16::from_be_bytes(payload[14..16].try_into().unwrap()) + 1
            );
            assert_eq!(&payload[16..18], &[0, 1]);
        }
        assert!(
            messages
                .iter()
                .any(|(t, p)| *t == crate::control::PT_INPUT && p.len() == 14),
            "keyboard input arrives decrypted"
        );
    }

    #[test]
    fn strict_media_policy_accepts_authenticated_video_datagrams() {
        let key = [9; 16];
        let frame = frame(0, 3000);
        let packet_size = (StreamConfig::LAN_PACKET_SIZE - sdp::ENC_VIDEO_HEADER_LEN) as usize;
        let host = MockHost::start_protected_video(key, vec![frame.clone()], packet_size);
        let mut config = test_config(&host, key);
        config.media_encryption = crate::MediaEncryptionPolicy::Require;
        let got = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Events(Mutex::new(Vec::new())));
        let session = StreamSession::start(config, Box::new(Collect(got.clone())), Box::new(NoAudio), events)
            .expect("host supports media encryption");
        assert_eq!(session.negotiated().encryption_enabled, 7);
        let deadline = Instant::now() + Duration::from_secs(3);
        while got.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "authenticated frame did not arrive");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(got.lock().unwrap()[0].data, frame);
    }

    #[test]
    fn the_microphone_goes_only_to_a_host_that_takes_it_and_when_asked() {
        let key = [0x27; 16];
        for (host_takes_it, wanted) in [(true, true), (true, false), (false, true)] {
            let host = if host_takes_it {
                MockHost::start_protected_video(key, vec![frame(0, 300)], 1392)
            } else {
                MockHost::start_on(std::net::Ipv4Addr::LOCALHOST.into(), key, vec![frame(0, 300)], 1392)
            };
            let mut config = test_config(&host, key);
            config.microphone = wanted;
            let session = StreamSession::start(
                config,
                Box::new(Collect(Arc::default())),
                Box::new(NoAudio),
                Arc::new(Events(Mutex::default())),
            )
            .unwrap();

            let microphone = session.microphone();
            assert_eq!(microphone.is_some(), host_takes_it && wanted);
            let announce = host.announce.lock().unwrap().clone().expect("ANNOUNCE received");
            let enabled: u32 = announce
                .split("x-ss-general.encryptionEnabled:")
                .nth(1)
                .and_then(|v| v.split_whitespace().next())
                .and_then(|v| v.parse().ok())
                .unwrap();
            assert_eq!(enabled & sdp::SS_ENC_MICROPHONE != 0, microphone.is_some());

            if let Some(microphone) = microphone {
                for (sequence, opus) in [b"first".as_slice(), b"second"].into_iter().enumerate() {
                    microphone.send(opus).unwrap();
                    let mut packet = [0; 1500];
                    let length = host.microphone.recv(&mut packet).unwrap();
                    let mut iv = [0; 16];
                    iv[..4].copy_from_slice(&(7 + sequence as u32).to_be_bytes());
                    assert_eq!(packet[2..4], (sequence as u16).to_le_bytes());
                    let heard = hestia_crypto::stream::cbc_decrypt_pkcs7(&key, &iv, &packet[12..length]);
                    assert_eq!(heard.as_deref(), Some(opus));
                }
            }
            session.stop();
        }
    }

    /// Starts a session, does `end` to it and returns the reason it ended
    /// with, and whether it counts as dropped.
    fn ended_after(end: impl FnOnce(&MockHost, &StreamSession)) -> (String, bool) {
        let key = [0x21; 16];
        let host = MockHost::stall_video(key, vec![frame(0, 3000)], 1392);
        let events = Arc::new(Events(Mutex::default()));
        let session = StreamSession::start(
            test_config(&host, key),
            Box::new(Collect(Arc::default())),
            Box::new(NoAudio),
            events.clone(),
        )
        .expect("session starts");
        end(&host, &session);
        let deadline = Instant::now() + Duration::from_secs(5);
        let ended = loop {
            let ended = events.0.lock().unwrap().iter().find_map(|event| match event {
                StreamEvent::Terminated { reason, dropped, .. } => Some((reason.clone(), *dropped)),
                _ => None,
            });
            if let Some(ended) = ended {
                break ended;
            }
            assert!(Instant::now() < deadline, "the session should have ended");
            std::thread::sleep(Duration::from_millis(10));
        };
        session.stop();
        ended
    }

    #[test]
    fn a_lost_control_connection_drops_the_session() {
        let ended = ended_after(|host, _| host.hang_up());
        assert_eq!(ended, ("lost the connection to the host".to_owned(), true));
    }

    #[test]
    fn a_control_socket_that_fails_here_is_not_a_drop() {
        let (reason, dropped) = ended_after(|_, session| session.control.block_socket());
        assert!(reason.starts_with("control socket failed: "), "{reason}");
        assert!(!dropped);
    }

    #[test]
    fn a_frozen_picture_lowers_the_adaptive_bitrate() {
        /// Always asks for a key frame, and the host never sends another one,
        /// so packets keep coming while no more frames can be shown.
        struct Frozen;
        impl VideoSink for Frozen {
            fn setup(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
                Ok(())
            }
            fn submit(&mut self, _: EncodedFrame) -> SubmitResult {
                SubmitResult::NeedKeyframe(crate::sink::KeyframeCause::Error)
            }
        }

        let key = [0x13; 16];
        // The host sends one every 5 ms: more than the wait below.
        let frames = (0..4000).map(|i| frame(i, 300)).collect();
        let host = MockHost::stall_video(key, frames, 1392);
        let mut config = test_config(&host, key);
        config.bitrate_kbps = 0;
        let start = bitrate::auto_start(&config.video_formats[0], config.width, config.height, config.fps);
        let session = StreamSession::start(
            config,
            Box::new(Frozen),
            Box::new(NoAudio),
            Arc::new(Events(Mutex::default())),
        )
        .expect("session starts");
        let deadline = Instant::now() + Duration::from_secs(15);
        let asked = loop {
            let asked = host
                .control_messages
                .lock()
                .unwrap()
                .iter()
                .find(|(ty, _)| *ty == crate::control::PT_BITRATE)
                .map(|(_, payload)| u32::from_le_bytes(payload[..4].try_into().unwrap()));
            if let Some(asked) = asked {
                break asked;
            }
            assert!(Instant::now() < deadline, "the rate should have been lowered");
            std::thread::sleep(Duration::from_millis(20));
        };
        session.stop();
        assert!(asked < start, "{asked} of {start} kbps");
    }

    #[test]
    fn losses_on_an_unused_copy_keep_the_adaptive_bitrate() {
        struct TwoRoutes(Option<Arc<OtherRoute>>);
        impl VideoSink for TwoRoutes {
            fn setup(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
                Ok(())
            }
            fn other_route(&self) -> Option<Arc<OtherRoute>> {
                self.0.clone()
            }
            fn submit(&mut self, _: EncodedFrame) -> SubmitResult {
                SubmitResult::Ok
            }
        }

        let key = [0x14; 16];
        let start = |other_route| {
            // A frame every 5 ms, and one lost every 100 ms.
            let frames = (0..4000)
                .map(|i| if i % 20 == 19 { Vec::new() } else { frame(i, 300) })
                .collect();
            let host = MockHost::stall_video(key, frames, 1392);
            let mut config = test_config(&host, key);
            config.bitrate_kbps = 0;
            let session = StreamSession::start(
                config,
                Box::new(TwoRoutes(other_route)),
                Box::new(NoAudio),
                Arc::new(Events(Mutex::default())),
            )
            .expect("session starts");
            (host, session)
        };
        let sent = |host: &MockHost, kind| {
            let messages = host.control_messages.lock().unwrap();
            messages.iter().filter(|(ty, _)| *ty == kind).count()
        };

        let other_route = Arc::new(OtherRoute::default());
        other_route.played(true, Instant::now());
        let (unused, on_other_route) = start(Some(other_route.clone()));
        let (host, session) = start(None);
        let deadline = Instant::now() + Duration::from_secs(15);
        while sent(&host, crate::control::PT_BITRATE) == 0 {
            assert!(Instant::now() < deadline, "the rate should have been lowered");
            other_route.played(false, Instant::now());
            std::thread::sleep(Duration::from_millis(10));
        }
        session.stop();
        assert!(sent(&host, crate::control::PT_LOSS_STATS) > 5);
        let lost = &on_other_route.video_counters().unwrap().lost_frames;
        assert!(lost.load(Ordering::Relaxed) > 50);
        on_other_route.stop();
        assert_eq!(sent(&unused, crate::control::PT_BITRATE), 0);
        assert_eq!(sent(&unused, crate::control::PT_LOSS_STATS), 0);
    }

    #[test]
    fn video_stall_ends_session_while_audio_and_control_continue() {
        struct CountAudio(Arc<AtomicUsize>);
        impl AudioSink for CountAudio {
            fn setup(&mut self, _: &AudioFormat) -> Result<(), String> {
                Ok(())
            }

            fn submit(&mut self, payload: &[u8]) {
                if !payload.is_empty() {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        struct Forward(Sender<StreamEvent>);
        impl SessionListener for Forward {
            fn on_event(&self, event: StreamEvent) {
                let _ = self.0.send(event);
            }
        }

        let key = [0x42u8; 16];
        let host = MockHost::stall_video(key, vec![frame(0, 3000)], 1392);
        let video_frames = Arc::new(Mutex::new(Vec::new()));
        let audio_packets = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let session = StreamSession::start(
            test_config(&host, key),
            Box::new(Collect(video_frames.clone())),
            Box::new(CountAudio(audio_packets.clone())),
            Arc::new(Forward(tx)),
        )
        .expect("session starts");

        let deadline = Instant::now() + Duration::from_secs(12);
        let mut audio_at_first_frame = None;
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("session should report a stall");
            match event {
                StreamEvent::FirstFrame => audio_at_first_frame = Some(audio_packets.load(Ordering::Relaxed)),
                StreamEvent::Terminated {
                    reason,
                    graceful,
                    dropped,
                } => {
                    assert!(!graceful);
                    assert!(dropped);
                    assert_eq!(reason, "video stopped arriving from the host");
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(video_frames.lock().unwrap().len(), 1);
        assert!(audio_packets.load(Ordering::Relaxed) > audio_at_first_frame.expect("video played"));
        let types: Vec<_> = host
            .control_messages
            .lock()
            .unwrap()
            .iter()
            .map(|(ty, _)| *ty)
            .collect();
        let mut requests = types
            .iter()
            .enumerate()
            .filter(|(_, ty)| **ty == crate::control::PT_REQUEST_IDR);
        requests.next().expect("START A");
        let (probe, _) = requests.next().expect("IDR probe for stalled video");
        assert!(types[probe + 1..].contains(&crate::control::PT_PERIODIC_PING));
        session.stop();
    }

    #[test]
    fn a_sink_with_another_route_can_pause_the_hosts_copy_and_get_a_new_ticket() {
        type Handles = (Option<MediaPause>, Option<MediaOfferRequester>);
        struct Pausing(Arc<Mutex<Handles>>);
        impl VideoSink for Pausing {
            fn attach_media_pause(&mut self, pause: MediaPause) {
                self.0.lock().unwrap().0 = Some(pause);
            }
            fn attach_media_offers(&mut self, requester: MediaOfferRequester) {
                self.0.lock().unwrap().1 = Some(requester);
            }
            fn setup(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
                assert!(self.0.lock().unwrap().0.is_some());
                Ok(())
            }
            fn submit(&mut self, _: EncodedFrame) -> SubmitResult {
                SubmitResult::Ok
            }
        }

        let key = [0x17; 16];
        let host = MockHost::start_on(std::net::Ipv4Addr::LOCALHOST.into(), key, vec![frame(0, 300)], 1392);
        let handles: Arc<Mutex<Handles>> = Arc::default();
        let session = StreamSession::start(
            test_config(&host, key),
            Box::new(Pausing(handles.clone())),
            Box::new(NoAudio),
            Arc::new(Events(Mutex::default())),
        )
        .expect("session starts");
        let (pause, offers) = std::mem::take(&mut *handles.lock().unwrap());
        let (pause, offers) = (pause.unwrap(), offers.unwrap());
        let tracks = |video, audio| crate::sink::PausedTracks { video, audio };
        pause.set(tracks(true, false));
        pause.set(tracks(true, true));
        pause.set(tracks(false, false));
        let sent = || -> Vec<Vec<u8>> {
            let messages = host.control_messages.lock().unwrap();
            let messages = messages.iter().filter(|(kind, _)| *kind == 0x5508);
            messages.map(|(_, payload)| payload.clone()).collect()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while sent().len() < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sent(), [[1], [3], [0]]);

        // Each request gets its own answer.
        for _ in 0..2 {
            assert_eq!(offers.answer(), None);
            offers.request();
            let answer = loop {
                assert!(Instant::now() < deadline, "no answer");
                std::thread::sleep(Duration::from_millis(5));
                if let Some(answer) = offers.answer() {
                    break answer;
                }
            };
            assert_eq!((answer.port, answer.ticket), (0x0707, [7; 16]));
        }

        // The session ends although the sink still holds this.
        let control = Arc::downgrade(&session.control);
        session.stop();
        assert!(control.upgrade().is_none());
        pause.set(tracks(true, true));
    }
}
