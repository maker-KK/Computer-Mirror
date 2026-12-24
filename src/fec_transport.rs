//! Frame-oriented FEC video packetizer, jitter-free reassembler, and 0ms bitrate controller.

use crate::fec::{encode_parity, reconstruct_data};
use crate::protocol::{
    VideoCodec, VideoShardHeader, MAX_DATA_SHARDS_PER_BLOCK, MAX_PARITY_SHARDS_PER_BLOCK,
    MAX_SHARD_PAYLOAD, VIDEO_HEADER_LEN,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Splits an encoded Annex-B frame into MTU-safe FEC-protected UDP datagrams.
/// Supports arbitrarily large keyframes by partitioning into multiple independent FEC blocks
/// of at most `MAX_DATA_SHARDS_PER_BLOCK` (96) data shards each.
pub fn packetize_frame(
    session_id: u64,
    frame_id: u32,
    capture_us: u64,
    encode_us: u16,
    codec: VideoCodec,
    is_keyframe: bool,
    width: u16,
    height: u16,
    fec_percent: u8,
    annexb: &[u8],
) -> Vec<Vec<u8>> {
    // Frame body = 4-byte exact length prefix + Annex-B bitstream.
    let total_payload = 4 + annexb.len();
    let max_block_bytes = MAX_DATA_SHARDS_PER_BLOCK * MAX_SHARD_PAYLOAD;
    let block_count = ((total_payload + max_block_bytes - 1) / max_block_bytes)
        .max(1)
        .min(255);

    let mut framed = Vec::with_capacity(total_payload);
    framed.extend_from_slice(&(annexb.len() as u32).to_be_bytes());
    framed.extend_from_slice(annexb);

    let mut packets = Vec::new();
    for block_idx in 0..block_count {
        let start = block_idx * max_block_bytes;
        let end = ((block_idx + 1) * max_block_bytes).min(framed.len());
        let block = &framed[start..end];

        let data_shards = ((block.len() + MAX_SHARD_PAYLOAD - 1) / MAX_SHARD_PAYLOAD)
            .max(1)
            .min(MAX_DATA_SHARDS_PER_BLOCK);
        // Equalize shard length within this block so RS parity works cleanly with minimal padding.
        let shard_len = ((block.len() + data_shards - 1) / data_shards)
            .max(1)
            .min(MAX_SHARD_PAYLOAD);

        let mut data_bufs: Vec<Vec<u8>> = Vec::with_capacity(data_shards);
        for i in 0..data_shards {
            let s = i * shard_len;
            let e = ((i + 1) * shard_len).min(block.len());
            let mut buf = vec![0u8; shard_len];
            if s < block.len() {
                buf[..(e - s)].copy_from_slice(&block[s..e]);
            }
            data_bufs.push(buf);
        }

        let parity_shards = if fec_percent == 0 {
            0
        } else {
            let min_parity = if is_keyframe { 3 } else { 2 };
            let scaled = (data_shards * usize::from(fec_percent) + 99) / 100;
            scaled
                .max(min_parity)
                .min(MAX_PARITY_SHARDS_PER_BLOCK)
                .min(255 - data_shards)
        };

        let refs: Vec<&[u8]> = data_bufs.iter().map(Vec::as_slice).collect();
        let parity_bufs = encode_parity(&refs, parity_shards);

        for (shard_idx, payload) in data_bufs
            .into_iter()
            .chain(parity_bufs.into_iter())
            .enumerate()
        {
            let header = VideoShardHeader {
                session_id,
                frame_id,
                capture_us,
                encode_us,
                codec,
                is_keyframe,
                block_idx: block_idx as u8,
                block_count: block_count as u8,
                data_shards: data_shards as u8,
                parity_shards: parity_shards as u8,
                shard_idx: shard_idx as u8,
                shard_len: shard_len as u16,
                width,
                height,
            };
            let mut pkt = vec![0u8; VIDEO_HEADER_LEN + shard_len];
            header.write_to(&mut pkt);
            pkt[VIDEO_HEADER_LEN..].copy_from_slice(&payload);
            packets.push(pkt);
        }
    }
    packets
}

#[derive(Debug, Clone)]
pub struct AssembledFrame {
    pub frame_id: u32,
    pub capture_us: u64,
    pub encode_us: u16,
    pub codec: VideoCodec,
    pub is_keyframe: bool,
    pub width: u16,
    pub height: u16,
    pub data: Vec<u8>,
    pub fec_recovered: usize,
}

struct BlockState {
    data_shards: usize,
    shard_len: usize,
    received: usize,
    shards: Vec<Option<Vec<u8>>>,
    completed: Option<(Vec<u8>, usize)>,
}

impl BlockState {
    fn new(data_shards: usize, parity_shards: usize, shard_len: usize) -> Self {
        Self {
            data_shards,
            shard_len,
            received: 0,
            shards: vec![None; data_shards + parity_shards],
            completed: None,
        }
    }

    fn insert(&mut self, shard_idx: usize, payload: &[u8]) -> bool {
        if self.completed.is_some()
            || shard_idx >= self.shards.len()
            || payload.len() != self.shard_len
        {
            return false;
        }
        if self.shards[shard_idx].is_some() {
            return false;
        }
        self.shards[shard_idx] = Some(payload.to_vec());
        self.received += 1;

        if self.received >= self.data_shards {
            if let Ok(recovered) = reconstruct_data(&mut self.shards, self.data_shards) {
                let mut joined = Vec::with_capacity(self.data_shards * self.shard_len);
                for slot in &self.shards[..self.data_shards] {
                    joined.extend_from_slice(slot.as_deref().unwrap());
                }
                self.completed = Some((joined, recovered));
                return true;
            }
        }
        false
    }
}

struct FrameAssembly {
    first_seen: Instant,
    capture_us: u64,
    encode_us: u16,
    codec: VideoCodec,
    is_keyframe: bool,
    width: u16,
    height: u16,
    blocks: Vec<Option<BlockState>>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ReassemblerStats {
    pub frames_completed: u64,
    pub frames_dropped: u64,
    pub packets_received: u64,
    pub fec_recovered: u64,
    pub need_idr: bool,
}

pub struct FrameReassembler {
    session_id: u64,
    last_emitted: Option<u32>,
    waiting_for_keyframe: bool,
    pending: BTreeMap<u32, FrameAssembly>,
    pub stats: ReassemblerStats,
}

impl FrameReassembler {
    pub fn new(session_id: u64) -> Self {
        Self {
            session_id,
            last_emitted: None,
            waiting_for_keyframe: true,
            pending: BTreeMap::new(),
            stats: ReassemblerStats::default(),
        }
    }

    pub fn reset(&mut self, session_id: u64) {
        self.session_id = session_id;
        self.last_emitted = None;
        self.waiting_for_keyframe = true;
        self.pending.clear();
        self.stats = ReassemblerStats::default();
    }

    /// Feeds one raw UDP packet. Returns any newly completed frames in order.
    pub fn push(&mut self, packet: &[u8], max_wait: Duration) -> Vec<AssembledFrame> {
        let Some(hdr) = VideoShardHeader::parse(packet) else {
            return Vec::new();
        };
        if hdr.session_id != self.session_id
            || hdr.block_count == 0
            || hdr.block_idx >= hdr.block_count
            || hdr.data_shards == 0
            || usize::from(hdr.data_shards) > MAX_DATA_SHARDS_PER_BLOCK
            || usize::from(hdr.parity_shards) > MAX_PARITY_SHARDS_PER_BLOCK
            || usize::from(hdr.shard_idx)
                >= usize::from(hdr.data_shards) + usize::from(hdr.parity_shards)
        {
            return Vec::new();
        }
        self.stats.packets_received += 1;

        if let Some(last) = self.last_emitted {
            let diff = hdr.frame_id.wrapping_sub(last);
            if diff == 0 || diff > i32::MAX as u32 {
                // Late shard for an already-emitted or abandoned frame.
                return Vec::new();
            }
        }

        let payload = &packet[VIDEO_HEADER_LEN..VIDEO_HEADER_LEN + hdr.shard_len as usize];
        let entry = self.pending.entry(hdr.frame_id).or_insert_with(|| FrameAssembly {
            first_seen: Instant::now(),
            capture_us: hdr.capture_us,
            encode_us: hdr.encode_us,
            codec: hdr.codec,
            is_keyframe: hdr.is_keyframe,
            width: hdr.width,
            height: hdr.height,
            blocks: (0..hdr.block_count).map(|_| None).collect(),
        });

        let b_idx = hdr.block_idx as usize;
        if b_idx >= entry.blocks.len() {
            return Vec::new();
        }
        let block = entry.blocks[b_idx].get_or_insert_with(|| {
            BlockState::new(
                hdr.data_shards as usize,
                hdr.parity_shards as usize,
                hdr.shard_len as usize,
            )
        });
        block.insert(hdr.shard_idx as usize, payload);

        let all_done = entry
            .blocks
            .iter()
            .all(|b| b.as_ref().is_some_and(|s| s.completed.is_some()));

        let mut ready = Vec::new();
        if all_done {
            if let Some(frame) = self.extract_frame(hdr.frame_id) {
                self.emit_frame(frame, &mut ready);
            }
        }
        self.expire_stale(max_wait);
        ready
    }

    fn extract_frame(&mut self, frame_id: u32) -> Option<AssembledFrame> {
        let asm = self.pending.remove(&frame_id)?;
        let mut raw = Vec::new();
        let mut fec_recovered = 0usize;
        for b in asm.blocks {
            let (bytes, rec) = b?.completed?;
            raw.extend_from_slice(&bytes);
            fec_recovered += rec;
        }
        if raw.len() < 4 {
            return None;
        }
        let exact_len = u32::from_be_bytes(raw[0..4].try_into().ok()?) as usize;
        if exact_len == 0 || 4 + exact_len > raw.len() {
            return None;
        }
        let data = raw[4..4 + exact_len].to_vec();
        Some(AssembledFrame {
            frame_id,
            capture_us: asm.capture_us,
            encode_us: asm.encode_us,
            codec: asm.codec,
            is_keyframe: asm.is_keyframe,
            width: asm.width,
            height: asm.height,
            data,
            fec_recovered,
        })
    }

    fn emit_frame(&mut self, frame: AssembledFrame, out: &mut Vec<AssembledFrame>) {
        // Drop any older incomplete frames immediately so latency never builds up!
        let stale_ids: Vec<u32> = self
            .pending
            .keys()
            .copied()
            .filter(|&id| {
                let d = frame.frame_id.wrapping_sub(id);
                d > 0 && d < i32::MAX as u32
            })
            .collect();
        let had_gap = !stale_ids.is_empty()
            || self
                .last_emitted
                .is_some_and(|prev| frame.frame_id.wrapping_sub(prev) > 1);
        for id in stale_ids {
            self.pending.remove(&id);
            self.stats.frames_dropped += 1;
        }

        if frame.is_keyframe {
            self.waiting_for_keyframe = false;
            self.stats.need_idr = false;
        } else if had_gap || self.waiting_for_keyframe {
            // Lost a reference P-frame — request an instant IDR (PLI) and wait for it
            // so the screen never shows smeared corruption!
            self.waiting_for_keyframe = true;
            self.stats.need_idr = true;
            self.last_emitted = Some(frame.frame_id);
            return;
        }

        self.stats.frames_completed += 1;
        self.stats.fec_recovered += frame.fec_recovered as u64;
        self.last_emitted = Some(frame.frame_id);
        out.push(frame);
    }

    pub fn expire_stale(&mut self, max_wait: Duration) {
        let expired: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, asm)| asm.first_seen.elapsed() > max_wait)
            .map(|(&id, _)| id)
            .collect();
        if !expired.is_empty() {
            for id in expired {
                self.pending.remove(&id);
                self.stats.frames_dropped += 1;
            }
            self.waiting_for_keyframe = true;
            self.stats.need_idr = true;
        }
        // Hard cap on concurrent pending frames (memory/latency safety).
        while self.pending.len() > 4 {
            if let Some(&oldest) = self.pending.keys().next() {
                self.pending.remove(&oldest);
                self.stats.frames_dropped += 1;
                self.waiting_for_keyframe = true;
                self.stats.need_idr = true;
            }
        }
    }
}

/// Smooth, zero-restart adaptive bitrate controller driven by receiver telemetry.
pub struct BitrateController {
    min_bps: u32,
    max_bps: u32,
    current_bps: u32,
    last_adjust: Instant,
    clean_streak: u8,
}

impl BitrateController {
    pub fn new(initial_mbps: u16, max_mbps: u16) -> Self {
        let max_bps = u32::from(max_mbps.max(initial_mbps).clamp(4, 150)) * 1_000_000;
        let current_bps = u32::from(initial_mbps.clamp(2, 100)) * 1_000_000;
        Self {
            min_bps: 3_000_000,
            max_bps,
            current_bps,
            last_adjust: Instant::now(),
            clean_streak: 0,
        }
    }

    pub fn current_bps(&self) -> u32 {
        self.current_bps
    }

    /// Returns `Some(new_bps)` when the encoder should reconfigure in-place (0ms freeze!).
    pub fn update(&mut self, loss_permille: u16, fec_recovered: u16, srtt_us: u32) -> Option<u32> {
        if self.last_adjust.elapsed() < Duration::from_millis(800) {
            return None;
        }
        // Unrecoverable frame loss (>= 1%) or severe latency spike (> 120ms) -> step down swiftly.
        if loss_permille >= 10 || srtt_us > 120_000 {
            self.clean_streak = 0;
            let next = ((u64::from(self.current_bps) * 75) / 100)
                .max(u64::from(self.min_bps)) as u32;
            if next != self.current_bps {
                self.current_bps = next;
                self.last_adjust = Instant::now();
                return Some(next);
            }
            return None;
        }
        // Heavy FEC recovery (> 8 packets/sec) -> hold steady (don't climb or drop unnecessarily).
        if fec_recovered > 8 {
            self.clean_streak = 0;
            return None;
        }
        // Clean network -> smoothly climb back up every 4 seconds.
        self.clean_streak = self.clean_streak.saturating_add(1);
        if self.clean_streak >= 4 && self.current_bps < self.max_bps {
            self.clean_streak = 0;
            let next = ((u64::from(self.current_bps) * 115) / 100).min(u64::from(self.max_bps))
                as u32;
            if next != self.current_bps {
                self.current_bps = next;
                self.last_adjust = Instant::now();
                return Some(next);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packetize_and_reassemble_with_packet_loss_and_multiblock_idr() {
        let session = 0xDEAD_BEEF_CAFE_BABEu64;
        // 250 KB keyframe -> spans 3 independent FEC blocks!
        let keyframe: Vec<u8> = (0..250_000).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        let pkts = packetize_frame(
            session,
            1,
            1000,
            2500,
            VideoCodec::Hevc,
            true,
            2880,
            1920,
            20,
            &keyframe,
        );
        assert!(pkts.len() > 240);

        let mut rx = FrameReassembler::new(session);
        let mut out = Vec::new();
        // Drop every 10th packet (~10% severe loss!) — RS FEC (20%) must recover 100% in 0 RTT!
        for (idx, p) in pkts.iter().enumerate() {
            if idx % 10 == 0 {
                continue;
            }
            // This checks loss recovery, not the deadline. With the live 50 ms budget an
            // unoptimized build on a busy machine expired the frame and failed at random.
            out.extend(rx.push(p, Duration::from_secs(30)));
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, keyframe);
        assert!(out[0].fec_recovered > 0);
        assert!(!rx.stats.need_idr);
    }

    #[test]
    fn missing_p_frame_triggers_instant_pli_and_resumes_on_keyframe() {
        let session = 77u64;
        let mut rx = FrameReassembler::new(session);
        let f1 = packetize_frame(session, 1, 10, 500, VideoCodec::Hevc, true, 1920, 1080, 20, b"IDR1");
        let f3 = packetize_frame(session, 3, 30, 500, VideoCodec::Hevc, false, 1920, 1080, 20, b"P3");
        let f4 = packetize_frame(session, 4, 40, 500, VideoCodec::Hevc, true, 1920, 1080, 20, b"IDR4");

        let mut out1 = Vec::new();
        for p in &f1 {
            out1.extend(rx.push(p, Duration::from_millis(50)));
        }
        assert_eq!(out1.len(), 1);
        assert_eq!(out1[0].data, b"IDR1");

        // Skip frame 2 completely, deliver frame 3 (P-frame) -> must suppress corruption & request PLI!
        let mut out3 = Vec::new();
        for p in &f3 {
            out3.extend(rx.push(p, Duration::from_millis(50)));
        }
        assert!(out3.is_empty());
        assert!(rx.stats.need_idr);

        // Next IDR (frame 4) immediately resumes cleanly!
        let mut out4 = Vec::new();
        for p in &f4 {
            out4.extend(rx.push(p, Duration::from_millis(50)));
        }
        assert_eq!(out4.len(), 1);
        assert_eq!(out4[0].data, b"IDR4");
        assert!(!rx.stats.need_idr);
    }
}
