//! Computer Mirror v2.0 binary wire protocol.
//!
//! Separated into two UDP channels to eliminate Head-of-Line blocking:
//! - Video channel (default UDP 48760): MTU-safe (<=1220B) FEC-protected video shards.
//! - Control channel (default UDP 48761): low-latency handshake, ping/pong, non-blocking
//!   mouse & scancode keyboard input, cursor shapes, PLI/IDR, bitrate feedback, clipboard.

pub const PROTOCOL_VERSION: u8 = 2;
pub const VIDEO_MAGIC: [u8; 4] = *b"CMV2";
pub const VIDEO_BIND_MAGIC: [u8; 4] = *b"CMVB";
pub const VIDEO_BIND_LEN: usize = 28;
pub const AUDIO_MAGIC: [u8; 4] = *b"CMA2";
pub const CTRL_MAGIC: [u8; 4] = *b"CMC2";

/// Maximum total UDP payload bytes (fits inside Tailscale WireGuard 1280B MTU with 0 fragmentation).
pub const MAX_UDP_PACKET: usize = 1220;
/// Size of the fixed video shard header in bytes.
pub const VIDEO_HEADER_LEN: usize = 40;
/// Size of the fixed audio packet header in bytes.
pub const AUDIO_HEADER_LEN: usize = 24;
/// Maximum raw shard payload carried per video datagram.
pub const MAX_SHARD_PAYLOAD: usize = MAX_UDP_PACKET - VIDEO_HEADER_LEN; // 1180 bytes
/// Maximum raw payload carried per audio datagram.
pub const MAX_AUDIO_PAYLOAD: usize = MAX_UDP_PACKET - AUDIO_HEADER_LEN; // 1196 bytes
/// Maximum data shards per FEC block (keeps GF(256) matrix inversion <0.3ms).
pub const MAX_DATA_SHARDS_PER_BLOCK: usize = 96;
/// Maximum parity shards per FEC block.
pub const MAX_PARITY_SHARDS_PER_BLOCK: usize = 48;

/// Clipboard payload limit (4 MiB — supports large text & PNG screenshots).
pub const CLIPBOARD_MAX_BYTES: usize = 4 * 1024 * 1024;
pub const CLIPBOARD_CHUNK_SIZE: usize = 1024;

/// Bit flags carried by `CtrlOp::HostPolicy` (`[flags: u8]`).
pub const HOST_POLICY_PRIVACY_CURTAIN: u8 = 1 << 0;
pub const HOST_POLICY_LOCK_ON_DISCONNECT: u8 = 1 << 1;
pub const HOST_POLICY_AUDIO_ENABLED: u8 = 1 << 2;

/// Bit flags carried in `AudioPacketHeader::flags`.
pub const AUDIO_FLAG_FEC_PARITY: u8 = 1 << 0;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    Pcm16 = 1,
    ImaAdpcm = 2,
}

impl AudioCodec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Pcm16),
            2 => Some(Self::ImaAdpcm),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Pcm16 => "PCM16",
            Self::ImaAdpcm => "ADPCM",
        }
    }
}

/// Header for every audio UDP packet multiplexed on the Video UDP port (`48760`) with `CMA2` magic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacketHeader {
    pub session_id: u64,
    pub seq: u32,
    pub sample_rate: u16,
    pub channels: u8,
    pub codec: AudioCodec,
    pub flags: u8,
    pub group_size: u8,
    pub payload_len: u16,
}

impl AudioPacketHeader {
    pub fn write_to(&self, dst: &mut [u8]) {
        debug_assert!(dst.len() >= AUDIO_HEADER_LEN);
        dst[0..4].copy_from_slice(&AUDIO_MAGIC);
        dst[4..12].copy_from_slice(&self.session_id.to_be_bytes());
        dst[12..16].copy_from_slice(&self.seq.to_be_bytes());
        dst[16..18].copy_from_slice(&self.sample_rate.to_be_bytes());
        dst[18] = self.channels;
        dst[19] = self.codec as u8;
        dst[20] = self.flags;
        dst[21] = self.group_size;
        dst[22..24].copy_from_slice(&self.payload_len.to_be_bytes());
    }

    pub fn parse(src: &[u8]) -> Option<Self> {
        if src.len() < AUDIO_HEADER_LEN || src[0..4] != AUDIO_MAGIC {
            return None;
        }
        let codec = AudioCodec::from_u8(src[19])?;
        let payload_len = u16::from_be_bytes([src[22], src[23]]);
        if usize::from(payload_len) > MAX_AUDIO_PAYLOAD
            || src.len() < AUDIO_HEADER_LEN + usize::from(payload_len)
        {
            return None;
        }
        Some(Self {
            session_id: u64::from_be_bytes(src[4..12].try_into().ok()?),
            seq: u32::from_be_bytes(src[12..16].try_into().ok()?),
            sample_rate: u16::from_be_bytes([src[16], src[17]]),
            channels: src[18],
            codec,
            flags: src[20],
            group_size: src[21],
            payload_len,
        })
    }

    pub fn is_parity(&self) -> bool {
        (self.flags & AUDIO_FLAG_FEC_PARITY) != 0
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

impl VideoCodec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::H264),
            2 => Some(Self::Hevc),
            3 => Some(Self::Av1),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

/// Control message opcodes on the dedicated Control UDP socket.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlOp {
    HelloReq = 0x10,
    HelloAck = 0x11,
    Ping = 0x12,
    Pong = 0x13,
    ProbeReq = 0x14,
    ProbeAck = 0x15,
    AuthRejected = 0x16,
    Mouse = 0x20,
    KeyBatch = 0x21,
    ReleaseAll = 0x22,
    InputAck = 0x23,
    CursorShape = 0x24,
    PliIdr = 0x30,
    BitrateFeedback = 0x31,
    SwitchMonitor = 0x32,
    HostPolicy = 0x33,
    ClipboardMeta = 0x40,
    ClipboardChunk = 0x41,
    ClipboardAck = 0x42,
    Disconnect = 0x50,
}

impl CtrlOp {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x10 => Some(Self::HelloReq),
            0x11 => Some(Self::HelloAck),
            0x12 => Some(Self::Ping),
            0x13 => Some(Self::Pong),
            0x14 => Some(Self::ProbeReq),
            0x15 => Some(Self::ProbeAck),
            0x16 => Some(Self::AuthRejected),
            0x20 => Some(Self::Mouse),
            0x21 => Some(Self::KeyBatch),
            0x22 => Some(Self::ReleaseAll),
            0x23 => Some(Self::InputAck),
            0x24 => Some(Self::CursorShape),
            0x30 => Some(Self::PliIdr),
            0x31 => Some(Self::BitrateFeedback),
            0x32 => Some(Self::SwitchMonitor),
            0x33 => Some(Self::HostPolicy),
            0x40 => Some(Self::ClipboardMeta),
            0x41 => Some(Self::ClipboardChunk),
            0x42 => Some(Self::ClipboardAck),
            0x50 => Some(Self::Disconnect),
            _ => None,
        }
    }
}

/// Header for every video FEC shard sent on the Video UDP socket (40 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoShardHeader {
    pub session_id: u64,
    pub frame_id: u32,
    pub capture_us: u64,
    pub encode_us: u16,
    pub codec: VideoCodec,
    pub is_keyframe: bool,
    pub block_idx: u8,
    pub block_count: u8,
    pub data_shards: u8,
    pub parity_shards: u8,
    pub shard_idx: u8,
    pub shard_len: u16,
    pub width: u16,
    pub height: u16,
}

impl VideoShardHeader {
    pub fn write_to(&self, dst: &mut [u8]) {
        debug_assert!(dst.len() >= VIDEO_HEADER_LEN);
        dst[0..4].copy_from_slice(&VIDEO_MAGIC);
        dst[4..12].copy_from_slice(&self.session_id.to_be_bytes());
        dst[12..16].copy_from_slice(&self.frame_id.to_be_bytes());
        dst[16..24].copy_from_slice(&self.capture_us.to_be_bytes());
        dst[24..26].copy_from_slice(&self.encode_us.to_be_bytes());
        let flags = (self.is_keyframe as u8) | (((self.codec as u8) & 0x07) << 1);
        dst[26] = flags;
        dst[27] = self.block_idx;
        dst[28] = self.block_count;
        dst[29] = self.data_shards;
        dst[30] = self.parity_shards;
        dst[31] = self.shard_idx;
        dst[32..34].copy_from_slice(&self.shard_len.to_be_bytes());
        dst[34..36].copy_from_slice(&self.width.to_be_bytes());
        dst[36..38].copy_from_slice(&self.height.to_be_bytes());
        dst[38..40].copy_from_slice(&0u16.to_be_bytes());
    }

    pub fn parse(src: &[u8]) -> Option<Self> {
        if src.len() < VIDEO_HEADER_LEN || src[0..4] != VIDEO_MAGIC {
            return None;
        }
        let flags = src[26];
        let codec = VideoCodec::from_u8((flags >> 1) & 0x07)?;
        let shard_len = u16::from_be_bytes([src[32], src[33]]);
        if src.len() < VIDEO_HEADER_LEN + shard_len as usize {
            return None;
        }
        Some(Self {
            session_id: u64::from_be_bytes(src[4..12].try_into().ok()?),
            frame_id: u32::from_be_bytes(src[12..16].try_into().ok()?),
            capture_us: u64::from_be_bytes(src[16..24].try_into().ok()?),
            encode_us: u16::from_be_bytes([src[24], src[25]]),
            codec,
            is_keyframe: (flags & 1) != 0,
            block_idx: src[27],
            block_count: src[28],
            data_shards: src[29],
            parity_shards: src[30],
            shard_idx: src[31],
            shard_len,
            width: u16::from_be_bytes([src[34], src[35]]),
            height: u16::from_be_bytes([src[36], src[37]]),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelloRequest {
    pub req_codec: u8, // 0 = auto, 1 = H264, 2 = HEVC, 3 = AV1
    pub req_width: u16,
    pub req_height: u16,
    pub req_fps: u16,
    pub req_bitrate_kbps: u32,
    pub client_video_port: u16,
    pub fec_percent: u8,
}

impl HelloRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(20);
        out.extend_from_slice(&CTRL_MAGIC);
        out.push(CtrlOp::HelloReq as u8);
        out.push(PROTOCOL_VERSION);
        out.push(self.req_codec);
        out.push(self.fec_percent);
        out.extend_from_slice(&self.req_width.to_be_bytes());
        out.extend_from_slice(&self.req_height.to_be_bytes());
        out.extend_from_slice(&self.req_fps.to_be_bytes());
        out.extend_from_slice(&self.req_bitrate_kbps.to_be_bytes());
        out.extend_from_slice(&self.client_video_port.to_be_bytes());
        out
    }

    /// Encodes `HelloReq` and, when `psk` is non-empty, appends a fresh 40-byte
    /// replay-protected HMAC-SHA256 `HelloAuthProof` trailer.
    pub fn encode_with_psk(&self, psk: &str) -> std::io::Result<Vec<u8>> {
        let mut out = self.encode();
        if !psk.is_empty() {
            let hdr20: [u8; 20] = out[0..20].try_into().unwrap();
            let proof =
                crate::auth::sign_hello(psk, &hdr20, crate::auth::unix_timestamp_secs())?;
            out.reserve(crate::auth::HELLO_AUTH_TRAILER_LEN);
            proof.write_to(&mut out);
        }
        Ok(out)
    }

    pub fn decode(pkt: &[u8]) -> Option<Self> {
        if pkt.len() < 20 || pkt[0..4] != CTRL_MAGIC || pkt[4] != CtrlOp::HelloReq as u8 {
            return None;
        }
        if pkt[5] != PROTOCOL_VERSION {
            return None;
        }
        Some(Self {
            req_codec: pkt[6],
            fec_percent: pkt[7],
            req_width: u16::from_be_bytes([pkt[8], pkt[9]]),
            req_height: u16::from_be_bytes([pkt[10], pkt[11]]),
            req_fps: u16::from_be_bytes([pkt[12], pkt[13]]),
            req_bitrate_kbps: u32::from_be_bytes(pkt[14..18].try_into().ok()?),
            client_video_port: u16::from_be_bytes([pkt[18], pkt[19]]),
        })
    }

    pub fn decode_with_auth(pkt: &[u8]) -> Option<(Self, Option<crate::auth::HelloAuthProof>)> {
        let req = Self::decode(pkt)?;
        let proof = if pkt.len() >= 20 + crate::auth::HELLO_AUTH_TRAILER_LEN {
            crate::auth::HelloAuthProof::parse(&pkt[20..])
        } else {
            None
        };
        Some((req, proof))
    }
}

/// Validates an incoming `HelloReq` datagram against the host's configured PSK and optional replay cache.
///
/// - When `psk` is empty, any well-formed `HelloReq` is accepted (backward-compatible).
/// - When `psk` is non-empty, a valid `HelloAuthProof` within the allowed clock skew is required.
pub fn verify_hello_request(
    pkt: &[u8],
    psk: &str,
    replay: Option<&mut crate::auth::ReplayGuard>,
) -> Result<HelloRequest, &'static str> {
    let Some((req, proof_opt)) = HelloRequest::decode_with_auth(pkt) else {
        return Err(crate::i18n::tr(
            "Invalid handshake packet.",
            "잘못된 핸드셰이크 패킷입니다.",
        ));
    };
    if psk.is_empty() {
        return Ok(req);
    }
    let Some(proof) = proof_opt else {
        return Err(crate::i18n::tr(
            "This host requires a password (PSK). Enter the password in Edit Host.",
            "이 호스트는 비밀번호(PSK) 인증이 필요합니다. 호스트 편집에서 비밀번호를 입력해 주세요.",
        ));
    };
    let hdr20: [u8; 20] = pkt[0..20].try_into().unwrap();
    if !crate::auth::verify_hello(psk, &hdr20, &proof, crate::auth::unix_timestamp_secs()) {
        return Err(crate::i18n::tr(
            "Host password (PSK) mismatch or system clock skew is too large.",
            "호스트 비밀번호(PSK)가 일치하지 않거나 시스템 시계 오차가 너무 큽니다.",
        ));
    }
    if let Some(guard) = replay {
        if !guard.check_and_record(proof.salt) {
            return Err(crate::i18n::tr(
                "Duplicate authentication request (replay) rejected.",
                "중복된 인증 요청(리플레이)이 거부되었습니다.",
            ));
        }
    }
    Ok(req)
}

/// Encodes an authenticated 28-byte `CMVB` video-channel NAT-bind / firewall pinhole packet.
/// Sent on the viewer's video UDP socket after `HelloAck` so hosts automatically discover the
/// viewer's exact NAT-translated video UDP `(ip, port)` without spoofing risk.
pub fn encode_video_bind(session_id: u64, nonce: &[u8; 16]) -> [u8; VIDEO_BIND_LEN] {
    let mut out = [0u8; VIDEO_BIND_LEN];
    out[0..4].copy_from_slice(&VIDEO_BIND_MAGIC);
    out[4..12].copy_from_slice(&session_id.to_be_bytes());
    out[12..28].copy_from_slice(nonce);
    out
}

/// Constant-time verification of an incoming `CMVB` video-channel NAT-bind packet.
pub fn verify_video_bind(pkt: &[u8], expected_session_id: u64, expected_nonce: &[u8; 16]) -> bool {
    if pkt.len() < VIDEO_BIND_LEN || pkt[0..4] != VIDEO_BIND_MAGIC {
        return false;
    }
    let Ok(sid_bytes) = pkt[4..12].try_into() else {
        return false;
    };
    let sid = u64::from_be_bytes(sid_bytes);
    sid == expected_session_id && crate::auth::ct_eq(&pkt[12..28], expected_nonce)
}

/// Encodes a `CtrlOp::AuthRejected` response carrying a UTF-8 reason message (capped at 256 bytes).
pub fn encode_auth_rejected(reason: &str) -> Vec<u8> {
    let mut bytes = reason.as_bytes();
    if bytes.len() > 256 {
        let mut end = 256;
        while end > 0 && !reason.is_char_boundary(end) {
            end -= 1;
        }
        bytes = &bytes[..end];
    }
    let mut out = Vec::with_capacity(8 + bytes.len());
    out.extend_from_slice(&CTRL_MAGIC);
    out.push(CtrlOp::AuthRejected as u8);
    out.push(PROTOCOL_VERSION);
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

/// Decodes a `CtrlOp::AuthRejected` datagram into its UTF-8 reason message.
pub fn decode_auth_rejected(pkt: &[u8]) -> Option<String> {
    if pkt.len() < 8
        || pkt[0..4] != CTRL_MAGIC
        || pkt[4] != CtrlOp::AuthRejected as u8
        || pkt[5] != PROTOCOL_VERSION
    {
        return None;
    }
    let len = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    if len > 256 || pkt.len() < 8 + len {
        return None;
    }
    Some(String::from_utf8_lossy(&pkt[8..8 + len]).into_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloAck {
    pub nonce: [u8; 16],
    pub session_id: u64,
    pub codec: VideoCodec,
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub monitor_count: u8,
    pub monitor_idx: u8,
    pub encoder_name: String,
}

impl HelloAck {
    pub fn encode(&self) -> Vec<u8> {
        let name_bytes = self.encoder_name.as_bytes();
        let name_len = name_bytes.len().min(64);
        let mut out = Vec::with_capacity(40 + name_len);
        out.extend_from_slice(&CTRL_MAGIC);
        out.push(CtrlOp::HelloAck as u8);
        out.push(PROTOCOL_VERSION);
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&self.session_id.to_be_bytes());
        out.push(self.codec as u8);
        out.push(self.monitor_count);
        out.push(self.monitor_idx);
        out.push(name_len as u8);
        out.extend_from_slice(&self.width.to_be_bytes());
        out.extend_from_slice(&self.height.to_be_bytes());
        out.extend_from_slice(&self.fps.to_be_bytes());
        out.extend_from_slice(&name_bytes[..name_len]);
        out
    }

    pub fn decode(pkt: &[u8]) -> Option<Self> {
        if pkt.len() < 40 || pkt[0..4] != CTRL_MAGIC || pkt[4] != CtrlOp::HelloAck as u8 {
            return None;
        }
        if pkt[5] != PROTOCOL_VERSION {
            return None;
        }
        let nonce: [u8; 16] = pkt[6..22].try_into().ok()?;
        let session_id = u64::from_be_bytes(pkt[22..30].try_into().ok()?);
        let codec = VideoCodec::from_u8(pkt[30])?;
        let monitor_count = pkt[31];
        let monitor_idx = pkt[32];
        let name_len = pkt[33] as usize;
        if pkt.len() < 40 + name_len {
            return None;
        }
        let width = u16::from_be_bytes([pkt[34], pkt[35]]);
        let height = u16::from_be_bytes([pkt[36], pkt[37]]);
        let fps = u16::from_be_bytes([pkt[38], pkt[39]]);
        let encoder_name = String::from_utf8_lossy(&pkt[40..40 + name_len]).into_owned();
        Some(Self {
            nonce,
            session_id,
            codec,
            width,
            height,
            fps,
            monitor_count,
            monitor_idx,
            encoder_name,
        })
    }
}

/// Mouse event packet (fixed size, non-blocking, zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MousePacket {
    pub seq: u32,
    pub x_norm: u16,
    pub y_norm: u16,
    pub dx: i16,
    pub dy: i16,
    pub buttons: u8,
    pub wheel_v: i16,
    pub wheel_h: i16,
    /// bit 0: has_abs_pos, bit 1: is_relative, bit 2: is_edge (button/wheel)
    pub flags: u8,
}

pub const MOUSE_FLAG_ABS: u8 = 1 << 0;
pub const MOUSE_FLAG_REL: u8 = 1 << 1;
pub const MOUSE_FLAG_EDGE: u8 = 1 << 2;

impl MousePacket {
    pub const WIRE_LEN: usize = 4 + 1 + 16 + 18; // 39 bytes

    pub fn encode_into(&self, nonce: &[u8; 16], dst: &mut [u8; Self::WIRE_LEN]) {
        dst[0..4].copy_from_slice(&CTRL_MAGIC);
        dst[4] = CtrlOp::Mouse as u8;
        dst[5..21].copy_from_slice(nonce);
        dst[21..25].copy_from_slice(&self.seq.to_be_bytes());
        dst[25..27].copy_from_slice(&self.x_norm.to_be_bytes());
        dst[27..29].copy_from_slice(&self.y_norm.to_be_bytes());
        dst[29..31].copy_from_slice(&self.dx.to_be_bytes());
        dst[31..33].copy_from_slice(&self.dy.to_be_bytes());
        dst[33] = self.buttons;
        dst[34..36].copy_from_slice(&self.wheel_v.to_be_bytes());
        dst[36..38].copy_from_slice(&self.wheel_h.to_be_bytes());
        dst[38] = self.flags;
    }

    pub fn decode(pkt: &[u8], expected_nonce: &[u8; 16]) -> Option<Self> {
        if pkt.len() != Self::WIRE_LEN
            || pkt[0..4] != CTRL_MAGIC
            || pkt[4] != CtrlOp::Mouse as u8
            || &pkt[5..21] != expected_nonce
        {
            return None;
        }
        Some(Self {
            seq: u32::from_be_bytes(pkt[21..25].try_into().ok()?),
            x_norm: u16::from_be_bytes([pkt[25], pkt[26]]),
            y_norm: u16::from_be_bytes([pkt[27], pkt[28]]),
            dx: i16::from_be_bytes([pkt[29], pkt[30]]),
            dy: i16::from_be_bytes([pkt[31], pkt[32]]),
            buttons: pkt[33],
            wheel_v: i16::from_be_bytes([pkt[34], pkt[35]]),
            wheel_h: i16::from_be_bytes([pkt[36], pkt[37]]),
            flags: pkt[38],
        })
    }
}

/// Physical keyboard event (5 bytes on wire) with true KeyDown/KeyUp + ScanCode + Extended bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    /// bit 0: is_down, bit 1: is_extended, bit 2: is_unicode
    pub flags: u8,
    pub scancode: u16,
    pub vk: u16,
}

pub const KEY_FLAG_DOWN: u8 = 1 << 0;
pub const KEY_FLAG_EXTENDED: u8 = 1 << 1;
pub const KEY_FLAG_UNICODE: u8 = 1 << 2;

impl KeyEvent {
    pub fn is_down(self) -> bool {
        (self.flags & KEY_FLAG_DOWN) != 0
    }
    pub fn is_extended(self) -> bool {
        (self.flags & KEY_FLAG_EXTENDED) != 0
    }
    pub fn is_unicode(self) -> bool {
        (self.flags & KEY_FLAG_UNICODE) != 0
    }
}

pub fn encode_key_batch(nonce: &[u8; 16], end_seq: u32, events: &[KeyEvent]) -> Vec<u8> {
    let count = events.len().min(32);
    let mut out = Vec::with_capacity(26 + count * 5);
    out.extend_from_slice(&CTRL_MAGIC);
    out.push(CtrlOp::KeyBatch as u8);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&end_seq.to_be_bytes());
    out.push(count as u8);
    for ev in &events[..count] {
        out.push(ev.flags);
        out.extend_from_slice(&ev.scancode.to_be_bytes());
        out.extend_from_slice(&ev.vk.to_be_bytes());
    }
    out
}

pub fn decode_key_batch(pkt: &[u8], expected_nonce: &[u8; 16]) -> Option<(u32, Vec<KeyEvent>)> {
    if pkt.len() < 26
        || pkt[0..4] != CTRL_MAGIC
        || pkt[4] != CtrlOp::KeyBatch as u8
        || &pkt[5..21] != expected_nonce
    {
        return None;
    }
    let end_seq = u32::from_be_bytes(pkt[21..25].try_into().ok()?);
    let count = pkt[25] as usize;
    if count == 0 || count > 32 || pkt.len() != 26 + count * 5 {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = 26 + i * 5;
        out.push(KeyEvent {
            flags: pkt[base],
            scancode: u16::from_be_bytes([pkt[base + 1], pkt[base + 2]]),
            vk: u16::from_be_bytes([pkt[base + 3], pkt[base + 4]]),
        });
    }
    Some((end_seq, out))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateFeedback {
    pub seq: u32,
    pub srtt_us: u32,
    pub loss_permille: u16,
    pub fec_recovered: u16,
    pub rx_fps_x10: u16,
    pub decode_us: u16,
}

impl BitrateFeedback {
    pub const WIRE_LEN: usize = 37;

    pub fn encode(&self, nonce: &[u8; 16]) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&CTRL_MAGIC);
        out[4] = CtrlOp::BitrateFeedback as u8;
        out[5..21].copy_from_slice(nonce);
        out[21..25].copy_from_slice(&self.seq.to_be_bytes());
        out[25..29].copy_from_slice(&self.srtt_us.to_be_bytes());
        out[29..31].copy_from_slice(&self.loss_permille.to_be_bytes());
        out[31..33].copy_from_slice(&self.fec_recovered.to_be_bytes());
        out[33..35].copy_from_slice(&self.rx_fps_x10.to_be_bytes());
        out[35..37].copy_from_slice(&self.decode_us.to_be_bytes());
        out
    }

    pub fn decode(pkt: &[u8], expected_nonce: &[u8; 16]) -> Option<Self> {
        if pkt.len() != Self::WIRE_LEN
            || pkt[0..4] != CTRL_MAGIC
            || pkt[4] != CtrlOp::BitrateFeedback as u8
            || &pkt[5..21] != expected_nonce
        {
            return None;
        }
        Some(Self {
            seq: u32::from_be_bytes(pkt[21..25].try_into().ok()?),
            srtt_us: u32::from_be_bytes(pkt[25..29].try_into().ok()?),
            loss_permille: u16::from_be_bytes([pkt[29], pkt[30]]),
            fec_recovered: u16::from_be_bytes([pkt[31], pkt[32]]),
            rx_fps_x10: u16::from_be_bytes([pkt[33], pkt[34]]),
            decode_us: u16::from_be_bytes([pkt[35], pkt[36]]),
        })
    }
}

pub fn encode_simple_ctrl(op: CtrlOp, nonce: &[u8; 16], extra: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(21 + extra.len());
    out.extend_from_slice(&CTRL_MAGIC);
    out.push(op as u8);
    out.extend_from_slice(nonce);
    out.extend_from_slice(extra);
    out
}

pub fn parse_ctrl_header(pkt: &[u8]) -> Option<(CtrlOp, &[u8])> {
    if pkt.len() < 5 || pkt[0..4] != CTRL_MAGIC {
        return None;
    }
    let op = CtrlOp::from_u8(pkt[4])?;
    Some((op, &pkt[5..]))
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardFormat {
    Utf8Text = 1,
    DibImage = 2,
}

impl ClipboardFormat {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Utf8Text),
            2 => Some(Self::DibImage),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardMeta {
    pub transfer_id: u32,
    pub format: ClipboardFormat,
    pub total_len: u32,
    pub hash64: u64,
}

impl ClipboardMeta {
    pub fn encode(&self, nonce: &[u8; 16]) -> Vec<u8> {
        let mut extra = Vec::with_capacity(17);
        extra.extend_from_slice(&self.transfer_id.to_be_bytes());
        extra.push(self.format as u8);
        extra.extend_from_slice(&self.total_len.to_be_bytes());
        extra.extend_from_slice(&self.hash64.to_be_bytes());
        encode_simple_ctrl(CtrlOp::ClipboardMeta, nonce, &extra)
    }

    pub fn decode(body: &[u8], expected_nonce: &[u8; 16]) -> Option<Self> {
        if body.len() != 33 || &body[0..16] != expected_nonce {
            return None;
        }
        let format = ClipboardFormat::from_u8(body[20])?;
        Some(Self {
            transfer_id: u32::from_be_bytes(body[16..20].try_into().ok()?),
            format,
            total_len: u32::from_be_bytes(body[21..25].try_into().ok()?),
            hash64: u64::from_be_bytes(body[25..33].try_into().ok()?),
        })
    }
}

pub fn fnv1a_64(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf29ce484222325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

/// Stateful reassembler for `CtrlOp::ClipboardMeta` + `CtrlOp::ClipboardChunk` transfers.
#[derive(Default)]
pub struct ClipboardReassembler {
    in_flight: Option<(ClipboardMeta, Vec<Option<Vec<u8>>>, usize)>,
    last_completed: Option<(u32, u64)>,
}

impl ClipboardReassembler {
    pub fn new() -> Self {
        Self {
            in_flight: None,
            last_completed: None,
        }
    }

    /// Starts (or replaces) an incoming clipboard transfer on a valid `ClipboardMeta`.
    /// Returns `true` if the packet carried a valid nonce and metadata.
    pub fn on_meta(&mut self, body: &[u8], expected_nonce: &[u8; 16]) -> bool {
        let Some(meta) = ClipboardMeta::decode(body, expected_nonce) else {
            return false;
        };
        if meta.total_len == 0 || (meta.total_len as usize) > CLIPBOARD_MAX_BYTES {
            self.in_flight = None;
            return true;
        }
        // Ignore late duplicate Meta for a transfer that already completed.
        if self.last_completed == Some((meta.transfer_id, meta.hash64)) {
            return true;
        }
        // Ignore duplicate retransmitted ClipboardMeta for the same in-flight transfer_id
        // so already-received chunks are not discarded when the sender sends Meta twice!
        if let Some((cur, _, _)) = &self.in_flight {
            if cur.transfer_id == meta.transfer_id
                && cur.format == meta.format
                && cur.total_len == meta.total_len
                && cur.hash64 == meta.hash64
            {
                return true;
            }
        }
        let chunks = ((meta.total_len as usize) + CLIPBOARD_CHUNK_SIZE - 1) / CLIPBOARD_CHUNK_SIZE;
        self.in_flight = Some((meta, vec![None; chunks], 0));
        true
    }

    /// Processes a `ClipboardChunk` body.
    /// Returns `(valid_nonce, Some((format, payload)))` when all chunks arrive and FNV-1a matches.
    pub fn on_chunk(
        &mut self,
        body: &[u8],
        expected_nonce: &[u8; 16],
    ) -> (bool, Option<(ClipboardFormat, Vec<u8>)>) {
        if body.len() <= 24 || &body[0..16] != expected_nonce {
            return (false, None);
        }
        let tid = u32::from_be_bytes(body[16..20].try_into().unwrap());
        let idx = u32::from_be_bytes(body[20..24].try_into().unwrap()) as usize;
        let chunk_bytes = &body[24..];
        let completed = if let Some((meta, ref mut slots, ref mut filled)) = self.in_flight {
            let expected_len = if idx + 1 < slots.len() {
                CLIPBOARD_CHUNK_SIZE
            } else {
                let rem = (meta.total_len as usize) % CLIPBOARD_CHUNK_SIZE;
                if rem == 0 {
                    CLIPBOARD_CHUNK_SIZE
                } else {
                    rem
                }
            };
            if meta.transfer_id == tid
                && idx < slots.len()
                && slots[idx].is_none()
                && chunk_bytes.len() == expected_len
            {
                slots[idx] = Some(chunk_bytes.to_vec());
                *filled += 1;
                if *filled == slots.len() {
                    let mut full = Vec::with_capacity(meta.total_len as usize);
                    for s in slots.iter() {
                        if let Some(b) = s {
                            full.extend_from_slice(b);
                        }
                    }
                    full.truncate(meta.total_len as usize);
                    let valid = fnv1a_64(&full) == meta.hash64;
                    Some((
                        meta.transfer_id,
                        meta.hash64,
                        if valid { Some((meta.format, full)) } else { None },
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some((tid, hash64, result)) = completed {
            self.in_flight = None;
            if result.is_some() {
                self.last_completed = Some((tid, hash64));
            }
            return (true, result);
        }
        (true, None)
    }
}

/// Encodes a clipboard payload into wire packets (`ClipboardMeta` + chunked `ClipboardChunk`s).
/// Set `duplicate_meta = false` when sending from Host -> legacy Viewers that reset in-flight
/// state on duplicate `ClipboardMeta` packets.
pub fn encode_clipboard_packets(
    nonce: &[u8; 16],
    transfer_id: u32,
    format: ClipboardFormat,
    data: &[u8],
    duplicate_meta: bool,
) -> Vec<Vec<u8>> {
    if data.is_empty() || data.len() > CLIPBOARD_MAX_BYTES {
        return Vec::new();
    }
    let meta = ClipboardMeta {
        transfer_id,
        format,
        total_len: data.len() as u32,
        hash64: fnv1a_64(data),
    };
    let meta_pkt = meta.encode(nonce);
    let chunk_count = (data.len() + CLIPBOARD_CHUNK_SIZE - 1) / CLIPBOARD_CHUNK_SIZE;
    let meta_copies = if duplicate_meta { 2 } else { 1 };
    let mut out = Vec::with_capacity(meta_copies + chunk_count);
    out.push(meta_pkt.clone());
    if duplicate_meta {
        out.push(meta_pkt);
    }
    for (idx, chunk) in data.chunks(CLIPBOARD_CHUNK_SIZE).enumerate() {
        let mut extra = Vec::with_capacity(8 + chunk.len());
        extra.extend_from_slice(&transfer_id.to_be_bytes());
        extra.extend_from_slice(&(idx as u32).to_be_bytes());
        extra.extend_from_slice(chunk);
        out.push(encode_simple_ctrl(CtrlOp::ClipboardChunk, nonce, &extra));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_video_header_and_ctrl_packets() {
        let h = VideoShardHeader {
            session_id: 0x0102_0304_0506_0708,
            frame_id: 42,
            capture_us: 1_234_567_890,
            encode_us: 3100,
            codec: VideoCodec::Hevc,
            is_keyframe: true,
            block_idx: 1,
            block_count: 2,
            data_shards: 40,
            parity_shards: 8,
            shard_idx: 47,
            shard_len: 100,
            width: 1920,
            height: 1200,
        };
        let mut buf = vec![0u8; VIDEO_HEADER_LEN + 100];
        h.write_to(&mut buf);
        assert_eq!(VideoShardHeader::parse(&buf), Some(h));

        let req = HelloRequest {
            req_codec: 2,
            req_width: 1920,
            req_height: 1200,
            req_fps: 60,
            req_bitrate_kbps: 20_000,
            client_video_port: 55123,
            fec_percent: 20,
        };
        assert_eq!(HelloRequest::decode(&req.encode()), Some(req));

        let nonce = [7u8; 16];
        let ack = HelloAck {
            nonce,
            session_id: 999,
            codec: VideoCodec::Hevc,
            width: 1920,
            height: 1200,
            fps: 60,
            monitor_count: 2,
            monitor_idx: 0,
            encoder_name: "NVIDIA HEVC Encoder MFT".into(),
        };
        assert_eq!(HelloAck::decode(&ack.encode()), Some(ack));

        let mp = MousePacket {
            seq: 10,
            x_norm: 32768,
            y_norm: 16384,
            dx: -4,
            dy: 9,
            buttons: 1,
            wheel_v: 120,
            wheel_h: -60,
            flags: MOUSE_FLAG_ABS | MOUSE_FLAG_EDGE,
        };
        let mut mbuf = [0u8; MousePacket::WIRE_LEN];
        mp.encode_into(&nonce, &mut mbuf);
        assert_eq!(MousePacket::decode(&mbuf, &nonce), Some(mp));

        let events = [
            KeyEvent {
                flags: KEY_FLAG_DOWN,
                scancode: 0x1E,
                vk: 0x41,
            },
            KeyEvent {
                flags: KEY_FLAG_EXTENDED,
                scancode: 0x48,
                vk: 0x26,
            },
        ];
        let kb = encode_key_batch(&nonce, 55, &events);
        assert_eq!(decode_key_batch(&kb, &nonce), Some((55, events.to_vec())));

        let ah = AudioPacketHeader {
            session_id: 0x1122_3344_5566_7788,
            seq: 123,
            sample_rate: 48_000,
            channels: 2,
            codec: AudioCodec::Pcm16,
            flags: AUDIO_FLAG_FEC_PARITY,
            group_size: 4,
            payload_len: 960,
        };
        let mut abuf = vec![0u8; AUDIO_HEADER_LEN + 960];
        ah.write_to(&mut abuf);
        assert_eq!(AudioPacketHeader::parse(&abuf), Some(ah));

        // PSK-authenticated HelloReq + ReplayGuard + AuthRejected roundtrip
        let signed = req.encode_with_psk("top-secret-psk").unwrap();
        assert_eq!(signed.len(), 20 + crate::auth::HELLO_AUTH_TRAILER_LEN);
        let mut guard = crate::auth::ReplayGuard::new();
        assert_eq!(
            verify_hello_request(&signed, "top-secret-psk", Some(&mut guard)),
            Ok(req)
        );
        // Replay of exact same packet rejected
        assert!(verify_hello_request(&signed, "top-secret-psk", Some(&mut guard)).is_err());
        // Wrong PSK rejected
        assert!(verify_hello_request(&signed, "wrong-psk", None).is_err());
        // Unsigned HelloReq rejected when host requires PSK, accepted when PSK is empty
        let unsigned = req.encode();
        assert!(verify_hello_request(&unsigned, "top-secret-psk", None).is_err());
        assert_eq!(verify_hello_request(&unsigned, "", None), Ok(req));

        let rej = encode_auth_rejected("비밀번호가 일치하지 않습니다");
        assert_eq!(
            decode_auth_rejected(&rej).as_deref(),
            Some("비밀번호가 일치하지 않습니다")
        );

        let vb = encode_video_bind(999, &nonce);
        assert!(verify_video_bind(&vb, 999, &nonce));
        assert!(!verify_video_bind(&vb, 1000, &nonce));
        let mut bad_nonce = nonce;
        bad_nonce[0] ^= 1;
        assert!(!verify_video_bind(&vb, 999, &bad_nonce));
    }

    #[test]
    fn clipboard_reassembler_handles_korean_multichunk_duplicate_meta_and_reordering() {
        let nonce = [0x5Au8; 16];
        // Build a >3 KiB Korean + ASCII UTF-8 payload spanning 4 chunks (splitting multi-byte chars).
        let text = "서피스 ↔ ZGX 양방향 클립보드 동기화 테스트! ".repeat(80);
        let bytes = text.as_bytes();
        assert!(bytes.len() > CLIPBOARD_CHUNK_SIZE * 3);

        let pkts = encode_clipboard_packets(&nonce, 42, ClipboardFormat::Utf8Text, bytes, true);
        assert!(pkts.len() >= 6); // 2x meta + >=4 chunks

        let mut reasm = ClipboardReassembler::new();
        // Receive first Meta, then chunk 2, then duplicate Meta (must NOT wipe chunk 2!),
        // then chunks 0, 3, duplicate 2, and finally chunk 1.
        let (op0, body0) = parse_ctrl_header(&pkts[0]).unwrap();
        assert_eq!(op0, CtrlOp::ClipboardMeta);
        assert!(reasm.on_meta(body0, &nonce));

        let (_, c2) = parse_ctrl_header(&pkts[2 + 2]).unwrap();
        assert_eq!(reasm.on_chunk(c2, &nonce), (true, None));

        // Duplicate retransmitted Meta arrives AFTER chunk 2 (UDP reordering)
        let (op1, body1) = parse_ctrl_header(&pkts[1]).unwrap();
        assert_eq!(op1, CtrlOp::ClipboardMeta);
        assert!(reasm.on_meta(body1, &nonce));

        let (_, c0) = parse_ctrl_header(&pkts[2]).unwrap();
        assert_eq!(reasm.on_chunk(c0, &nonce), (true, None));

        for p in &pkts[2 + 3..] {
            let (_, body) = parse_ctrl_header(p).unwrap();
            let (ok, out) = reasm.on_chunk(body, &nonce);
            assert!(ok);
            assert!(out.is_none());
        }
        // Duplicate chunk 2 ignored
        assert_eq!(reasm.on_chunk(c2, &nonce), (true, None));
        // Final missing chunk 1 completes transfer
        let (_, c1) = parse_ctrl_header(&pkts[2 + 1]).unwrap();
        let (ok, last_out) = reasm.on_chunk(c1, &nonce);
        assert!(ok);

        let (fmt, assembled) = last_out.expect("reassembly must complete");
        assert_eq!(fmt, ClipboardFormat::Utf8Text);
        assert_eq!(assembled, bytes);

        // Late duplicate Meta after completion must NOT re-arm in_flight.
        assert!(reasm.on_meta(body1, &nonce));
        assert!(reasm.in_flight.is_none());
    }

    #[test]
    fn clipboard_reassembler_rejects_corrupted_payload_oversized_chunk_and_bad_nonce() {
        let nonce = [0xA5u8; 16];
        let bad_nonce = [0x01u8; 16];
        let data = b"clipboard integrity check";
        let mut pkts = encode_clipboard_packets(&nonce, 7, ClipboardFormat::Utf8Text, data, false);
        assert_eq!(pkts.len(), 2); // 1x meta + 1 chunk

        let mut reasm = ClipboardReassembler::new();
        let (_, mbody) = parse_ctrl_header(&pkts[0]).unwrap();
        assert!(!reasm.on_meta(mbody, &bad_nonce));
        assert!(reasm.on_meta(mbody, &nonce));

        // Oversized chunk must be rejected (expected len != actual len)
        let mut oversized = pkts[1].clone();
        oversized.extend_from_slice(b"EXTRA");
        let (_, obody) = parse_ctrl_header(&oversized).unwrap();
        assert_eq!(reasm.on_chunk(obody, &nonce), (true, None));

        // Corrupt last byte of chunk 0
        let last = pkts[1].len() - 1;
        pkts[1][last] ^= 0xFF;
        let (_, cbody) = parse_ctrl_header(&pkts[1]).unwrap();
        assert_eq!(reasm.on_chunk(cbody, &bad_nonce), (false, None));
        assert_eq!(reasm.on_chunk(cbody, &nonce), (true, None));
    }
}
