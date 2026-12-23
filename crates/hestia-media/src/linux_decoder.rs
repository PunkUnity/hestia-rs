//! Keep H.264 available even on hardware that only accepts other codecs.
//! Never feed a negotiated HEVC or AV1 stream to the H.264 decoder.

use std::sync::Arc;
use std::time::{Duration, Instant};

use hestia_stream::sink::HdrMetadataSource;

use crate::decode::{FrameTiming, OutputWaker};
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
    (
        Box::new(LinuxDecoder {
            decoder,
            colorimetry,
            gpu,
            stats: None,
            config: None,
            can_retry: false,
        }),
        formats,
    )
}

struct LinuxDecoder {
    decoder: Box<dyn FrameDecoder>,
    colorimetry: Colorimetry,
    gpu: Option<Arc<GpuOutput>>,
    // Handed to the software decoder too, so it starts where the hardware
    // one was left.
    stats: Option<Arc<DecodeStats>>,
    config: Option<(VideoFormat, u32, u32, u32)>,
    can_retry: bool,
}

impl LinuxDecoder {
    fn switch(&mut self, why: &str) -> Result<(), String> {
        let mut software = OpenH264Decoder::with_gpu_output(self.colorimetry, self.gpu.clone())?;
        if let Some(stats) = &self.stats {
            software.attach_stats(stats.clone());
        }
        if let Some((format, width, height, fps)) = self.config {
            software.configure(format, width, height, fps)?;
        }
        log::warn!("{}: {why}. Switching to OpenH264", self.decoder.name());
        self.can_retry = false;
        self.decoder = Box::new(software);
        Ok(())
    }

    fn software_format(format: VideoFormat) -> bool {
        format.codec == VideoCodec::H264 && !format.ten_bit && !format.yuv444
    }
}

impl FrameDecoder for LinuxDecoder {
    fn set_hevc_dolby_vision(&mut self, enabled: bool) {
        self.decoder.set_hevc_dolby_vision(enabled);
    }

    fn name(&self) -> &'static str {
        self.decoder.name()
    }

    fn supports(&self, format: VideoFormat) -> bool {
        self.decoder.supports(format) || Self::software_format(format)
    }

    fn configure(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> Result<(), String> {
        self.config = Some((format, width, height, fps));
        self.can_retry = Self::software_format(format);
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

    fn in_flight(&self) -> usize {
        self.decoder.in_flight()
    }

    fn limits_in_flight(&self) -> bool {
        self.decoder.limits_in_flight()
    }

    fn attach_output_waker(&mut self, waker: OutputWaker) {
        self.decoder.attach_output_waker(waker);
    }

    fn output_poll_interval(&self) -> Option<Duration> {
        self.decoder.output_poll_interval()
    }

    fn drain_output(&mut self, out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
        let result = self.decoder.drain_output(out);
        // A decoder with asynchronous output may only fail here, after its
        // keyframe was accepted: too late to decode that one again.
        if self.can_retry
            && let Some(why) = self.decoder.terminal_error().map(str::to_owned)
        {
            self.switch(&why)?;
            out.discard_native();
            return Err(format!("{why}. Waiting for a software decoder keyframe"));
        }
        result
    }

    fn set_newer_frame_waiting(&mut self, waiting: bool) {
        self.decoder.set_newer_frame_waiting(waiting);
    }

    fn reset(&mut self) -> Result<(), String> {
        self.decoder.reset()
    }

    fn restart(&mut self) -> Result<bool, String> {
        self.decoder.restart()
    }

    fn terminal_error(&self) -> Option<&str> {
        self.decoder.terminal_error()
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
        let result = self.decoder.decode_timed(frame, out, timing);
        if !self.can_retry {
            return result;
        }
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
        };
        let mut out = DecodedFrame::default();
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
        assert!(decoder.decode(&frame, &mut out).unwrap());
        assert_eq!((out.width, out.height), (1280, 720));
        assert!(decoder.name().starts_with("OpenH264"));
    }

    /// Accepts access units and fails later.
    struct FailsLater(bool);
    impl FrameDecoder for FailsLater {
        fn name(&self) -> &'static str {
            "fails later"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            Ok(false)
        }
        fn drain_output(&mut self, _: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
            self.0 = true;
            Err("no picture".into())
        }
        fn terminal_error(&self) -> Option<&str> {
            self.0.then_some("no picture")
        }
        fn in_flight(&self) -> usize {
            3
        }
        fn limits_in_flight(&self) -> bool {
            true
        }
    }

    #[test]
    fn asynchronous_failure_hands_h264_over_and_ends_hevc() {
        let choice: DecoderChoice = (Box::new(FailsLater(false)), vec![]);
        let (mut decoder, formats) = with_fallback(choice, Colorimetry::default(), None);
        let mut out = DecodedFrame::default();
        let hevc = VideoFormat {
            codec: VideoCodec::Hevc,
            ..formats[0]
        };
        decoder.configure(hevc, 1280, 720, 60).unwrap();
        assert!(decoder.drain_output(&mut out).is_err());
        assert_eq!(decoder.name(), "fails later");
        assert_eq!((decoder.in_flight(), decoder.limits_in_flight()), (3, true));
        assert!(decoder.terminal_error().is_some());

        decoder.configure(formats[0], 1280, 720, 60).unwrap();
        // An error, so that the stream asks for a keyframe.
        assert!(decoder.drain_output(&mut out).is_err());
        assert!(decoder.name().starts_with("OpenH264"));
        assert_eq!(decoder.terminal_error(), None);
        assert_eq!((decoder.in_flight(), decoder.limits_in_flight()), (0, false));
    }
}
