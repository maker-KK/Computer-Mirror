//! Native loopback AI Agent IPC (`127.0.0.1:<agent_port>`) for Computer Mirror v3.0.
//!
//! Exposes authenticated, fail-closed capture & input endpoints directly inside
//! `ComputerMirrorHost` so AI agents (including `mirror-mobile` or local Skydive engines)
//! can observe frames and inject `SendInput` events across Winlogon/UAC desktops without
//! duplicating capture pipelines.
//!
//! Security model:
//! - Strictly binds to `127.0.0.1` (never `0.0.0.0`).
//! - Fails closed if `token` is empty; every request requires `Authorization: Bearer <token>`
//!   verified with constant-time `crate::auth::ct_eq`.
//! - Supports `<50ms` emergency stop (`POST /agent/stop`) that sets `emergency_stop`,
//!   enqueues `ReleaseAll`, and rejects subsequent `/agent/input` calls with `409 Conflict`
//!   until `POST /agent/resume`.

use crate::auth::ct_eq;
use crate::protocol::{KeyEvent, KEY_FLAG_DOWN, KEY_FLAG_EXTENDED, KEY_FLAG_UNICODE};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub const DEFAULT_AGENT_PORT: u16 = 48764;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentInputCommand {
    MouseMove {
        x_norm: u16,
        y_norm: u16,
    },
    MouseClick {
        x_norm: u16,
        y_norm: u16,
        button: u8,
        count: u8,
    },
    Scroll {
        x_norm: u16,
        y_norm: u16,
        wheel_v: i16,
    },
    KeyChord {
        keys: Vec<KeyEvent>,
    },
    TypeUnicode {
        text: String,
    },
    ReleaseAll,
}

#[derive(Debug, Clone)]
pub struct HostAgentFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub codec: u8,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

pub struct HostAgentBridge {
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub codec: AtomicU8,
    pub viewer_connected: AtomicBool,
    pub emergency_stop: AtomicBool,
    pub ai_paused_by_human: AtomicBool,
    pub desktop_name: Mutex<String>,
    latest_frame: Mutex<Option<HostAgentFrame>>,
    latest_keyframe: Mutex<Option<HostAgentFrame>>,
    input_tx: Mutex<Option<mpsc::SyncSender<AgentInputCommand>>>,
}

impl Default for HostAgentBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl HostAgentBridge {
    pub fn new() -> Self {
        Self {
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            codec: AtomicU8::new(0),
            viewer_connected: AtomicBool::new(false),
            emergency_stop: AtomicBool::new(false),
            ai_paused_by_human: AtomicBool::new(false),
            desktop_name: Mutex::new("Default".to_owned()),
            latest_frame: Mutex::new(None),
            latest_keyframe: Mutex::new(None),
            input_tx: Mutex::new(None),
        }
    }

    pub fn update_frame(
        &self,
        seq: u64,
        width: u32,
        height: u32,
        codec: u8,
        is_keyframe: bool,
        data: &[u8],
    ) {
        self.width.store(width, Ordering::Relaxed);
        self.height.store(height, Ordering::Relaxed);
        self.codec.store(codec, Ordering::Relaxed);
        let frame = HostAgentFrame {
            seq,
            width,
            height,
            codec,
            is_keyframe,
            data: data.to_vec(),
        };
        if is_keyframe {
            *self.latest_keyframe.lock().unwrap() = Some(frame.clone());
        }
        *self.latest_frame.lock().unwrap() = Some(frame);
    }

    pub fn latest_frame(&self) -> Option<HostAgentFrame> {
        self.latest_frame.lock().unwrap().clone()
    }

    pub fn latest_keyframe(&self) -> Option<HostAgentFrame> {
        self.latest_keyframe.lock().unwrap().clone()
    }

    pub fn attach_input_channel(&self, tx: mpsc::SyncSender<AgentInputCommand>) {
        *self.input_tx.lock().unwrap() = Some(tx);
        self.viewer_connected.store(true, Ordering::Release);
    }

    pub fn detach_input_channel(&self) {
        *self.input_tx.lock().unwrap() = None;
        self.viewer_connected.store(false, Ordering::Release);
    }

    pub fn enqueue_input(&self, cmd: AgentInputCommand) -> Result<(), &'static str> {
        if !matches!(cmd, AgentInputCommand::ReleaseAll) {
            if self.emergency_stop.load(Ordering::Acquire) {
                return Err("emergency_stop_active");
            }
            if self.ai_paused_by_human.load(Ordering::Acquire) {
                return Err("paused_by_human");
            }
        }
        let guard = self.input_tx.lock().unwrap();
        let Some(ref tx) = *guard else {
            return Err("no_active_session");
        };
        match tx.try_send(cmd) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => Err("input_queue_full"),
            Err(mpsc::TrySendError::Disconnected(_)) => Err("session_disconnected"),
        }
    }

    pub fn trigger_stop(&self) {
        self.emergency_stop.store(true, Ordering::Release);
        let guard = self.input_tx.lock().unwrap();
        if let Some(ref tx) = *guard {
            let _ = tx.try_send(AgentInputCommand::ReleaseAll);
        }
    }

    pub fn resume(&self) {
        self.emergency_stop.store(false, Ordering::Release);
        self.ai_paused_by_human.store(false, Ordering::Release);
    }

    pub fn health_json(&self) -> String {
        let desktop = escape_json(&self.desktop_name.lock().unwrap());
        format!(
            "{{\"ok\":true,\"width\":{},\"height\":{},\"codec\":{},\"desktop\":\"{}\",\"viewer_connected\":{},\"emergency_stop\":{},\"ai_paused\":{}}}",
            self.width.load(Ordering::Relaxed),
            self.height.load(Ordering::Relaxed),
            self.codec.load(Ordering::Relaxed),
            desktop,
            self.viewer_connected.load(Ordering::Acquire),
            self.emergency_stop.load(Ordering::Acquire),
            self.ai_paused_by_human.load(Ordering::Acquire),
        )
    }
}

pub fn spawn_agent_ipc_server(
    port: u16,
    token: String,
    bridge: Arc<HostAgentBridge>,
    shutdown: Arc<AtomicBool>,
) -> io::Result<JoinHandle<()>> {
    let trimmed = token.trim().to_owned();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "agent IPC requires a non-empty Bearer token (fail-closed)",
        ));
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    listener.set_nonblocking(true)?;
    let token_bytes = Arc::new(trimmed.into_bytes());

    let handle = std::thread::Builder::new()
        .name("cm-agent-ipc".into())
        .spawn(move || {
            while !shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, peer)) => {
                        if !peer.ip().is_loopback() {
                            continue;
                        }
                        let b = bridge.clone();
                        let tok = token_bytes.clone();
                        std::thread::spawn(move || {
                            let _ = handle_connection(stream, &b, &tok);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        })?;
    Ok(handle)
}

fn handle_connection(
    mut stream: TcpStream,
    bridge: &HostAgentBridge,
    expected_token: &[u8],
) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_nodelay(true);

    let Some((method, target, auth_header, body)) = read_http_request(&mut stream)? else {
        return Ok(());
    };

    if !is_bearer_authorized(auth_header.as_deref(), expected_token) {
        return write_json(
            &mut stream,
            "401 Unauthorized",
            "{\"ok\":false,\"error\":\"unauthorized\"}",
        );
    }

    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    match (method.as_str(), path) {
        ("GET", "/agent/health") => {
            write_json(&mut stream, "200 OK", &bridge.health_json())
        }
        ("GET", "/agent/frame") => {
            let want_latest = query.split('&').any(|kv| kv == "latest=1");
            let frame_opt = if want_latest {
                bridge.latest_frame()
            } else {
                bridge.latest_keyframe().or_else(|| bridge.latest_frame())
            };
            let Some(frame) = frame_opt else {
                return write_json(
                    &mut stream,
                    "503 Service Unavailable",
                    "{\"ok\":false,\"error\":\"no_frame_available\"}",
                );
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/octet-stream\r\n\
                 Content-Length: {}\r\n\
                 X-CM-Width: {}\r\n\
                 X-CM-Height: {}\r\n\
                 X-CM-Seq: {}\r\n\
                 X-CM-Codec: {}\r\n\
                 X-CM-Keyframe: {}\r\n\
                 Cache-Control: no-store\r\n\
                 Connection: close\r\n\r\n",
                frame.data.len(),
                frame.width,
                frame.height,
                frame.seq,
                frame.codec,
                if frame.is_keyframe { 1 } else { 0 },
            );
            stream.write_all(header.as_bytes())?;
            stream.write_all(&frame.data)?;
            stream.flush()
        }
        ("POST", "/agent/input") => {
            let text = String::from_utf8_lossy(&body);
            let cmd = match parse_agent_input_json(&text) {
                Ok(c) => c,
                Err(msg) => {
                    return write_json(
                        &mut stream,
                        "400 Bad Request",
                        &format!("{{\"ok\":false,\"error\":\"{}\"}}", escape_json(msg)),
                    );
                }
            };
            match bridge.enqueue_input(cmd) {
                Ok(()) => write_json(&mut stream, "200 OK", "{\"ok\":true}"),
                Err(reason) => write_json(
                    &mut stream,
                    "409 Conflict",
                    &format!("{{\"ok\":false,\"error\":\"{reason}\"}}"),
                ),
            }
        }
        ("POST", "/agent/stop") => {
            bridge.trigger_stop();
            write_json(&mut stream, "200 OK", "{\"ok\":true,\"stopped\":true}")
        }
        ("POST", "/agent/resume") => {
            bridge.resume();
            write_json(&mut stream, "200 OK", "{\"ok\":true,\"resumed\":true}")
        }
        _ => write_json(
            &mut stream,
            "404 Not Found",
            "{\"ok\":false,\"error\":\"not_found\"}",
        ),
    }
}

fn is_bearer_authorized(header: Option<&str>, expected_token: &[u8]) -> bool {
    let Some(raw) = header else {
        return false;
    };
    let Some((scheme, val)) = raw.trim().split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let provided = val.trim().as_bytes();
    !provided.is_empty() && ct_eq(provided, expected_token)
}

fn read_http_request(
    stream: &mut TcpStream,
) -> io::Result<Option<(String, String, Option<String>, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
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
    let method = method.to_ascii_uppercase();
    let target = target.to_owned();

    let mut auth_header = None;
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "authorization" {
                auth_header = Some(val.to_owned());
            } else if key == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0);
            }
        }
    }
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

    Ok(Some((method, target, auth_header, body)))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn write_json(stream: &mut TcpStream, status: &str, body: &str) -> io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

pub fn norm_f64_to_u16(val: f64) -> u16 {
    if !val.is_finite() {
        return 0;
    }
    (val.clamp(0.0, 1.0) * 65535.0).round() as u16
}

pub fn parse_agent_input_json(raw: &str) -> Result<AgentInputCommand, &'static str> {
    let action = extract_json_string(raw, "action").ok_or("missing_action")?;
    let x_norm = extract_json_number(raw, "x")
        .map(norm_f64_to_u16)
        .unwrap_or(32767);
    let y_norm = extract_json_number(raw, "y")
        .map(norm_f64_to_u16)
        .unwrap_or(32767);
    match action.as_str() {
        "move" => Ok(AgentInputCommand::MouseMove { x_norm, y_norm }),
        "click" => Ok(AgentInputCommand::MouseClick {
            x_norm,
            y_norm,
            button: 1,
            count: 1,
        }),
        "double_click" => Ok(AgentInputCommand::MouseClick {
            x_norm,
            y_norm,
            button: 1,
            count: 2,
        }),
        "right_click" => Ok(AgentInputCommand::MouseClick {
            x_norm,
            y_norm,
            button: 2,
            count: 1,
        }),
        "scroll" => {
            let delta = extract_json_number(raw, "delta").unwrap_or(-120.0);
            let wheel_v = delta.round().clamp(-1200.0, 1200.0) as i16;
            Ok(AgentInputCommand::Scroll {
                x_norm,
                y_norm,
                wheel_v,
            })
        }
        "type" => {
            let text = extract_json_string(raw, "text").unwrap_or_default();
            if text.is_empty() {
                return Err("empty_text");
            }
            Ok(AgentInputCommand::TypeUnicode { text })
        }
        "key" => {
            let key = extract_json_string(raw, "key").ok_or("missing_key")?;
            let keys = key_name_to_events(&key).ok_or("unsupported_key")?;
            Ok(AgentInputCommand::KeyChord { keys })
        }
        "release_all" => Ok(AgentInputCommand::ReleaseAll),
        _ => Err("unknown_action"),
    }
}

/// Converts a Unicode string into down/up `KEY_FLAG_UNICODE` UTF-16 `KeyEvent` pairs.
pub fn unicode_text_to_events(text: &str) -> Vec<KeyEvent> {
    let mut out = Vec::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if ch == '\n' {
            out.extend(key_name_to_events("enter").unwrap_or_default());
            continue;
        }
        if ch == '\r' {
            continue;
        }
        let mut units = [0u16; 2];
        for &u in ch.encode_utf16(&mut units).iter() {
            out.push(KeyEvent {
                flags: KEY_FLAG_UNICODE | KEY_FLAG_DOWN,
                scancode: u,
                vk: 0,
            });
            out.push(KeyEvent {
                flags: KEY_FLAG_UNICODE,
                scancode: u,
                vk: 0,
            });
        }
    }
    out
}

/// Maps friendly key names / chords (`enter`, `esc`, `ctrl+c`, `win`, `hangul`, etc.)
/// to physical Windows scancode/VK `KeyEvent` sequences.
pub fn key_name_to_events(spec: &str) -> Option<Vec<KeyEvent>> {
    let normalized = spec.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    let parts: Vec<&str> = normalized.split('+').map(str::trim).collect();
    let mut downs = Vec::new();
    for part in parts {
        let (scan, vk, ext) = match part {
            "ctrl" | "control" => (0x1D, 0xA2, false),
            "alt" | "menu" => (0x38, 0xA4, false),
            "shift" => (0x2A, 0xA0, false),
            "win" | "meta" | "super" | "cmd" => (0x5B, 0x5B, true),
            "enter" | "return" => (0x1C, 0x0D, false),
            "esc" | "escape" => (0x01, 0x1B, false),
            "tab" => (0x0F, 0x09, false),
            "space" => (0x39, 0x20, false),
            "backspace" | "bs" => (0x0E, 0x08, false),
            "del" | "delete" => (0x53, 0x2E, true),
            "up" | "arrowup" => (0x48, 0x26, true),
            "down" | "arrowdown" => (0x50, 0x28, true),
            "left" | "arrowleft" => (0x4B, 0x25, true),
            "right" | "arrowright" => (0x4D, 0x27, true),
            "home" => (0x47, 0x24, true),
            "end" => (0x4F, 0x23, true),
            "pgup" | "pageup" => (0x49, 0x21, true),
            "pgdn" | "pagedown" => (0x51, 0x22, true),
            "hangul" | "kana" | "korean" => (0x00, 0x15, false),
            "f1" => (0x3B, 0x70, false),
            "f2" => (0x3C, 0x71, false),
            "f3" => (0x3D, 0x72, false),
            "f4" => (0x3E, 0x73, false),
            "f5" => (0x3F, 0x74, false),
            "f6" => (0x40, 0x75, false),
            "f7" => (0x41, 0x76, false),
            "f8" => (0x42, 0x77, false),
            "f9" => (0x43, 0x78, false),
            "f10" => (0x44, 0x79, false),
            "f11" => (0x57, 0x7A, false),
            "f12" => (0x58, 0x7B, false),
            "a" => (0x1E, 0x41, false),
            "b" => (0x30, 0x42, false),
            "c" => (0x2E, 0x43, false),
            "d" => (0x20, 0x44, false),
            "e" => (0x12, 0x45, false),
            "f" => (0x21, 0x46, false),
            "g" => (0x22, 0x47, false),
            "h" => (0x23, 0x48, false),
            "i" => (0x17, 0x49, false),
            "j" => (0x24, 0x4A, false),
            "k" => (0x25, 0x4B, false),
            "l" => (0x26, 0x4C, false),
            "m" => (0x32, 0x4D, false),
            "n" => (0x31, 0x4E, false),
            "o" => (0x18, 0x4F, false),
            "p" => (0x19, 0x50, false),
            "q" => (0x10, 0x51, false),
            "r" => (0x13, 0x52, false),
            "s" => (0x1F, 0x53, false),
            "t" => (0x14, 0x54, false),
            "u" => (0x16, 0x55, false),
            "v" => (0x2F, 0x56, false),
            "w" => (0x11, 0x57, false),
            "x" => (0x2D, 0x58, false),
            "y" => (0x15, 0x59, false),
            "z" => (0x2C, 0x5A, false),
            "0" => (0x0B, 0x30, false),
            "1" => (0x02, 0x31, false),
            "2" => (0x03, 0x32, false),
            "3" => (0x04, 0x33, false),
            "4" => (0x05, 0x34, false),
            "5" => (0x06, 0x35, false),
            "6" => (0x07, 0x36, false),
            "7" => (0x08, 0x37, false),
            "8" => (0x09, 0x38, false),
            "9" => (0x0A, 0x39, false),
            _ => return None,
        };
        let ext_bit = if ext { KEY_FLAG_EXTENDED } else { 0 };
        downs.push(KeyEvent {
            flags: KEY_FLAG_DOWN | ext_bit,
            scancode: scan,
            vk,
        });
    }
    if downs.is_empty() {
        return None;
    }
    let mut seq = downs.clone();
    for ev in downs.into_iter().rev() {
        seq.push(KeyEvent {
            flags: ev.flags & !KEY_FLAG_DOWN,
            scancode: ev.scancode,
            vk: ev.vk,
        });
    }
    Some(seq)
}

fn escape_json(s: &str) -> String {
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

fn extract_json_string(raw: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let idx = raw.find(&needle)?;
    let rest = raw[idx + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut chars = rest.chars();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let mut hex = String::with_capacity(4);
                    for _ in 0..4 {
                        hex.push(chars.next()?);
                    }
                    if let Ok(code) = u32::from_str_radix(&hex, 16) {
                        if let Some(c) = char::from_u32(code) {
                            out.push(c);
                        }
                    }
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

fn extract_json_number(raw: &str, key: &str) -> Option<f64> {
    let needle = format!("\"{key}\"");
    let idx = raw.find(&needle)?;
    let rest = raw[idx + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-' || c == '+' || c == '.' || c == 'e' || c == 'E'))
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_call(port: u16, method: &str, path: &str, token: Option<&str>, body: &str) -> (String, String) {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        let full = String::from_utf8_lossy(&resp).into_owned();
        let (hdr, bdy) = full.split_once("\r\n\r\n").unwrap_or((&full, ""));
        let status = hdr.lines().next().unwrap_or("").to_owned();
        (status, bdy.to_owned())
    }

    #[test]
    fn rejects_empty_token_fail_closed() {
        let bridge = Arc::new(HostAgentBridge::new());
        let stop = Arc::new(AtomicBool::new(false));
        let err = spawn_agent_ipc_server(0, "   ".into(), bridge, stop).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn auth_frame_input_stop_and_resume_flow() {
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let bridge = Arc::new(HostAgentBridge::new());
        let (tx, rx) = mpsc::sync_channel(8);
        bridge.attach_input_channel(tx);
        bridge.update_frame(7, 1920, 1080, 1, true, &[0, 0, 0, 1, 0x67, 0x42]);

        let shutdown = Arc::new(AtomicBool::new(false));
        let handle = spawn_agent_ipc_server(port, "unit-secret-tok".into(), bridge.clone(), shutdown.clone())
            .expect("spawn server");

        let (st_noauth, _) = http_call(port, "GET", "/agent/health", None, "");
        assert!(st_noauth.starts_with("HTTP/1.1 401"));

        let (st_bad, _) = http_call(port, "GET", "/agent/health", Some("wrong"), "");
        assert!(st_bad.starts_with("HTTP/1.1 401"));

        let (st_ok, body_ok) = http_call(port, "GET", "/agent/health", Some("unit-secret-tok"), "");
        assert!(st_ok.starts_with("HTTP/1.1 200"));
        assert!(body_ok.contains("\"width\":1920"));
        assert!(body_ok.contains("\"viewer_connected\":true"));

        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        s.write_all(b"GET /agent/frame HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer unit-secret-tok\r\nConnection: close\r\n\r\n").unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let sep = find_header_end(&raw).unwrap();
        assert_eq!(&raw[sep + 4..], &[0, 0, 0, 1, 0x67, 0x42]);

        let (st_in, _) = http_call(
            port,
            "POST",
            "/agent/input",
            Some("unit-secret-tok"),
            "{\"action\":\"click\",\"x\":0.5,\"y\":0.25}",
        );
        assert!(st_in.starts_with("HTTP/1.1 200"));
        match rx.try_recv().unwrap() {
            AgentInputCommand::MouseClick { button, count, .. } => {
                assert_eq!(button, 1);
                assert_eq!(count, 1);
            }
            other => panic!("unexpected cmd: {other:?}"),
        }

        let (st_stop, _) = http_call(port, "POST", "/agent/stop", Some("unit-secret-tok"), "{}");
        assert!(st_stop.starts_with("HTTP/1.1 200"));
        assert!(bridge.emergency_stop.load(Ordering::Acquire));
        assert!(matches!(rx.try_recv().unwrap(), AgentInputCommand::ReleaseAll));

        let (st_blocked, _) = http_call(
            port,
            "POST",
            "/agent/input",
            Some("unit-secret-tok"),
            "{\"action\":\"click\",\"x\":0.5,\"y\":0.5}",
        );
        assert!(st_blocked.starts_with("HTTP/1.1 409"));

        let (st_res, _) = http_call(port, "POST", "/agent/resume", Some("unit-secret-tok"), "{}");
        assert!(st_res.starts_with("HTTP/1.1 200"));
        assert!(!bridge.emergency_stop.load(Ordering::Acquire));

        shutdown.store(true, Ordering::Release);
        let _ = handle.join();
    }
}
