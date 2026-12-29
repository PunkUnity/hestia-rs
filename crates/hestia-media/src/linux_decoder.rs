//! Keep H.264 available even on hardware that only accepts other codecs.
//! Never feed a negotiated HEVC or AV1 stream to the H.264 decoder.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use hestia_stream::sink::HdrMetadataSource;

use crate::decode::FrameTiming;
use crate::native_picture::GpuOutput;
use crate::software_h264::OpenH264Decoder;
use crate::{
    Colorimetry, DecodeStats, DecodedFrame, DecoderChoice, EncodedFrame, FrameDecoder, VideoCodec, VideoFormat,
};

pub(crate) fn with_fallback(
    (decoder, mut formats): DecoderChoice,
    colorimetry: Colorimetry,
    gpu: Option<Arc<GpuOutput>>,
) -> DecoderChoice {
    for format in OpenH264Decoder::formats() {
        if !formats.contains(&format) {
            formats.push(format);
        }
    }
    (Box::new(LinuxDecoder::new(decoder, colorimetry, gpu, true)), formats)
}

/// `decoder` alone, for Strict GPU-only: opened again when it is stuck, and
/// never replaced by OpenH264.
pub(crate) fn without_fallback(decoder: Box<dyn FrameDecoder>, colorimetry: Colorimetry) -> Box<dyn FrameDecoder> {
    Box::new(LinuxDecoder::new(decoder, colorimetry, None, false))
}

struct LinuxDecoder {
    decoder: Box<dyn FrameDecoder>,
    colorimetry: Colorimetry,
    gpu: Option<Arc<GpuOutput>>,
    // Handed to the software decoder too, so it starts where the hardware
    // one was left.
    stats: Option<Arc<DecodeStats>>,
    config: Option<(VideoFormat, u32, u32, u32)>,
    /// OpenH264 may take H.264 over.
    software: bool,
    can_retry: bool,
    /// Keyframes in a row that did not decode.
    failed_keyframes: u32,
    /// When it was last opened again.
    reopened: Option<Instant>,
    /// Why this decoder stopped, when it was not the hardware one's word.
    failed: Option<String>,
}

/// Keyframes in a row that a decoder may fail before it is opened again: its
/// session may be lost, with the driver or the GPU restarted.
const REOPEN_AFTER: u32 = 3;
/// One that breaks again this soon stays broken. The stream ends with the
/// reason instead of showing a picture now and then.
const REOPEN_GAP: Duration = Duration::from_secs(60);

impl LinuxDecoder {
    fn new(
        decoder: Box<dyn FrameDecoder>,
        colorimetry: Colorimetry,
        gpu: Option<Arc<GpuOutput>>,
        software: bool,
    ) -> Self {
        Self {
            decoder,
            colorimetry,
            gpu,
            stats: None,
            config: None,
            software,
            can_retry: false,
            failed_keyframes: 0,
            reopened: None,
            failed: None,
        }
    }

    fn switch(&mut self, why: &str) -> Result<(), String> {
        let mut software = OpenH264Decoder::with_gpu_output(self.colorimetry, self.gpu.clone())?;
        if let Some(stats) = &self.stats {
            software.attach_stats(stats.clone());
            // Without a profile for the format, there was nothing to fail.
            if self.config.is_some_and(|(format, ..)| self.decoder.supports(format)) {
                stats.decoder_failed.store(true, Ordering::Relaxed);
            }
        }
        if let Some((format, width, height, fps)) = self.config {
            software.configure(format, width, height, fps)?;
        }
        log::warn!("{}: {why}. Switching to OpenH264", self.decoder.name());
        self.can_retry = false;
        self.decoder = Box::new(software);
        Ok(())
    }

    /// For a stream that OpenH264 can't take over: opens the decoder again when
    /// not even keyframes decode, and stops when that doesn't help either.
    fn decode_or_reopen(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        let result = self.decoder.decode_timed(frame, out, timing);
        let why = match &result {
            Ok(Some(_)) => {
                self.failed_keyframes = 0;
                return result;
            }
            Err(why) if frame.keyframe && self.decoder.terminal_error().is_none() => why.clone(),
            _ => return result,
        };
        self.failed_keyframes += 1;
        if self.failed_keyframes < REOPEN_AFTER {
            return result;
        }
        let name = self.decoder.name();
        let reopened = match self.config {
            Some((format, width, height, fps))
                if self.failed_keyframes == REOPEN_AFTER
                    && self.reopened.is_none_or(|at| at.elapsed() >= REOPEN_GAP) =>
            {
                self.reopened = Some(Instant::now());
                log::warn!("{name}: {why}. Opening it again");
                self.decoder.configure(format, width, height, fps)
            }
            _ => Err(why),
        };
        match reopened {
            Ok(()) => {
                let result = self.decoder.decode_timed(frame, out, timing);
                if matches!(result, Ok(Some(_))) {
                    self.failed_keyframes = 0;
                }
                result
            }
            Err(why) => {
                self.failed = Some(format!("{name} stopped: {why}"));
                Err(why)
            }
        }
    }

    fn software_format(&self, format: VideoFormat) -> bool {
        self.software && format.codec == VideoCodec::H264 && !format.ten_bit && !format.yuv444
    }
}

impl FrameDecoder for LinuxDecoder {
    fn set_hevc_dolby_vision(&mut self, enabled: bool) {
        self.decoder.set_hevc_dolby_vision(enabled);
    }

    fn name(&self) -> &'static str {
        self.decoder.name()
    }

    fn driver(&self) -> String {
        self.decoder.driver()
    }

    fn supports(&self, format: VideoFormat) -> bool {
        self.decoder.supports(format) || self.software_format(format)
    }

    fn in_hardware(&self, format: VideoFormat) -> bool {
        self.decoder.in_hardware(format)
    }

    fn configure(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> Result<(), String> {
        self.config = Some((format, width, height, fps));
        self.failed_keyframes = 0;
        self.reopened = None;
        self.failed = None;
        self.can_retry = self.software_format(format);
        if !self.decoder.supports(format) && self.can_retry {
            return self.switch("no hardware H.264 profile");
        }
        match self.decoder.configure(format, width, height, fps) {
            Err(e) if self.can_retry => self.switch(&e),
            result => result,
        }
    }

    fn attach_stats(&mut self, stats: Arc<DecodeStats>) {
        self.stats = Some(stats.clone());
        self.decoder.attach_stats(stats);
    }

    fn attach_hdr_metadata(&mut self, source: HdrMetadataSource) {
        self.decoder.attach_hdr_metadata(source);
    }

    fn output_poll_interval(&self) -> Option<Duration> {
        self.decoder.output_poll_interval()
    }

    fn drain_output(&mut self, out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
        self.decoder.drain_output(out)
    }

    fn set_newer_frame_waiting(&mut self, waiting: bool) {
        self.decoder.set_newer_frame_waiting(waiting);
    }

    fn reset(&mut self) -> Result<(), String> {
        self.decoder.reset()
    }

    fn resumes_at_keyframe(&self) -> bool {
        self.decoder.resumes_at_keyframe()
    }

    fn terminal_error(&self) -> Option<&str> {
        self.failed.as_deref().or_else(|| self.decoder.terminal_error())
    }

    fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
        let now = Instant::now();
        self.decode_timed(frame, out, FrameTiming::new(frame, now, now))
            .map(|t| t.is_some())
    }

    fn decode_timed(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        if !self.can_retry {
            return self.decode_or_reopen(frame, out, timing);
        }
        let result = self.decoder.decode_timed(frame, out, timing);
        // A terminal device error cannot be repaired with an IDR. A normal
        // corrupt packet after startup still uses the usual recovery path.
        let failure = self
            .decoder
            .terminal_error()
            .or_else(|| (frame.keyframe && result.is_err()).then(|| result.as_ref().unwrap_err().as_str()));
        if let Some(why) = failure {
            let why = why.to_owned();
            self.switch(&why)?;
            out.discard_native();
            if frame.keyframe {
                return self.decoder.decode_timed(frame, out, timing);
            }
            // Returning an error invalidates queued inter frames and requests an IDR.
            return Err(format!("{why}. Waiting for a software decoder keyframe"));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Broken;
    impl FrameDecoder for Broken {
        fn name(&self) -> &'static str {
            "broken"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            Err("allocation failed".into())
        }
    }

    /// Decodes HEVC once it was opened `works_after` times.
    struct Lost {
        opened: Arc<std::sync::atomic::AtomicU32>,
        works_after: u32,
    }
    impl FrameDecoder for Lost {
        fn name(&self) -> &'static str {
            "lost"
        }
        fn supports(&self, format: VideoFormat) -> bool {
            format.codec == VideoCodec::Hevc
        }
        fn configure(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
            self.opened.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            if self.opened.load(Ordering::Relaxed) >= self.works_after {
                Ok(true)
            } else {
                Err("device lost".into())
            }
        }
    }

    #[test]
    fn a_lost_decoder_is_opened_once_more_or_stops() {
        let hevc = VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: false,
            yuv444: false,
        };
        for (works_after, software) in [(2, true), (3, true), (2, false), (3, false)] {
            let opened = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let lost = Lost {
                opened: opened.clone(),
                works_after,
            };
            let h264 = VideoFormat {
                codec: VideoCodec::H264,
                ..hevc
            };
            let probe: crate::DecoderChoice = (Box::new(lost), vec![hevc]);
            let mut decoder = if software {
                let (decoder, formats) = with_fallback(probe, Colorimetry::default(), None);
                assert_eq!(formats, [hevc, h264]);
                decoder
            } else {
                without_fallback(probe.0, Colorimetry::default())
            };
            assert!(decoder.in_hardware(hevc) && !decoder.in_hardware(h264));
            assert_eq!(decoder.supports(h264), software);
            decoder.configure(hevc, 1280, 720, 60).unwrap();
            let mut decode = |keyframe| {
                let frame = EncodedFrame {
                    frame_number: 1,
                    keyframe,
                    data: vec![0].into(),
                    received_at: Instant::now(),
                    idr_requested_at: None,
                    loss_detected_at: None,
                    host_latency: None,
                    host_time: None,
                };
                let result = decoder.decode(&frame, &mut DecodedFrame::default());
                (result.is_ok(), decoder.terminal_error().is_some())
            };
            // Only keyframes count: the others need one first.
            for _ in 0..10 {
                assert_eq!(decode(false), (false, false));
            }
            assert_eq!(decode(true), (false, false));
            assert_eq!(decode(true), (false, false));
            assert_eq!(opened.load(Ordering::Relaxed), 1);
            let works = works_after == 2;
            assert_eq!(decode(true), (works, false));
            assert_eq!(decode(true), (works, !works));
            assert_eq!(opened.load(Ordering::Relaxed), 2);
        }
    }

    /// The picture that comes right after opening the decoder again ends that
    /// failure: the next bad keyframe is the first of a new one. Only when it
    /// breaks again at once, the stream ends.
    #[test]
    fn a_decoder_that_came_back_may_fail_again() {
        struct Script(std::vec::IntoIter<bool>);
        impl FrameDecoder for Script {
            fn name(&self) -> &'static str {
                "script"
            }
            fn supports(&self, _: VideoFormat) -> bool {
                true
            }
            fn configure(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
                Ok(())
            }
            fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
                let works = self.0.next().unwrap();
                works.then_some(true).ok_or_else(|| "device lost".into())
            }
        }
        // Three failures and the retry that works, all of it twice, and three more.
        let script = vec![
            false, false, false, true, false, false, false, true, false, false, false,
        ];
        let script = Box::new(Script(script.into_iter()));
        let mut decoder = LinuxDecoder::new(script, Colorimetry::default(), None, false);
        let hevc = VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: false,
            yuv444: false,
        };
        decoder.configure(hevc, 1280, 720, 60).unwrap();
        let keyframe = EncodedFrame {
            frame_number: 1,
            keyframe: true,
            data: vec![0].into(),
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
            host_time: None,
        };
        for _ in 0..2 {
            // A minute after the last time.
            decoder.reopened = decoder.reopened.map(|at| at.checked_sub(REOPEN_GAP).unwrap());
            for decoded in [false, false, true] {
                assert_eq!(decoder.decode(&keyframe, &mut DecodedFrame::default()).is_ok(), decoded);
                assert_eq!(decoder.terminal_error(), None);
            }
        }
        // Right after it was opened again, it is broken for good.
        for stopped in [false, false, true] {
            assert!(decoder.decode(&keyframe, &mut DecodedFrame::default()).is_err());
            assert_eq!(decoder.terminal_error().is_some(), stopped);
        }
    }

    #[test]
    fn replays_h264_idr_but_never_changes_the_wire_codec() {
        let (mut decoder, formats) = with_fallback((Box::new(Broken), vec![]), Colorimetry::default(), None);
        let h264 = formats[0];
        let frame = EncodedFrame {
            frame_number: 1,
            keyframe: true,
            data: crate::benchmark::reference_access_units(VideoCodec::H264, 1280, 720).unwrap()[0]
                .to_vec()
                .into(),
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
            host_time: None,
        };
        let mut out = DecodedFrame::default();
        let stats = Arc::new(DecodeStats::default());
        decoder.attach_stats(stats.clone());
        decoder
            .configure(
                VideoFormat {
                    codec: VideoCodec::Hevc,
                    ..h264
                },
                1280,
                720,
                60,
            )
            .unwrap();
        assert!(decoder.decode(&frame, &mut out).is_err());
        assert_eq!(decoder.name(), "broken");
        decoder.configure(h264, 1280, 720, 60).unwrap();
        assert!(!stats.decoder_failed.load(Ordering::Relaxed));
        assert!(decoder.decode(&frame, &mut out).unwrap());
        assert_eq!((out.width, out.height), (1280, 720));
        assert!(decoder.name().starts_with("OpenH264"));
        assert!(stats.decoder_failed.load(Ordering::Relaxed));
    }

    /// Whether a backlog reopens a decoder is asked of this wrapper, not of
    /// the decoder inside it.
    #[test]
    fn passes_on_whether_a_keyframe_alone_restarts_the_decoder() {
        struct Resumes(bool);
        impl FrameDecoder for Resumes {
            fn name(&self) -> &'static str {
                "resumes"
            }
            fn supports(&self, _: VideoFormat) -> bool {
                true
            }
            fn resumes_at_keyframe(&self) -> bool {
                self.0
            }
            fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
                Ok(false)
            }
        }
        for resumes in [true, false] {
            let (decoder, _) = with_fallback((Box::new(Resumes(resumes)), vec![]), Colorimetry::default(), None);
            assert_eq!(decoder.resumes_at_keyframe(), resumes);
        }
    }
}
