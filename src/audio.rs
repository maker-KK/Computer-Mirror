//! Pure-Rust ultra-low-latency audio streaming core (cross-platform: Windows & macOS).
//!
//! - 48 kHz Stereo, 5 ms packet granularity (`240` stereo frames = `960 B` PCM16 or `247 B` IMA-ADPCM),
//!   fitting inside a single Tailscale 1280 B MTU UDP datagram with zero IP fragmentation.
//! - 0-RTT 1-of-4 XOR FEC parity recovery (recovers any single dropped packet per 20 ms block without retransmission).
//! - Stateful click-free streaming resampler & multi-channel downmixer.
//! - Adaptive low-latency jitter buffer (~25 ms target) with clock-drift trimming and smooth PLC fade-out.
//! - Automatic silence suppression (saves bandwidth when desktop is silent; wakes in <5 ms).

use crate::protocol::{
    AudioCodec, AudioPacketHeader, AUDIO_FLAG_FEC_PARITY, AUDIO_HEADER_LEN,
};
use std::collections::{BTreeMap, VecDeque};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u8 = 2;
/// 5.0 ms at 48 kHz = 240 stereo frames (480 interleaved i16 samples).
pub const AUDIO_FRAME_SAMPLES: usize = 240;
pub const AUDIO_FRAME_I16_COUNT: usize = AUDIO_FRAME_SAMPLES * 2;
pub const AUDIO_PCM_PACKET_BYTES: usize = AUDIO_FRAME_I16_COUNT * 2; // 960 bytes
/// 8-byte stereo IMA-ADPCM state header + 239 stereo nibble pairs = 247 bytes.
pub const AUDIO_ADPCM_PACKET_BYTES: usize = 8 + (AUDIO_FRAME_SAMPLES - 1); // 247 bytes
pub const AUDIO_FEC_GROUP_SIZE: u8 = 4;

// Standard Intel/DVI IMA-ADPCM tables.
const IMA_INDEX_TABLE: [i8; 16] = [
    -1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8,
];
const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408,
    449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066,
    2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630,
    9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794,
    32767,
];

#[inline]
fn ima_encode_sample(sample: i16, predictor: &mut i32, step_idx: &mut i32) -> u8 {
    let step = IMA_STEP_TABLE[*step_idx as usize];
    let mut diff = i32::from(sample) - *predictor;
    let mut nibble: u8 = 0;
    if diff < 0 {
        nibble = 8;
        diff = -diff;
    }
    let mut vpdiff = step >> 3;
    if diff >= step {
        nibble |= 4;
        diff -= step;
        vpdiff += step;
    }
    if diff >= (step >> 1) {
        nibble |= 2;
        diff -= step >> 1;
        vpdiff += step >> 1;
    }
    if diff >= (step >> 2) {
        nibble |= 1;
        vpdiff += step >> 2;
    }
    if (nibble & 8) != 0 {
        *predictor -= vpdiff;
    } else {
        *predictor += vpdiff;
    }
    *predictor = (*predictor).clamp(-32768, 32767);
    *step_idx = (*step_idx + i32::from(IMA_INDEX_TABLE[nibble as usize])).clamp(0, 88);
    nibble
}

#[inline]
fn ima_decode_sample(nibble: u8, predictor: &mut i32, step_idx: &mut i32) -> i16 {
    let step = IMA_STEP_TABLE[*step_idx as usize];
    let mut vpdiff = step >> 3;
    if (nibble & 4) != 0 {
        vpdiff += step;
    }
    if (nibble & 2) != 0 {
        vpdiff += step >> 1;
    }
    if (nibble & 1) != 0 {
        vpdiff += step >> 2;
    }
    if (nibble & 8) != 0 {
        *predictor -= vpdiff;
    } else {
        *predictor += vpdiff;
    }
    *predictor = (*predictor).clamp(-32768, 32767);
    *step_idx = (*step_idx + i32::from(IMA_INDEX_TABLE[(nibble & 0x0F) as usize])).clamp(0, 88);
    *predictor as i16
}

/// Encodes one 5 ms stereo frame (240 stereo frames = 480 i16) into a self-contained 247-byte
/// stereo IMA-ADPCM payload. Carries step indices across consecutive packets for smooth dynamics
/// while embedding initial predictors & indices in every packet so packet loss never desyncs.
pub fn encode_adpcm_frame(
    pcm: &[i16; AUDIO_FRAME_I16_COUNT],
    left_step_idx: &mut i32,
    right_step_idx: &mut i32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(AUDIO_ADPCM_PACKET_BYTES);
    let mut lp = i32::from(pcm[0]);
    let mut rp = i32::from(pcm[1]);
    // Prime step index from initial slope on cold-start so frame 0 avoids slope overload.
    if *left_step_idx == 0 {
        let d0 = (i32::from(pcm[2]) - lp).abs();
        while *left_step_idx < 88 && IMA_STEP_TABLE[*left_step_idx as usize] < d0 / 2 {
            *left_step_idx += 1;
        }
    }
    if *right_step_idx == 0 {
        let d0 = (i32::from(pcm[3]) - rp).abs();
        while *right_step_idx < 88 && IMA_STEP_TABLE[*right_step_idx as usize] < d0 / 2 {
            *right_step_idx += 1;
        }
    }
    *left_step_idx = (*left_step_idx).clamp(0, 88);
    *right_step_idx = (*right_step_idx).clamp(0, 88);

    out.extend_from_slice(&pcm[0].to_le_bytes());
    out.push(*left_step_idx as u8);
    out.push(0);
    out.extend_from_slice(&pcm[1].to_le_bytes());
    out.push(*right_step_idx as u8);
    out.push(0);

    for i in 1..AUDIO_FRAME_SAMPLES {
        let ln = ima_encode_sample(pcm[i * 2], &mut lp, left_step_idx);
        let rn = ima_encode_sample(pcm[i * 2 + 1], &mut rp, right_step_idx);
        out.push((ln & 0x0F) | ((rn & 0x0F) << 4));
    }
    out
}

/// Decodes a self-contained 247-byte stereo IMA-ADPCM packet back to 480 interleaved i16 samples.
pub fn decode_adpcm_frame(payload: &[u8]) -> Option<Vec<i16>> {
    if payload.len() != AUDIO_ADPCM_PACKET_BYTES {
        return None;
    }
    let mut lp = i32::from(i16::from_le_bytes([payload[0], payload[1]]));
    let mut li = i32::from(payload[2].min(88));
    let mut rp = i32::from(i16::from_le_bytes([payload[4], payload[5]]));
    let mut ri = i32::from(payload[6].min(88));

    let mut out = Vec::with_capacity(AUDIO_FRAME_I16_COUNT);
    out.push(lp as i16);
    out.push(rp as i16);
    for &byte in &payload[8..] {
        let l = ima_decode_sample(byte & 0x0F, &mut lp, &mut li);
        let r = ima_decode_sample((byte >> 4) & 0x0F, &mut rp, &mut ri);
        out.push(l);
        out.push(r);
    }
    Some(out)
}

pub fn encode_pcm16_frame(pcm: &[i16; AUDIO_FRAME_I16_COUNT]) -> Vec<u8> {
    let mut out = Vec::with_capacity(AUDIO_PCM_PACKET_BYTES);
    for &s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

pub fn decode_pcm16_frame(payload: &[u8]) -> Option<Vec<i16>> {
    if payload.len() != AUDIO_PCM_PACKET_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(AUDIO_FRAME_I16_COUNT);
    for chunk in payload.chunks_exact(2) {
        out.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Some(out)
}

pub fn decode_audio_payload(codec: AudioCodec, payload: &[u8]) -> Option<Vec<i16>> {
    match codec {
        AudioCodec::Pcm16 => decode_pcm16_frame(payload),
        AudioCodec::ImaAdpcm => decode_adpcm_frame(payload),
    }
}

pub fn expected_payload_len(codec: AudioCodec) -> usize {
    match codec {
        AudioCodec::Pcm16 => AUDIO_PCM_PACKET_BYTES,
        AudioCodec::ImaAdpcm => AUDIO_ADPCM_PACKET_BYTES,
    }
}

#[inline]
pub fn f32_to_i16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

#[inline]
pub fn i16_to_f32(v: i16) -> f32 {
    f32::from(v) / 32768.0
}

/// Downmixes/upmixes arbitrary interleaved `f32` channels (`1..=8`) into interleaved stereo `f32`.
pub fn mix_interleaved_f32_to_stereo(src: &[f32], channels: usize, out_stereo: &mut Vec<f32>) {
    out_stereo.clear();
    if channels == 0 || src.is_empty() {
        return;
    }
    let frames = src.len() / channels;
    out_stereo.reserve(frames * 2);
    match channels {
        1 => {
            for &m in src.iter().take(frames) {
                let v = m.clamp(-1.0, 1.0);
                out_stereo.push(v);
                out_stereo.push(v);
            }
        }
        2 => {
            for frame in src.chunks_exact(2) {
                out_stereo.push(frame[0].clamp(-1.0, 1.0));
                out_stereo.push(frame[1].clamp(-1.0, 1.0));
            }
        }
        4 => {
            for frame in src.chunks_exact(4) {
                let l = (frame[0] + 0.707 * frame[2]).clamp(-1.0, 1.0);
                let r = (frame[1] + 0.707 * frame[3]).clamp(-1.0, 1.0);
                out_stereo.push(l);
                out_stereo.push(r);
            }
        }
        6 => {
            // 5.1: FL, FR, FC, LFE, BL, BR
            for frame in src.chunks_exact(6) {
                let c = 0.707 * frame[2];
                let l = (frame[0] + c + 0.5 * frame[4]).clamp(-1.0, 1.0);
                let r = (frame[1] + c + 0.5 * frame[5]).clamp(-1.0, 1.0);
                out_stereo.push(l);
                out_stereo.push(r);
            }
        }
        8 => {
            // 7.1: FL, FR, FC, LFE, BL, BR, SL, SR
            for frame in src.chunks_exact(8) {
                let c = 0.707 * frame[2];
                let l = (frame[0] + c + 0.5 * frame[4] + 0.5 * frame[6]).clamp(-1.0, 1.0);
                let r = (frame[1] + c + 0.5 * frame[5] + 0.5 * frame[7]).clamp(-1.0, 1.0);
                out_stereo.push(l);
                out_stereo.push(r);
            }
        }
        n => {
            for frame in src.chunks_exact(n) {
                out_stereo.push(frame[0].clamp(-1.0, 1.0));
                out_stereo.push(frame[1].clamp(-1.0, 1.0));
            }
        }
    }
}

/// Click-free stateful linear stereo resampler (fast-path bypass when `src_rate == dst_rate`).
pub struct StereoResampler {
    src_rate: u32,
    dst_rate: u32,
    pos: f64,
    prev_l: f32,
    prev_r: f32,
    have_prev: bool,
}

impl StereoResampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate: src_rate.max(8_000),
            dst_rate: dst_rate.max(8_000),
            pos: 0.0,
            prev_l: 0.0,
            prev_r: 0.0,
            have_prev: false,
        }
    }

    pub fn set_rates(&mut self, src_rate: u32, dst_rate: u32) {
        let sr = src_rate.max(8_000);
        let dr = dst_rate.max(8_000);
        if sr != self.src_rate || dr != self.dst_rate {
            self.src_rate = sr;
            self.dst_rate = dr;
            self.pos = 0.0;
            self.have_prev = false;
        }
    }

    /// Resamples interleaved stereo `f32` samples and appends interleaved stereo `i16` to `out`.
    pub fn push_f32_to_i16(&mut self, input: &[f32], out: &mut Vec<i16>) {
        let frames = input.len() / 2;
        if frames == 0 {
            return;
        }
        if self.src_rate == self.dst_rate {
            out.reserve(frames * 2);
            for &v in &input[..frames * 2] {
                out.push(f32_to_i16(v));
            }
            self.prev_l = input[(frames - 1) * 2];
            self.prev_r = input[(frames - 1) * 2 + 1];
            self.have_prev = true;
            return;
        }

        if !self.have_prev {
            self.prev_l = input[0];
            self.prev_r = input[1];
            self.have_prev = true;
        }
        let step = f64::from(self.src_rate) / f64::from(self.dst_rate);
        let n_f = frames as f64;
        while self.pos < n_f {
            let idx = self.pos.floor() as usize;
            let frac = (self.pos - idx as f64) as f32;
            let (l0, r0) = if idx == 0 {
                (self.prev_l, self.prev_r)
            } else {
                (input[(idx - 1) * 2], input[(idx - 1) * 2 + 1])
            };
            let (l1, r1) = (input[idx * 2], input[idx * 2 + 1]);
            out.push(f32_to_i16(l0 + (l1 - l0) * frac));
            out.push(f32_to_i16(r0 + (r1 - r0) * frac));
            self.pos += step;
        }
        self.pos -= n_f;
        self.prev_l = input[(frames - 1) * 2];
        self.prev_r = input[(frames - 1) * 2 + 1];
    }

    /// Resamples interleaved stereo `i16` samples and appends interleaved stereo `f32` to `out`.
    pub fn push_i16_to_f32(&mut self, input: &[i16], out: &mut Vec<f32>) {
        let frames = input.len() / 2;
        if frames == 0 {
            return;
        }
        if self.src_rate == self.dst_rate {
            out.reserve(frames * 2);
            for &s in &input[..frames * 2] {
                out.push(i16_to_f32(s));
            }
            self.prev_l = i16_to_f32(input[(frames - 1) * 2]);
            self.prev_r = i16_to_f32(input[(frames - 1) * 2 + 1]);
            self.have_prev = true;
            return;
        }

        if !self.have_prev {
            self.prev_l = i16_to_f32(input[0]);
            self.prev_r = i16_to_f32(input[1]);
            self.have_prev = true;
        }
        let step = f64::from(self.src_rate) / f64::from(self.dst_rate);
        let n_f = frames as f64;
        while self.pos < n_f {
            let idx = self.pos.floor() as usize;
            let frac = (self.pos - idx as f64) as f32;
            let (l0, r0) = if idx == 0 {
                (self.prev_l, self.prev_r)
            } else {
                (
                    i16_to_f32(input[(idx - 1) * 2]),
                    i16_to_f32(input[(idx - 1) * 2 + 1]),
                )
            };
            let (l1, r1) = (i16_to_f32(input[idx * 2]), i16_to_f32(input[idx * 2 + 1]));
            out.push(l0 + (l1 - l0) * frac);
            out.push(r0 + (r1 - r0) * frac);
            self.pos += step;
        }
        self.pos -= n_f;
        self.prev_l = i16_to_f32(input[(frames - 1) * 2]);
        self.prev_r = i16_to_f32(input[(frames - 1) * 2 + 1]);
    }
}

/// Host-side audio packetizer: accumulates 48 kHz stereo i16 into 5 ms packets,
/// applies optional silence suppression, and emits 1-of-4 0-RTT XOR FEC parity packets.
pub struct AudioPacketizer {
    session_id: u64,
    codec: AudioCodec,
    enable_fec: bool,
    silence_suppression: bool,
    seq: u32,
    pending: Vec<i16>,
    adpcm_left_idx: i32,
    adpcm_right_idx: i32,
    fec_xor: Vec<u8>,
    fec_count: u8,
    fec_group_base: u32,
    silent_streak: u32,
    tx_paused: bool,
}

impl AudioPacketizer {
    pub fn new(session_id: u64, codec: AudioCodec, enable_fec: bool) -> Self {
        let payload_len = expected_payload_len(codec);
        Self {
            session_id,
            codec,
            enable_fec,
            silence_suppression: true,
            seq: 0,
            pending: Vec::with_capacity(AUDIO_FRAME_I16_COUNT * 4),
            adpcm_left_idx: 0,
            adpcm_right_idx: 0,
            fec_xor: vec![0u8; payload_len],
            fec_count: 0,
            fec_group_base: 0,
            silent_streak: 0,
            tx_paused: false,
        }
    }

    pub fn set_silence_suppression(&mut self, enabled: bool) {
        self.silence_suppression = enabled;
        if !enabled {
            self.tx_paused = false;
            self.silent_streak = 0;
        }
    }

    pub fn is_paused(&self) -> bool {
        self.tx_paused
    }

    pub fn next_seq(&self) -> u32 {
        self.seq
    }

    pub fn set_seq(&mut self, seq: u32) {
        let mut s = seq;
        if self.enable_fec {
            let g = u32::from(AUDIO_FEC_GROUP_SIZE);
            let rem = s % g;
            if rem != 0 {
                s = s.wrapping_add(g - rem);
            }
        }
        self.seq = s;
        self.fec_group_base = s;
        self.fec_count = 0;
        self.fec_xor.fill(0);
    }

    /// Resets transient state (e.g. when audio streaming is muted and later resumed).
    pub fn reset_stream_pause(&mut self) {
        self.pending.clear();
        self.fec_xor.fill(0);
        self.fec_count = 0;
        self.adpcm_left_idx = 0;
        self.adpcm_right_idx = 0;
        if self.enable_fec {
            let g = u32::from(AUDIO_FEC_GROUP_SIZE);
            let rem = self.seq % g;
            if rem != 0 {
                self.seq = self.seq.wrapping_add(g - rem);
            }
        }
        self.fec_group_base = self.seq;
        self.silent_streak = 0;
        self.tx_paused = false;
    }

    /// Feeds interleaved 48 kHz stereo `i16` samples and appends ready `CMA2` UDP packets to `out`.
    pub fn push_stereo_i16(&mut self, samples: &[i16], out: &mut Vec<Vec<u8>>) {
        let even_len = samples.len() & !1;
        if even_len == 0 {
            return;
        }
        self.pending.extend_from_slice(&samples[..even_len]);

        while self.pending.len() >= AUDIO_FRAME_I16_COUNT {
            let mut frame = [0i16; AUDIO_FRAME_I16_COUNT];
            frame.copy_from_slice(&self.pending[..AUDIO_FRAME_I16_COUNT]);
            self.pending.drain(..AUDIO_FRAME_I16_COUNT);

            let peak = frame
                .iter()
                .map(|&s| s.saturating_abs())
                .max()
                .unwrap_or(0);

            if self.silence_suppression {
                if peak <= 4 {
                    self.silent_streak = self.silent_streak.saturating_add(1);
                    // Send 12 trailing silent frames (60ms) so receiver fades cleanly & finishes current FEC block.
                    if self.silent_streak > 12 && self.fec_count == 0 {
                        if !self.tx_paused {
                            self.tx_paused = true;
                        }
                        continue;
                    }
                } else {
                    if self.tx_paused {
                        self.tx_paused = false;
                        // Align sequence to FEC group boundary on resume when FEC is active.
                        if self.enable_fec {
                            let g = u32::from(AUDIO_FEC_GROUP_SIZE);
                            let rem = self.seq % g;
                            if rem != 0 {
                                self.seq = self.seq.wrapping_add(g - rem);
                            }
                        }
                        self.fec_count = 0;
                        self.fec_xor.fill(0);
                        self.adpcm_left_idx = 0;
                        self.adpcm_right_idx = 0;
                    }
                    self.silent_streak = 0;
                }
            }

            let payload = match self.codec {
                AudioCodec::Pcm16 => encode_pcm16_frame(&frame),
                AudioCodec::ImaAdpcm => {
                    encode_adpcm_frame(&frame, &mut self.adpcm_left_idx, &mut self.adpcm_right_idx)
                }
            };

            let seq = self.seq;
            self.seq = self.seq.wrapping_add(1);
            let group_size = if self.enable_fec {
                AUDIO_FEC_GROUP_SIZE
            } else {
                0
            };

            let hdr = AudioPacketHeader {
                session_id: self.session_id,
                seq,
                sample_rate: AUDIO_SAMPLE_RATE as u16,
                channels: AUDIO_CHANNELS,
                codec: self.codec,
                flags: 0,
                group_size,
                payload_len: payload.len() as u16,
            };
            let mut pkt = vec![0u8; AUDIO_HEADER_LEN + payload.len()];
            hdr.write_to(&mut pkt);
            pkt[AUDIO_HEADER_LEN..].copy_from_slice(&payload);
            out.push(pkt);

            if self.enable_fec {
                if self.fec_count == 0 {
                    self.fec_group_base = seq;
                    self.fec_xor.resize(payload.len(), 0);
                    self.fec_xor.fill(0);
                }
                for (dst, &b) in self.fec_xor.iter_mut().zip(payload.iter()) {
                    *dst ^= b;
                }
                self.fec_count += 1;
                if self.fec_count == AUDIO_FEC_GROUP_SIZE {
                    let phdr = AudioPacketHeader {
                        session_id: self.session_id,
                        seq: self.fec_group_base,
                        sample_rate: AUDIO_SAMPLE_RATE as u16,
                        channels: AUDIO_CHANNELS,
                        codec: self.codec,
                        flags: AUDIO_FLAG_FEC_PARITY,
                        group_size: AUDIO_FEC_GROUP_SIZE,
                        payload_len: self.fec_xor.len() as u16,
                    };
                    let mut ppkt = vec![0u8; AUDIO_HEADER_LEN + self.fec_xor.len()];
                    phdr.write_to(&mut ppkt);
                    ppkt[AUDIO_HEADER_LEN..].copy_from_slice(&self.fec_xor);
                    out.push(ppkt);
                    self.fec_count = 0;
                    self.fec_xor.fill(0);
                }
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AudioRxStats {
    pub packets_rx: u64,
    pub fec_recovered: u64,
    pub packets_lost: u64,
    pub underruns: u64,
    pub last_codec: u8,
}

struct FecGroup {
    codec: AudioCodec,
    slots: [Option<Vec<u8>>; 4],
    parity: Option<Vec<u8>>,
    recovered: bool,
}

impl FecGroup {
    fn new(codec: AudioCodec) -> Self {
        Self {
            codec,
            slots: [None, None, None, None],
            parity: None,
            recovered: false,
        }
    }

    /// If exactly 3 data slots + parity are present, XOR-recovers the missing 4th slot.
    fn try_recover(&mut self) -> Option<(u32, Vec<u8>)> {
        if self.recovered {
            return None;
        }
        let parity = self.parity.as_ref()?;
        let mut missing_idx: Option<usize> = None;
        let mut present = 0usize;
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.is_some() {
                present += 1;
            } else {
                missing_idx = Some(i);
            }
        }
        if present != 3 {
            return None;
        }
        let miss = missing_idx?;
        let mut rec = parity.clone();
        for slot in self.slots.iter().flatten() {
            if slot.len() != rec.len() {
                return None;
            }
            for (d, &s) in rec.iter_mut().zip(slot.iter()) {
                *d ^= s;
            }
        }
        self.slots[miss] = Some(rec.clone());
        self.recovered = true;
        Some((miss as u32, rec))
    }
}

#[inline]
fn seq_diff(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

/// Adaptive low-latency audio jitter buffer with 0-RTT XOR FEC recovery,
/// smooth PLC fade-out on unrecovered loss, and crystal clock-drift trimming.
pub struct AudioJitterBuffer {
    session_id: u64,
    packets: BTreeMap<u32, Vec<i16>>,
    fec_groups: BTreeMap<u32, FecGroup>,
    pcm_queue: VecDeque<i16>,
    next_play_seq: Option<u32>,
    priming: bool,
    target_frames: usize,
    last_good_frame: Vec<i16>,
    plc_streak: u32,
    drift_counter: u32,
    pub stats: AudioRxStats,
}

impl AudioJitterBuffer {
    pub fn new(session_id: u64) -> Self {
        Self {
            session_id,
            packets: BTreeMap::new(),
            fec_groups: BTreeMap::new(),
            pcm_queue: VecDeque::with_capacity(AUDIO_FRAME_I16_COUNT * 24),
            next_play_seq: None,
            priming: true,
            target_frames: AUDIO_FRAME_SAMPLES * 5, // 25 ms default target buffer
            last_good_frame: vec![0i16; AUDIO_FRAME_I16_COUNT],
            plc_streak: 0,
            drift_counter: 0,
            stats: AudioRxStats::default(),
        }
    }

    pub fn reset(&mut self, session_id: u64) {
        self.session_id = session_id;
        self.packets.clear();
        self.fec_groups.clear();
        self.pcm_queue.clear();
        self.next_play_seq = None;
        self.priming = true;
        self.last_good_frame.fill(0);
        self.plc_streak = 0;
        self.drift_counter = 0;
    }

    /// Updates target jitter depth smoothly from measured network jitter (`jitter_us`).
    pub fn update_network_jitter_us(&mut self, jitter_us: u32) {
        let jitter_ms = (jitter_us / 1000) as usize;
        let target_ms = (jitter_ms * 2 + 20).clamp(20, 65);
        self.target_frames = (target_ms * (AUDIO_SAMPLE_RATE as usize)) / 1000;
    }

    /// Total queued audio duration in milliseconds (playout PCM + ready packets).
    pub fn buffered_ms(&self) -> u32 {
        let frames = (self.pcm_queue.len() / 2) + (self.packets.len() * AUDIO_FRAME_SAMPLES);
        ((frames * 1000) / (AUDIO_SAMPLE_RATE as usize)) as u32
    }

    pub fn is_priming(&self) -> bool {
        self.priming
    }

    /// Pushes one raw `CMA2` UDP packet into the jitter buffer & XOR FEC table.
    pub fn push_packet(&mut self, raw: &[u8]) -> bool {
        let Some(hdr) = AudioPacketHeader::parse(raw) else {
            return false;
        };
        if self.session_id != 0 && hdr.session_id != self.session_id {
            return false;
        }
        if hdr.sample_rate != AUDIO_SAMPLE_RATE as u16 || hdr.channels != AUDIO_CHANNELS {
            return false;
        }
        let expected_len = expected_payload_len(hdr.codec);
        let payload = &raw[AUDIO_HEADER_LEN..AUDIO_HEADER_LEN + usize::from(hdr.payload_len)];
        if payload.len() != expected_len {
            return false;
        }

        self.stats.last_codec = hdr.codec as u8;

        if hdr.is_parity() {
            if hdr.group_size != AUDIO_FEC_GROUP_SIZE
                || hdr.seq % u32::from(AUDIO_FEC_GROUP_SIZE) != 0
            {
                return false;
            }
            let base = hdr.seq;
            let group = self
                .fec_groups
                .entry(base)
                .or_insert_with(|| FecGroup::new(hdr.codec));
            if group.codec != hdr.codec {
                *group = FecGroup::new(hdr.codec);
            }
            group.parity = Some(payload.to_vec());
            let recovered = group.try_recover();
            if let Some((offset, rec_payload)) = recovered {
                let rec_seq = base.wrapping_add(offset);
                if let Some(pcm) = decode_audio_payload(hdr.codec, &rec_payload) {
                    if self.insert_decoded_packet(rec_seq, pcm) {
                        self.stats.fec_recovered += 1;
                    }
                }
            }
            self.prune_old_fec_groups(base);
            return true;
        }

        self.stats.packets_rx += 1;
        let seq = hdr.seq;

        // If the stream resumed after a silence pause (or initial packet), lock onto the new seq.
        match self.next_play_seq {
            None => {
                self.next_play_seq = Some(seq);
            }
            Some(next) => {
                let diff = seq_diff(seq, next);
                if diff < 0 {
                    // Late packet already played/skipped; still feed FEC group in case siblings need it.
                } else if diff > 32 && self.priming && self.pcm_queue.is_empty() {
                    // Large forward jump after silence pause -> resync cleanly without counting as loss.
                    self.packets.clear();
                    self.fec_groups.clear();
                    self.next_play_seq = Some(seq);
                }
            }
        }

        if let Some(pcm) = decode_audio_payload(hdr.codec, payload) {
            self.insert_decoded_packet(seq, pcm);
        }

        if hdr.group_size == AUDIO_FEC_GROUP_SIZE {
            let g = u32::from(AUDIO_FEC_GROUP_SIZE);
            let offset = (seq % g) as usize;
            let base = seq.wrapping_sub(offset as u32);
            let group = self
                .fec_groups
                .entry(base)
                .or_insert_with(|| FecGroup::new(hdr.codec));
            if group.codec != hdr.codec {
                *group = FecGroup::new(hdr.codec);
            }
            group.slots[offset] = Some(payload.to_vec());
            let recovered = group.try_recover();
            if let Some((rec_off, rec_payload)) = recovered {
                let rec_seq = base.wrapping_add(rec_off);
                if let Some(pcm) = decode_audio_payload(hdr.codec, &rec_payload) {
                    if self.insert_decoded_packet(rec_seq, pcm) {
                        self.stats.fec_recovered += 1;
                    }
                }
            }
            self.prune_old_fec_groups(base);
        }

        true
    }

    fn insert_decoded_packet(&mut self, seq: u32, pcm: Vec<i16>) -> bool {
        if let Some(next) = self.next_play_seq {
            if seq_diff(seq, next) < 0 {
                return false;
            }
        }
        if self.packets.contains_key(&seq) {
            return false;
        }
        self.packets.insert(seq, pcm);
        // Bound packet map size using wrap-safe sequence order so pathological bursts/wraps stay bounded.
        while self.packets.len() > 48 {
            let anchor = self.next_play_seq.unwrap_or(seq);
            let oldest = self
                .packets
                .keys()
                .copied()
                .min_by_key(|&k| seq_diff(k, anchor));
            let Some(oldest_key) = oldest else {
                break;
            };
            self.packets.remove(&oldest_key);
            if let Some(next_oldest) = self
                .packets
                .keys()
                .copied()
                .min_by_key(|&k| seq_diff(k, anchor))
            {
                if self
                    .next_play_seq
                    .is_some_and(|cur| seq_diff(next_oldest, cur) > 0)
                {
                    self.next_play_seq = Some(next_oldest);
                }
            }
        }
        true
    }

    fn prune_old_fec_groups(&mut self, latest_base: u32) {
        while self.fec_groups.len() > 10 {
            let oldest = self
                .fec_groups
                .keys()
                .copied()
                .min_by_key(|&k| seq_diff(k, latest_base));
            if let Some(k) = oldest {
                self.fec_groups.remove(&k);
            } else {
                break;
            }
        }
    }

    /// Moves ready in-order packets from `packets` into `pcm_queue`, allowing gaps up to the
    /// FEC group window to wait while `pcm_queue` still has enough audio to play smoothly.
    fn drain_packets_into_pcm(&mut self, min_needed_i16: usize) {
        let mut plc_generated = 0u32;
        loop {
            let Some(next) = self.next_play_seq else {
                break;
            };
            if let Some(pcm) = self.packets.remove(&next) {
                self.last_good_frame.copy_from_slice(&pcm);
                self.plc_streak = 0;
                self.pcm_queue.extend(pcm);
                self.next_play_seq = Some(next.wrapping_add(1));
                continue;
            }

            // `next` is missing! Find earliest packet strictly ahead of `next` in wrap-safe order.
            let mut ahead_count = 0usize;
            let mut min_ahead: Option<(u32, i32)> = None;
            for &k in self.packets.keys() {
                let d = seq_diff(k, next);
                if d > 0 {
                    ahead_count += 1;
                    if min_ahead.is_none_or(|(_, best_d)| d < best_d) {
                        min_ahead = Some((k, d));
                    }
                }
            }
            let Some((earliest_ahead, gap_len)) = min_ahead else {
                break;
            };

            // Large forward sequence discontinuity (e.g. pause, sleep/wake, malformed seq):
            // resync directly to `earliest_ahead` instead of synthesizing unbounded PLC frames!
            if gap_len > 32 {
                self.packets.retain(|&k, _| seq_diff(k, earliest_ahead) >= 0);
                self.fec_groups.clear();
                self.next_play_seq = Some(earliest_ahead);
                self.plc_streak = 0;
                continue;
            }

            // Wait for late/FEC-recovered packet if we still have buffered PCM and gap isn't too deep.
            let need_now = !self.priming && self.pcm_queue.len() < min_needed_i16;
            if !need_now && ahead_count < 6 {
                break;
            }
            // Bound PLC frames generated in a single drain call so memory stays strictly bounded.
            if plc_generated >= 8 {
                break;
            }
            plc_generated += 1;

            // Unrecoverable packet loss at `next`: synthesize smooth attenuated PLC frame!
            self.stats.packets_lost += 1;
            self.plc_streak = self.plc_streak.saturating_add(1);
            if self.plc_streak <= 3 {
                let start_gain = match self.plc_streak {
                    1 => 0.80f32,
                    2 => 0.45f32,
                    _ => 0.20f32,
                };
                let end_gain = match self.plc_streak {
                    1 => 0.45f32,
                    2 => 0.20f32,
                    _ => 0.0f32,
                };
                for i in 0..AUDIO_FRAME_SAMPLES {
                    let t = i as f32 / AUDIO_FRAME_SAMPLES as f32;
                    let g = start_gain + (end_gain - start_gain) * t;
                    let l = (f32::from(self.last_good_frame[i * 2]) * g).round() as i16;
                    let r = (f32::from(self.last_good_frame[i * 2 + 1]) * g).round() as i16;
                    self.pcm_queue.push_back(l);
                    self.pcm_queue.push_back(r);
                }
            } else {
                for _ in 0..AUDIO_FRAME_I16_COUNT {
                    self.pcm_queue.push_back(0);
                }
            }
            self.next_play_seq = Some(next.wrapping_add(1));
        }
    }

    /// Pulls `out_stereo_i16.len() / 2` stereo frames into `out_stereo_i16` for WASAPI render.
    pub fn pull_frames(&mut self, out_stereo_i16: &mut [i16]) {
        let want_samples = out_stereo_i16.len() & !1;
        out_stereo_i16.fill(0);
        if want_samples == 0 {
            return;
        }

        self.drain_packets_into_pcm(want_samples);

        if self.priming {
            let queued_frames = self.pcm_queue.len() / 2;
            if queued_frames < self.target_frames {
                return;
            }
            self.priming = false;
        }

        // Clock-drift & burst-latency guard: keep playout latency bounded near `target_frames`!
        let total_frames = (self.pcm_queue.len() / 2) + (self.packets.len() * AUDIO_FRAME_SAMPLES);
        let snap_limit = self.target_frames + (AUDIO_FRAME_SAMPLES * 24); // +120ms burst -> snap trim
        if total_frames > snap_limit {
            let keep_samples = self.target_frames * 2;
            if self.pcm_queue.len() > keep_samples {
                let drop_count = (self.pcm_queue.len() - keep_samples) & !1;
                self.pcm_queue.drain(..drop_count);
            }
        }

        let gentle_trim = total_frames > self.target_frames + (AUDIO_FRAME_SAMPLES * 6); // +30ms drift

        let mut written = 0usize;
        while written + 1 < want_samples {
            if self.pcm_queue.len() < 2 {
                // Re-try draining in case a gap just crossed threshold.
                self.drain_packets_into_pcm(want_samples - written);
                if self.pcm_queue.len() < 2 {
                    // Clean fade-out on last written samples to prevent clicks when entering silence/underrun.
                    let fade_frames = (written / 2).min(48);
                    for i in 0..fade_frames {
                        let idx = written - (fade_frames - i) * 2;
                        let g = 1.0 - ((i + 1) as f32 / fade_frames as f32);
                        out_stereo_i16[idx] = (f32::from(out_stereo_i16[idx]) * g).round() as i16;
                        out_stereo_i16[idx + 1] =
                            (f32::from(out_stereo_i16[idx + 1]) * g).round() as i16;
                    }
                    self.priming = true;
                    // Only count as underrun if host wasn't already silent (peak > 4).
                    let was_silent = self
                        .last_good_frame
                        .iter()
                        .all(|&s| s.saturating_abs() <= 4);
                    if !was_silent {
                        self.stats.underruns += 1;
                    } else {
                        // Silence pause ended cleanly -> allow resync on next audio burst.
                        self.next_play_seq = None;
                    }
                    break;
                }
            }
            let l = self.pcm_queue.pop_front().unwrap();
            let r = self.pcm_queue.pop_front().unwrap();
            out_stereo_i16[written] = l;
            out_stereo_i16[written + 1] = r;
            written += 2;

            if gentle_trim && self.pcm_queue.len() >= 4 {
                self.drift_counter = self.drift_counter.wrapping_add(1);
                if self.drift_counter % 32 == 0 {
                    // Drop 1 stereo frame (~3% inaudible speedup) to bleed off clock drift.
                    let _ = self.pcm_queue.pop_front();
                    let _ = self.pcm_queue.pop_front();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_sine_stereo(frames: usize, freq_hz: f64, amp: f64) -> Vec<i16> {
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f64 / AUDIO_SAMPLE_RATE as f64;
            let l = (2.0 * std::f64::consts::PI * freq_hz * t).sin() * amp;
            let r = (2.0 * std::f64::consts::PI * (freq_hz * 1.25) * t).sin() * amp;
            out.push(l.round() as i16);
            out.push(r.round() as i16);
        }
        out
    }

    #[test]
    fn adpcm_roundtrip_preserves_waveform_with_high_snr() {
        let src = make_sine_stereo(AUDIO_FRAME_SAMPLES, 440.0, 20_000.0);
        let mut frame = [0i16; AUDIO_FRAME_I16_COUNT];
        frame.copy_from_slice(&src);

        let mut li = 0;
        let mut ri = 0;
        let enc = encode_adpcm_frame(&frame, &mut li, &mut ri);
        assert_eq!(enc.len(), AUDIO_ADPCM_PACKET_BYTES);

        let dec = decode_adpcm_frame(&enc).expect("adpcm decode");
        assert_eq!(dec.len(), AUDIO_FRAME_I16_COUNT);
        assert_eq!(dec[0], frame[0]);
        assert_eq!(dec[1], frame[1]);

        let signal_pow: f64 = frame.iter().map(|&s| (s as f64).powi(2)).sum();
        let noise_pow: f64 = frame
            .iter()
            .zip(dec.iter())
            .map(|(&a, &b)| ((a as f64) - (b as f64)).powi(2))
            .sum();
        let snr_db = 10.0 * (signal_pow / noise_pow.max(1.0)).log10();
        assert!(snr_db > 30.0, "IMA-ADPCM SNR too low: {snr_db:.1} dB");
    }

    #[test]
    fn xor_fec_recovers_dropped_audio_packet_losslessly() {
        let sid = 0xCAFE_BABE_1234_5678;
        let mut tx = AudioPacketizer::new(sid, AudioCodec::Pcm16, true);
        tx.set_silence_suppression(false);
        let mut rx = AudioJitterBuffer::new(sid);

        // Generate 8 packets (40 ms = 2 FEC groups).
        let src = make_sine_stereo(AUDIO_FRAME_SAMPLES * 8, 660.0, 18_000.0);
        let mut pkts = Vec::new();
        tx.push_stereo_i16(&src, &mut pkts);
        // 8 data packets + 2 XOR parity packets = 10 packets!
        assert_eq!(pkts.len(), 10);

        // Drop data packet #1 (index 1 in group 0) and data packet #6 (index 2 in group 1)!
        for (idx, p) in pkts.iter().enumerate() {
            if idx == 1 || idx == 7 {
                // Note: pkts layout: [d0, d1, d2, d3, p0, d4, d5, d6, d7, p1] -> idx 1 = d1, idx 7 = d6
                continue;
            }
            assert!(rx.push_packet(p));
        }

        assert_eq!(rx.stats.fec_recovered, 2);
        assert_eq!(rx.stats.packets_lost, 0);

        let mut out = vec![0i16; src.len()];
        rx.pull_frames(&mut out);
        assert_eq!(out, src, "FEC-recovered PCM must be bit-exact!");
    }

    #[test]
    fn resampler_44100_to_48000_is_continuous_and_accurate() {
        let mut rs = StereoResampler::new(44_100, 48_000);
        let total_src = 4410; // 100 ms at 44.1 kHz
        let mut src = Vec::with_capacity(total_src * 2);
        for i in 0..total_src {
            let v = (2.0 * std::f64::consts::PI * 500.0 * (i as f64) / 44_100.0).sin() as f32 * 0.5;
            src.push(v);
            src.push(-v);
        }
        // Feed in small irregular chunks to verify boundary continuity.
        let mut out = Vec::new();
        for chunk in src.chunks(294) {
            rs.push_f32_to_i16(chunk, &mut out);
        }
        let out_frames = out.len() / 2;
        // 100 ms at 48 kHz = 4800 frames (±2 frames).
        assert!(
            (4798..=4802).contains(&out_frames),
            "expected ~4800 frames, got {out_frames}"
        );
        // Verify no sudden huge spikes between adjacent samples.
        for i in 1..out_frames {
            let dl = (i32::from(out[i * 2]) - i32::from(out[(i - 1) * 2])).abs();
            assert!(dl < 3000, "discontinuity detected at frame {i}: dl={dl}");
        }
    }

    #[test]
    fn silence_suppression_pauses_and_resumes_cleanly() {
        let sid = 0x9999;
        let mut tx = AudioPacketizer::new(sid, AudioCodec::ImaAdpcm, true);
        let mut rx = AudioJitterBuffer::new(sid);

        // 200 ms of pure silence -> should pause after trailing tail (~12-16 packets).
        let silence = vec![0i16; AUDIO_FRAME_I16_COUNT * 40];
        let mut pkts = Vec::new();
        tx.push_stereo_i16(&silence, &mut pkts);
        assert!(
            pkts.len() <= 20,
            "silence suppression should pause TX, sent {}",
            pkts.len()
        );

        // Drain receiver into idle/priming.
        for p in &pkts {
            rx.push_packet(p);
        }
        let mut sink = vec![0i16; AUDIO_FRAME_I16_COUNT * 20];
        rx.pull_frames(&mut sink);
        assert!(rx.is_priming());

        // Resume with 40 ms of loud tone -> receiver should immediately lock & play cleanly!
        let tone = make_sine_stereo(AUDIO_FRAME_SAMPLES * 8, 880.0, 15_000.0);
        let mut pkts2 = Vec::new();
        tx.push_stereo_i16(&tone, &mut pkts2);
        assert_eq!(pkts2.len(), 10);
        for p in &pkts2 {
            rx.push_packet(p);
        }
        let mut out = vec![0i16; AUDIO_FRAME_I16_COUNT * 6];
        rx.pull_frames(&mut out);
        let peak = out.iter().map(|&s| s.saturating_abs()).max().unwrap_or(0);
        assert!(peak > 10_000, "resumed audio should play loudly, peak={peak}");
        assert_eq!(rx.stats.packets_lost, 0);
    }

    #[test]
    fn large_forward_sequence_jump_resyncs_without_unbounded_plc_or_oom() {
        let sid = 0x5555;
        let mut rx = AudioJitterBuffer::new(sid);
        let tone = make_sine_stereo(AUDIO_FRAME_SAMPLES, 440.0, 12_000.0);
        let mut frame = [0i16; AUDIO_FRAME_I16_COUNT];
        frame.copy_from_slice(&tone);
        let payload = encode_pcm16_frame(&frame);

        let make_pkt = |seq: u32| {
            let hdr = AudioPacketHeader {
                session_id: sid,
                seq,
                sample_rate: AUDIO_SAMPLE_RATE as u16,
                channels: AUDIO_CHANNELS,
                codec: AudioCodec::Pcm16,
                flags: 0,
                group_size: 0,
                payload_len: payload.len() as u16,
            };
            let mut pkt = vec![0u8; AUDIO_HEADER_LEN + payload.len()];
            hdr.write_to(&mut pkt);
            pkt[AUDIO_HEADER_LEN..].copy_from_slice(&payload);
            pkt
        };

        // Prime and exit priming cleanly with 6 packets [0..6).
        for s in 0..6u32 {
            assert!(rx.push_packet(&make_pkt(s)));
        }
        let mut out = vec![0i16; AUDIO_FRAME_I16_COUNT * 2];
        rx.pull_frames(&mut out);
        assert!(!rx.is_priming());

        // Suddenly jump by 500,000 packets during active playout -> must resync, NOT allocate GBs!
        for s in 500_000..500_008u32 {
            assert!(rx.push_packet(&make_pkt(s)));
        }
        rx.pull_frames(&mut out);
        assert!(rx.buffered_ms() < 100, "buffer exploded: {}ms", rx.buffered_ms());
        assert_eq!(rx.stats.packets_lost, 0);
    }

    #[test]
    fn sequence_wraparound_at_u32_max_plays_in_order_and_evicts_oldest() {
        let sid = 0x7777;
        let mut rx = AudioJitterBuffer::new(sid);
        let tone = make_sine_stereo(AUDIO_FRAME_SAMPLES, 520.0, 10_000.0);
        let mut frame = [0i16; AUDIO_FRAME_I16_COUNT];
        frame.copy_from_slice(&tone);
        let payload = encode_pcm16_frame(&frame);

        let make_pkt = |seq: u32| {
            let hdr = AudioPacketHeader {
                session_id: sid,
                seq,
                sample_rate: AUDIO_SAMPLE_RATE as u16,
                channels: AUDIO_CHANNELS,
                codec: AudioCodec::Pcm16,
                flags: 0,
                group_size: 0,
                payload_len: payload.len() as u16,
            };
            let mut pkt = vec![0u8; AUDIO_HEADER_LEN + payload.len()];
            hdr.write_to(&mut pkt);
            pkt[AUDIO_HEADER_LEN..].copy_from_slice(&payload);
            pkt
        };

        // Feed 60 packets spanning u32::MAX -> 0 wrap boundary so eviction (>48) triggers across wrap!
        let start = u32::MAX - 20;
        for i in 0..60u32 {
            assert!(rx.push_packet(&make_pkt(start.wrapping_add(i))));
        }
        assert!(rx.packets.len() <= 48);
        // Newest packet (start + 59 = 38) must survive eviction across wrap!
        assert!(rx.packets.contains_key(&start.wrapping_add(59)));
        let mut out = vec![0i16; AUDIO_FRAME_I16_COUNT * 6];
        rx.pull_frames(&mut out);
        let peak = out.iter().map(|&s| s.saturating_abs()).max().unwrap_or(0);
        assert!(peak > 5_000);
    }
}
