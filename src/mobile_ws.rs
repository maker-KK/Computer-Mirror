//! Pure-Rust HTTP/WebSocket helpers, FIPS 180-4 SHA-1, Base64, minimal JSON codec,
//! and fail-closed PIN/session auth store for `mirror-mobile`.
//!
//! Zero external crate dependencies.

use crate::auth::ct_eq;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
pub const MAX_WS_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;

// --- FIPS 180-4 SHA-1 (RFC 6455 Sec-WebSocket-Accept only) ---

pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let b = i * 4;
            *word = u32::from_be_bytes([chunk[b], chunk[b + 1], chunk[b + 2], chunk[b + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 { chunk[1] as usize } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as usize } else { 0 };
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((b1 & 0x0F) << 2) | (b2 >> 6)] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[b2 & 0x3F] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.is_empty() {
        return Some(Vec::new());
    }
    if clean.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.chunks(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk.len() > 2 && chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk.len() > 3 && chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

pub fn ws_accept_key(client_key: &str) -> String {
    let mut combined = String::with_capacity(client_key.len() + WS_GUID.len());
    combined.push_str(client_key.trim());
    combined.push_str(WS_GUID);
    base64_encode(&sha1(combined.as_bytes()))
}

// --- RFC 6455 WebSocket Frame Codec ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFrame {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close,
}

pub fn encode_ws_server_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 10);
    out.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len <= 125 {
        out.push(len as u8);
    } else if len <= 65535 {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

pub fn write_ws_text(stream: &mut TcpStream, text: &str) -> io::Result<()> {
    let frame = encode_ws_server_frame(0x1, text.as_bytes());
    stream.write_all(&frame)?;
    stream.flush()
}

pub fn write_ws_binary(stream: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    let frame = encode_ws_server_frame(0x2, data);
    stream.write_all(&frame)?;
    stream.flush()
}

pub fn write_ws_pong(stream: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    let frame = encode_ws_server_frame(0xA, data);
    stream.write_all(&frame)?;
    stream.flush()
}

pub fn read_ws_frame(stream: &mut TcpStream) -> io::Result<Option<WsFrame>> {
    let mut hdr = [0u8; 2];
    match stream.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    }

    let opcode = hdr[0] & 0x0F;
    let masked = (hdr[1] & 0x80) != 0;
    let mut payload_len = (hdr[1] & 0x7F) as u64;
    if payload_len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext)?;
        payload_len = u16::from_be_bytes(ext) as u64;
    } else if payload_len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext)?;
        payload_len = u64::from_be_bytes(ext);
    }
    if payload_len as usize > MAX_WS_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "websocket payload too large",
        ));
    }

    let mask = if masked {
        let mut m = [0u8; 4];
        stream.read_exact(&mut m)?;
        Some(m)
    } else {
        None
    };

    let mut payload = vec![0u8; payload_len as usize];
    if !payload.is_empty() {
        stream.read_exact(&mut payload)?;
    }
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i & 3];
        }
    }

    let frame = match opcode {
        0x1 => WsFrame::Text(String::from_utf8_lossy(&payload).into_owned()),
        0x2 => WsFrame::Binary(payload),
        0x8 => WsFrame::Close,
        0x9 => WsFrame::Ping(payload),
        0xA => WsFrame::Pong(payload),
        _ => WsFrame::Binary(Vec::new()),
    };
    Ok(Some(frame))
}

// --- Minimal HTTP Request Parsing ---

pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        let raw = self.header("cookie")?;
        for part in raw.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_owned());
                }
            }
        }
        None
    }

    pub fn query_param(&self, name: &str) -> Option<String> {
        for pair in self.query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == name {
                    return Some(url_decode(v));
                }
            }
        }
        None
    }

    pub fn bearer_token(&self) -> Option<String> {
        let raw = self.header("authorization")?;
        let (scheme, val) = raw.trim().split_once(' ')?;
        if scheme.eq_ignore_ascii_case("bearer") && !val.trim().is_empty() {
            Some(val.trim().to_owned())
        } else {
            None
        }
    }
}

/// Host name without port, lower-cased. `[::1]:80` becomes `[::1]`.
fn host_name(authority: &str) -> String {
    let a = authority.trim().to_ascii_lowercase();
    if a.starts_with('[') {
        return a.split_inclusive(']').next().unwrap_or("").to_owned();
    }
    a.split(':').next().unwrap_or("").to_owned()
}

/// True when a browser sent this request on behalf of a page from another site.
///
/// The VPN proxy adds the owner header to every request from the owner's devices, including
/// ones a malicious page triggers, and browsers do not apply CORS to WebSockets. Without this
/// check any page the owner opened could drive the mouse and keyboard. Native apps send
/// neither `Origin` nor `Sec-Fetch-Site`, so they are unaffected.
pub fn is_cross_site_request(req: &HttpRequest) -> bool {
    if let Some(site) = req.header("sec-fetch-site") {
        if site != "same-origin" && site != "none" {
            return true;
        }
    }
    let Some(origin) = req.header("origin") else {
        return false;
    };
    let Some((_scheme, origin_authority)) = origin.split_once("://") else {
        return true; // "null" and other opaque origins
    };
    // Names only: a TLS-terminating proxy may legitimately change the port and scheme.
    let origin_host = host_name(origin_authority);
    let host = req.header("host").map(host_name).unwrap_or_default();
    origin_host.is_empty() || origin_host != host
}

/// True when `Host` names this machine or a private-VPN name, not a public domain.
///
/// A public domain re-pointed at 127.0.0.1 (DNS rebinding) reaches the gateway without the
/// proxy and can then forge the owner header, so the header only counts on private names.
fn has_private_host(req: &HttpRequest) -> bool {
    let host = req.header("host").map(host_name).unwrap_or_default();
    if host.is_empty() {
        return false;
    }
    host.starts_with('[')
        || host.parse::<std::net::Ipv4Addr>().is_ok()
        || !host.contains('.')
        || host.ends_with(".ts.net")
}

pub fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + b - b'a'),
        b'A'..=b'F' => Some(10 + b - b'A'),
        _ => None,
    }
}

pub fn read_http_request(stream: &mut TcpStream) -> io::Result<Option<HttpRequest>> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Ok(None);
        }
        let n = match stream.read(&mut tmp) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(_) => return Ok(None),
        };
        buf.extend_from_slice(&tmp[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.split("\r\n");
    let Some(req_line) = lines.next() else {
        return Ok(None);
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Ok(None);
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_HTTP_BODY_BYTES {
        return Ok(None);
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buf.len() > body_start {
        let take = (buf.len() - body_start).min(content_length);
        body.extend_from_slice(&buf[body_start..body_start + take]);
    }
    while body.len() < content_length {
        let take = (content_length - body.len()).min(tmp.len());
        let n = stream.read(&mut tmp[..take])?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }

    Ok(Some(HttpRequest {
        method: method.to_ascii_uppercase(),
        path: path.to_owned(),
        query: query.to_owned(),
        headers,
        body,
    }))
}

pub fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) -> io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         {extra_headers}\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

pub fn write_json_response(stream: &mut TcpStream, status: &str, json: &str) -> io::Result<()> {
    write_http_response(
        stream,
        status,
        "application/json; charset=utf-8",
        "",
        json.as_bytes(),
    )
}

// --- Fail-Closed PIN + Session Cookie Auth Store ---

pub struct AuthStore {
    pin: Vec<u8>,
    pub pin_file: PathBuf,
    trusted_tailscale_login: Option<String>,
    inner: Mutex<AuthState>,
}

struct AuthState {
    sessions: HashSet<String>,
    failed_attempts: u32,
    locked_until: Option<Instant>,
}

impl AuthStore {
    pub fn load_or_create(pin_file: &Path) -> io::Result<Self> {
        let pin = if let Ok(existing) = fs::read_to_string(pin_file) {
            let trimmed = existing.trim();
            if trimmed.len() >= 6 && trimmed.chars().all(|c| c.is_ascii_digit()) {
                trimmed.to_owned()
            } else {
                // Save the replacement: a PIN kept only in memory is one nobody can type.
                eprintln!(
                    "[mirror-mobile] {} did not hold a PIN of 6 or more digits; wrote a new one",
                    pin_file.display()
                );
                create_pin_file(pin_file)?
            }
        } else {
            create_pin_file(pin_file)?
        };
        restrict_to_owner(pin_file);
        Ok(Self::from_pin(pin, pin_file.to_path_buf()))
    }

    pub fn from_pin(pin: String, pin_file: PathBuf) -> Self {
        Self {
            pin: pin.into_bytes(),
            pin_file,
            trusted_tailscale_login: None,
            inner: Mutex::new(AuthState {
                sessions: HashSet::new(),
                failed_attempts: 0,
                locked_until: None,
            }),
        }
    }

    /// Enables zero-PIN automatic authentication for requests arriving through local
    /// `tailscale serve` carrying the cryptographically verified owner `Tailscale-User-Login`.
    pub fn set_trusted_tailscale_login(&mut self, login: Option<String>) {
        self.trusted_tailscale_login = login
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
    }

    pub fn is_trusted_tailscale_request(&self, req: &HttpRequest) -> bool {
        let Some(expected) = self.trusted_tailscale_login.as_deref() else {
            return false;
        };
        if !has_private_host(req) || is_cross_site_request(req) {
            return false;
        }
        let Some(got) = req.header("tailscale-user-login") else {
            return false;
        };
        let norm = got.trim().to_ascii_lowercase();
        !norm.is_empty() && ct_eq(norm.as_bytes(), expected.as_bytes())
    }

    pub fn issue_trusted_session(&self) -> Result<String, &'static str> {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).map_err(|_| "rng_failed")?;
        let tok: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let mut st = self.inner.lock().unwrap();
        if st.sessions.len() >= 64 {
            st.sessions.clear();
        }
        st.sessions.insert(tok.clone());
        Ok(tok)
    }

    pub fn verify_pin_and_issue_session(&self, candidate: &str) -> Result<String, &'static str> {
        let mut st = self.inner.lock().unwrap();
        if let Some(until) = st.locked_until {
            if Instant::now() < until {
                return Err("locked_out");
            }
            st.locked_until = None;
            st.failed_attempts = 0;
        }
        let provided = candidate.trim().as_bytes();
        if provided.is_empty() || !ct_eq(provided, &self.pin) {
            st.failed_attempts = st.failed_attempts.saturating_add(1);
            if st.failed_attempts >= 5 {
                st.locked_until = Some(Instant::now() + Duration::from_secs(30));
                return Err("locked_out");
            }
            return Err("invalid_pin");
        }
        st.failed_attempts = 0;
        st.locked_until = None;
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).map_err(|_| "rng_failed")?;
        let tok: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        if st.sessions.len() >= 64 {
            st.sessions.clear();
        }
        st.sessions.insert(tok.clone());
        Ok(tok)
    }

    pub fn is_session_valid(&self, token: Option<&str>) -> bool {
        let Some(tok) = token else {
            return false;
        };
        let t = tok.trim();
        if t.len() < 32 {
            return false;
        }
        let st = self.inner.lock().unwrap();
        st.sessions
            .iter()
            .any(|stored| ct_eq(stored.as_bytes(), t.as_bytes()))
    }

    pub fn is_request_authorized(&self, req: &HttpRequest) -> bool {
        if self.is_trusted_tailscale_request(req) {
            return true;
        }
        if let Some(b) = req.bearer_token() {
            if self.is_session_valid(Some(&b)) {
                return true;
            }
        }
        if let Some(c) = req.cookie("cm_mob_sess") {
            if self.is_session_valid(Some(&c)) {
                return true;
            }
        }
        if let Some(q) = req.query_param("token") {
            if self.is_session_valid(Some(&q)) {
                return true;
            }
        }
        false
    }
}

fn create_pin_file(pin_file: &Path) -> io::Result<String> {
    let pin = generate_6digit_pin()?;
    if let Some(parent) = pin_file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(pin_file)?.write_all(format!("{pin}\n").as_bytes())?;
    Ok(pin)
}

/// The PIN controls this computer, so other local accounts must not read it. On Windows the
/// default location is inside the user's own %APPDATA%, which already limits access.
fn restrict_to_owner(_pin_file: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(_pin_file, fs::Permissions::from_mode(0o600)) {
            eprintln!("[mirror-mobile] could not restrict {}: {e}", _pin_file.display());
        }
    }
}

fn generate_6digit_pin() -> io::Result<String> {
    let mut b = [0u8; 4];
    getrandom::fill(&mut b).map_err(|_| io::Error::other("CSPRNG failed"))?;
    let val = u32::from_be_bytes(b) % 1_000_000;
    Ok(format!("{val:06}"))
}

// --- Minimal JSON Escape & Parser (Zero Dependencies) ---

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(HashMap<String, JsonVal>),
}

impl JsonVal {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn get(&self, key: &str) -> Option<&JsonVal> {
        match self {
            Self::Obj(m) => m.get(key),
            _ => None,
        }
    }
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(JsonVal::as_str)
    }
    pub fn get_f64(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(JsonVal::as_f64)
    }
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(JsonVal::as_bool)
    }
    pub fn as_arr(&self) -> Option<&[JsonVal]> {
        match self {
            Self::Arr(a) => Some(a.as_slice()),
            _ => None,
        }
    }
}

pub fn parse_json(input: &str) -> Option<JsonVal> {
    let clean = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut p = JsonParser {
        bytes: clean.as_bytes(),
        pos: 0,
    };
    let val = p.parse_value(0)?;
    p.skip_ws();
    Some(val)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonVal> {
        if depth > 32 {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'"' => self.parse_string().map(JsonVal::Str),
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b't' => {
                if self.bytes[self.pos..].starts_with(b"true") {
                    self.pos += 4;
                    Some(JsonVal::Bool(true))
                } else {
                    None
                }
            }
            b'f' => {
                if self.bytes[self.pos..].starts_with(b"false") {
                    self.pos += 5;
                    Some(JsonVal::Bool(false))
                } else {
                    None
                }
            }
            b'n' => {
                if self.bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    Some(JsonVal::Null)
                } else {
                    None
                }
            }
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonVal::Num),
            _ => None,
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code)
                            && self.bytes.get(self.pos) == Some(&b'\\')
                            && self.bytes.get(self.pos + 1) == Some(&b'u')
                        {
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let cp = 0x10000
                                    + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                if let Some(ch) = char::from_u32(cp) {
                                    out.push(ch);
                                }
                            }
                        } else if let Some(ch) = char::from_u32(code as u32) {
                            out.push(ch);
                        }
                    }
                    other => out.push(other as char),
                }
            } else {
                // Consume full UTF-8 character safely.
                let slice = std::str::from_utf8(&self.bytes[self.pos..]).ok()?;
                let ch = slice.chars().next()?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        None
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let s = std::str::from_utf8(self.bytes.get(self.pos..self.pos + 4)?).ok()?;
        self.pos += 4;
        u16::from_str_radix(s, 16).ok()
    }

    fn parse_number(&mut self) -> Option<f64> {
        let start = self.pos;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E' => self.pos += 1,
                _ => break,
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        s.parse::<f64>().ok()
    }

    fn parse_array(&mut self, depth: usize) -> Option<JsonVal> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.peek()? == b']' {
                self.pos += 1;
                return Some(JsonVal::Arr(items));
            }
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(JsonVal::Arr(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Option<JsonVal> {
        self.pos += 1; // '{'
        let mut map = HashMap::new();
        loop {
            self.skip_ws();
            if self.peek()? == b'}' {
                self.pos += 1;
                return Some(JsonVal::Obj(map));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek()? != b':' {
                return None;
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(JsonVal::Obj(map));
                }
                _ => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_ws_accept_vector() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn base64_encoding_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn ws_frame_encode_short_and_medium() {
        let f1 = encode_ws_server_frame(0x1, b"hello");
        assert_eq!(&f1[..2], &[0x81, 0x05]);
        assert_eq!(&f1[2..], b"hello");

        let big = vec![0xABu8; 300];
        let f2 = encode_ws_server_frame(0x2, &big);
        assert_eq!(f2[0], 0x82);
        assert_eq!(f2[1], 126);
        assert_eq!(u16::from_be_bytes([f2[2], f2[3]]), 300);
        assert_eq!(f2.len(), 4 + 300);
    }

    #[test]
    fn json_parser_handles_nested_and_korean_unicode() {
        let raw = r#"{"choices":[{"message":{"content":"{\"thought\":\"한글 테스트\",\"action\":\"click\",\"x\":0.42,\"y\":0.75}"}}],"ok":true}"#;
        let v = parse_json(raw).unwrap();
        assert_eq!(v.get_bool("ok"), Some(true));
        let content = v
            .get("choices")
            .and_then(JsonVal::as_arr)
            .unwrap()[0]
            .get("message")
            .unwrap()
            .get_str("content")
            .unwrap();
        let inner = parse_json(content).unwrap();
        assert_eq!(inner.get_str("thought"), Some("한글 테스트"));
        assert_eq!(inner.get_str("action"), Some("click"));
        assert!((inner.get_f64("x").unwrap() - 0.42).abs() < 1e-6);

        // Windows PowerShell UTF-8 BOM must not break JSON config files
        let bom_raw = "\u{feff}{\"gateway_url\":\"https://example.ts.net:8475\",\"profile\":\"smart\"}";
        let bom_val = parse_json(bom_raw).expect("BOM-prefixed JSON must parse");
        assert_eq!(
            bom_val.get_str("gateway_url"),
            Some("https://example.ts.net:8475")
        );
    }

    #[test]
    fn auth_store_lockout_and_session_validation() {
        let store = AuthStore::from_pin("123456".into(), PathBuf::from("unused.txt"));
        for _ in 0..4 {
            assert_eq!(store.verify_pin_and_issue_session("000000"), Err("invalid_pin"));
        }
        assert_eq!(store.verify_pin_and_issue_session("000000"), Err("locked_out"));
        // Even correct PIN is blocked while lockout is active.
        assert_eq!(store.verify_pin_and_issue_session("123456"), Err("locked_out"));

        let fresh = AuthStore::from_pin("654321".into(), PathBuf::from("unused.txt"));
        let tok = fresh.verify_pin_and_issue_session("654321").expect("valid pin");
        assert!(fresh.is_session_valid(Some(&tok)));
        assert!(!fresh.is_session_valid(Some("bad")));

        // Tailscale owner header authorizes seamlessly without PIN, while strangers fail closed.
        let mut ts_store = AuthStore::from_pin("654321".into(), PathBuf::from("unused.txt"));
        ts_store.set_trusted_tailscale_login(Some("owner@example.com".into()));
        let mut ok_hdrs = HashMap::new();
        ok_hdrs.insert("tailscale-user-login".into(), "OWNER@example.com".into());
        ok_hdrs.insert("host".into(), "surface.tail1234.ts.net".into());
        let ok_req = HttpRequest {
            method: "GET".into(),
            path: "/api/status".into(),
            query: String::new(),
            headers: ok_hdrs,
            body: Vec::new(),
        };
        assert!(ts_store.is_request_authorized(&ok_req));

        let mut bad_hdrs = HashMap::new();
        bad_hdrs.insert("tailscale-user-login".into(), "other@example.com".into());
        bad_hdrs.insert("host".into(), "surface.tail1234.ts.net".into());
        let bad_req = HttpRequest {
            method: "GET".into(),
            path: "/api/status".into(),
            query: String::new(),
            headers: bad_hdrs,
            body: Vec::new(),
        };
        assert!(!ts_store.is_request_authorized(&bad_req));
    }

    fn owner_request(extra: &[(&str, &str)]) -> HttpRequest {
        let mut headers = HashMap::new();
        headers.insert("host".to_owned(), "surface.tail1234.ts.net".to_owned());
        headers.insert("tailscale-user-login".to_owned(), "owner@example.com".to_owned());
        for (k, v) in extra {
            headers.insert((*k).to_owned(), (*v).to_owned());
        }
        HttpRequest {
            method: "GET".into(),
            path: "/ws".into(),
            query: String::new(),
            headers,
            body: Vec::new(),
        }
    }

    #[test]
    fn owner_header_does_not_authorize_other_sites() {
        let mut store = AuthStore::from_pin("654321".into(), PathBuf::from("unused.txt"));
        store.set_trusted_tailscale_login(Some("owner@example.com".into()));

        for ok in [
            vec![], // native iOS/macOS client
            vec![("origin", "https://surface.tail1234.ts.net")],
            vec![("origin", "https://surface.tail1234.ts.net:8443"), ("host", "surface.tail1234.ts.net")],
            vec![("sec-fetch-site", "same-origin")],
            vec![("sec-fetch-site", "none")],
            vec![("host", "127.0.0.1:48765"), ("origin", "http://127.0.0.1:48765")],
            vec![("host", "[::1]:48765"), ("origin", "http://[::1]:48765")],
            vec![("host", "surface")],
        ] {
            assert!(store.is_request_authorized(&owner_request(&ok)), "{ok:?}");
        }
        for bad in [
            vec![("origin", "https://evil.example")],
            vec![("origin", "https://surface.tail1234.ts.net.evil.example")],
            vec![("origin", "https://other.tail1234.ts.net")],
            vec![("origin", "null")],
            vec![("sec-fetch-site", "cross-site")],
            vec![("sec-fetch-site", "same-site")],
            // DNS rebinding: same-origin for the browser, but not a private name.
            vec![("host", "evil.example:48765"), ("origin", "http://evil.example:48765")],
            vec![("host", "")],
        ] {
            assert!(!store.is_request_authorized(&owner_request(&bad)), "{bad:?}");
        }
    }

    #[test]
    fn unusable_pin_file_is_replaced_with_one_the_owner_can_read() {
        let dir = std::env::temp_dir().join(format!("cm-pin-{}", std::process::id()));
        let file = dir.join("mobile-pin.txt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, "my pin\n").unwrap();

        let store = AuthStore::load_or_create(&file).unwrap();
        let saved = fs::read_to_string(&file).unwrap();
        assert!(store.verify_pin_and_issue_session(&saved).is_ok());

        // A valid PIN is kept as it is.
        fs::write(&file, "12345678\n").unwrap();
        let kept = AuthStore::load_or_create(&file).unwrap();
        assert!(kept.verify_pin_and_issue_session("12345678").is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_decode_roundtrips_arbitrary_bytes() {
        for sample in [b"".as_slice(), b"a", b"ab", b"abc", b"hello world!", &[0u8, 1, 2, 254, 255]] {
            let enc = base64_encode(sample);
            assert_eq!(base64_decode(&enc).as_deref(), Some(sample));
        }
        assert!(base64_decode("!!!invalid").is_none());
    }
}
