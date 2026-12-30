//! What a streaming session produces and where it goes. Decoders and renderers
//! (in `hestia-media` or platform code) implement these traits, which keeps
//! the network stack independent of any codec or graphics API.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::media_route::OtherRoute;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
    PyroWave,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFormat {
    pub codec: VideoCodec,
    pub ten_bit: bool,
    pub yuv444: bool,
}

/// The CTA-861.3 Type 1 static metadata fields in little-endian wire order.
/// GameStream's optional full-frame luminance field follows these 24 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdrStaticMetadata(pub [u8; 24]);

impl HdrStaticMetadata {
    fn field(&self, index: usize) -> u16 {
        u16::from_le_bytes([self.0[2 * index], self.0[2 * index + 1]])
    }

    /// The mastering display's red, green and blue primaries and white
    /// point, `[x, y]` in 0.00002 units, in that order (as Android's
    /// `hdr-static-info` takes them).
    pub fn primaries(&self) -> [[u16; 2]; 4] {
        std::array::from_fn(|i| [self.field(2 * i), self.field(2 * i + 1)])
    }

    /// The mastering display's peak (cd/m²); 0 when unknown.
    pub fn max_display_luminance(&self) -> u16 {
        self.field(8)
    }

    /// The mastering display's black level, in 0.0001 cd/m².
    pub fn min_display_luminance(&self) -> u16 {
        self.field(9)
    }

    /// The brightest pixel of the content (MaxCLL, cd/m²); 0 when unknown.
    pub fn max_content_light_level(&self) -> u16 {
        self.field(10)
    }

    /// The brightest frame average of the content (MaxFALL, cd/m²); 0 when
    /// unknown.
    pub fn max_frame_average_light_level(&self) -> u16 {
        self.field(11)
    }

    /// How bright the content gets (cd/m²): its MaxCLL, else its mastering
    /// display's peak; `None` when neither is given.
    pub fn peak_nits(&self) -> Option<u16> {
        [self.max_content_light_level(), self.max_display_luminance()]
            .into_iter()
            .find(|&nits| nits > 0)
    }
}

/// What the host last said in its HDR mode message, which hosts send at the
/// start of each encode session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostHdr {
    /// `None` until the host says.
    pub enabled: Option<bool>,
    pub metadata: Option<HdrStaticMetadata>,
}

impl HostHdr {
    /// Whether 10-bit video is HDR10 (PQ, BT.2020). A host whose screen isn't
    /// in HDR mode still sends 10-bit video when asked, but SDR, in the
    /// colours the client asked for; until the host says, it's taken as HDR10.
    pub fn pq(&self) -> bool {
        self.enabled != Some(false)
    }

    /// [`Self::pq`] for a picture whose stream signals `transfer`, an H.273
    /// transfer_characteristics code. The host's message can arrive some
    /// frames before or after the switch, so it only decides when the stream
    /// doesn't say (2) or says something hosts don't send.
    pub fn pq_for(&self, transfer: u32) -> bool {
        match transfer {
            16 => true,
            // BT.709, gamma 2.2 and 2.8, BT.601, SMPTE 240M, sRGB, BT.2020 SDR.
            1 | 4..=7 | 13..=15 => false,
            _ => self.pq(),
        }
    }
}

/// The host's latest HDR mode and static metadata. Each stream has its own
/// source.
pub type HdrMetadataSource = Arc<Mutex<HostHdr>>;

/// One complete access unit, reassembled and FEC-recovered.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub frame_number: u32,
    pub keyframe: bool,
    /// Annex B bitstream (H.264/HEVC) or OBU stream (AV1), or a complete opaque PyroWave packet.
    /// On the video path this is recycled from the assembler's buffer pool;
    /// see [`crate::pool::PooledBytes`], which reads as a `Vec<u8>`.
    pub data: crate::pool::PooledBytes,
    /// When the first packet of this frame arrived.
    pub received_at: Instant,
    /// First request in the last recovery that supplied a complete keyframe.
    pub idr_requested_at: Option<Instant>,
    pub loss_detected_at: Option<Instant>,
    /// Host-side capture→send latency, when the host reports it.
    pub host_latency: Option<Duration>,
    /// The host's time for this picture: the RTP timestamp, on a 90 kHz clock
    /// that wraps. `None` when the host repeated the picture before it, which
    /// only GameStream tells.
    pub host_time: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitResult {
    Ok,
    /// The decoder lost its reference; ask the host for an IDR frame.
    NeedKeyframe(KeyframeCause),
}

/// Why a sink needs a keyframe, which decides how soon the host is asked again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyframeCause {
    /// Decoding failed. The next keyframe may fail too, so repeated requests
    /// space out.
    Error,
    /// The decoder works but fell too far behind and its queue was emptied:
    /// a keyframe gets it going again, so it is asked for without delay.
    Backlog,
}

/// Lets a sink that decodes on its own thread ask the host for an IDR frame
/// after the fact (a decode error or a backlog found after `submit` returned).
#[derive(Clone)]
pub struct KeyframeRequester(Arc<dyn Fn(KeyframeCause) + Send + Sync>);

impl KeyframeRequester {
    pub fn new(f: impl Fn(KeyframeCause) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn request(&self, cause: KeyframeCause) {
        (self.0)(cause)
    }
}

impl fmt::Debug for KeyframeRequester {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KeyframeRequester")
    }
}

/// The GameStream tracks that the host does not send.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PausedTracks {
    pub video: bool,
    pub audio: bool,
}

impl PausedTracks {
    pub(crate) fn byte(self) -> u8 {
        u8::from(self.video) | u8::from(self.audio) << 1
    }
}

/// Lets the other route of a sink have the host pause its GameStream copy.
#[derive(Clone)]
pub struct MediaPause(Arc<dyn Fn(PausedTracks) + Send + Sync>);

impl MediaPause {
    pub fn new(f: impl Fn(PausedTracks) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn set(&self, tracks: PausedTracks) {
        (self.0)(tracks)
    }
}

/// A new offer of the other route: its UDP port, the longest time between two
/// pictures of a still screen, and a ticket.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MediaOffer {
    pub port: u16,
    pub longest_gap: Duration,
    pub ticket: [u8; 16],
}

impl fmt::Debug for MediaOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaOffer")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

/// The host's latest answer, until the sink takes it.
pub type MediaOfferAnswer = Arc<Mutex<Option<MediaOffer>>>;

/// Lets the other route of a sink ask the host for a new offer.
#[derive(Clone)]
pub struct MediaOfferRequester {
    ask: Arc<dyn Fn() + Send + Sync>,
    answer: MediaOfferAnswer,
}

impl MediaOfferRequester {
    /// The host's answers go to `answer`.
    pub fn new(answer: MediaOfferAnswer, ask: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            ask: Arc::new(ask),
            answer,
        }
    }

    pub fn request(&self) {
        self.answer();
        (self.ask)()
    }

    /// The answer to the last request, once. The host may never give one.
    pub fn answer(&self) -> Option<MediaOffer> {
        self.answer.lock().unwrap_or_else(|p| p.into_inner()).take()
    }
}

/// `submit` runs on the network receive thread: implementations must not
/// block on decoding there (queue the frame and decode elsewhere).
pub trait VideoSink: Send {
    /// Called before setup with the negotiated HEVC metadata mode.
    fn set_hevc_dolby_vision(&mut self, _enabled: bool) {}
    /// Optionally initialize a decoder before RTSP commits to its format.
    /// Errors reject this candidate and leave the sink available for another.
    fn prepare_format(
        &mut self,
        _format: VideoFormat,
        _width: u32,
        _height: u32,
        _fps: u32,
        _hevc_dolby_vision: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn setup(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> Result<(), String>;
    /// Called once before `setup` with a handle for asynchronous IDR requests.
    fn attach_keyframe_requester(&mut self, _requester: KeyframeRequester) {}
    /// Called before setup to share host HDR metadata from the control stream.
    fn attach_hdr_metadata(&mut self, _source: HdrMetadataSource) {}
    /// Reports a permanent sink failure from the decoder thread.
    fn attach_failure_handler(&mut self, _handler: Box<dyn Fn(String) + Send>) {}
    /// Called before setup, unless the control stream is not encrypted.
    fn attach_media_pause(&mut self, _pause: MediaPause) {}
    /// Called along with [`attach_media_pause`](Self::attach_media_pause).
    fn attach_media_offers(&mut self, _requester: MediaOfferRequester) {}
    /// A second route that feeds the same decoder. While it plays, the session
    /// goes on without video of its own.
    fn other_route(&self) -> Option<Arc<OtherRoute>> {
        None
    }
    fn submit(&mut self, frame: EncodedFrame) -> SubmitResult;
    fn cleanup(&mut self) {}
}

/// Opus multistream layout announced by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u8,
    pub streams: u8,
    pub coupled_streams: u8,
    pub samples_per_frame: u32,
    /// Opus indices in playback order: FL FR FC LFE BL BR SL SR.
    pub mapping: [u8; 8],
}

impl AudioFormat {
    pub fn stereo() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            streams: 1,
            coupled_streams: 1,
            samples_per_frame: 240,
            mapping: [0, 1, 0, 0, 0, 0, 0, 0],
        }
    }
}

pub trait AudioSink: Send {
    fn setup(&mut self, format: &AudioFormat) -> Result<(), String>;
    /// One Opus packet (already decrypted). An empty slice marks a lost
    /// packet so the decoder can run packet-loss concealment.
    fn submit(&mut self, opus_packet: &[u8]);
    /// Reset codec history after changing the source of the encoded audio.
    fn reset_decoder(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn cleanup(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_bit_video_is_pq_unless_the_host_says_hdr_is_off() {
        assert!(HostHdr::default().pq());
        let on = HostHdr {
            enabled: Some(true),
            metadata: None,
        };
        assert!(on.pq());
        assert!(
            !HostHdr {
                enabled: Some(false),
                ..on
            }
            .pq()
        );
    }

    #[test]
    fn the_streams_own_transfer_goes_before_the_hosts_message() {
        for enabled in [None, Some(true), Some(false)] {
            let host = HostHdr {
                enabled,
                metadata: None,
            };
            assert!(host.pq_for(16));
            for sdr in [1, 6, 13, 14] {
                assert!(!host.pq_for(sdr), "{sdr}");
            }
            for unknown in [0, 2, 3, 18, 255] {
                assert_eq!(host.pq_for(unknown), host.pq(), "{unknown}");
            }
        }
    }

    #[test]
    fn hdr_static_metadata_reads_its_fields() {
        let mut bytes = [0u8; 24];
        let fields: [u16; 12] = [34000, 16000, 13250, 34500, 7500, 3000, 15635, 16450, 1000, 50, 800, 400];
        for (i, value) in fields.into_iter().enumerate() {
            bytes[2 * i..2 * i + 2].copy_from_slice(&value.to_le_bytes());
        }
        let metadata = HdrStaticMetadata(bytes);
        assert_eq!(
            metadata.primaries(),
            [[34000, 16000], [13250, 34500], [7500, 3000], [15635, 16450]]
        );
        assert_eq!(metadata.max_display_luminance(), 1000);
        assert_eq!(metadata.min_display_luminance(), 50);
        assert_eq!(metadata.max_content_light_level(), 800);
        assert_eq!(metadata.max_frame_average_light_level(), 400);
        assert_eq!(metadata.peak_nits(), Some(800));
        bytes[20..22].fill(0);
        assert_eq!(HdrStaticMetadata(bytes).peak_nits(), Some(1000));
        bytes[16..18].fill(0);
        assert_eq!(HdrStaticMetadata(bytes).peak_nits(), None);
    }
}
