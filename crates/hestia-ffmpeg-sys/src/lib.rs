//! Raw bindings to the static FFmpeg built by `scripts/build-ffmpeg.sh`:
//! libavcodec's H.264, HEVC and AV1 decoders with their Vulkan hwaccels, and
//! libavutil's Vulkan hardware context. Only `hestia-media` uses these.
#![allow(non_upper_case_globals, non_camel_case_types, non_snake_case, dead_code, clippy::all)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

/// `AVERROR(EAGAIN)`: the decoder wants more input, or has no picture yet.
pub const AVERROR_EAGAIN: i32 = -11;
/// `AVERROR_EOF`.
pub const AVERROR_EOF_: i32 = -0x2046_4f45;
