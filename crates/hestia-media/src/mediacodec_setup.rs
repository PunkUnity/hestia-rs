//! How `mediacodec` opens a decoder: where the pictures go, the low-latency
//! keys, and what to try after a failure. A module of its own so that its
//! tests run on every platform.

use crate::{VideoCodec, VideoFormat};

/// Where the codec puts its pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Output {
    /// The direct video surface behind the window: the system shows the
    /// pictures, the UI draws nothing (see `direct_video`).
    Direct,
    /// GPU buffers the UI draws directly (zero-copy).
    Gpu,
    /// An image reader's surface, read on the CPU.
    Images,
    /// The codec's own output buffers.
    Buffers,
}

/// Real-time decoding, no reordering delay (Android 11+ and vendors).
const LOW_LATENCY: &[(&str, i32)] = &[
    ("priority", 0),
    ("operating-rate", i16::MAX as i32),
    ("low-latency", 1),
    ("vendor.qti-ext-dec-low-latency.enable", 1),
    ("vendor.qti-ext-dec-picture-order.enable", 1),
    ("vendor.rtc-ext-dec-low-latency.enable", 1),
    ("vendor.low-latency.enable", 1),
    (
        "vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-req",
        1,
    ),
];

/// Affected Realtek Codec2 decoders can stop returning surface buffers with
/// Android's standard low-latency key. Use the vendor key for Direct video.
const REALTEK_DIRECT_LOW_LATENCY: &[(&str, i32)] = &[("vdec-lowlatency", 1)];

pub(crate) fn realtek_hdr_direct(format: VideoFormat, output: Output, component: Option<&str>) -> bool {
    format.codec == VideoCodec::Hevc
        && format.ten_bit
        && output == Output::Direct
        && component.is_some_and(|name| name.starts_with("c2.realtek."))
}

/// `plain` leaves out every optional key: some decoders fail with them.
pub(crate) fn low_latency_keys(realtek_hdr: bool, plain: bool) -> &'static [(&'static str, i32)] {
    match (realtek_hdr, plain) {
        (_, true) => &[],
        (true, false) => REALTEK_DIRECT_LOW_LATENCY,
        (false, false) => LOW_LATENCY,
    }
}

/// `first` and the outputs to try after it.
pub(crate) fn outputs_from(first: Output, gpu: bool) -> &'static [Output] {
    match first {
        Output::Direct if gpu => &[Output::Direct, Output::Gpu, Output::Images, Output::Buffers],
        Output::Direct => &[Output::Direct, Output::Images, Output::Buffers],
        Output::Gpu => &[Output::Gpu, Output::Images, Output::Buffers],
        Output::Images => &[Output::Images, Output::Buffers],
        Output::Buffers => &[Output::Buffers],
    }
}

/// A started decoder that failed.
#[derive(Clone, Copy)]
pub(crate) struct Failed {
    pub output: Output,
    pub ten_bit: bool,
    pub realtek_hdr: bool,
    /// It ran without the low-latency keys.
    pub plain: bool,
    /// It gave at least one picture.
    pub pictured: bool,
    /// Its Direct surface has been replaced, and it didn't take the new one.
    pub surface_replaced: bool,
    /// Direct HDR was already opened again once.
    pub restarted: bool,
    /// Without the keys no picture came either, so they aren't what it fails on.
    pub keys_cleared: bool,
}

/// The outputs to try after `failed`, and whether the first one is opened
/// without the low-latency keys. A decoder that never gave a picture gets the
/// same output once more without them: they may be what it fails on. If that
/// doesn't help, the other outputs don't lose time on it. One whose surface was
/// replaced is opened again on the new surface.
pub(crate) fn next_outputs(failed: Failed, gpu: bool) -> (&'static [Output], bool) {
    let keys_suspected = failed.realtek_hdr || (!failed.pictured && !failed.keys_cleared && !failed.surface_replaced);
    let drop_keys = !failed.plain && keys_suspected && (failed.output != Output::Gpu || gpu);
    // The other outputs cannot present Main 10.
    let direct_hdr = failed.ten_bit && failed.output == Output::Direct;
    let again = drop_keys || failed.surface_replaced || (direct_hdr && !failed.realtek_hdr && !failed.restarted);
    let outputs = if direct_hdr {
        &[Output::Direct]
    } else {
        outputs_from(failed.output, gpu)
    };
    (&outputs[usize::from(!again)..], again && (drop_keys || failed.plain))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realtek_main10_direct_video_avoids_the_low_latency_tunnel() {
        // TCL Smart TV Pro (RTD2875P, Android 14), 2026-12-04: with
        // low-latency on Direct video, c2.realtek.video.hevc.decoder stopped
        // taking input within a second and only produced bursts after flushes.
        let format = VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: true,
            yuv444: false,
        };
        let affected = realtek_hdr_direct(format, Output::Direct, Some("c2.realtek.video.hevc.decoder"));
        assert!(affected);
        assert_eq!(low_latency_keys(affected, false), &[("vdec-lowlatency", 1)]);
        assert!(low_latency_keys(affected, true).is_empty());
    }

    #[test]
    fn other_formats_decoders_and_outputs_keep_every_low_latency_key() {
        let hdr = VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: true,
            yuv444: false,
        };
        let sdr = VideoFormat { ten_bit: false, ..hdr };
        let av1 = VideoFormat {
            codec: VideoCodec::Av1,
            ..hdr
        };
        let realtek = Some("c2.realtek.video.hevc.decoder");
        let cases = [
            (hdr, Output::Gpu, realtek),
            (sdr, Output::Direct, realtek),
            (av1, Output::Direct, Some("c2.realtek.video.av1.decoder")),
            (hdr, Output::Direct, Some("c2.qti.hevc.decoder")),
            (hdr, Output::Direct, None),
        ];
        for (format, output, component) in cases {
            let affected = realtek_hdr_direct(format, output, component);
            assert!(!affected);
            assert_eq!(low_latency_keys(affected, false), LOW_LATENCY);
        }
    }

    const FAILED: Failed = Failed {
        output: Output::Direct,
        ten_bit: false,
        realtek_hdr: false,
        plain: false,
        pictured: false,
        surface_replaced: false,
        restarted: false,
        keys_cleared: false,
    };

    #[test]
    fn a_decoder_without_a_picture_gets_the_same_output_without_the_keys() {
        assert!(low_latency_keys(false, true).is_empty());
        for first in [Output::Direct, Output::Gpu, Output::Images, Output::Buffers] {
            let outputs = outputs_from(first, true);
            let failed = Failed {
                output: first,
                ..FAILED
            };
            assert_eq!(next_outputs(failed, true), (outputs, true));
            // Once: then the next output, with the keys again.
            let plain = Failed { plain: true, ..failed };
            assert_eq!(next_outputs(plain, true), (&outputs[1..], false));
            // The keys did no harm to one that gave pictures.
            let pictured = Failed {
                pictured: true,
                ..failed
            };
            assert_eq!(next_outputs(pictured, true), (&outputs[1..], false));
        }
    }

    #[test]
    fn only_one_output_is_tried_without_the_keys_in_vain() {
        let (mut failed, mut tried) = (FAILED, vec![(Output::Direct, false)]);
        while let (&[output, ..], plain) = next_outputs(failed, true) {
            tried.push((output, plain));
            failed = Failed {
                output,
                plain,
                keys_cleared: failed.keys_cleared || plain,
                ..failed
            };
        }
        assert_eq!(
            tried,
            [
                (Output::Direct, false),
                (Output::Direct, true),
                (Output::Gpu, false),
                (Output::Images, false),
                (Output::Buffers, false),
            ]
        );
    }

    #[test]
    fn a_replaced_surface_is_not_the_keys_fault() {
        for ten_bit in [false, true] {
            for (pictured, restarted) in [(false, false), (false, true), (true, true)] {
                for plain in [false, true] {
                    let failed = Failed {
                        ten_bit,
                        plain,
                        pictured,
                        surface_replaced: true,
                        restarted,
                        ..FAILED
                    };
                    let (outputs, without_keys) = next_outputs(failed, true);
                    assert_eq!((outputs.first(), without_keys), (Some(&Output::Direct), plain));
                }
            }
        }
    }

    #[test]
    fn a_failed_renderer_gets_no_second_try() {
        let failed = Failed {
            output: Output::Gpu,
            ..FAILED
        };
        assert_eq!(
            next_outputs(failed, false),
            (&[Output::Images, Output::Buffers][..], false)
        );
        assert_eq!(
            outputs_from(Output::Direct, false),
            [Output::Direct, Output::Images, Output::Buffers]
        );
    }

    #[test]
    fn hdr_stays_on_direct_video() {
        let direct = &[Output::Direct][..];
        let hdr = Failed {
            ten_bit: true,
            ..FAILED
        };
        let restarted = Failed { restarted: true, ..hdr };
        let pictured = Failed { pictured: true, ..hdr };
        assert_eq!(next_outputs(hdr, true), (direct, true));
        assert_eq!(next_outputs(restarted, true), (direct, true));
        assert_eq!(
            next_outputs(
                Failed {
                    plain: true,
                    ..restarted
                },
                true
            ),
            (&[][..], false)
        );
        assert_eq!(next_outputs(pictured, true), (direct, false));
        assert_eq!(
            next_outputs(
                Failed {
                    plain: true,
                    ..pictured
                },
                true
            ),
            (direct, true)
        );
        assert_eq!(
            next_outputs(
                Failed {
                    restarted: true,
                    ..pictured
                },
                true
            ),
            (&[][..], false)
        );
        // Realtek's decoder can stop after some pictures too.
        let realtek = Failed {
            realtek_hdr: true,
            ..pictured
        };
        assert_eq!(next_outputs(realtek, true), (direct, true));
        assert_eq!(next_outputs(Failed { plain: true, ..realtek }, true), (&[][..], false));
    }
}
