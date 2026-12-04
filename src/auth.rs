//! Zero-dependency cryptographic authentication for Computer Mirror v2.0.
//!
//! Implements standard FIPS 180-4 SHA-256, RFC 2104 HMAC-SHA256, constant-time
//! comparison, and replay-protected `HelloReq` pre-shared key (PSK) proofs.
//!
//! Design goals:
//! - Zero external crypto crates (minimal supply-chain footprint, clean dual-license).
//! - Authenticates the entire 20-byte `HelloReq` header (including `client_video_port`,
//!   requested codec/resolution/FPS/bitrate) together with a Unix timestamp and 128-bit
//!   random salt, preventing parameter tampering and replay attacks.

use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Maximum permitted wall-clock skew between viewer and host for PSK handshakes.
pub const HELLO_AUTH_MAX_SKEW_SECS: u64 = 120;

/// Wire size of a `HelloAuthProof` appended to `HelloReq`:
/// `[timestamp_secs: u64 BE][salt: 16B][hmac_tag: 16B]` = 40 bytes.
pub const HELLO_AUTH_TRAILER_LEN: usize = 40;

const HELLO_AUTH_DOMAIN: &[u8] = b"ComputerMirror-v2-HelloAuth\0";
/// Must strictly exceed `2 * HELLO_AUTH_MAX_SKEW_SECS` so a +120s-skewed proof accepted at T
/// remains cached until after it expires at T + 240s.
const REPLAY_WINDOW: Duration = Duration::from_secs(HELLO_AUTH_MAX_SKEW_SECS * 2 + 30);
const REPLAY_CAPACITY: usize = 4096;

const SHA256_IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Streaming FIPS 180-4 SHA-256 hasher.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: SHA256_IV,
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self
            .total_bits
            .wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let block = self.buf;
            compress(&mut self.state, &block);
            self.buf_len = 0;
            data = &data[need..];
        }
        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64].try_into().unwrap();
            compress(&mut self.state, block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        compress(&mut self.state, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

/// Computes RFC 2104 HMAC-SHA256 over `data` using `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let digest = sha256(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(&inner_digest);
    outer.finalize()
}

/// Constant-time equality comparison for authentication tags and nonces.
/// Uses `std::hint::black_box` to inhibit compiler short-circuit optimizations under LTO.
#[inline(never)]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

/// Current Unix timestamp in seconds.
pub fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Replay-protected HMAC-SHA256 authentication trailer attached to `HelloReq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelloAuthProof {
    pub timestamp_secs: u64,
    pub salt: [u8; 16],
    pub tag: [u8; 16],
}

impl HelloAuthProof {
    pub fn write_to(&self, dst: &mut Vec<u8>) {
        dst.extend_from_slice(&self.timestamp_secs.to_be_bytes());
        dst.extend_from_slice(&self.salt);
        dst.extend_from_slice(&self.tag);
    }

    pub fn parse(src: &[u8]) -> Option<Self> {
        if src.len() < HELLO_AUTH_TRAILER_LEN {
            return None;
        }
        Some(Self {
            timestamp_secs: u64::from_be_bytes(src[0..8].try_into().ok()?),
            salt: src[8..24].try_into().ok()?,
            tag: src[24..40].try_into().ok()?,
        })
    }
}

fn compute_hello_tag(
    psk: &str,
    hello_header_20: &[u8; 20],
    timestamp_secs: u64,
    salt: &[u8; 16],
) -> [u8; 16] {
    let mut msg = Vec::with_capacity(HELLO_AUTH_DOMAIN.len() + 20 + 8 + 16);
    msg.extend_from_slice(HELLO_AUTH_DOMAIN);
    msg.extend_from_slice(hello_header_20);
    msg.extend_from_slice(&timestamp_secs.to_be_bytes());
    msg.extend_from_slice(salt);
    let mac = hmac_sha256(psk.as_bytes(), &msg);
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&mac[..16]);
    tag
}

/// Generates a fresh PSK proof for a 20-byte `HelloReq` header.
pub fn sign_hello(
    psk: &str,
    hello_header_20: &[u8; 20],
    now_unix_secs: u64,
) -> io::Result<HelloAuthProof> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|_| io::Error::other("CSPRNG failed"))?;
    let tag = compute_hello_tag(psk, hello_header_20, now_unix_secs, &salt);
    Ok(HelloAuthProof {
        timestamp_secs: now_unix_secs,
        salt,
        tag,
    })
}

/// Verifies a PSK proof against the 20-byte `HelloReq` header and host wall clock.
pub fn verify_hello(
    psk: &str,
    hello_header_20: &[u8; 20],
    proof: &HelloAuthProof,
    now_unix_secs: u64,
) -> bool {
    if psk.is_empty() {
        return true;
    }
    if now_unix_secs == 0 || proof.timestamp_secs == 0 {
        return false;
    }
    if now_unix_secs.abs_diff(proof.timestamp_secs) > HELLO_AUTH_MAX_SKEW_SECS {
        return false;
    }
    let expected = compute_hello_tag(psk, hello_header_20, proof.timestamp_secs, &proof.salt);
    ct_eq(&expected, &proof.tag)
}

/// Bounded fail-closed in-memory replay cache rejecting duplicate `HelloAuthProof` salts
/// throughout the full ±`HELLO_AUTH_MAX_SKEW_SECS` (240s+30s) validity window.
pub struct ReplayGuard {
    seen: VecDeque<([u8; 16], Instant)>,
    capacity: usize,
}

impl Default for ReplayGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayGuard {
    pub fn new() -> Self {
        Self::with_capacity(REPLAY_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            seen: VecDeque::with_capacity(cap.min(256)),
            capacity: cap,
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&(_, ts)) = self.seen.front() {
            if now.saturating_duration_since(ts) > REPLAY_WINDOW {
                self.seen.pop_front();
            } else {
                break;
            }
        }
    }

    /// Returns `true` if `salt` has NOT been seen recently and records it.
    /// Fails closed (`false`) on replay OR if the cache is saturated with unexpired entries.
    pub fn check_and_record(&mut self, salt: [u8; 16]) -> bool {
        self.check_and_record_at(salt, Instant::now())
    }

    pub fn check_and_record_at(&mut self, salt: [u8; 16], now: Instant) -> bool {
        self.prune(now);
        if self.seen.iter().any(|(s, _)| ct_eq(s, &salt)) {
            return false;
        }
        if self.seen.len() >= self.capacity {
            // Fail closed: never evict unexpired salts!
            return false;
        }
        self.seen.push_back((salt, now));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    #[test]
    fn sha256_nist_fips_180_4_and_padding_boundary_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56 bytes -> triggers second padding block
        let msg56 = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(
            hex(&sha256(msg56)),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Streaming multi-chunk update must equal single-shot across 55/63/64-byte boundaries
        for len in [55usize, 56, 63, 64, 65, 128, 129] {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let one_shot = sha256(&data);
            let mut st = Sha256::new();
            for chunk in data.chunks(7) {
                st.update(chunk);
            }
            assert_eq!(st.finalize(), one_shot, "mismatch at len={len}");
        }
    }

    #[test]
    fn hmac_sha256_rfc4231_vectors() {
        // Test Case 1
        let key1 = [0x0bu8; 20];
        assert_eq!(
            hex(&hmac_sha256(&key1, b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // Test Case 2
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Exact 64-byte block key (must NOT pre-hash) vs 65-byte key (must pre-hash)
        let key64 = [0x42u8; 64];
        let mac64 = hmac_sha256(&key64, b"exact-block");
        let key65 = [0x42u8; 65];
        let mac65 = hmac_sha256(&key65, b"exact-block");
        assert_ne!(mac64, mac65);
        // Test Case 6 (key > 64 bytes -> hashed key path)
        let key6 = [0xaau8; 131];
        assert_eq!(
            hex(&hmac_sha256(
                &key6,
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn hello_psk_sign_verify_and_full_window_replay_protection() {
        let mut header = *b"CMC2\x10\x02\x02\x14\x07\x80\x04\xb0\x00\x3c\x00\x00\x4e\x20\xbf\x10";
        let now = 1_750_000_000u64;
        let proof = sign_hello("my-secret-passphrase", &header, now).unwrap();

        assert!(verify_hello("my-secret-passphrase", &header, &proof, now));
        assert!(verify_hello("my-secret-passphrase", &header, &proof, now + 120));
        assert!(verify_hello("my-secret-passphrase", &header, &proof, now - 120));
        // Zero timestamps must be rejected
        assert!(!verify_hello("my-secret-passphrase", &header, &proof, 0));
        let zero_ts = sign_hello("my-secret-passphrase", &header, 0).unwrap();
        assert!(!verify_hello("my-secret-passphrase", &header, &zero_ts, now));

        // Wrong PSK & skew > 120s rejected
        assert!(!verify_hello("wrong-passphrase", &header, &proof, now));
        assert!(!verify_hello("my-secret-passphrase", &header, &proof, now + 121));
        assert!(!verify_hello("my-secret-passphrase", &header, &proof, now - 121));

        // Header tampering rejected
        header[19] ^= 0x01;
        assert!(!verify_hello("my-secret-passphrase", &header, &proof, now));

        // Regression test: +120s skewed proof accepted at T must STILL be rejected at T + 240s!
        let mut guard = ReplayGuard::with_capacity(2);
        let t0 = Instant::now();
        assert!(guard.check_and_record_at(proof.salt, t0));
        assert!(!guard.check_and_record_at(proof.salt, t0 + Duration::from_secs(151)));
        assert!(!guard.check_and_record_at(proof.salt, t0 + Duration::from_secs(240)));

        // Fail-closed when saturated with unexpired entries (no premature eviction!)
        let salt2 = [2u8; 16];
        let salt3 = [3u8; 16];
        assert!(guard.check_and_record_at(salt2, t0 + Duration::from_secs(1)));
        assert!(!guard.check_and_record_at(salt3, t0 + Duration::from_secs(2)));
        // Original salt MUST still be blocked (was not evicted)
        assert!(!guard.check_and_record_at(proof.salt, t0 + Duration::from_secs(3)));
        // After full replay window (>270s) elapses, cache prunes and accepts new salts again
        assert!(guard.check_and_record_at(salt3, t0 + Duration::from_secs(275)));
    }
}
