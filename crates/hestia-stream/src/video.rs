//! Video: UDP receive, (optional) decryption, FEC-block reassembly with
//! Reed–Solomon recovery and frame depacketization. Ported from
//! moonlight-common-c `VideoStream.c`, `RtpVideoQueue.c` and
//! `VideoDepacketizer.c`, simplified to "drop until the next IDR" on loss
//! (we don't use reference frame invalidation). Experimentally, delta frames
//! can keep flowing to the decoder while that IDR is on its way
//! ([`VideoConfig::show_through_loss`]).
//!
//! Wire layout of one shard (`packet_size + 16` bytes):
//! `RTP(12) | reserved(4) | NV_VIDEO_PACKET(16) | payload`. The payload of the
//! first data shard starts with an 8-byte frame header. FEC covers whole
//! shards; after recovery only the payload bytes are trusted.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hestia_crypto::stream::{GCM_TAG_LEN, gcm_decrypt_in_place, gcm_session};
use log::{debug, info, warn};

use crate::fec;
use crate::pool::{BufferPool, PooledBytes};
use crate::sink::{EncodedFrame, KeyframeCause, KeyframeRequester, SubmitResult, VideoCodec, VideoFormat, VideoSink};

pub const RTP_HEADER_LEN: usize = 12;
pub const MAX_RTP_HEADER_LEN: usize = 16;
pub const NV_HEADER_LEN: usize = 16;
pub const SHARD_HEADER_LEN: usize = MAX_RTP_HEADER_LEN + NV_HEADER_LEN;
const ENC_PREFIX_LEN: usize = 12 + 4 + 16;
const FLAG_EXTENSION: u8 = 0x10;
pub const FLAG_CONTAINS_PIC_DATA: u8 = 0x1;
pub const FLAG_EOF: u8 = 0x2;
pub const FLAG_SOF: u8 = 0x4;

const PING_INTERVAL: Duration = Duration::from_millis(500);
/// How long startup may wait for video once the video transport is running.
pub const FIRST_DATA_TIMEOUT: Duration = Duration::from_secs(10);
const VIDEO_STALL_PROBE: Duration = Duration::from_secs(2);
const VIDEO_STALL_TIMEOUT: Duration = Duration::from_secs(6);
/// How long an incomplete frame waits once a newer one has started, at
/// least: packets reordered by more than this mean a lost frame and a
/// keyframe request. It is also the receive loop's polling interval.
const REORDER_WINDOW: Duration = Duration::from_millis(6);
/// The most the window grows to when packets keep arriving just after their
/// frame was given up (see [`FrameAssembler::note_late`]). Waiting longer
/// would delay every real loss by as much, and at 60 fps
/// [`MAX_FRAME_LOOKAHEAD`] gives up on a frame after about this long anyway.
const MAX_REORDER_WINDOW: Duration = Duration::from_millis(25);
/// A widened window halves its extra time after this long without a
/// packet that needed it.
const REORDER_WINDOW_HOLD: Duration = Duration::from_secs(2);
const MAX_FRAME_LOOKAHEAD: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketInfo {
    pub seq: u16,
    pub timestamp: u32,
    pub frame: u32,
    pub flags: u8,
    pub fec_index: u16,
    pub data_shards: u16,
    pub fec_percent: u16,
    pub block: u8,
    pub last_block: u8,
}

impl PacketInfo {
    pub fn parity_shards(&self) -> u16 {
        ((self.data_shards as u32 * self.fec_percent as u32).div_ceil(100)) as u16
    }
}

pub fn parse_packet(p: &[u8]) -> Option<PacketInfo> {
    if p.len() < RTP_HEADER_LEN {
        return None;
    }
    let nv = if p[0] & FLAG_EXTENSION != 0 { 16 } else { 12 };
    if p.len() < nv + NV_HEADER_LEN {
        return None;
    }
    let le32 = |at: usize| u32::from_le_bytes([p[at], p[at + 1], p[at + 2], p[at + 3]]);
    let fec_info = le32(nv + 12);
    let multi_blocks = p[nv + 11];
    Some(PacketInfo {
        seq: u16::from_be_bytes([p[2], p[3]]),
        timestamp: u32::from_be_bytes([p[4], p[5], p[6], p[7]]),
        frame: le32(nv + 4),
        flags: p[nv + 8],
        fec_index: ((fec_info & 0x003f_f000) >> 12) as u16,
        data_shards: ((fec_info & 0xffc0_0000) >> 22) as u16,
        fec_percent: ((fec_info & 0x0000_0ff0) >> 4) as u16,
        block: (multi_blocks >> 4) & 0x3,
        last_block: (multi_blocks >> 6) & 0x3,
    })
}

fn frame_before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// One reassembled access unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledFrame {
    pub frame: u32,
    /// Reused from the assembler's [`BufferPool`]; it returns there once the
    /// decoder has copied it into a codec input buffer.
    pub data: PooledBytes,
    pub keyframe: bool,
    pub host_latency_100us: u16,
    pub received_at: Instant,
    /// The RTP timestamp of its packets.
    pub timestamp: u32,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AssemblerStats {
    pub frames: u64,
    pub recovered_packets: u64,
    pub lost_frames: u64,
    pub dropped_waiting_idr: u64,
    /// Packets that arrived for a frame already given up on (marked lost).
    pub late_packets: u64,
    /// Distinct lost frames that received at least one such late packet:
    /// frames declared lost although their data was still on the way.
    pub late_frames: u64,
    /// How late those packets were after the frame was given up on, in
    /// [`LATE_BUCKETS_MS`] buckets (the last one is everything later).
    pub late_buckets: [u64; LATE_BUCKETS_MS.len() + 1],
    pub late_max_us: u64,
    /// Delta frames forwarded while a keyframe was on its way after a loss
    /// ([`FrameAssembler::show_through_loss`]).
    pub shown_through_loss: u64,
    /// Shards dropped because their frame's last block disagreed with the
    /// first packet seen for that frame. See [`VideoCounters`].
    pub mismatched_last_block: u64,
    /// The reorder window now, and the widest it got.
    pub reorder_window_us: u64,
    pub max_reorder_window_us: u64,
}

/// Upper bounds of the lateness buckets in [`AssemblerStats::late_buckets`].
pub const LATE_BUCKETS_MS: [u64; 5] = [10, 25, 50, 100, 250];
/// How many recently lost frames are remembered for late-arrival accounting.
const LATE_TRACKED_FRAMES: usize = 256;
/// How often the receive loop publishes its counters: whichever comes first.
const PUBLISH_PACKETS: u64 = 256;
const PUBLISH_INTERVAL: Duration = Duration::from_millis(50);

/// A frame given up on, remembered to count packets that still arrive.
struct ExpiredFrame {
    number: u32,
    at: Instant,
    late: bool,
    /// The reorder window it was given up under.
    window: Duration,
}

/// Sunshine's SS_FRAME_FEC_STATUS, packed in network byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFecStatus(pub [u8; 21]);

/// Shard buffers are all the same size and every packet copies into one, so
/// they are recycled instead of allocated per packet: about 4 000 allocations
/// a second at 4K. A frame holds up to 4 blocks of up to 255 shards, so the
/// ring is sized for a couple of frames and nothing more.
const MAX_POOLED_SHARDS: usize = 512;

#[derive(Default)]
struct ShardPool {
    buffers: Vec<Vec<u8>>,
}

impl ShardPool {
    fn take(&mut self, shard_len: usize) -> Vec<u8> {
        match self.buffers.iter().rposition(|buffer| buffer.capacity() >= shard_len) {
            Some(index) => {
                let mut buffer = self.buffers.remove(index);
                buffer.clear();
                buffer
            }
            None => Vec::with_capacity(shard_len),
        }
    }

    fn give(&mut self, mut buffer: Vec<u8>) {
        buffer.clear();
        if self.buffers.len() < MAX_POOLED_SHARDS {
            self.buffers.push(buffer);
        }
    }
}

struct Block {
    info: PacketInfo,
    lowest_seq: u16,
    data_shards: usize,
    parity_shards: usize,
    shards: Vec<Option<Vec<u8>>>,
    received: usize,
    received_data: usize,
}

impl Block {
    fn new(info: PacketInfo) -> Self {
        let data_shards = usize::from(info.data_shards);
        let parity_shards = usize::from(info.parity_shards());
        Self {
            info,
            lowest_seq: info.seq.wrapping_sub(info.fec_index),
            data_shards,
            parity_shards,
            shards: vec![None; data_shards + parity_shards],
            received: 0,
            received_data: 0,
        }
    }

    fn complete(&self) -> bool {
        self.received >= self.data_shards
    }

    fn status(&self) -> FrameFecStatus {
        let highest = self
            .shards
            .iter()
            .rposition(Option::is_some)
            .expect("block received a shard");
        let contiguous = self.shards.iter().take_while(|shard| shard.is_some()).count();
        let mut bytes = [0; 21];
        bytes[..4].copy_from_slice(&self.info.frame.to_be_bytes());
        let counts = [
            self.lowest_seq.wrapping_add(highest as u16),
            self.lowest_seq.wrapping_add(contiguous as u16),
            (highest + 1 - self.received) as u16,
            self.data_shards as u16,
            self.parity_shards as u16,
            self.received_data as u16,
            (self.received - self.received_data) as u16,
        ];
        for (field, count) in bytes[4..18].chunks_exact_mut(2).zip(counts) {
            field.copy_from_slice(&count.to_be_bytes());
        }
        bytes[18..].copy_from_slice(&[self.info.fec_percent as u8, self.info.block, self.info.last_block + 1]);
        FrameFecStatus(bytes)
    }

    fn add(
        &mut self,
        info: PacketInfo,
        packet: &[u8],
        shard_len: usize,
        report_fec: bool,
        pool: &mut ShardPool,
    ) -> Result<(usize, Option<FrameFecStatus>), fec::FecError> {
        let index = usize::from(info.seq.wrapping_sub(self.lowest_seq));
        if self.complete() || index >= self.shards.len() || self.shards[index].is_some() {
            return Ok((0, None));
        }
        let mut shard = pool.take(shard_len);
        shard.extend_from_slice(packet);
        shard.resize(shard_len, 0);
        self.shards[index] = Some(shard);
        self.received += 1;
        if index < self.data_shards {
            self.received_data += 1;
        }
        if !self.complete() || self.received_data == self.data_shards {
            return Ok((0, None));
        }
        let status = report_fec.then(|| self.status());
        fec::reconstruct(&mut self.shards, self.data_shards, self.parity_shards, shard_len)?;
        Ok((self.data_shards - self.received_data, status))
    }
}

struct FrameState {
    number: u32,
    received_at: Instant,
    timestamp: u32,
    blocks: [Option<Block>; 4],
    last_block: usize,
    result: Option<Option<AssembledFrame>>,
}

impl FrameState {
    /// Whether the frame header, at the start of the first shard, says so.
    /// An incomplete frame may lack that shard: then it doesn't count as one.
    fn is_keyframe(&self) -> bool {
        self.blocks[0]
            .as_ref()
            .and_then(|block| block.shards[0].as_ref())
            .is_some_and(|shard| shard.get(SHARD_HEADER_LEN + 3) == Some(&2))
    }
}

/// Reassembles frames from shards. Pure logic, no I/O. Newer frames may finish
/// first but are emitted in sequence while the preceding frame can still arrive.
pub struct FrameAssembler {
    report_fec: bool,
    shard_len: usize,
    codec: VideoCodec,
    next_frame: Option<u32>,
    pending: Vec<FrameState>,
    /// A keyframe was asked for: after a loss, or because the decoder
    /// needs one.
    waiting_for_idr: bool,
    /// The decoder has no reference to decode a delta frame against: at the
    /// start, and after it asked for a keyframe itself.
    needs_keyframe: bool,
    /// Experimental: after a transport loss, keep forwarding delta frames
    /// while the keyframe is on its way instead of holding them back. The
    /// picture smears where the lost frame changed it, until the keyframe
    /// lands, but it keeps moving.
    pub show_through_loss: bool,
    /// See [`REORDER_WINDOW`]; widened by late packets, up to `max_reorder_window`.
    reorder_window: Duration,
    max_reorder_window: Duration,
    /// When a late packet last widened the window.
    widened_at: Option<Instant>,
    /// Recently lost frames, oldest first (late-arrival accounting only).
    expired: std::collections::VecDeque<ExpiredFrame>,
    /// Reused access-unit buffers, one per frame in flight (see [`BufferPool`]).
    pool: BufferPool,
    /// Reused per-packet shard buffers (see [`ShardPool`]).
    shard_pool: ShardPool,
    pub stats: AssemblerStats,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AssemblerOutput {
    FecStatus(FrameFecStatus),
    Frame(AssembledFrame),
    /// A frame was lost; the decoder needs an IDR to recover.
    NeedIdr,
    /// The lost frame reported next was a keyframe; its first packet came
    /// at this time.
    KeyframeLost(Instant),
}

impl FrameAssembler {
    /// `packet_size` is the value announced as `x-nv-video[0].packetSize`.
    pub fn new(packet_size: u32, codec: VideoCodec) -> Self {
        Self {
            shard_len: packet_size as usize + MAX_RTP_HEADER_LEN,
            codec,
            next_frame: None,
            pending: Vec::with_capacity(MAX_FRAME_LOOKAHEAD as usize + 2),
            report_fec: false,
            waiting_for_idr: true,
            needs_keyframe: true,
            show_through_loss: false,
            reorder_window: REORDER_WINDOW,
            max_reorder_window: MAX_REORDER_WINDOW,
            widened_at: None,
            expired: std::collections::VecDeque::with_capacity(LATE_TRACKED_FRAMES),
            pool: BufferPool::default(),
            shard_pool: ShardPool::default(),
            stats: AssemblerStats {
                reorder_window_us: REORDER_WINDOW.as_micros() as u64,
                max_reorder_window_us: REORDER_WINDOW.as_micros() as u64,
                ..AssemblerStats::default()
            },
        }
    }

    pub fn shard_len(&self) -> usize {
        self.shard_len
    }

    /// Suppresses delta frames until the decoder has a fresh reference
    /// (even with [`show_through_loss`](Self::show_through_loss)).
    pub fn wait_for_keyframe(&mut self) {
        self.waiting_for_idr = true;
        self.needs_keyframe = true;
    }

    pub fn add(&mut self, packet: &[u8]) -> Vec<AssemblerOutput> {
        self.add_at(packet, Instant::now())
    }

    fn add_at(&mut self, packet: &[u8], now: Instant) -> Vec<AssemblerOutput> {
        // Time-based expiry runs once per packet, not once per stage: the
        // trailing drain in [`Self::add_shard`] covers the same ground.
        let mut out = self.expire(now);
        if let Some(info) = self.packet_info(packet) {
            out.extend(self.add_shard(packet, info, now));
        }
        out
    }

    fn packet_info(&self, packet: &[u8]) -> Option<PacketInfo> {
        let info = parse_packet(packet)?;
        let total_shards = usize::from(info.data_shards) + usize::from(info.parity_shards());
        (info.data_shards != 0
            && total_shards <= fec::MAX_SHARDS
            && usize::from(info.fec_index) < total_shards
            && info.block <= info.last_block
            && packet.len() <= self.shard_len)
            .then_some(info)
    }

    /// Hands the shard buffers of a finished or lost frame back to the pool.
    fn recycle_blocks(blocks: &mut [Option<Block>; 4], pool: &mut ShardPool) {
        for block in blocks.iter_mut() {
            let Some(block) = block.as_mut() else {
                continue;
            };
            for shard in block.shards.iter_mut() {
                if let Some(shard) = shard.take() {
                    pool.give(shard);
                }
            }
        }
    }

    /// Adds one shard to its frame. The caller has already run time-based
    /// expiry for this `now` (see [`Self::add_at`]).
    fn add_shard(&mut self, packet: &[u8], info: PacketInfo, now: Instant) -> Vec<AssemblerOutput> {
        let mut out = Vec::new();
        let next = *self.next_frame.get_or_insert(info.frame);
        if frame_before(info.frame, next) {
            self.note_late(info.frame, now);
            return out;
        }
        let index = self
            .pending
            .binary_search_by_key(&info.frame.wrapping_sub(next), |f| f.number.wrapping_sub(next))
            .unwrap_or_else(|index| {
                self.pending.insert(
                    index,
                    FrameState {
                        number: info.frame,
                        received_at: now,
                        timestamp: info.timestamp,
                        blocks: Default::default(),
                        last_block: usize::from(info.last_block),
                        result: None,
                    },
                );
                index
            });
        let frame = &mut self.pending[index];
        if frame.result.is_none() && frame.last_block == usize::from(info.last_block) {
            let block = frame.blocks[usize::from(info.block)].get_or_insert_with(|| Block::new(info));
            match block.add(info, packet, self.shard_len, self.report_fec, &mut self.shard_pool) {
                Ok((recovered, status)) => {
                    if let Some(status) = status {
                        out.push(AssemblerOutput::FecStatus(status));
                    }
                    self.stats.recovered_packets += recovered as u64;
                    if frame.blocks[..=frame.last_block]
                        .iter()
                        .all(|b| b.as_ref().is_some_and(Block::complete))
                    {
                        let payloads: Vec<_> = frame
                            .blocks
                            .iter()
                            .flatten()
                            .flat_map(|block| block.shards[..block.data_shards].iter().flatten())
                            .map(|shard| &shard[SHARD_HEADER_LEN..])
                            .collect();
                        frame.result = Some(depacketize_at(
                            frame.number,
                            &payloads,
                            self.codec,
                            frame.received_at,
                            frame.timestamp,
                            &self.pool,
                        ));
                        Self::recycle_blocks(&mut frame.blocks, &mut self.shard_pool);
                        frame.blocks = Default::default();
                    }
                }
                Err(_) => frame.result = Some(None),
            }
        } else if frame.result.is_none() {
            // A shard whose frame ends at a different block than the ones already
            // seen. Usually a corrupted multi_blocks field; the host reconfiguring
            // mid-frame would look the same. Without this the packet disappears and
            // the frame only shows up as an unexplained loss.
            self.stats.mismatched_last_block += 1;
        }

        self.drain(now, &mut out);
        out
    }

    /// Copies the assembler's counters to the shared block the UI polls. They
    /// are only read for the on-screen report, so this runs a few times a
    /// second rather than once per datagram.
    fn publish(&self, counters: &VideoCounters) {
        let stats = &self.stats;
        counters.recovered.store(stats.recovered_packets, Ordering::Relaxed);
        counters.lost_frames.store(stats.lost_frames, Ordering::Relaxed);
        counters
            .dropped_waiting_idr
            .store(stats.dropped_waiting_idr, Ordering::Relaxed);
        counters.late_packets.store(stats.late_packets, Ordering::Relaxed);
        counters.late_frames.store(stats.late_frames, Ordering::Relaxed);
        for (counter, value) in counters.late_buckets.iter().zip(stats.late_buckets) {
            counter.store(value, Ordering::Relaxed);
        }
        counters.late_max_us.store(stats.late_max_us, Ordering::Relaxed);
        counters
            .shown_through_loss
            .store(stats.shown_through_loss, Ordering::Relaxed);
        counters
            .mismatched_last_block
            .store(stats.mismatched_last_block, Ordering::Relaxed);
        counters
            .reorder_window_us
            .store(stats.reorder_window_us, Ordering::Relaxed);
        counters
            .max_reorder_window_us
            .store(stats.max_reorder_window_us, Ordering::Relaxed);
    }

    fn expire(&mut self, now: Instant) -> Vec<AssemblerOutput> {
        let mut out = Vec::new();
        self.drain(now, &mut out);
        out
    }

    fn drain(&mut self, now: Instant, out: &mut Vec<AssemblerOutput>) {
        self.relax_reorder_window(now);
        while let Some(first) = self.pending.first_mut() {
            let next = self.next_frame.expect("buffered frames have a sequence start");
            let number = first.number;
            if number == next
                && let Some(result) = first.result.take()
            {
                self.pending.remove(0);
                self.next_frame = Some(next.wrapping_add(1));
                match result {
                    Some(frame)
                        if frame.keyframe
                            || !self.waiting_for_idr
                            || (self.show_through_loss && !self.needs_keyframe) =>
                    {
                        if frame.keyframe {
                            self.waiting_for_idr = false;
                            self.needs_keyframe = false;
                        } else if self.waiting_for_idr {
                            self.stats.shown_through_loss += 1;
                        }
                        self.stats.frames += 1;
                        out.push(AssemblerOutput::Frame(frame));
                    }
                    Some(_) => self.stats.dropped_waiting_idr += 1,
                    None => self.mark_lost(1, out),
                }
                continue;
            }

            // Evidence of a newer frame starts the deadline. A slow sender
            // alone is never treated as packet loss.
            let Some(deadline) = self.deadline() else {
                break;
            };
            let newest = self.pending.last().expect("we have at least one future frame");
            if newest.number.wrapping_sub(next) <= MAX_FRAME_LOOKAHEAD && now < deadline {
                break;
            }
            let skipped = if number == next {
                let mut expired = self.pending.remove(0);
                self.remember_expired(number, now);
                if self.report_fec {
                    for block in expired
                        .blocks
                        .iter()
                        .flatten()
                        .filter(|b| !b.complete() && b.received > 0)
                    {
                        out.push(AssemblerOutput::FecStatus(block.status()));
                    }
                }
                if self.codec != VideoCodec::PyroWave && expired.is_keyframe() {
                    out.push(AssemblerOutput::KeyframeLost(expired.received_at));
                }
                Self::recycle_blocks(&mut expired.blocks, &mut self.shard_pool);
                1
            } else {
                let skipped = number.wrapping_sub(next);
                // Frames with no packet yet: remember them too, a packet may
                // still arrive. Only the most recent ones fit.
                let first = skipped.saturating_sub(LATE_TRACKED_FRAMES as u32);
                for offset in first..skipped {
                    self.remember_expired(next.wrapping_add(offset), now);
                }
                skipped
            };
            self.next_frame = Some(next.wrapping_add(skipped));
            self.mark_lost(skipped, out);
        }
    }

    /// When the frame everything newer waits for is given up on; `None` while
    /// nothing newer has arrived.
    fn deadline(&self) -> Option<Instant> {
        let next = self.next_frame?;
        let newer = self.pending.iter().filter(|frame| frame.number != next);
        Some(newer.map(|frame| frame.received_at).min()? + self.reorder_window)
    }

    fn remember_expired(&mut self, number: u32, at: Instant) {
        if self.expired.len() == LATE_TRACKED_FRAMES {
            self.expired.pop_front();
        }
        self.expired.push_back(ExpiredFrame {
            number,
            at,
            late: false,
            window: self.reorder_window,
        });
    }

    /// A packet for a frame before the next expected one: count it when that
    /// frame was given up on (duplicates of delivered frames are ignored).
    fn note_late(&mut self, number: u32, now: Instant) {
        // Given-up-on frames are remembered in increasing order, so the
        // window is searched by number instead of scanning up to
        // LATE_TRACKED_FRAMES entries for every late packet. Relative
        // subtraction keeps the order meaningful across the 32-bit wrap.
        let base = match self.expired.front() {
            Some(oldest) => oldest.number,
            None => return,
        };
        let index = match self
            .expired
            .make_contiguous()
            .binary_search_by_key(&number.wrapping_sub(base), |frame| frame.number.wrapping_sub(base))
        {
            Ok(index) => index,
            Err(_) => return,
        };
        let frame = &mut self.expired[index];
        let late = now.saturating_duration_since(frame.at);
        let needed = frame.window + late + Duration::from_millis(2);
        self.stats.late_packets += 1;
        if !frame.late {
            frame.late = true;
            self.stats.late_frames += 1;
        }
        let ms = late.as_millis() as u64;
        let bucket = LATE_BUCKETS_MS
            .iter()
            .position(|&limit| ms < limit)
            .unwrap_or(LATE_BUCKETS_MS.len());
        self.stats.late_buckets[bucket] += 1;
        self.stats.late_max_us = self.stats.late_max_us.max(late.as_micros() as u64);

        // This packet came shortly after its frame was given up on: a
        // slightly longer window would have kept the frame (and spared a
        // keyframe). Widen it, but only as far as a link's jitter is worth
        // waiting for; packets later than that stay lost.
        if needed <= self.max_reorder_window {
            self.reorder_window = self.reorder_window.max(needed);
            self.widened_at = Some(now);
            self.note_reorder_window();
        }
    }

    /// Narrows a widened window again once the late packets stop.
    fn relax_reorder_window(&mut self, now: Instant) {
        if let Some(at) = self.widened_at
            && now.saturating_duration_since(at) >= REORDER_WINDOW_HOLD
        {
            let extra = self.reorder_window.saturating_sub(REORDER_WINDOW) / 2;
            self.reorder_window = REORDER_WINDOW + extra;
            self.widened_at = (extra >= Duration::from_millis(1)).then_some(now);
            if self.widened_at.is_none() {
                self.reorder_window = REORDER_WINDOW;
            }
            self.note_reorder_window();
        }
    }

    fn note_reorder_window(&mut self) {
        let us = self.reorder_window.as_micros() as u64;
        self.stats.reorder_window_us = us;
        self.stats.max_reorder_window_us = self.stats.max_reorder_window_us.max(us);
    }

    fn mark_lost(&mut self, count: u32, out: &mut Vec<AssemblerOutput>) {
        self.stats.lost_frames += u64::from(count);
        if self.codec == VideoCodec::PyroWave {
            return;
        }
        self.waiting_for_idr = true;
        if !matches!(out.last(), Some(AssemblerOutput::NeedIdr)) {
            out.push(AssemblerOutput::NeedIdr);
        }
    }
}

/// Tells the host's frame times from the ones on repeated pictures.
#[derive(Default)]
struct HostTimes {
    reports_latency: bool,
}

impl HostTimes {
    /// Hermes and Sunshine send no latency (0) with a picture they encoded
    /// again: it has no capture time, and its timestamp is when it was sent.
    fn of(&mut self, frame: &AssembledFrame) -> Option<u32> {
        self.reports_latency |= frame.host_latency_100us > 0;
        (frame.host_latency_100us > 0 || !self.reports_latency).then_some(frame.timestamp)
    }
}

/// Joins shard payloads into an access unit and strips the frame header.
pub fn depacketize(frame: u32, payloads: &[Vec<u8>], codec: VideoCodec) -> Option<AssembledFrame> {
    depacketize_at(frame, payloads, codec, Instant::now(), 0, &BufferPool::default())
}

fn depacketize_at(
    frame: u32,
    payloads: &[impl AsRef<[u8]>],
    codec: VideoCodec,
    received_at: Instant,
    timestamp: u32,
    pool: &BufferPool,
) -> Option<AssembledFrame> {
    let first = payloads.first()?.as_ref();
    if first.len() < 8 {
        return None;
    }
    let header_len = if first[0] == 0x01 { 8 } else { 44 };
    let frame_type = first[3];
    let latency = u16::from_le_bytes([first[1], first[2]]);
    let last_len = u16::from_le_bytes([first[4], first[5]]) as usize;
    let capacity = first.len();

    // Hermes pads the last RTP shard. Zeroes are valid codec bytes, so use
    // only the explicit last-payload length, including the single-shard case.
    if codec == VideoCodec::PyroWave {
        let (last, prefix) = payloads.split_last()?;
        let tail = last.as_ref().get(..last_len)?;
        if header_len != 8 || tail.is_empty() {
            return None;
        }
        let mut parts = prefix.iter().map(AsRef::as_ref).chain(std::iter::once(tail));
        let start = parts.next()?.get(header_len..)?;
        let mut data = pool.take(start.len() + parts.clone().map(<[u8]>::len).sum::<usize>());
        data.extend_from_slice(start);
        for part in parts {
            data.extend_from_slice(part);
        }
        return (!data.is_empty()).then_some(AssembledFrame {
            frame,
            data,
            keyframe: true,
            host_latency_100us: latency,
            received_at,
            timestamp,
        });
    }

    let total_len: usize = payloads.iter().map(|part| part.as_ref().len()).sum();
    if total_len < header_len {
        return None;
    }
    let mut data = pool.take(total_len - header_len);
    data.extend_from_slice(first.get(header_len..)?);
    for part in &payloads[1..] {
        data.extend_from_slice(part.as_ref());
    }
    // Exact length: (packets - 1) full payloads + the last packet's length.
    if header_len == 8 && last_len > 0 && last_len <= capacity {
        let exact = (payloads.len() - 1) * capacity + last_len;
        if exact <= total_len && exact >= header_len {
            data.truncate(exact - header_len);
        }
    } else if codec != VideoCodec::Av1 {
        while data.last() == Some(&0) {
            data.pop();
        }
    }
    let keyframe = frame_type == 2 || is_keyframe_bitstream(&data, codec);
    Some(AssembledFrame {
        frame,
        data,
        keyframe,
        host_latency_100us: latency,
        received_at,
        timestamp,
    })
}

/// Scans Annex B NAL headers for IDR/parameter sets.
pub fn is_keyframe_bitstream(data: &[u8], codec: VideoCodec) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        let start = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            Some(i + 3)
        } else {
            None
        };
        if let Some(n) = start {
            if n < data.len() {
                let header = data[n];
                match codec {
                    VideoCodec::H264 => {
                        let t = header & 0x1f;
                        if t == 5 || t == 7 {
                            return true;
                        }
                        if t == 1 {
                            return false;
                        }
                    }
                    VideoCodec::Hevc => {
                        let t = (header >> 1) & 0x3f;
                        if (16..=21).contains(&t) || t == 32 || t == 33 {
                            return true;
                        }
                        if t < 16 {
                            return false;
                        }
                    }
                    VideoCodec::Av1 | VideoCodec::PyroWave => return false,
                }
            }
            i = n;
        } else {
            i += 1;
        }
    }
    false
}

const HDR10PLUS: [u8; 7] = [0xb5, 0, 0x3c, 0, 1, 4, 1];

fn read_av1_leb128(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..56).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn contains_av1_hdr10plus(mut data: &[u8]) -> bool {
    while let Some((&header, rest)) = data.split_first() {
        if header & 0x83 != 0x02 {
            return false;
        }
        data = if header & 0x04 != 0 {
            let Some((&extension, payload)) = rest.split_first() else {
                return false;
            };
            if extension != 0 {
                return false;
            }
            payload
        } else {
            rest
        };
        let Some(size) = read_av1_leb128(&mut data).and_then(|size| usize::try_from(size).ok()) else {
            return false;
        };
        let Some((mut payload, rest)) = data.split_at_checked(size) else {
            return false;
        };
        match (header >> 3) & 0x0f {
            3 | 6 => return false,
            5 if read_av1_leb128(&mut payload) == Some(4) => {
                if payload.len() > HDR10PLUS.len() + 1
                    && payload.starts_with(&HDR10PLUS)
                    && payload.last() == Some(&0x80)
                {
                    return true;
                }
            }
            _ => {}
        }
        data = rest;
    }
    false
}

fn contains_hevc_hdr10plus(mut data: &[u8]) -> bool {
    const START: [u8; 3] = [0, 0, 1];
    let start = |bytes: &[u8]| bytes.windows(3).position(|w| w == START);
    let Some(first) = start(data) else { return false };
    data = &data[first + START.len()..];
    while data.len() >= 2 {
        let kind = (data[0] >> 1) & 0x3f;
        if kind < 32 {
            return false;
        }
        let end = start(&data[2..]).map_or(data.len(), |pos| pos + 2);
        if kind == 39 {
            let mut zeros = 0;
            let mut rbsp = data[2..end].iter().copied().filter(|&b| {
                let escape = zeros == 2 && b == 3;
                zeros = if b == 0 { (zeros + 1).min(2) } else { 0 };
                !escape
            });
            fn sei_value(bytes: &mut impl Iterator<Item = u8>) -> Option<usize> {
                let mut value = 0usize;
                for b in bytes {
                    value = value.checked_add(usize::from(b))?;
                    if b != 255 {
                        return Some(value);
                    }
                }
                None
            }
            while let Some(kind) = sei_value(&mut rbsp) {
                let Some(size) = sei_value(&mut rbsp) else { break };
                if kind == 4 && size > HDR10PLUS.len() {
                    let mut payload = rbsp.by_ref().take(size);
                    let matches = payload.by_ref().take(HDR10PLUS.len()).eq(HDR10PLUS);
                    let remaining = payload.count();
                    if matches && remaining == size - HDR10PLUS.len() {
                        return true;
                    }
                } else if rbsp.by_ref().take(size).count() != size {
                    break;
                }
            }
        }
        if end == data.len() {
            break;
        }
        data = &data[end + START.len()..];
    }
    false
}

/// Configuration of the receive side.
#[derive(Debug, Clone)]
pub struct VideoConfig {
    pub report_fec: bool,
    pub remote: SocketAddr,
    pub local: Option<SocketAddr>,
    pub ping_payload: Option<[u8; 16]>,
    pub packet_size: u32,
    pub format: VideoFormat,
    pub hdr10plus: bool,
    pub hevc_dolby_vision: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// `Some(key)` when the host encrypts video.
    pub decrypt_key: Option<[u8; 16]>,
    /// The control link's round trip, which times keyframe requests.
    pub round_trip: Arc<RoundTrip>,
    /// See [`FrameAssembler::show_through_loss`].
    pub show_through_loss: bool,
}

/// The control link's smoothed round trip and its variance, shared with the
/// video receive loop. Empty until the control stream has measured one.
#[derive(Debug, Default)]
pub struct RoundTrip(AtomicU64);

impl RoundTrip {
    pub fn set(&self, rtt_ms: u32, variance_ms: u32) {
        self.0.store(
            u64::from(rtt_ms.max(1)) << 32 | u64::from(variance_ms),
            Ordering::Relaxed,
        );
    }

    pub fn get(&self) -> Option<(Duration, Duration)> {
        let value = self.0.load(Ordering::Relaxed);
        (value != 0).then(|| {
            (
                Duration::from_millis(value >> 32),
                Duration::from_millis(value & 0xffff_ffff),
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoFeedback {
    FecStatus(FrameFecStatus),
    NeedIdr { loss_detected_at: Option<Instant> },
    FirstFrame,
    Hdr10PlusMetadata,
    DolbyVisionMetadata,
    NoVideo,
    VideoStalled,
    SocketFailed(String),
    SinkFailed(String),
}

#[derive(Debug, Default)]
pub struct VideoCounters {
    pub packets: AtomicU64,
    pub fec_reports_sent: AtomicU64,
    /// [`crate::control::Control::report_loss_stats`] sends that left the socket.
    /// The host needs them to size adaptive FEC, so a session that shows none
    /// means the client never counted a loss, not that the link was clean.
    pub loss_stats_sent: AtomicU64,
    pub bytes: AtomicU64,
    pub frames: AtomicU64,
    /// Frame index of the last frame handed to the decoder, for loss reports.
    pub last_good_frame: AtomicU32,
    pub recovered: AtomicU64,
    pub lost_frames: AtomicU64,
    pub dropped_waiting_idr: AtomicU64,
    /// See [`AssemblerStats::late_packets`] and the fields after it.
    pub late_packets: AtomicU64,
    pub late_frames: AtomicU64,
    pub late_buckets: [AtomicU64; LATE_BUCKETS_MS.len() + 1],
    pub late_max_us: AtomicU64,
    /// See the [`AssemblerStats`] fields of the same names.
    pub shown_through_loss: AtomicU64,
    pub mismatched_last_block: AtomicU64,
    pub reorder_window_us: AtomicU64,
    pub max_reorder_window_us: AtomicU64,
    pub recovery: VideoRecoveryCounters,
    /// Sum of host-reported processing latency, and how many frames had it.
    pub host_latency_us: AtomicU64,
    pub host_latency_frames: AtomicU64,
}

#[derive(Debug, Default)]
pub struct VideoRecoveryCounters {
    pub loss_requests: AtomicU64,
    pub loss_sends: AtomicU64,
    pub loss_to_send_us: AtomicU64,
    pub max_loss_to_send_us: AtomicU64,
    pub decoder_requests: AtomicU64,
    pub backlog_requests: AtomicU64,
    pub silence_requests: AtomicU64,
    pub retries: AtomicU64,
    pub send_errors: AtomicU64,
    pub keyframes_received: AtomicU64,
    pub request_to_keyframe_us: AtomicU64,
    pub max_request_to_keyframe_us: AtomicU64,
    pub keyframes_already_arriving: AtomicU64,
    pub request_to_keyframe_packet_us: AtomicU64,
    pub max_request_to_keyframe_packet_us: AtomicU64,
    pub keyframe_packet_to_assembly_us: AtomicU64,
    pub max_keyframe_packet_to_assembly_us: AtomicU64,
    /// How long an unanswered request waits before asking again, and the
    /// least spacing between requests for separate losses, as last timed
    /// from the round trip (see [`IdrRequests::adapt`]).
    pub retry_after_us: AtomicU64,
    pub min_gap_us: AtomicU64,
}

impl VideoRecoveryCounters {
    pub fn requests(&self) -> u64 {
        [
            &self.loss_requests,
            &self.decoder_requests,
            &self.backlog_requests,
            &self.silence_requests,
            &self.retries,
        ]
        .into_iter()
        .map(|n| n.load(Ordering::Relaxed))
        .sum()
    }

    fn request(&self, reason: IdrReason, loss_detected_at: Option<Instant>, emit: &impl Fn(VideoFeedback)) {
        match reason {
            IdrReason::Loss => &self.loss_requests,
            IdrReason::Decoder => &self.decoder_requests,
            IdrReason::Backlog => &self.backlog_requests,
            IdrReason::Silence => &self.silence_requests,
            IdrReason::Retry => &self.retries,
        }
        .fetch_add(1, Ordering::Relaxed);
        debug!("video keyframe requested ({reason:?})");
        emit(VideoFeedback::NeedIdr { loss_detected_at });
    }

    fn recovered(&self, requested: Instant, frame: &AssembledFrame, assembled: Instant) {
        let total_us = assembled.saturating_duration_since(requested).as_micros() as u64;
        let assembly_us = assembled.saturating_duration_since(frame.received_at).as_micros() as u64;
        self.request_to_keyframe_us.fetch_add(total_us, Ordering::Relaxed);
        self.max_request_to_keyframe_us.fetch_max(total_us, Ordering::Relaxed);
        self.keyframe_packet_to_assembly_us
            .fetch_add(assembly_us, Ordering::Relaxed);
        self.max_keyframe_packet_to_assembly_us
            .fetch_max(assembly_us, Ordering::Relaxed);
        if let Some(elapsed) = frame.received_at.checked_duration_since(requested) {
            let first_packet_us = elapsed.as_micros() as u64;
            self.request_to_keyframe_packet_us
                .fetch_add(first_packet_us, Ordering::Relaxed);
            self.max_request_to_keyframe_packet_us
                .fetch_max(first_packet_us, Ordering::Relaxed);
        } else {
            // The keyframe was already arriving when we asked for one.
            self.keyframes_already_arriving.fetch_add(1, Ordering::Relaxed);
        }
        self.keyframes_received.fetch_add(1, Ordering::Relaxed);
        debug!(
            "video recovered with keyframe {} after {:.2} ms (first packet to assembly {:.2} ms)",
            frame.frame,
            total_us as f64 / 1000.0,
            assembly_us as f64 / 1000.0,
        );
    }
}

pub struct VideoReceiver {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    pub counters: Arc<VideoCounters>,
}

pub fn bind_udp(remote: &SocketAddr) -> io::Result<UdpSocket> {
    bind_udp_from(remote, None)
}

pub(crate) fn bind_udp_from(remote: &SocketAddr, local: Option<SocketAddr>) -> io::Result<UdpSocket> {
    if let Some(local) = local {
        return UdpSocket::bind(crate::rtsp::media_source(local, *remote));
    }
    let bind: SocketAddr = match remote.ip() {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    UdpSocket::bind(bind)
}

/// Receive buffer for the video socket. A 1080p keyframe arrives as a
/// burst of a few hundred packets; the default (~200 KB on Android) can't
/// hold one while the receive thread is busy, and the kernel drops what
/// doesn't fit, more than FEC can repair. Moonlight asks for ~3 MB too.
///
/// The kernel clamps the *request* to `net.core.rmem_max` and then reports
/// twice what it reserved, so asking for 8 MiB with `rmem_max` at 2 MiB
/// yields a 4 MiB reading and only 2 MiB of usable queue. A 4K host that
/// overshoots its own rate limit has been seen to send a single frame of
/// 2.4 MB at once, which is larger than the queue most devices grant here.
pub const VIDEO_RECV_BUFFER: usize = 8 << 20;

/// Asks the kernel for a `bytes` receive buffer (it may grant less, up to
/// `net.core.rmem_max`); returns what it actually reserved.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn set_recv_buffer(socket: &UdpSocket, bytes: usize) -> io::Result<usize> {
    use std::os::fd::AsRawFd;

    const SOL_SOCKET: i32 = 1;
    const SO_RCVBUF: i32 = 8;
    unsafe extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const std::ffi::c_void, len: u32) -> i32;
        fn getsockopt(fd: i32, level: i32, name: i32, value: *mut std::ffi::c_void, len: *mut u32) -> i32;
    }
    let fd = socket.as_raw_fd();
    let wanted = i32::try_from(bytes).unwrap_or(i32::MAX);
    // SAFETY: plain setsockopt/getsockopt on a socket we own, with a
    // correctly sized i32 option value.
    unsafe {
        if setsockopt(fd, SOL_SOCKET, SO_RCVBUF, (&raw const wanted).cast(), 4) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut got: i32 = 0;
        let mut len: u32 = 4;
        if getsockopt(fd, SOL_SOCKET, SO_RCVBUF, (&raw mut got).cast(), &mut len) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(got.max(0) as usize)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn set_recv_buffer(_socket: &UdpSocket, _bytes: usize) -> io::Result<usize> {
    Ok(0)
}

/// `payload(16) | seq(be32)` or the legacy "PING".
pub fn ping_packet(payload: Option<&[u8; 16]>, seq: u32) -> Vec<u8> {
    match payload {
        Some(p) => {
            let mut v = p.to_vec();
            v.extend_from_slice(&seq.to_be_bytes());
            v
        }
        None => b"PING".to_vec(),
    }
}

impl VideoReceiver {
    pub fn start(cfg: VideoConfig, sink: Box<dyn VideoSink>, feedback: Sender<VideoFeedback>) -> io::Result<Self> {
        Self::start_with_events(cfg, sink, move |event| {
            let _ = feedback.send(event);
        })
    }

    pub(super) fn start_with_events(
        cfg: VideoConfig,
        mut sink: Box<dyn VideoSink>,
        emit: impl Fn(VideoFeedback) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let emit = Arc::new(emit);
        // The decoder's requests go through the receive loop, which keeps
        // one IDR request in flight (see `IdrRequests`).
        let decoder_wants_idr = Arc::new(DecoderRequests::default());
        {
            let requests = decoder_wants_idr.clone();
            sink.attach_keyframe_requester(KeyframeRequester::new(move |cause| requests.set(cause)));
        }
        let failed = emit.clone();
        sink.attach_failure_handler(Box::new(move |why| {
            failed(VideoFeedback::SinkFailed(why));
        }));
        sink.set_hevc_dolby_vision(cfg.hevc_dolby_vision);
        sink.setup(cfg.format, cfg.width, cfg.height, cfg.fps)
            .map_err(|e| io::Error::other(format!("video decoder setup failed: {e}")))?;
        let socket = bind_udp_from(&cfg.remote, cfg.local)?;
        match set_recv_buffer(&socket, VIDEO_RECV_BUFFER) {
            // Linux reports twice the usable size (bookkeeping included).
            Ok(got) if got >= VIDEO_RECV_BUFFER => info!("video receive buffer: {} KiB", got / 1024),
            Ok(got) => warn!(
                "video receive buffer: {} KiB of the {} KiB asked for; a single large host frame can be \
                 bigger than this queue, and the overflow looks like a whole missing frame. Raising \
                 net.core.rmem_max to at least {} KiB on this device would let the request through.",
                got / 1024,
                VIDEO_RECV_BUFFER / 1024,
                VIDEO_RECV_BUFFER / 1024
            ),
            Err(e) => warn!("could not enlarge the video receive buffer: {e}"),
        }
        socket.set_read_timeout(Some(REORDER_WINDOW))?;
        let mut receiver = Self {
            stop: Arc::new(AtomicBool::new(false)),
            counters: Arc::new(VideoCounters::default()),
            threads: Vec::new(),
        };

        {
            let socket = socket.try_clone()?;
            let stop = receiver.stop.clone();
            let remote = cfg.remote;
            let payload = cfg.ping_payload;
            receiver.threads.push(
                std::thread::Builder::new()
                    .name("hestia-video-ping".into())
                    .spawn(move || {
                        let mut seq = 0u32;
                        while !stop.load(Ordering::Relaxed) {
                            seq += 1;
                            let _ = socket.send_to(&ping_packet(payload.as_ref(), seq), remote);
                            std::thread::sleep(PING_INTERVAL);
                        }
                    })?,
            );
        }

        {
            let stop = receiver.stop.clone();
            let counters = receiver.counters.clone();
            receiver.threads.push(
                std::thread::Builder::new()
                    .name("hestia-video-rx".into())
                    .spawn(move || {
                        crate::thread_priority::raise_current("hestia-video-rx", crate::thread_priority::Role::Video);
                        receive_loop(socket, cfg, sink, emit.as_ref(), stop, counters, decoder_wants_idr)
                    })?,
            );
        }
        Ok(receiver)
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for VideoReceiver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum VideoInactivity {
    WaitingForFirstPacket,
    Probe,
    Stalled,
}

struct VideoActivity {
    started: Instant,
    last_packet: Option<Instant>,
    probed: bool,
}

impl VideoActivity {
    fn new(started: Instant) -> Self {
        Self {
            started,
            last_packet: None,
            probed: false,
        }
    }

    fn received(&mut self, now: Instant) {
        if self.last_packet.replace(now).is_none() {
            info!("first video packet after {:?}", now.duration_since(self.started));
        }
        self.probed = false;
    }

    fn inactivity(&mut self, now: Instant) -> Option<VideoInactivity> {
        let Some(last) = self.last_packet else {
            return (now.duration_since(self.started) >= FIRST_DATA_TIMEOUT)
                .then_some(VideoInactivity::WaitingForFirstPacket);
        };
        let silent = now.duration_since(last);
        if silent >= VIDEO_STALL_TIMEOUT {
            return Some(VideoInactivity::Stalled);
        }
        if silent >= VIDEO_STALL_PROBE && !self.probed {
            self.probed = true;
            return Some(VideoInactivity::Probe);
        }
        None
    }
}

/// Keyframe requests the decode thread left for the receive loop. One flag
/// per cause, so a backlog can't overwrite an error the loop hasn't seen yet.
#[derive(Debug, Default)]
struct DecoderRequests {
    error: AtomicBool,
    backlog: AtomicBool,
}

impl DecoderRequests {
    fn set(&self, cause: KeyframeCause) {
        match cause {
            KeyframeCause::Error => &self.error,
            KeyframeCause::Backlog => &self.backlog,
        }
        .store(true, Ordering::Relaxed);
    }

    /// Takes both: one keyframe answers them, at the error's pace.
    fn take(&self) -> Option<KeyframeCause> {
        let error = self.error.swap(false, Ordering::Relaxed);
        let backlog = self.backlog.swap(false, Ordering::Relaxed);
        if error {
            Some(KeyframeCause::Error)
        } else {
            backlog.then_some(KeyframeCause::Backlog)
        }
    }
}

/// What happened to a completed frame offered to the decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Offered {
    Submitted,
    /// The decoder asked for a keyframe; the frames still to come are
    /// skipped until one is submitted.
    NeedKeyframe,
    /// A delta frame skipped while waiting for a keyframe.
    Skipped,
}

/// Feeds one batch of completed frames to the decoder. When it asks for a
/// keyframe the rest of the batch is still offered: delta frames are skipped,
/// but a keyframe that completed in the same batch (often the IDR the client
/// asked for earlier) is submitted and ends the wait.
#[derive(Debug, Default)]
struct KeyframeGate {
    waiting: Option<KeyframeCause>,
}

impl KeyframeGate {
    /// Submits `frame` unless it's a delta frame and the decoder is waiting
    /// for a keyframe. `honour_need_keyframe` is false for codecs whose frames
    /// stand alone (PyroWave), where the decoder's answer is ignored.
    fn offer(&mut self, sink: &mut dyn VideoSink, frame: EncodedFrame, honour_need_keyframe: bool) -> Offered {
        if self.waiting.is_some() && !frame.keyframe {
            return Offered::Skipped;
        }
        let keyframe = frame.keyframe;
        if let SubmitResult::NeedKeyframe(cause) = sink.submit(frame)
            && honour_need_keyframe
        {
            self.waiting = Some(cause);
            Offered::NeedKeyframe
        } else {
            if keyframe {
                self.waiting = None;
            }
            Offered::Submitted
        }
    }

    /// Why the decoder still needs a keyframe at the end of the batch, if it does.
    fn waiting(&self) -> Option<KeyframeCause> {
        self.waiting
    }
}

/// One step of the receive loop: a datagram to process, nothing to do, or a
/// socket error that ends the stream.
enum Datagram {
    /// `slot` indexes this receiver's own buffers, so the caller can decrypt
    /// in place before reading the bytes back.
    Packet {
        slot: usize,
        len: usize,
    },
    Idle,
    Error(io::Error),
}

/// Reads the video socket a batch of datagrams at a time. `recvmmsg` costs one
/// syscall per burst instead of one per packet, which is most of the receive
/// thread's overhead at 4K bitrates. The socket's read timeout still bounds how
/// long a batch may wait.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct DatagramReader {
    socket: UdpSocket,
    slots: Vec<Vec<u8>>,
    iovs: Vec<libc::iovec>,
    addrs: Vec<libc::sockaddr_storage>,
    headers: Vec<libc::mmsghdr>,
    from: Vec<IpAddr>,
    next: usize,
    ready: usize,
}

/// Measured on the SHIELD at 4K60: a batch larger than one datagram delays the
/// last packet of a frame by up to a frame period (first packet to decode
/// queue p95 3 ms -> 14 ms), and the late picture loses its refresh slot.
/// One syscall per packet is what keeps the arrival spread flat.
#[cfg(any(target_os = "linux", target_os = "android"))]
const BATCH_SLOTS: usize = 1;

#[cfg(any(target_os = "linux", target_os = "android"))]
impl DatagramReader {
    fn new(socket: UdpSocket, size: usize) -> Self {
        let slots: Vec<Vec<u8>> = (0..BATCH_SLOTS).map(|_| vec![0u8; size]).collect();
        let mut iovs: Vec<libc::iovec> = slots
            .iter()
            .map(|slot| libc::iovec {
                iov_base: slot.as_ptr() as *mut std::ffi::c_void,
                iov_len: size,
            })
            .collect();
        let addrs = vec![unsafe { std::mem::zeroed::<libc::sockaddr_storage>() }; BATCH_SLOTS];
        let headers: Vec<libc::mmsghdr> = (0..BATCH_SLOTS)
            .map(|i| libc::mmsghdr {
                msg_hdr: libc::msghdr {
                    msg_name: (&raw const addrs[i]).cast_mut().cast(),
                    msg_namelen: std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t,
                    msg_iov: (&raw mut iovs[i]).cast(),
                    msg_iovlen: 1,
                    msg_control: std::ptr::null_mut(),
                    msg_controllen: 0,
                    msg_flags: 0,
                },
                msg_len: 0,
            })
            .collect();
        Self {
            socket,
            slots,
            iovs,
            addrs,
            headers,
            from: vec![IpAddr::V4(Ipv4Addr::UNSPECIFIED); BATCH_SLOTS],
            next: 0,
            ready: 0,
        }
    }

    fn slot(&mut self, index: usize) -> &mut [u8] {
        &mut self.slots[index]
    }

    /// Waits for the read timeout at most, and not beyond `deadline`.
    fn next(&mut self, expect: IpAddr, deadline: Option<Instant>) -> Datagram {
        if self.next >= self.ready {
            self.next = 0;
            self.ready = 0;
            match self.receive(deadline) {
                Ok(0) => return Datagram::Idle,
                Ok(count) => self.ready = count,
                Err(e) => return Datagram::Error(e),
            }
            for i in 0..self.ready {
                self.from[i] = storage_ip(&self.addrs[i]).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
                // Overlong datagrams are truncated like a plain recv_from, and
                // a shard that big cannot be reassembled anyway.
                if self.headers[i].msg_len as usize >= self.slots[i].len() {
                    self.headers[i].msg_len = 0;
                }
            }
        }
        while self.next < self.ready {
            let slot = self.next;
            self.next += 1;
            let len = self.headers[slot].msg_len as usize;
            if len == 0 {
                continue;
            }
            if self.from[slot] != expect {
                continue;
            }
            return Datagram::Packet { slot, len };
        }
        Datagram::Idle
    }

    /// Whether a datagram (or an error) is there before `deadline`. The
    /// socket's own timeout can't tell: it is rounded up to kernel ticks (6 ms
    /// takes 8 to 14 at 250 Hz) and starts again with every packet.
    fn readable_before(&self, deadline: Instant) -> bool {
        use std::os::fd::AsRawFd;

        // Never longer than the usual polling interval: the loop has a stop
        // flag and requests to look at too.
        let left = deadline.saturating_duration_since(Instant::now()).min(REORDER_WINDOW);
        let mut fd = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut timeout = unsafe { std::mem::zeroed::<libc::timespec>() };
        timeout.tv_nsec = left.subsec_nanos() as _;
        // An interrupted wait (-1) is an empty turn too.
        unsafe { libc::ppoll(&mut fd, 1, &timeout, std::ptr::null()) > 0 }
    }

    /// Datagrams are handed back even when the sender is not the host, so the
    /// caller's byte counters can ignore them; only errors are unusual.
    fn receive(&mut self, deadline: Option<Instant>) -> Result<usize, io::Error> {
        use std::os::fd::AsRawFd;

        let flags = match deadline {
            Some(deadline) if !self.readable_before(deadline) => return Ok(0),
            Some(_) => libc::MSG_DONTWAIT,
            None => 0,
        };
        // Re-arm the scatter/gather pointers: the kernel writes msg_len and the
        // address length back into the headers, and the buffers themselves are
        // stable because the slots never grow.
        for (i, header) in self.headers.iter_mut().enumerate() {
            header.msg_hdr.msg_iov = (&raw mut self.iovs[i]).cast();
            header.msg_hdr.msg_iovlen = 1;
            header.msg_hdr.msg_name = (&raw const self.addrs[i]).cast_mut().cast();
            header.msg_hdr.msg_namelen = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            header.msg_len = 0;
        }
        let got = unsafe {
            libc::recvmmsg(
                self.socket.as_raw_fd(),
                self.headers.as_mut_ptr(),
                BATCH_SLOTS as libc::c_uint,
                flags as _,
                std::ptr::null_mut(),
            )
        };
        if got < 0 {
            let e = io::Error::last_os_error();
            return Err(match e.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted => return Ok(0),
                io::ErrorKind::ConnectionRefused => io::Error::new(io::ErrorKind::ConnectionReset, e),
                _ => e,
            });
        }
        Ok(got as usize)
    }
}

/// Same interface without `recvmmsg`: one datagram per call.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
struct DatagramReader {
    socket: UdpSocket,
    slot: Vec<u8>,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl DatagramReader {
    fn new(socket: UdpSocket, size: usize) -> Self {
        Self {
            socket,
            slot: vec![0u8; size],
        }
    }

    fn slot(&mut self, _index: usize) -> &mut [u8] {
        &mut self.slot
    }

    /// The deadline is only as exact as the read timeout here.
    fn next(&mut self, expect: IpAddr, _deadline: Option<Instant>) -> Datagram {
        match self.socket.recv_from(&mut self.slot) {
            Ok((0, _)) => Datagram::Idle,
            Ok((len, from)) if from.ip() == expect => Datagram::Packet { slot: 0, len },
            Ok(_) => Datagram::Idle,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                Datagram::Idle
            }
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => Datagram::Idle,
            Err(e) => Datagram::Error(e),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn storage_ip(storage: &libc::sockaddr_storage) -> Option<IpAddr> {
    match i32::from(storage.ss_family) {
        libc::AF_INET => {
            let addr = unsafe { &*(storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>() };
            Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr))))
        }
        libc::AF_INET6 => {
            let addr = unsafe { &*(storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in6>() };
            Some(IpAddr::V6(Ipv6Addr::from(addr.sin6_addr.s6_addr)))
        }
        _ => None,
    }
}

fn receive_loop(
    socket: UdpSocket,
    cfg: VideoConfig,
    mut sink: Box<dyn VideoSink>,
    emit: &impl Fn(VideoFeedback),
    stop: Arc<AtomicBool>,
    counters: Arc<VideoCounters>,
    decoder_wants_idr: Arc<DecoderRequests>,
) {
    let mut assembler = FrameAssembler::new(cfg.packet_size, cfg.format.codec);
    assembler.report_fec = cfg.report_fec;
    assembler.show_through_loss = cfg.show_through_loss;
    if cfg.show_through_loss {
        info!("video: showing delta frames through losses (experimental)");
    }
    let shard_len = assembler.shard_len();
    let mut reader = DatagramReader::new(socket, shard_len + ENC_PREFIX_LEN + 64);
    let session = cfg.decrypt_key.as_ref().map(gcm_session);
    let mut activity = VideoActivity::new(Instant::now());
    let mut first_frame = false;
    let mut host_times = HostTimes::default();
    let mut check_hdr10plus = cfg.hdr10plus;
    let has_hdr10plus = match cfg.format.codec {
        VideoCodec::Av1 => contains_av1_hdr10plus,
        _ => contains_hevc_hdr10plus,
    };
    let mut check_dolby_vision = cfg.hevc_dolby_vision;
    let mut idr = IdrRequests::default();
    // Packet and byte totals accumulate here and reach the shared counters on
    // a cadence (see PUBLISH_*), not once per datagram.
    let mut packet_run = 0u64;
    let mut byte_run = 0u64;
    let mut published_at = Instant::now();
    let frame_interval = Duration::from_micros(1_000_000 / u64::from(cfg.fps.max(1)));
    idr.note_timing(&counters.recovery);
    let mut recovered_request = None;
    let mut recovered_loss = None;

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if let Some((rtt, variance)) = cfg.round_trip.get()
            && idr.adapt(rtt, variance, frame_interval)
        {
            idr.note_timing(&counters.recovery);
        }
        if let Some(cause) = decoder_wants_idr.take()
            && cfg.format.codec != VideoCodec::PyroWave
        {
            assembler.wait_for_keyframe();
            if let Some(reason) = idr.want(now, cause.into()) {
                counters.recovery.request(reason, idr.loss_detected_at, emit);
            }
        }
        let mut received = None;
        match reader.next(cfg.remote.ip(), assembler.deadline()) {
            Datagram::Packet { slot, len } => {
                packet_run += 1;
                byte_run += len as u64;
                received = Some((slot, len));
            }
            // Timeouts and interrupts are just an empty turn. ConnectionReset
            // can be an ICMP port-unreachable, and a signal while Android
            // sends the app to the background interrupts the wait.
            Datagram::Idle => {}
            Datagram::Error(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
            Datagram::Error(e) => {
                if !stop.load(Ordering::Relaxed) {
                    warn!("video socket error: {e}");
                    emit(VideoFeedback::SocketFailed(e.to_string()));
                }
                break;
            }
        }
        let now = Instant::now();
        let packet = if let Some((slot, len)) = received {
            match &session {
                Some(cipher) if len >= ENC_PREFIX_LEN + RTP_HEADER_LEN => {
                    let bytes = reader.slot(slot);
                    let iv: [u8; 12] = bytes[..12].try_into().unwrap_or_default();
                    let mut tag = [0u8; GCM_TAG_LEN];
                    tag.copy_from_slice(&bytes[16..32]);
                    // The shard decrypts where it landed, so a packet costs no
                    // allocation beyond the datagram the kernel already copied.
                    if gcm_decrypt_in_place(cipher, &iv, &mut bytes[ENC_PREFIX_LEN..len], &tag).is_some() {
                        Some(&bytes[ENC_PREFIX_LEN..len])
                    } else {
                        None
                    }
                }
                None => Some(&reader.slot(slot)[..len]),
                _ => None,
            }
        } else {
            None
        };
        // One clock reading per turn, shared by expiry, the assembler and the
        // idle checks; `Instant::now()` is a syscall on some platforms and this
        // loop runs once per datagram.
        let outputs = {
            let mut outputs = assembler.expire(now);
            if let Some((packet, info)) =
                packet.and_then(|packet| assembler.packet_info(packet).map(|info| (packet, info)))
            {
                activity.received(now);
                outputs.extend(assembler.add_shard(packet, info, now));
            }
            outputs
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match activity.inactivity(now) {
            Some(VideoInactivity::WaitingForFirstPacket) => {
                warn!("no video traffic from the host");
                emit(VideoFeedback::NoVideo);
                break;
            }
            Some(VideoInactivity::Probe) => {
                debug!("video paused; probing with a keyframe request");
                if let Some(reason) = idr.want(now, IdrReason::Silence) {
                    counters.recovery.request(reason, idr.loss_detected_at, emit);
                }
            }
            Some(VideoInactivity::Stalled) => {
                warn!("video stopped arriving from the host");
                emit(VideoFeedback::VideoStalled);
                break;
            }
            None => {}
        }
        let mut gate = KeyframeGate::default();
        for output in outputs {
            match output {
                AssemblerOutput::FecStatus(status) => emit(VideoFeedback::FecStatus(status)),
                AssemblerOutput::KeyframeLost(first_packet) => idr.keyframe_lost(first_packet),
                AssemblerOutput::NeedIdr => {
                    if let Some(reason) = idr.want(now, IdrReason::Loss) {
                        counters.recovery.request(reason, idr.loss_detected_at, emit);
                    }
                }
                AssemblerOutput::Frame(frame) => {
                    if gate.waiting().is_some() && !frame.keyframe {
                        // Out of the assembler already: count it as the
                        // assembler would have, had it been told sooner.
                        assembler.stats.dropped_waiting_idr += 1;
                        continue;
                    }
                    if check_dolby_vision && crate::dolby_vision::has_rpu(&frame.data) {
                        check_dolby_vision = false;
                        emit(VideoFeedback::DolbyVisionMetadata);
                    }
                    if check_hdr10plus && has_hdr10plus(&frame.data) {
                        check_hdr10plus = false;
                        emit(VideoFeedback::Hdr10PlusMetadata);
                    }
                    if !first_frame {
                        first_frame = true;
                        emit(VideoFeedback::FirstFrame);
                    }
                    counters.frames.fetch_add(1, Ordering::Relaxed);
                    counters.last_good_frame.store(frame.frame, Ordering::Relaxed);
                    if frame.keyframe {
                        let (request, loss) = idr.keyframe_arrived();
                        recovered_loss = loss.or(recovered_loss);
                        if let Some(request) = request {
                            counters.recovery.recovered(request, &frame, now);
                            recovered_request = Some(request);
                        }
                    }
                    if frame.host_latency_100us > 0 {
                        counters
                            .host_latency_us
                            .fetch_add(u64::from(frame.host_latency_100us) * 100, Ordering::Relaxed);
                        counters.host_latency_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    let host_time = host_times.of(&frame);
                    let encoded = EncodedFrame {
                        frame_number: frame.frame,
                        keyframe: frame.keyframe,
                        data: frame.data,
                        received_at: frame.received_at,
                        idr_requested_at: recovered_request,
                        loss_detected_at: recovered_loss,
                        host_latency: Some(Duration::from_micros(frame.host_latency_100us as u64 * 100)),
                        host_time,
                    };
                    let honour = cfg.format.codec != VideoCodec::PyroWave;
                    if gate.offer(sink.as_mut(), encoded, honour) == Offered::NeedKeyframe {
                        debug!("decoder asked for a keyframe");
                    }
                }
            }
        }
        // Only when no keyframe followed in this batch: one that did has
        // already given the decoder a fresh reference.
        if let Some(cause) = gate.waiting() {
            assembler.wait_for_keyframe();
            if let Some(reason) = idr.want(Instant::now(), cause.into()) {
                counters.recovery.request(reason, idr.loss_detected_at, emit);
            }
        }
        if let Some(reason) = idr.retry_due(now) {
            counters.recovery.request(reason, idr.loss_detected_at, emit);
        }
        // Publish at a fixed cadence instead of on every datagram: ~4 000
        // packets a second would otherwise do 13 shared stores each, and the UI
        // only reads them once a second.
        if packet_run >= PUBLISH_PACKETS || published_at.elapsed() >= PUBLISH_INTERVAL {
            counters.packets.fetch_add(packet_run, Ordering::Relaxed);
            counters.bytes.fetch_add(byte_run, Ordering::Relaxed);
            packet_run = 0;
            byte_run = 0;
            assembler.publish(&counters);
            published_at = now;
        }
    }
    counters.packets.fetch_add(packet_run, Ordering::Relaxed);
    counters.bytes.fetch_add(byte_run, Ordering::Relaxed);
    assembler.publish(&counters);
    stop.store(true, Ordering::Relaxed);
    sink.cleanup();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdrReason {
    Loss,
    Decoder,
    /// The decoder fell behind and dropped its queue.
    Backlog,
    Silence,
    Retry,
}

impl From<KeyframeCause> for IdrReason {
    fn from(cause: KeyframeCause) -> Self {
        match cause {
            KeyframeCause::Error => Self::Decoder,
            KeyframeCause::Backlog => Self::Backlog,
        }
    }
}

/// Keyframe requests: one in flight at a time. Losses while waiting don't
/// ask again (each IDR is large; asking per lost frame floods a lossy link
/// with keyframes and makes the loss worse); if none arrives within the
/// retry time, ask once more, or already after the minimum gap when the
/// keyframe came but was lost ([`IdrRequests::keyframe_lost`]). A loss
/// right after a usable keyframe waits for the minimum gap since the last
/// request. Both follow the link's round trip once it is known
/// ([`IdrRequests::adapt`]). When keyframes don't help (the decoder fails
/// again right after each one), requests space out, up to
/// [`IdrRequests::MAX_GAP`] apart, until the stream runs cleanly again.
/// A decoder that only fell behind is not failing: its request waits for the
/// minimum gap at most, and neither adds to that spacing nor cuts it short.
#[derive(Debug)]
struct IdrRequests {
    /// First assembly loss in this episode, including deferred requests.
    loss_detected_at: Option<Instant>,
    pending_since: Option<Instant>,
    /// The keyframe that answered the pending request was lost.
    answer_lost: bool,
    first_request: Option<Instant>,
    last_sent: Option<Instant>,
    /// The last request that wasn't for a backlog: how long ago the decoder
    /// last had to recover from anything but being slow.
    last_recovery: Option<Instant>,
    /// Least time between requests; grows while keyframes don't help.
    gap: Duration,
    /// The gap already grew for the last request.
    grew: bool,
    /// A request held back by the gap, sent once it has passed.
    deferred: Option<IdrReason>,
    /// How long a request may go unanswered before asking again.
    retry: Duration,
    /// Least spacing after the last request before a fresh loss or a decoder
    /// that fell behind asks again.
    min_gap: Duration,
}

impl Default for IdrRequests {
    fn default() -> Self {
        Self {
            loss_detected_at: None,
            pending_since: None,
            answer_lost: false,
            first_request: None,
            last_sent: None,
            last_recovery: None,
            gap: Duration::ZERO,
            grew: false,
            deferred: None,
            retry: Self::RETRY,
            min_gap: Self::MIN_GAP,
        }
    }
}

impl IdrRequests {
    /// The retry time until the round trip is known, and its ceiling.
    const RETRY: Duration = Duration::from_millis(1000);
    const RETRY_FLOOR: Duration = Duration::from_millis(200);
    /// Asking again this soon after a request means the keyframe didn't help.
    const STORM: Duration = Duration::from_millis(1500);
    /// The minimum gap until the round trip is known, and its ceiling.
    const MIN_GAP: Duration = Duration::from_millis(250);
    const MIN_GAP_FLOOR: Duration = Duration::from_millis(100);
    const MAX_GAP: Duration = Duration::from_secs(4);

    /// Times requests from the control link's round trip. A keyframe
    /// answers within about a round trip plus a frame or two (Hermes encodes
    /// one 5-25 ms after the request): on a 50 ms link, waiting a full
    /// second to ask again, or a quarter of one before reporting a fresh
    /// loss, only makes each freeze longer. Slow links keep the old timing,
    /// which the ceilings are. Returns whether anything changed.
    fn adapt(&mut self, rtt: Duration, variance: Duration, frame: Duration) -> bool {
        let retry = (rtt + variance * 4 + frame * 2).clamp(Self::RETRY_FLOOR, Self::RETRY);
        let min_gap = (rtt + frame * 2).clamp(Self::MIN_GAP_FLOOR, Self::MIN_GAP);
        let changed = (retry, min_gap) != (self.retry, self.min_gap);
        self.retry = retry;
        self.min_gap = min_gap;
        changed
    }

    fn note_timing(&self, counters: &VideoRecoveryCounters) {
        counters
            .retry_after_us
            .store(self.retry.as_micros() as u64, Ordering::Relaxed);
        counters
            .min_gap_us
            .store(self.min_gap.as_micros() as u64, Ordering::Relaxed);
    }

    /// A keyframe is needed: return the reason if a request should go out now.
    fn want(&mut self, now: Instant, reason: IdrReason) -> Option<IdrReason> {
        if reason == IdrReason::Loss {
            self.loss_detected_at.get_or_insert(now);
        }
        if self.pending_since.is_some() {
            return self.retry_due(now);
        }
        if reason == IdrReason::Backlog {
            if self.deferred.is_some() {
                // The held-back request brings the keyframe, at its own pace.
                return self.retry_due(now);
            }
            // Backlogs can keep requests closer than STORM for a whole stream:
            // don't let that keep the spacing of long-gone errors alive.
            if self
                .last_recovery
                .is_none_or(|at| now.duration_since(at) >= Self::STORM)
            {
                self.gap = Duration::ZERO;
                self.grew = false;
            }
        }
        match self.last_sent.map(|at| now.duration_since(at)) {
            Some(since) if since < Self::STORM => {
                // A fresh transport loss after a usable IDR is a new episode.
                // Keep a spacing floor, preserving exponential backoff for decoder failures.
                if reason == IdrReason::Loss {
                    self.gap = self.min_gap;
                    self.deferred = Some(reason);
                    self.grew = true;
                } else if reason != IdrReason::Backlog && !self.grew {
                    self.gap = (self.gap * 2).clamp(self.min_gap, Self::MAX_GAP);
                    self.grew = true;
                }
                if since < self.spacing(reason) {
                    // Anything else outranks a held-back backlog.
                    if matches!(self.deferred, None | Some(IdrReason::Backlog)) {
                        self.deferred = Some(reason);
                    }
                    return None;
                }
            }
            _ => self.gap = Duration::ZERO,
        }
        Some(self.send(now, reason))
    }

    /// Least time between the last request and one for `reason`.
    fn spacing(&self, reason: IdrReason) -> Duration {
        if reason == IdrReason::Backlog {
            self.min_gap
        } else {
            self.gap
        }
    }

    fn send(&mut self, now: Instant, reason: IdrReason) -> IdrReason {
        if reason != IdrReason::Backlog {
            self.last_recovery = Some(now);
        }
        self.pending_since = Some(now);
        self.answer_lost = false;
        self.first_request.get_or_insert(now);
        self.last_sent = Some(now);
        self.grew = false;
        self.deferred = None;
        reason
    }

    /// A keyframe was lost whose first packet came at `first_packet`. If that
    /// was after the pending request, it most likely was the answer. An older
    /// keyframe says nothing about it: the answer may still be on its way.
    fn keyframe_lost(&mut self, first_packet: Instant) {
        self.answer_lost |= self.pending_since.is_some_and(|asked| first_packet > asked);
    }

    /// A request is due: the pending one went unanswered for too long, or
    /// a held-back one's gap has passed.
    fn retry_due(&mut self, now: Instant) -> Option<IdrReason> {
        let retry = if self.answer_lost { self.min_gap } else { self.retry };
        match (self.pending_since, self.last_sent) {
            (Some(at), _) if now.duration_since(at) >= retry => Some(self.send(now, IdrReason::Retry)),
            (None, Some(last)) => self
                .deferred
                .filter(|&reason| now.duration_since(last) >= self.spacing(reason))
                .map(|reason| self.send(now, reason)),
            _ => None,
        }
    }

    fn keyframe_arrived(&mut self) -> (Option<Instant>, Option<Instant>) {
        self.pending_since = None;
        self.deferred = None;
        (self.first_request.take(), self.loss_detected_at.take())
    }
}

/// Test helper: packetizes a frame the way Sunshine/Hermes do.
#[cfg(any(test, feature = "mock-host"))]
pub(crate) fn packetize(
    frame: u32,
    data: &[u8],
    packet_size: usize,
    fec_percent: usize,
    seq_start: u16,
    idr: bool,
) -> Vec<Vec<u8>> {
    let blocksize = packet_size + MAX_RTP_HEADER_LEN;
    let capacity = blocksize - SHARD_HEADER_LEN;
    let mut header = vec![0x01, 0, 0, if idr { 2 } else { 1 }, 0, 0, 0, 0];
    let total = data.len() + header.len();
    let mut last = total % (packet_size - NV_HEADER_LEN);
    if last == 0 {
        last = packet_size - NV_HEADER_LEN;
    }
    header[4..6].copy_from_slice(&(last as u16).to_le_bytes());
    let mut payload = header;
    payload.extend_from_slice(data);
    let chunks: Vec<&[u8]> = payload.chunks(capacity).collect();
    let ds = chunks.len();
    let ps = (ds * fec_percent).div_ceil(100).max(1);
    let pct = (ps * 100).div_ceil(ds);
    let ps = (ds * pct).div_ceil(100);
    let mut shards: Vec<Vec<u8>> = chunks
        .iter()
        .enumerate()
        .map(|(x, c)| {
            let mut s = vec![0u8; blocksize];
            let nv = MAX_RTP_HEADER_LEN;
            s[nv + 4..nv + 8].copy_from_slice(&frame.to_le_bytes());
            let mut flags = FLAG_CONTAINS_PIC_DATA;
            if x == 0 {
                flags |= FLAG_SOF;
            }
            if x == ds - 1 {
                flags |= FLAG_EOF;
            }
            s[nv + 8] = flags;
            s[nv + 10] = 0x10;
            s[SHARD_HEADER_LEN..SHARD_HEADER_LEN + c.len()].copy_from_slice(c);
            s
        })
        .collect();
    shards.extend((0..ps).map(|_| vec![0u8; blocksize]));
    fec::encode(&mut shards, ds, ps).unwrap();
    for (x, s) in shards.iter_mut().enumerate() {
        let nv = MAX_RTP_HEADER_LEN;
        let fec_info = (x << 12 | ds << 22 | pct << 4) as u32;
        s[nv + 12..nv + 16].copy_from_slice(&fec_info.to_le_bytes());
        s[0] = 0x80 | FLAG_EXTENSION;
        s[2..4].copy_from_slice(&seq_start.wrapping_add(x as u16).to_be_bytes());
        s[nv + 4..nv + 8].copy_from_slice(&frame.to_le_bytes());
    }
    shards
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET_SIZE: usize = 1392;

    fn h264_frame(len: usize, idr: bool) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, if idr { 0x65 } else { 0x41 }];
        v.extend((0..len).map(|i| (i * 7 + 3) as u8 | 1));
        v
    }

    /// A decoder that falls behind on the delta frames listed in `overloaded`.
    struct BacklogSink {
        overloaded: Vec<u32>,
        submitted: Vec<u32>,
    }

    impl VideoSink for BacklogSink {
        fn setup(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
            Ok(())
        }
        fn submit(&mut self, frame: EncodedFrame) -> SubmitResult {
            self.submitted.push(frame.frame_number);
            if !frame.keyframe && self.overloaded.contains(&frame.frame_number) {
                SubmitResult::NeedKeyframe(KeyframeCause::Backlog)
            } else {
                SubmitResult::Ok
            }
        }
    }

    fn encoded(frame_number: u32, keyframe: bool) -> EncodedFrame {
        EncodedFrame {
            frame_number,
            keyframe,
            data: Vec::new().into(),
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
            host_time: None,
        }
    }

    fn offer_batch(
        sink: &mut BacklogSink,
        batch: &[(u32, bool)],
        honour: bool,
    ) -> (Vec<Offered>, Option<KeyframeCause>) {
        let mut gate = KeyframeGate::default();
        let offered = batch
            .iter()
            .map(|&(n, key)| gate.offer(sink, encoded(n, key), honour))
            .collect();
        (offered, gate.waiting())
    }

    #[test]
    fn keyframe_later_in_the_batch_still_reaches_the_decoder() {
        let mut sink = BacklogSink {
            overloaded: vec![10],
            submitted: Vec::new(),
        };
        let (offered, waiting) = offer_batch(&mut sink, &[(10, false), (11, false), (12, true), (13, false)], true);
        assert_eq!(
            offered,
            [
                Offered::NeedKeyframe,
                Offered::Skipped,
                Offered::Submitted,
                Offered::Submitted
            ]
        );
        assert_eq!(sink.submitted, [10, 12, 13]);
        // The keyframe arrived: no second request needed.
        assert_eq!(waiting, None);
    }

    #[test]
    fn batch_without_a_keyframe_keeps_waiting() {
        let mut sink = BacklogSink {
            overloaded: vec![20],
            submitted: Vec::new(),
        };
        let (offered, waiting) = offer_batch(&mut sink, &[(19, false), (20, false), (21, false)], true);
        assert_eq!(offered, [Offered::Submitted, Offered::NeedKeyframe, Offered::Skipped]);
        assert_eq!(sink.submitted, [19, 20]);
        assert_eq!(waiting, Some(KeyframeCause::Backlog));
    }

    #[test]
    fn standalone_frames_ignore_need_keyframe() {
        let mut sink = BacklogSink {
            overloaded: vec![1],
            submitted: Vec::new(),
        };
        let (offered, waiting) = offer_batch(&mut sink, &[(1, false), (2, false)], false);
        assert_eq!(offered, [Offered::Submitted, Offered::Submitted]);
        assert_eq!(sink.submitted, [1, 2]);
        assert_eq!(waiting, None);
    }

    #[test]
    fn video_inactivity_probes_then_times_out_and_rearms_on_packets() {
        let start = Instant::now();
        let mut watchdog = VideoActivity::new(start);
        assert_eq!(watchdog.inactivity(start + VIDEO_STALL_TIMEOUT), None);
        assert_eq!(
            watchdog.inactivity(start + FIRST_DATA_TIMEOUT),
            Some(VideoInactivity::WaitingForFirstPacket)
        );

        let first = start + FIRST_DATA_TIMEOUT;
        watchdog.received(first);
        assert_eq!(watchdog.inactivity(first + VIDEO_STALL_PROBE / 2), None);
        assert_eq!(
            watchdog.inactivity(first + VIDEO_STALL_PROBE),
            Some(VideoInactivity::Probe)
        );
        assert_eq!(watchdog.inactivity(first + VIDEO_STALL_PROBE), None);

        let recovered = first + VIDEO_STALL_PROBE + Duration::from_millis(50);
        watchdog.received(recovered);
        assert_eq!(
            watchdog.inactivity(recovered + VIDEO_STALL_PROBE),
            Some(VideoInactivity::Probe)
        );
        assert_eq!(
            watchdog.inactivity(recovered + VIDEO_STALL_TIMEOUT),
            Some(VideoInactivity::Stalled)
        );
    }

    #[test]
    fn reassembles_with_losses() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        let data = h264_frame(10_000, true);
        let mut packets = packetize(1, &data, PACKET_SIZE, 20, 100, true);
        // Drop two data packets; 20% FEC on 8 shards gives 2 parity.
        packets.remove(3);
        packets.remove(0);
        packets.reverse(); // and deliver out of order
        let mut frames = Vec::new();
        for p in &packets {
            for o in asm.add(p) {
                if let AssemblerOutput::Frame(f) = o {
                    frames.push(f);
                }
            }
        }
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, data);
        assert!(frames[0].keyframe);
        assert_eq!(asm.stats.recovered_packets, 2);
    }

    #[test]
    fn waits_for_idr_after_loss() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        let mut seq = 0u16;
        let start = Instant::now();
        let mut feed = |asm: &mut FrameAssembler, frame: u32, idr: bool, drop: usize| {
            let packets = packetize(frame, &h264_frame(4000, idr), PACKET_SIZE, 20, seq, idr);
            seq = seq.wrapping_add(packets.len() as u16);
            let now = start + Duration::from_millis(u64::from(frame) * 16);
            let mut out = Vec::new();
            for p in packets.iter().skip(drop) {
                out.extend(asm.add_at(p, now));
            }
            out
        };
        assert!(matches!(feed(&mut asm, 1, true, 0)[..], [AssemblerOutput::Frame(_)]));
        assert!(feed(&mut asm, 2, false, 3).is_empty());
        // The newer frame is complete, but the missing frame gets a short grace period.
        assert!(feed(&mut asm, 3, false, 0).is_empty());
        let out = asm.expire(start + Duration::from_millis(48) + REORDER_WINDOW);
        assert_eq!(out, vec![AssemblerOutput::NeedIdr]);
        assert_eq!(asm.stats.lost_frames, 1);
        assert_eq!(asm.stats.dropped_waiting_idr, 1);
        let out = feed(&mut asm, 4, true, 0);
        assert!(matches!(&out[..], [AssemblerOutput::Frame(f)] if f.keyframe && f.frame == 4));
    }

    #[test]
    fn a_frame_keeps_the_hosts_time_even_when_recovered() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        let mut feed = |number: u32, timestamp: u32, lost: usize| {
            let mut packets = packetize(number, &h264_frame(5000, number == 1), PACKET_SIZE, 50, 0, number == 1);
            for packet in &mut packets {
                packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
            }
            let mut out: Vec<_> = packets.iter().skip(lost).flat_map(|p| asm.add(p)).collect();
            match out.remove(0) {
                AssemblerOutput::Frame(frame) => frame,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(feed(1, 0xffff_fc18, 0).timestamp, 0xffff_fc18);
        assert_eq!(feed(2, 500, 1).timestamp, 500, "the first packet was lost");
    }

    #[test]
    fn a_repeated_frame_has_no_host_time() {
        let mut frame = depacketize(1, &[vec![1; 64]], VideoCodec::H264).unwrap();
        let mut times = HostTimes::default();
        let mut time = |latency, timestamp| {
            frame.host_latency_100us = latency;
            frame.timestamp = timestamp;
            times.of(&frame)
        };
        assert_eq!(time(0, 1), Some(1), "a host that reports no latency at all");
        assert_eq!(time(50, 2), Some(2));
        assert_eq!(time(0, 3), None);
        assert_eq!(time(50, 4), Some(4));
    }

    #[test]
    fn counts_packets_that_arrive_after_their_frame_was_lost() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        let start = Instant::now();
        let ms = |n: u64| start + Duration::from_millis(n);
        let mut seq = 0u16;
        let mut frame = |number: u32, idr: bool| {
            let packets = packetize(number, &h264_frame(4000, idr), PACKET_SIZE, 20, seq, idr);
            seq = seq.wrapping_add(packets.len() as u16);
            packets
        };
        let (f1, f2, f3) = (frame(1, true), frame(2, false), frame(3, false));
        for p in &f1 {
            asm.add_at(p, ms(0));
        }
        // Frame 2 starts, frame 3 arrives whole; frame 2 is given up on.
        asm.add_at(&f2[0], ms(16));
        for p in &f3 {
            asm.add_at(p, ms(32));
        }
        asm.expire(ms(32) + REORDER_WINDOW);
        assert_eq!(asm.stats.lost_frames, 1);
        // The rest of frame 2 arrives 22 ms after it was given up on.
        for p in &f2[1..] {
            asm.add_at(p, ms(60));
        }
        assert_eq!(asm.stats.late_frames, 1);
        assert_eq!(asm.stats.late_packets, (f2.len() - 1) as u64);
        assert_eq!(asm.stats.late_buckets[1], (f2.len() - 1) as u64, "10-25 ms");
        assert_eq!(asm.stats.late_max_us, 22_000);
        // A duplicate of a delivered frame isn't a late arrival.
        asm.add_at(&f1[0], ms(70));
        assert_eq!(asm.stats.late_packets, (f2.len() - 1) as u64);
    }

    #[test]
    fn counts_frames_skipped_before_any_packet_arrived() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        let start = Instant::now();
        let mut seq = 0u16;
        let mut packets = Vec::new();
        for number in 1..=6u32 {
            let p = packetize(number, &h264_frame(800, number == 1), PACKET_SIZE, 20, seq, number == 1);
            seq = seq.wrapping_add(p.len() as u16);
            packets.push(p);
        }
        for p in &packets[0] {
            asm.add_at(p, start);
        }
        // Frames 3-6 arrive before anything of frame 2: more than
        // MAX_FRAME_LOOKAHEAD ahead, so frame 2 is lost at once.
        for frame in &packets[2..] {
            for p in frame {
                asm.add_at(p, start + Duration::from_millis(1));
            }
        }
        assert_eq!(asm.stats.lost_frames, 1);
        for p in &packets[1] {
            asm.add_at(p, start + Duration::from_millis(8));
        }
        assert_eq!(asm.stats.late_frames, 1);
        assert_eq!(asm.stats.late_buckets[0], packets[1].len() as u64, "<10 ms");
    }

    /// A replay of a jittery link with **no packet loss at all**: 120 frames
    /// at 60 fps, every packet delayed by a deterministic 0-30 ms, delivered
    /// in arrival order, with the reorder window allowed to grow to
    /// `max_window`.
    fn jittery_link_replay(max_window: Duration) -> AssemblerStats {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        asm.max_reorder_window = max_window;
        let start = Instant::now();
        let mut rng = 0x2545_f491_u32;
        let mut jitter_us = || {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            u64::from(rng >> 8) % 30_000
        };
        let mut seq = 0u16;
        let mut arrivals = Vec::new();
        for number in 1..=120u32 {
            let idr = number == 1;
            let packets = packetize(number, &h264_frame(6000, idr), PACKET_SIZE, 20, seq, idr);
            seq = seq.wrapping_add(packets.len() as u16);
            let sent_us = u64::from(number) * 16_667;
            for p in packets {
                arrivals.push((sent_us + jitter_us(), p));
            }
        }
        arrivals.sort_by_key(|(at, _)| *at);
        let mut delivered = 0;
        for (at, p) in &arrivals {
            for o in asm.add_at(p, start + Duration::from_micros(*at)) {
                delivered += usize::from(matches!(o, AssemblerOutput::Frame(_)));
            }
        }
        asm.expire(start + Duration::from_secs(5));
        let s = asm.stats;
        assert_eq!(delivered as u64, s.frames);
        assert_eq!(s.frames + s.dropped_waiting_idr + s.lost_frames, 120);
        s
    }

    /// With a fixed 6 ms window, frames whose packets are all still coming
    /// are declared lost, and every one of them later shows up in the
    /// late-arrival counts.
    #[test]
    fn jittery_link_without_loss_replay_under_a_fixed_window() {
        let s = jittery_link_replay(REORDER_WINDOW);
        assert!(s.lost_frames > 0, "the 6 ms window loses frames on this replay: {s:?}");
        assert_eq!(
            s.late_frames, s.lost_frames,
            "every lost frame's packets still arrived: {s:?}"
        );
        assert!(s.late_packets >= s.late_frames);
        assert_eq!(s.max_reorder_window_us, 6_000);
    }

    /// The same replay with the adaptive window: the late packets widen it,
    /// and fewer frames are given up on.
    #[test]
    fn adaptive_reorder_window_keeps_more_frames_on_a_jittery_link() {
        let fixed = jittery_link_replay(REORDER_WINDOW);
        let adaptive = jittery_link_replay(MAX_REORDER_WINDOW);
        assert!(
            adaptive.lost_frames < fixed.lost_frames,
            "adaptive {adaptive:?} vs fixed {fixed:?}"
        );
        assert!(adaptive.max_reorder_window_us > 6_000, "{adaptive:?}");
        assert!(adaptive.max_reorder_window_us <= 25_000, "{adaptive:?}");
    }

    #[test]
    fn reorder_window_widens_for_slightly_late_packets_then_narrows() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        let start = Instant::now();
        let ms = |n: u64| start + Duration::from_millis(n);
        let mut seq = 0u16;
        let mut frame = |number: u32, idr: bool| {
            let packets = packetize(number, &h264_frame(4000, idr), PACKET_SIZE, 20, seq, idr);
            seq = seq.wrapping_add(packets.len() as u16);
            packets
        };
        let (f1, f2, f3, f4) = (frame(1, true), frame(2, false), frame(3, false), frame(4, false));
        for p in &f1 {
            asm.add_at(p, ms(0));
        }
        asm.add_at(&f2[0], ms(16));
        for p in &f3 {
            asm.add_at(p, ms(32));
        }
        asm.expire(ms(38));
        assert_eq!(asm.stats.lost_frames, 1);
        // The rest of frame 2, 4 ms after it was given up on: 6 + 4 + 2 ms.
        for p in &f2[1..] {
            asm.add_at(p, ms(42));
        }
        assert_eq!(asm.reorder_window, Duration::from_millis(12));
        assert_eq!(asm.stats.max_reorder_window_us, 12_000);

        // Frame 5 is given up on under the 12 ms window, and the rest of it
        // comes 40 ms later: more than the cap allows, so no change.
        let (f5, f6) = (frame(5, false), frame(6, false));
        for p in &f4 {
            asm.add_at(p, ms(64));
        }
        asm.add_at(&f5[0], ms(80));
        for p in &f6 {
            asm.add_at(p, ms(96));
        }
        asm.expire(ms(110));
        assert_eq!(asm.stats.lost_frames, 2);
        for p in &f5[1..] {
            asm.add_at(p, ms(150));
        }
        assert_eq!(asm.stats.late_frames, 2);
        assert_eq!(asm.reorder_window, Duration::from_millis(12));

        // Two quiet seconds halve the extra time, and it settles back.
        asm.expire(ms(42) + REORDER_WINDOW_HOLD);
        assert_eq!(asm.reorder_window, Duration::from_millis(9));
        for n in 2..=4u32 {
            asm.expire(ms(42) + REORDER_WINDOW_HOLD * n);
        }
        assert_eq!(asm.reorder_window, REORDER_WINDOW);
        assert_eq!(asm.stats.reorder_window_us, 6_000);
        assert_eq!(asm.stats.max_reorder_window_us, 12_000);
    }

    #[test]
    fn shows_delta_frames_through_a_loss_until_the_keyframe() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        asm.show_through_loss = true;
        let mut seq = 0u16;
        let start = Instant::now();
        let mut feed = |asm: &mut FrameAssembler, frame: u32, idr: bool, drop: usize| {
            let packets = packetize(frame, &h264_frame(4000, idr), PACKET_SIZE, 20, seq, idr);
            seq = seq.wrapping_add(packets.len() as u16);
            let now = start + Duration::from_millis(u64::from(frame) * 16);
            let mut out = Vec::new();
            for p in packets.iter().skip(drop) {
                out.extend(asm.add_at(p, now));
            }
            out
        };
        // Before the first keyframe nothing can be decoded.
        assert!(feed(&mut asm, 1, false, 0).is_empty());
        assert_eq!(asm.stats.dropped_waiting_idr, 1);
        assert!(matches!(feed(&mut asm, 2, true, 0)[..], [AssemblerOutput::Frame(_)]));
        // Frame 3 is lost: the keyframe is still asked for, but frame 4 goes on.
        assert!(feed(&mut asm, 3, false, 3).is_empty());
        assert!(feed(&mut asm, 4, false, 0).is_empty());
        let out = asm.expire(start + Duration::from_millis(64) + REORDER_WINDOW);
        assert!(
            matches!(&out[..], [AssemblerOutput::NeedIdr, AssemblerOutput::Frame(f)] if f.frame == 4 && !f.keyframe),
            "{out:?}"
        );
        assert!(matches!(&feed(&mut asm, 5, false, 0)[..], [AssemblerOutput::Frame(f)] if f.frame == 5));
        assert_eq!(asm.stats.shown_through_loss, 2);
        assert!(matches!(&feed(&mut asm, 6, true, 0)[..], [AssemblerOutput::Frame(f)] if f.keyframe));
        assert!(matches!(&feed(&mut asm, 7, false, 0)[..], [AssemblerOutput::Frame(_)]));
        assert_eq!(asm.stats.shown_through_loss, 2, "the keyframe ended the loss");
        // A decoder that asked for a keyframe gets nothing else.
        asm.wait_for_keyframe();
        assert!(feed(&mut asm, 8, false, 0).is_empty());
        assert!(matches!(&feed(&mut asm, 9, true, 0)[..], [AssemblerOutput::Frame(f)] if f.keyframe));
        assert_eq!(asm.stats.dropped_waiting_idr, 2);
        assert_eq!(asm.stats.lost_frames, 1);
    }

    #[test]
    fn accepts_late_frame_before_its_deadline_across_sequence_wrap() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        let start = Instant::now();
        let older = packetize(u32::MAX, &h264_frame(4000, true), PACKET_SIZE, 20, 100, true);
        let newer = packetize(0, &h264_frame(500, false), PACKET_SIZE, 20, 200, false);
        assert!(asm.add_at(&older[0], start).is_empty());
        for p in &newer {
            assert!(asm.add_at(p, start + Duration::from_millis(1)).is_empty());
        }
        let mut out = Vec::new();
        for p in &older[1..] {
            out.extend(asm.add_at(p, start + Duration::from_millis(2)));
        }
        assert!(matches!(
            &out[..],
            [AssemblerOutput::Frame(a), AssemblerOutput::Frame(b)]
                if a.frame == u32::MAX && a.received_at == start && b.frame == 0
        ));
        assert_eq!(asm.stats.lost_frames, 0);
    }

    #[test]
    fn pyrowave_preserves_binary_padding_and_resumes_after_loss() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::PyroWave);
        let start = Instant::now();
        let data: Vec<u8> = [0, 0, 1, 0, 0, 0, 0].into_iter().cycle().take(4200).collect();
        // Drop a shard and reconstruct through FEC. The picture is independent
        // even when the generic frame header does not mark an IDR.
        let packets = packetize(1, &data, PACKET_SIZE, 30, 10, false);
        let out: Vec<_> = packets.iter().skip(1).flat_map(|p| asm.add_at(p, start)).collect();
        assert!(matches!(&out[..], [AssemblerOutput::Frame(f)] if f.keyframe && f.data == data));
        let next = packetize(3, &[4, 0, 0], PACKET_SIZE, 20, 40, false);
        assert!(asm.add_at(&next[0], start).is_empty());
        let out = asm.expire(start + REORDER_WINDOW);
        assert!(matches!(&out[..], [AssemblerOutput::Frame(f)] if f.frame == 3 && f.data == [4,0,0]));
        assert_eq!((asm.stats.lost_frames, asm.stats.dropped_waiting_idr), (1, 0));
    }

    #[test]
    fn pyrowave_requires_an_exact_nonempty_payload() {
        for last in [0u16, 7, 8, 11] {
            let mut payload = vec![1, 0, 0, 2, 0, 0, 0, 0, 0, 0];
            payload[4..6].copy_from_slice(&last.to_le_bytes());
            assert!(depacketize(1, &[payload], VideoCodec::PyroWave).is_none());
        }
    }

    #[test]
    fn av1_hdr10plus_requires_a_complete_registered_metadata_obu() {
        let prefix = [0x12, 0, 0x0a, 1, 0x80];
        let metadata = [0x2a, 10, 4, 0xb5, 0, 0x3c, 0, 1, 4, 1, 0x42, 0x80];
        let frame = [0x32, 1, 0x80];
        let data = [&prefix[..], &metadata, &frame].concat();
        assert!(contains_av1_hdr10plus(&data));
        assert!(!contains_av1_hdr10plus(&data[..prefix.len() + metadata.len() - 1]));
        assert!(!contains_av1_hdr10plus(&[&prefix[..], &frame, &metadata].concat()));
        assert!(!contains_av1_hdr10plus(&[0x2a, 0x80]));
        let mut wrong_provider = data;
        wrong_provider[prefix.len() + 5] = 0x01;
        assert!(!contains_av1_hdr10plus(&wrong_provider));
    }

    #[test]
    fn hevc_hdr10plus_prefix_survives_shards_and_fec() {
        // A registered T.35 Profile A prefix SEI from a PQ HEVC fixture.
        let hdr10plus = [
            0x00, 0x00, 0x00, 0x01, 0x4e, 0x01, 0x04, 0x31, 0xb5, 0x00, 0x3c, 0x00, 0x01, 0x04, 0x01, 0x40, 0x00, 0x00,
            0x03, 0x01, 0x38, 0x80, 0x9c, 0x40, 0x4e, 0x20, 0x02, 0x20, 0xe4, 0x08, 0x00, 0x60, 0x28, 0x00, 0x00, 0x50,
            0x03, 0xfc, 0xc8, 0x26, 0x21, 0x90, 0x26, 0x22, 0x58, 0x26, 0x22, 0xd0, 0xf3, 0x02, 0xf8, 0xf3, 0x03, 0x1a,
            0x71, 0x00, 0x00, 0x03, 0x00, 0x80,
        ];
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::Hevc);
        assert!(contains_hevc_hdr10plus(&hdr10plus));
        assert!(!contains_hevc_hdr10plus(&hdr10plus[..25]));
        let start = Instant::now();
        for (index, nal_type) in [19, 1].into_iter().enumerate() {
            let frame = index as u32 + 1;
            // Make the SEI cross the first shard boundary. Omit the first shard
            // so the assembler has to reconstruct the beginning through FEC.
            let mut data = vec![0, 0, 0, 1, 0x4e, 1];
            data.resize(PACKET_SIZE - NV_HEADER_LEN - 24, 0x55);
            data.extend_from_slice(&hdr10plus);
            data.extend_from_slice(&[0, 0, 0, 1, nal_type << 1, 1, 0x80]);
            data.resize(data.len() + 50, 0x55);
            let packets = packetize(frame, &data, PACKET_SIZE, 50, index as u16 * 10, index == 0);
            let out: Vec<_> = packets.iter().skip(1).flat_map(|p| asm.add_at(p, start)).collect();
            assert!(matches!(&out[..], [AssemblerOutput::Frame(f)] if f.keyframe == (index == 0) && f.data == data));
            assert!(matches!(&out[..], [AssemblerOutput::Frame(f)] if contains_hevc_hdr10plus(&f.data)));
        }
    }

    #[test]
    fn exact_length_without_padding() {
        let data = h264_frame(1300 - 5, false); // ends exactly at a packet boundary region
        let packets = packetize(7, &data, PACKET_SIZE, 20, 0, false);
        let payloads: Vec<Vec<u8>> = packets
            .iter()
            .take(packets.len() - 1)
            .map(|p| p[SHARD_HEADER_LEN..].to_vec())
            .collect();
        let frame = depacketize(7, &payloads, VideoCodec::H264).unwrap();
        assert_eq!(frame.data, data);
        assert!(!frame.keyframe);
    }

    #[test]
    fn one_keyframe_request_in_flight() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut idr = IdrRequests::default();
        assert_eq!(idr.want(t0, IdrReason::Loss), Some(IdrReason::Loss));
        assert_eq!(idr.want(ms(250), IdrReason::Decoder), None);
        assert_eq!(idr.retry_due(ms(900)), None);
        assert_eq!(idr.retry_due(ms(1000)), Some(IdrReason::Retry));
        assert_eq!(idr.retry_due(ms(1500)), None);
        assert_eq!(
            idr.keyframe_arrived(),
            (Some(t0), Some(t0)),
            "retries keep the first request time"
        );
        assert_eq!(idr.keyframe_arrived(), (None, None));
        assert_eq!(idr.retry_due(ms(5000)), None);
        assert_eq!(idr.want(ms(5001), IdrReason::Loss), Some(IdrReason::Loss));
    }

    #[test]
    fn a_lost_keyframe_is_told_apart_from_other_losses() {
        let expire = |codec, idr, kept: std::ops::Range<usize>| {
            let mut asm = FrameAssembler::new(PACKET_SIZE as u32, codec);
            let start = Instant::now();
            let lost = packetize(9, &h264_frame(4000, idr), PACKET_SIZE, 20, 0, idr);
            let next = packetize(10, &h264_frame(4000, false), PACKET_SIZE, 20, 8, false);
            for p in &lost[kept] {
                assert!(asm.add_at(p, start).is_empty());
            }
            let newer = start + Duration::from_millis(16);
            assert!(asm.add_at(&next[1], newer).is_empty());
            (start, asm.expire(newer + REORDER_WINDOW))
        };
        let (start, out) = expire(VideoCodec::H264, true, 0..2);
        assert_eq!(out, [AssemblerOutput::KeyframeLost(start), AssemblerOutput::NeedIdr]);
        // Without the first shard nothing says what the frame was.
        assert_eq!(expire(VideoCodec::H264, true, 1..3).1, [AssemblerOutput::NeedIdr]);
        assert_eq!(expire(VideoCodec::H264, false, 0..2).1, [AssemblerOutput::NeedIdr]);
        assert_eq!(expire(VideoCodec::PyroWave, true, 0..2).1, []);
    }

    #[test]
    fn a_lost_keyframe_is_asked_for_again_after_the_minimum_gap() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut idr = IdrRequests::default();
        idr.adapt(
            Duration::from_millis(20),
            Duration::from_millis(2),
            Duration::from_millis(16),
        );
        assert_eq!((idr.retry, idr.min_gap), (ms(200) - t0, ms(100) - t0));
        // A keyframe already arriving when the request went out isn't its answer.
        assert_eq!(idr.want(ms(0), IdrReason::Loss), Some(IdrReason::Loss));
        idr.keyframe_lost(ms(0));
        assert_eq!(idr.want(ms(20), IdrReason::Loss), None);
        assert_eq!(idr.retry_due(ms(199)), None);
        assert_eq!(idr.retry_due(ms(200)), Some(IdrReason::Retry));
        // The answer is lost: the next request keeps the minimum gap.
        idr.keyframe_lost(ms(230));
        assert_eq!(idr.want(ms(250), IdrReason::Loss), None);
        assert_eq!(idr.retry_due(ms(299)), None);
        assert_eq!(idr.retry_due(ms(300)), Some(IdrReason::Retry));
        // It has its own answer to wait for, for the full time.
        assert_eq!(idr.want(ms(320), IdrReason::Loss), None);
        assert_eq!(idr.retry_due(ms(499)), None);
        // Known only after the gap has passed: ask right away.
        idr.keyframe_lost(ms(330));
        assert_eq!(idr.want(ms(499), IdrReason::Loss), Some(IdrReason::Retry));
        assert_eq!(idr.keyframe_arrived(), (Some(t0), Some(t0)), "still the same recovery");
        // With no request pending there is nothing to shorten.
        idr.keyframe_lost(ms(520));
        assert_eq!(idr.retry_due(ms(5000)), None);
    }

    #[test]
    fn a_lost_keyframe_keeps_the_spacing_of_decoder_errors() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut idr = IdrRequests::default();
        assert!(idr.want(ms(0), IdrReason::Decoder).is_some());
        idr.keyframe_arrived();
        assert!(idr.want(ms(100), IdrReason::Decoder).is_none());
        assert!(idr.retry_due(ms(250)).is_some());
        idr.keyframe_arrived();
        assert!(idr.want(ms(300), IdrReason::Decoder).is_none());
        assert!(idr.retry_due(ms(750)).is_some());
        let gap = idr.gap;
        assert!(gap > idr.min_gap);
        idr.keyframe_lost(ms(800));
        assert_eq!(idr.retry_due(ms(1000)), Some(IdrReason::Retry));
        assert_eq!(idr.gap, gap);
    }

    #[test]
    fn the_deadline_starts_with_the_first_newer_packet() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let first = packetize(1, &h264_frame(4000, true), PACKET_SIZE, 20, 0, true);
        let second = packetize(2, &h264_frame(4000, false), PACKET_SIZE, 20, 8, false);
        let third = packetize(3, &h264_frame(500, false), PACKET_SIZE, 20, 16, false);
        assert_eq!(asm.deadline(), None);
        // Frames in order never set one, however slowly they come.
        for p in &first {
            asm.add_at(p, ms(0));
            assert_eq!(asm.deadline(), None);
        }
        asm.add_at(&second[0], ms(16));
        assert_eq!(asm.deadline(), None);
        // Later packets don't move it.
        for (p, at) in third.iter().zip([33, 35]) {
            assert!(asm.add_at(p, ms(at)).is_empty());
            assert_eq!(asm.deadline(), Some(ms(33) + REORDER_WINDOW));
        }
        assert!(asm.expire(ms(38)).is_empty());
        assert_eq!(asm.expire(ms(39)), [AssemblerOutput::NeedIdr]);
        assert_eq!(asm.deadline(), None);
        // A frame of which nothing has come holds the next one back too.
        let fifth = packetize(5, &h264_frame(500, false), PACKET_SIZE, 20, 24, false);
        asm.add_at(&fifth[0], ms(66));
        assert_eq!(asm.deadline(), Some(ms(66) + REORDER_WINDOW));
    }

    #[test]
    fn keyframe_timing_follows_the_round_trip() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let d = Duration::from_millis;
        let frame = Duration::from_micros(16_667);
        let mut idr = IdrRequests::default();
        assert_eq!((idr.retry, idr.min_gap), (IdrRequests::RETRY, IdrRequests::MIN_GAP));
        // A 48 ms link with 35 ms of variance (home Wi-Fi): ask again after
        // 48 + 4 x 35 + 2 frames = 221 ms; space fresh losses 100 ms apart (the floor).
        assert!(idr.adapt(d(48), d(35), frame));
        assert!(!idr.adapt(d(48), d(35), frame), "unchanged");
        assert_eq!(idr.min_gap, IdrRequests::MIN_GAP_FLOOR);
        assert_eq!(idr.want(t0, IdrReason::Loss), Some(IdrReason::Loss));
        assert_eq!(idr.retry_due(ms(220)), None);
        assert_eq!(idr.retry_due(ms(222)), Some(IdrReason::Retry));
        idr.keyframe_arrived();
        // A loss 60 ms after the last request waits for the 100 ms gap, not 250 ms.
        assert_eq!(idr.want(ms(282), IdrReason::Loss), None);
        assert_eq!(idr.retry_due(ms(321)), None);
        assert_eq!(idr.retry_due(ms(322)), Some(IdrReason::Loss));
        // A very slow link keeps the old timing: the ceilings.
        assert!(idr.adapt(d(600), d(100), frame));
        assert_eq!((idr.retry, idr.min_gap), (IdrRequests::RETRY, IdrRequests::MIN_GAP));
        // A very fast one stops at the floors.
        idr.adapt(d(2), d(1), frame);
        assert_eq!(
            (idr.retry, idr.min_gap),
            (IdrRequests::RETRY_FLOOR, IdrRequests::MIN_GAP_FLOOR)
        );
    }

    #[test]
    fn round_trip_is_empty_until_set() {
        let rt = RoundTrip::default();
        assert_eq!(rt.get(), None);
        rt.set(0, 0);
        assert_eq!(rt.get(), Some((Duration::from_millis(1), Duration::ZERO)));
        rt.set(48, 35);
        assert_eq!(rt.get(), Some((Duration::from_millis(48), Duration::from_millis(35))));
    }

    #[test]
    fn burst_loss_replay_separates_keyframe_wait_from_assembly() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        let partial = packetize(9, &h264_frame(4000, false), PACKET_SIZE, 20, 0, false);
        let next = packetize(10, &h264_frame(500, false), PACKET_SIZE, 20, 8, false);
        assert!(asm.add_at(&partial[0], start).is_empty());
        assert!(asm.add_at(&next[0], start).is_empty());
        let requested = start + REORDER_WINDOW;
        assert!(matches!(&asm.expire(requested)[..], [AssemblerOutput::NeedIdr]));
        assert_eq!(asm.stats.dropped_waiting_idr, 1);

        let mut idr = IdrRequests::default();
        assert_eq!(idr.want(requested, IdrReason::Loss), Some(IdrReason::Loss));
        let recovery = VideoRecoveryCounters::default();
        let packets = packetize(11, &h264_frame(4000, true), PACKET_SIZE, 20, 16, true);
        assert!(asm.add_at(&packets[0], ms(400)).is_empty());
        let assembled = ms(430);
        let output: Vec<_> = packets[1..].iter().flat_map(|p| asm.add_at(p, assembled)).collect();
        let [AssemblerOutput::Frame(frame)] = &output[..] else {
            panic!("expected one assembled keyframe");
        };
        assert!(frame.keyframe);
        let (request, _) = idr.keyframe_arrived();
        recovery.recovered(request.unwrap(), frame, assembled);

        // A second request went out after its keyframe had started arriving.
        recovery.recovered(ms(420), frame, assembled);
        let count = |a: &AtomicU64| a.load(Ordering::Relaxed);
        assert_eq!(count(&recovery.keyframes_received), 2);
        assert_eq!(count(&recovery.keyframes_already_arriving), 1);
        assert_eq!(count(&recovery.request_to_keyframe_packet_us), 394_000);
        assert_eq!(count(&recovery.max_request_to_keyframe_packet_us), 394_000);
        assert_eq!(count(&recovery.keyframe_packet_to_assembly_us), 60_000);
        assert_eq!(count(&recovery.max_keyframe_packet_to_assembly_us), 30_000);
        assert_eq!(count(&recovery.max_request_to_keyframe_us), 424_000);
    }

    #[test]
    fn recovered_transport_losses_have_bounded_spacing() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut idr = IdrRequests::default();
        assert_eq!(idr.want(start, IdrReason::Loss), Some(IdrReason::Loss));
        for previous in [0, 250, 500, 750, 1000] {
            let (request, loss) = idr.keyframe_arrived();
            assert_eq!(request, Some(ms(previous)));
            assert_eq!(loss, Some(ms(previous.saturating_sub(100))));
            assert_eq!(idr.want(ms(previous + 150), IdrReason::Loss), None);
            assert_eq!(idr.retry_due(ms(previous + 249)), None);
            assert_eq!(idr.retry_due(ms(previous + 250)), Some(IdrReason::Loss));
        }
        idr.keyframe_arrived();
        assert_eq!(idr.want(ms(1300), IdrReason::Loss), None);
        assert_eq!(idr.keyframe_arrived(), (None, Some(ms(1300))));
        assert_eq!(
            idr.retry_due(ms(1550)),
            None,
            "unsolicited keyframe cancelled deferred feedback"
        );
    }

    #[test]
    fn reports_partial_block_once_at_expiry_with_wrapping_sequences() {
        let mut asm = FrameAssembler::new(PACKET_SIZE as u32, VideoCodec::H264);
        asm.report_fec = true;
        let start = Instant::now();
        let partial = packetize(9, &h264_frame(4000, false), PACKET_SIZE, 20, 65535, false);
        for index in [0, 2, 2] {
            assert!(asm.add_at(&partial[index], start).is_empty());
        }
        let next = packetize(10, &h264_frame(500, true), PACKET_SIZE, 20, 4, true);
        assert!(asm.add_at(&next[0], start).is_empty());
        let out = asm.expire(start + REORDER_WINDOW);
        assert!(
            matches!(&out[..], [AssemblerOutput::FecStatus(FrameFecStatus(bytes)), AssemblerOutput::NeedIdr, AssemblerOutput::Frame(_)]
            if bytes == &[0,0,0,9, 0,1, 0,0, 0,1, 0,3, 0,2, 0,2, 0,0, 34,0,1])
        );
        assert!(asm.expire(start + REORDER_WINDOW * 2).is_empty());
    }

    #[test]
    fn keyframes_that_dont_help_space_requests_out() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut idr = IdrRequests::default();
        // The decoder fails 50 ms after every keyframe (40 ms after asking).
        let mut sent = vec![0u64];
        assert_eq!(idr.want(ms(0), IdrReason::Decoder), Some(IdrReason::Decoder));
        let mut t = 0;
        while t < 20_000 {
            t += 10;
            let last = *sent.last().unwrap();
            if t == last + 40 {
                idr.keyframe_arrived();
            }
            if t == last + 90 {
                assert!(
                    idr.want(ms(t), IdrReason::Decoder).is_none() || t - last >= 1500,
                    "held back at {t}"
                );
            }
            if let Some(reason) = idr.retry_due(ms(t)) {
                assert_eq!(reason, IdrReason::Decoder, "deferred requests keep their cause");
                sent.push(t);
            }
        }
        let gaps: Vec<u64> = sent.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.windows(2).all(|w| w[1] >= w[0]), "{gaps:?}");
        assert!(*gaps.last().unwrap() >= 4000, "settles at the longest gap: {gaps:?}");
        assert!(sent.len() < 12, "{} requests in 20 s", sent.len());

        // Running cleanly for a while: the next loss asks right away.
        let later = 30_000;
        assert_eq!(idr.want(ms(later), IdrReason::Loss), Some(IdrReason::Loss));
    }

    #[test]
    fn an_error_outranks_a_backlog_the_loop_has_not_seen() {
        let requests = DecoderRequests::default();
        assert_eq!(requests.take(), None);
        requests.set(KeyframeCause::Backlog);
        assert_eq!(requests.take(), Some(KeyframeCause::Backlog));
        requests.set(KeyframeCause::Error);
        requests.set(KeyframeCause::Backlog);
        assert_eq!(requests.take(), Some(KeyframeCause::Error));
        assert_eq!(requests.take(), None, "one keyframe answers both");
    }

    /// Replays a 60 fps stream for 30 s into a decoder taking `decode_us` per
    /// frame, with `DecodingSink`'s 300 ms backlog limit and a host that
    /// answers 20 ms after each request. Returns when requests went out and
    /// the longest wait from a flush to its keyframe, in milliseconds.
    fn replay_slow_decoder(decode_us: u64, reason: IdrReason) -> (Vec<u64>, u64) {
        const MAX_AGE_US: u64 = 300_000;
        let t0 = Instant::now();
        let mut idr = IdrRequests::default();
        idr.adapt(
            Duration::from_millis(3),
            Duration::from_millis(1),
            Duration::from_micros(16_667),
        );
        let mut queue = std::collections::VecDeque::from([0u64]);
        let (mut busy_until, mut next_frame) = (0, 16_667);
        let mut flushed_at = None;
        let mut answer_at = None;
        let (mut sent, mut longest) = (Vec::new(), 0);
        for us in (0..30_000_000u64).step_by(1000) {
            let now = t0 + Duration::from_micros(us);
            let mut flush = false;
            if us >= busy_until
                && let Some(queued) = queue.pop_front()
            {
                if us - queued > MAX_AGE_US {
                    flush = true;
                } else {
                    busy_until = us.max(busy_until) + decode_us;
                }
            }
            if us >= next_frame {
                next_frame += 16_667;
                if answer_at.is_some_and(|at| us >= at) {
                    answer_at = None;
                    idr.keyframe_arrived();
                    longest = longest.max(us - flushed_at.take().unwrap());
                }
                flush |= queue.front().is_some_and(|queued| us - queued > MAX_AGE_US);
                if flushed_at.is_none() && !flush {
                    queue.push_back(us);
                }
            }
            let mut request = None;
            if flush {
                queue.clear();
                flushed_at = Some(us);
                request = idr.want(now, reason);
            }
            if request.or_else(|| idr.retry_due(now)).is_some() {
                sent.push(us / 1000);
                answer_at = Some(us + 20_000);
            }
        }
        (sent, longest / 1000)
    }

    #[test]
    fn a_slow_decoder_gets_its_keyframes_without_delay() {
        // 45 fps from a 60 fps stream: a flush every 1.2 s or so.
        let (sent, longest) = replay_slow_decoder(22_222, IdrReason::Backlog);
        assert!((15..=30).contains(&sent.len()), "{sent:?}");
        assert!(longest <= 40, "froze for {longest} ms");
        // Taken for failures, the same flushes freeze the stream for seconds.
        let (_, longest) = replay_slow_decoder(22_222, IdrReason::Decoder);
        assert!(longest >= 1500, "{longest} ms");
    }

    #[test]
    fn a_hung_decoder_asks_no_faster_than_its_queue_ages() {
        let (sent, _) = replay_slow_decoder(60_000_000, IdrReason::Backlog);
        assert!(sent.len() > 10, "{sent:?}");
        assert!(sent.windows(2).all(|w| w[1] - w[0] >= 300), "{sent:?}");
    }

    #[test]
    fn backlogs_wait_the_minimum_gap_and_leave_the_error_spacing_alone() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut idr = IdrRequests::default();
        // Errors right after each keyframe: 0, 250, 750, 1750.
        assert_eq!(idr.want(ms(0), IdrReason::Decoder), Some(IdrReason::Decoder));
        for (failed, sent) in [(50, 250), (300, 750), (800, 1750)] {
            idr.keyframe_arrived();
            assert_eq!(idr.want(ms(failed), IdrReason::Decoder), None);
            assert_eq!(idr.retry_due(ms(sent - 1)), None);
            assert_eq!(idr.retry_due(ms(sent)), Some(IdrReason::Decoder));
        }
        // Already asked for: nothing more to send.
        assert_eq!(idr.want(ms(1760), IdrReason::Backlog), None);
        idr.keyframe_arrived();
        // This time it decodes, only too slowly: the minimum gap, not 2 s.
        assert_eq!(idr.want(ms(1900), IdrReason::Backlog), None);
        assert_eq!(idr.retry_due(ms(1999)), None);
        assert_eq!(idr.retry_due(ms(2000)), Some(IdrReason::Backlog));
        idr.keyframe_arrived();
        // Failing again goes on from the spacing the errors had reached, and
        // a backlog meanwhile doesn't bring that request forward.
        assert_eq!(idr.want(ms(2050), IdrReason::Decoder), None);
        assert_eq!(idr.want(ms(2400), IdrReason::Backlog), None);
        assert_eq!(idr.want(ms(3600), IdrReason::Backlog), None);
        assert_eq!(idr.retry_due(ms(3999)), None);
        assert_eq!(idr.retry_due(ms(4000)), Some(IdrReason::Decoder));
    }

    #[test]
    fn an_error_takes_over_a_held_back_backlog() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut idr = IdrRequests::default();
        assert_eq!(idr.want(ms(0), IdrReason::Decoder), Some(IdrReason::Decoder));
        idr.keyframe_arrived();
        assert_eq!(idr.want(ms(50), IdrReason::Decoder), None);
        assert_eq!(idr.retry_due(ms(250)), Some(IdrReason::Decoder));
        idr.keyframe_arrived();
        assert_eq!(idr.want(ms(300), IdrReason::Backlog), None);
        assert_eq!(idr.want(ms(310), IdrReason::Decoder), None);
        assert_eq!(idr.retry_due(ms(749)), None);
        assert_eq!(idr.retry_due(ms(750)), Some(IdrReason::Decoder));
    }

    #[test]
    fn steady_backlogs_dont_keep_old_error_spacing_alive() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut idr = IdrRequests::default();
        idr.want(ms(0), IdrReason::Decoder);
        for (failed, sent) in [(50, 250), (300, 750), (800, 1750)] {
            idr.keyframe_arrived();
            idr.want(ms(failed), IdrReason::Decoder);
            assert_eq!(idr.retry_due(ms(sent)), Some(IdrReason::Decoder));
        }
        // Never 1.5 s without a request, but no errors either.
        for t in [2950, 4150, 5350] {
            idr.keyframe_arrived();
            assert_eq!(idr.want(ms(t), IdrReason::Backlog), Some(IdrReason::Backlog));
        }
        idr.keyframe_arrived();
        // A first error after that is a new one: the minimum gap.
        assert_eq!(idr.want(ms(5400), IdrReason::Decoder), None);
        assert_eq!(idr.retry_due(ms(5600)), Some(IdrReason::Decoder));
    }

    #[test]
    fn waiting_for_a_keyframe_keeps_statistics() {
        let mut a = FrameAssembler::new(1024, VideoCodec::H264);
        a.stats.lost_frames = 7;
        a.wait_for_keyframe();
        assert_eq!(a.stats.lost_frames, 7);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn enlarges_the_receive_buffer() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let before = set_recv_buffer(&socket, 4096).unwrap();
        let after = set_recv_buffer(&socket, 1 << 20).unwrap();
        assert!(after > before, "{before} -> {after}");
    }

    #[test]
    fn keyframe_detection() {
        assert!(is_keyframe_bitstream(&[0, 0, 0, 1, 0x67, 1, 2], VideoCodec::H264));
        assert!(!is_keyframe_bitstream(&[0, 0, 1, 0x41, 1], VideoCodec::H264));
        assert!(is_keyframe_bitstream(&[0, 0, 0, 1, 0x40, 1], VideoCodec::Hevc)); // VPS
        assert_eq!(ping_packet(Some(b"0123456789abcdef"), 2).len(), 20);
        assert_eq!(ping_packet(None, 1), b"PING");
    }
}

#[cfg(test)]
mod receive_tests {
    use super::*;

    #[test]
    fn batch_reader_sees_every_datagram() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        socket.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let mut reader = DatagramReader::new(socket, 256);
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        for i in 0..5u8 {
            peer.send_to(&vec![i; 40], format!("127.0.0.1:{port}")).unwrap();
        }
        let mut seen = Vec::new();
        for _ in 0..8 {
            match reader.next("127.0.0.1".parse().unwrap(), None) {
                Datagram::Packet { slot, len } => {
                    assert_eq!(len, 40);
                    let first = reader.slot(slot)[0];
                    seen.push(first);
                }
                Datagram::Idle => break,
                Datagram::Error(e) => panic!("{e}"),
            }
        }
        assert_eq!(seen, vec![0, 1, 2, 3, 4]);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_deadline_still_lets_packets_and_the_loop_through() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = socket.local_addr().unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut reader = DatagramReader::new(socket, 256);
        let now = Instant::now();
        let deadline = Some(now + Duration::from_secs(60));
        // Nothing to read: back to the loop long before the deadline.
        assert!(matches!(reader.next(to.ip(), deadline), Datagram::Idle));
        assert!(now.elapsed() < Duration::from_millis(500));
        peer.send_to(&[7; 40], to).unwrap();
        assert!(matches!(
            reader.next(to.ip(), deadline),
            Datagram::Packet { len: 40, .. }
        ));
        // A packet that is there is read even when the deadline has passed.
        peer.send_to(&[7; 41], to).unwrap();
        assert!(matches!(
            reader.next(to.ip(), Some(now)),
            Datagram::Packet { len: 41, .. }
        ));
        assert!(matches!(reader.next(to.ip(), Some(now)), Datagram::Idle));
    }

    struct NullSink;

    impl VideoSink for NullSink {
        fn setup(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
            Ok(())
        }
        fn submit(&mut self, _: EncodedFrame) -> SubmitResult {
            SubmitResult::Ok
        }
    }

    const PACKET_SIZE: usize = 1392;

    /// A running receiver, the host's socket and the address to send to, and
    /// what the receiver reported when.
    fn start_receiver() -> (
        VideoReceiver,
        UdpSocket,
        SocketAddr,
        std::sync::mpsc::Receiver<(Instant, VideoFeedback)>,
    ) {
        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let cfg = VideoConfig {
            report_fec: true,
            remote: host.local_addr().unwrap(),
            local: None,
            ping_payload: None,
            packet_size: PACKET_SIZE as u32,
            format: VideoFormat {
                codec: VideoCodec::H264,
                ten_bit: false,
                yuv444: false,
            },
            hdr10plus: false,
            hevc_dolby_vision: false,
            width: 1280,
            height: 720,
            fps: 60,
            decrypt_key: None,
            round_trip: Arc::default(),
            show_through_loss: false,
        };
        let (events, reported) = std::sync::mpsc::channel();
        let receiver = VideoReceiver::start_with_events(cfg, Box::new(NullSink), move |event| {
            let _ = events.send((Instant::now(), event));
        })
        .unwrap();
        let (_, to) = host.recv_from(&mut [0; 64]).unwrap();
        (receiver, host, to, reported)
    }

    /// The parts of a frame of `len` bytes, with sequence numbers of its own.
    fn frame(number: u32, len: usize, idr: bool) -> Vec<Vec<u8>> {
        packetize(number, &vec![1; len], PACKET_SIZE, 20, number as u16 * 8, idr)
    }

    #[test]
    fn a_lost_answer_is_requested_again_before_the_retry_time() {
        let (receiver, host, to, reported) = start_receiver();
        let requested = || loop {
            let (at, event) = reported.recv_timeout(Duration::from_secs(5)).unwrap();
            if matches!(event, VideoFeedback::NeedIdr { .. }) {
                return at;
            }
        };
        host.send_to(&frame(1, 4000, false)[0], to).unwrap();
        host.send_to(&frame(2, 500, false)[0], to).unwrap();
        let first = requested();
        // The keyframe comes, but only its first packet makes it.
        host.send_to(&frame(3, 4000, true)[0], to).unwrap();
        host.send_to(&frame(4, 500, false)[0], to).unwrap();
        let waited = requested() - first;
        assert!(waited < IdrRequests::RETRY * 3 / 4, "{waited:?}");
        assert!(waited > IdrRequests::MIN_GAP / 2, "{waited:?}");
        let recovery = &receiver.counters.recovery;
        assert_eq!(recovery.loss_requests.load(Ordering::Relaxed), 1);
        assert_eq!(recovery.retries.load(Ordering::Relaxed), 1);
        receiver.stop();
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_loss_is_noticed_at_the_deadline_although_packets_keep_coming() {
        let (receiver, host, to, reported) = start_receiver();
        // The best of several rounds: a busy machine only adds time.
        let noticed = (0..10)
            .map(|round| {
                let number = round * 2 + 1;
                let newer = frame(number + 1, 500, false);
                host.send_to(&frame(number, 4000, false)[0], to).unwrap();
                let start = Instant::now();
                host.send_to(&newer[0], to).unwrap();
                std::thread::sleep(Duration::from_millis(4));
                host.send_to(&newer[1], to).unwrap();
                loop {
                    let (at, event) = reported.recv_timeout(Duration::from_secs(5)).unwrap();
                    if matches!(event, VideoFeedback::FecStatus(_)) {
                        break at - start;
                    }
                }
            })
            .min()
            .unwrap();
        // 4 ms and another whole window without the deadline.
        assert!(noticed >= REORDER_WINDOW, "{noticed:?}");
        assert!(noticed < Duration::from_millis(9), "{noticed:?}");
        receiver.stop();
    }
}
