use crate::protocol::AudioCodec;
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

pub const DEFAULT_VIDEO_PORT: u16 = 48760;
pub const DEFAULT_CONTROL_PORT: u16 = 48761;
pub const DEFAULT_FILE_PORT: u16 = 48762;
pub const DEFAULT_RESCUE_PORT: u16 = 48763;
pub const DEFAULT_AGENT_PORT: u16 = 48764;

/// Returns `true` if `ip` belongs to loopback, RFC 1918 private LAN, link-local,
/// or RFC 6598 CGNAT (`100.64.0.0/10`, used by Tailscale / WireGuard overlay meshes).
/// Public WAN IPv4 addresses return `false` so hosts never silently expose themselves
/// to the open internet when `allowed_peers` is left empty.
pub fn is_private_or_vpn_ip(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let is_cgnat = o[0] == 100 && (o[1] & 0xC0) == 64;
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || is_cgnat
}

/// Returns `true` if `ip` is in RFC 6598 CGNAT (`100.64.0.0/10`, Tailscale / WireGuard mesh).
fn is_cgnat_ip(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0xC0) == 64
}

/// Returns `true` if `ip` is currently assigned to a non-loopback local network interface
/// on this machine (e.g., this device's own Tailscale or LAN IP).
/// Loopback (`127.0.0.0/8`), unspecified (`0.0.0.0`), multicast, and broadcast always return
/// `false` so explicit loopback tests are never hidden.
pub fn is_local_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() {
        return false;
    }
    // Guard against Linux `net.ipv4.ip_nonlocal_bind=1` where any arbitrary IPv4 can bind.
    if std::net::UdpSocket::bind((Ipv4Addr::new(192, 0, 2, 1), 0)).is_ok() {
        return false;
    }
    std::net::UdpSocket::bind((ip, 0)).is_ok()
}

/// Fail-closed peer IP allowlist shared across video/control UDP and file-transfer TCP.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerPolicy {
    pub allowed_peers: Vec<Ipv4Addr>,
    /// True when the user wrote a non-empty `allowed_peers` entry in TOML; if all entries
    /// failed to parse (typo), this keeps the policy fail-closed instead of opening LAN/VPN.
    pub explicit: bool,
}

impl PeerPolicy {
    pub fn is_allowed(&self, ip: Ipv4Addr) -> bool {
        if self.allowed_peers.is_empty() && !self.explicit {
            is_private_or_vpn_ip(ip)
        } else {
            self.allowed_peers.contains(&ip) || ip.is_loopback()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodecChoice {
    Pcm,
    Adpcm,
}

impl AudioCodecChoice {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "adpcm" | "ima" | "ima-adpcm" | "compressed" => Self::Adpcm,
            _ => Self::Pcm,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pcm => "pcm",
            Self::Adpcm => "adpcm",
        }
    }

    pub fn to_wire(self) -> AudioCodec {
        match self {
            Self::Pcm => AudioCodec::Pcm16,
            Self::Adpcm => AudioCodec::ImaAdpcm,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecChoice {
    Auto,
    Hevc,
    H264,
    Av1,
}

impl CodecChoice {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "hevc" | "h265" | "h.265" => Self::Hevc,
            "h264" | "avc" | "h.264" => Self::H264,
            "av1" => Self::Av1,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Hevc => "hevc",
            Self::H264 => "h264",
            Self::Av1 => "av1",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostTarget {
    pub id: String,
    pub name: String,
    pub os: String,
    pub ip: Ipv4Addr,
    pub lan_ip: Option<Ipv4Addr>,
    pub port: u16,
    pub codec: CodecChoice,
    pub fps: u16,
    pub bitrate_mbps: u16,
    pub match_viewer_resolution: bool,
    pub auth_psk: String,
}

impl HostTarget {
    /// Returns this target's per-host PSK if set, otherwise falls back to the global config PSK.
    pub fn effective_psk<'a>(&'a self, global_psk: &'a str) -> &'a str {
        if !self.auth_psk.is_empty() {
            &self.auth_psk
        } else {
            global_psk
        }
    }

    /// Returns `true` if this target's primary IP or LAN IP belongs to the local machine
    /// running the viewer (so a shared `computer-mirror.toml` never lists this PC to itself).
    pub fn is_local_machine(&self) -> bool {
        is_local_ipv4(self.ip) || self.lan_ip.is_some_and(is_local_ipv4)
    }
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub bind_ip: Ipv4Addr,
    pub video_port: u16,
    pub control_port: u16,
    pub file_port: u16,
    pub rescue_port: u16,
    pub allowed_peers: Vec<Ipv4Addr>,
    pub allowed_peers_explicit: bool,
    pub auth_psk: String,
    pub rescue_psk: String,
    pub allow_remote_rescue: bool,
    pub allow_remote_reboot: bool,
    pub enable_agent_ipc: bool,
    pub agent_port: u16,
    pub agent_token: String,
    pub rescue_host_service: String,
    pub rescue_host_user: String,
    pub codec: CodecChoice,
    pub fps: u16,
    pub bitrate_mbps: u16,
    pub max_bitrate_mbps: u16,
    pub fec_percent: u8,
    pub monitor_index: u8,
    pub privacy_curtain: bool,
    pub lock_on_disconnect: bool,
    pub disconnect_lock_grace_secs: u16,
    pub audio_enabled: bool,
    pub audio_codec: AudioCodecChoice,
    pub language: String,
    pub allow_tearing: bool,
    pub show_hud: bool,
    pub show_toolbar: bool,
    pub targets: Vec<HostTarget>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            bind_ip: Ipv4Addr::UNSPECIFIED,
            video_port: DEFAULT_VIDEO_PORT,
            control_port: DEFAULT_CONTROL_PORT,
            file_port: DEFAULT_FILE_PORT,
            rescue_port: DEFAULT_RESCUE_PORT,
            allowed_peers: Vec::new(),
            allowed_peers_explicit: false,
            auth_psk: String::new(),
            rescue_psk: String::new(),
            allow_remote_rescue: true,
            allow_remote_reboot: false,
            enable_agent_ipc: false,
            agent_port: DEFAULT_AGENT_PORT,
            agent_token: String::new(),
            rescue_host_service: "computer-mirror-host.service".into(),
            rescue_host_user: String::new(),
            codec: CodecChoice::Auto,
            fps: 60,
            bitrate_mbps: 20,
            max_bitrate_mbps: 35,
            fec_percent: 20,
            monitor_index: 0,
            privacy_curtain: true,
            lock_on_disconnect: true,
            disconnect_lock_grace_secs: 60,
            audio_enabled: true,
            audio_codec: AudioCodecChoice::Pcm,
            language: "auto".into(),
            allow_tearing: true,
            show_hud: true,
            show_toolbar: true,
            targets: Vec::new(),
        }
    }
}

fn strip_toml_comment(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => return raw[..i].trim(),
                _ => {}
            }
        }
    }
    raw.trim()
}

fn unescape_toml_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn escape_toml_string(val: &str) -> String {
    let mut out = String::with_capacity(val.len() + 2);
    out.push('"');
    for ch in val.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn parse_allowed_peers_array(raw_array: &str) -> (Vec<Ipv4Addr>, bool) {
    let inner = raw_array.trim().trim_start_matches('[').trim_end_matches(']').trim();
    if inner.is_empty() {
        return (Vec::new(), false);
    }
    let mut list = Vec::new();
    let mut saw_any_token = false;
    for token in inner.split(',') {
        let cleaned = unescape_toml_value(token);
        let t = cleaned.trim();
        if t.is_empty() {
            continue;
        }
        saw_any_token = true;
        if let Ok(ip) = t.parse::<Ipv4Addr>() {
            list.push(ip);
        }
    }
    (list, saw_any_token)
}

impl AppConfig {
    fn user_config_path() -> Option<PathBuf> {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return Some(
                PathBuf::from(appdata)
                    .join("ComputerMirror")
                    .join("computer-mirror.toml"),
            );
        }
        if let Ok(home) = std::env::var("HOME") {
            if cfg!(target_os = "macos") {
                return Some(
                    PathBuf::from(home)
                        .join("Library")
                        .join("Application Support")
                        .join("ComputerMirror")
                        .join("computer-mirror.toml"),
                );
            }
            return Some(
                PathBuf::from(home)
                    .join(".config")
                    .join("computer-mirror")
                    .join("computer-mirror.toml"),
            );
        }
        None
    }

    /// Unified config path lookup shared by both `load` and `save` to avoid split-brain.
    /// Priority: per-user config (takes precedence if previously saved due to read-only install dir)
    /// -> beside executable -> Windows ProgramData (service) -> CWD.
    pub fn default_path() -> PathBuf {
        if let Some(p) = Self::user_config_path() {
            if p.exists() {
                return p;
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let beside = dir.join("computer-mirror.toml");
                if beside.exists() {
                    return beside;
                }
            }
        }
        if let Ok(progdata) = std::env::var("ProgramData") {
            let p = PathBuf::from(progdata)
                .join("ComputerMirror")
                .join("computer-mirror.toml");
            if p.exists() {
                return p;
            }
        }
        #[cfg(unix)]
        {
            let etc = PathBuf::from("/etc/computer-mirror/computer-mirror.toml");
            if etc.exists() {
                return etc;
            }
        }
        PathBuf::from("computer-mirror.toml")
    }

    /// Loads ONLY file-backed settings (without merging `COMPUTER_MIRROR_*` env overrides).
    /// Use this before mutating & saving settings from UI dialogs so ephemeral env secrets
    /// like `COMPUTER_MIRROR_PSK` are never accidentally written to disk!
    pub fn load_file_only(path: Option<&Path>) -> Self {
        let mut cfg = Self::default();
        let target_path = path
            .map(PathBuf::from)
            .unwrap_or_else(Self::default_path);
        if let Ok(text) = fs::read_to_string(&target_path) {
            cfg.apply_toml(&text);
        }
        cfg
    }

    pub fn load(path: Option<&Path>) -> Self {
        let mut cfg = Self::load_file_only(path);
        cfg.apply_env();
        crate::i18n::init_from_config(&cfg.language);
        cfg
    }

    /// Indices into `self.targets` for remote machines only (automatically hides the local PC
    /// while preserving all entries in `self.targets` when saving shared configs).
    ///
    /// When this machine matches a CGNAT/Tailscale target IP (`100.64.0.0/10`), other CGNAT
    /// targets are checked strictly by their primary `ip` so a colliding hotel/office RFC 1918
    /// `lan_ip` on a traveling laptop can never falsely hide a reachable home host.
    pub fn remote_target_indices(&self) -> Vec<usize> {
        Self::filter_remote_target_indices(&self.targets, is_local_ipv4)
    }

    fn filter_remote_target_indices<F>(targets: &[HostTarget], is_local: F) -> Vec<usize>
    where
        F: Fn(Ipv4Addr) -> bool,
    {
        let has_local_cgnat = targets.iter().any(|t| is_cgnat_ip(t.ip) && is_local(t.ip));
        targets
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                if is_local(t.ip) {
                    return false;
                }
                if (!has_local_cgnat || !is_cgnat_ip(t.ip)) && t.lan_ip.is_some_and(&is_local) {
                    return false;
                }
                true
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Cloned remote targets excluding the local machine itself.
    pub fn remote_targets(&self) -> Vec<HostTarget> {
        self.remote_target_indices()
            .into_iter()
            .map(|i| self.targets[i].clone())
            .collect()
    }

    pub fn apply_env(&mut self) {
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_CODEC") {
            self.codec = CodecChoice::parse(&val);
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_BIND") {
            if let Ok(ip) = val.parse::<Ipv4Addr>() {
                self.bind_ip = ip;
            }
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_PSK") {
            self.auth_psk = val;
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_RESCUE_PSK") {
            self.rescue_psk = val;
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_ALLOW_REMOTE_RESCUE") {
            let v = val.trim().to_ascii_lowercase();
            self.allow_remote_rescue = !matches!(v.as_str(), "0" | "false" | "off" | "no");
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_ALLOW_REMOTE_REBOOT") {
            let v = val.trim().to_ascii_lowercase();
            self.allow_remote_reboot = matches!(v.as_str(), "1" | "true" | "on" | "yes");
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_RESCUE_PORT") {
            if let Ok(p) = val.parse::<u16>() {
                if p >= 1024 {
                    self.rescue_port = p;
                }
            }
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_AGENT_TOKEN") {
            if !val.trim().is_empty() {
                self.agent_token = val.trim().to_owned();
                self.enable_agent_ipc = true;
            }
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_AGENT_PORT") {
            if let Ok(p) = val.parse::<u16>() {
                if p >= 1024 {
                    self.agent_port = p;
                }
            }
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_FPS") {
            if let Ok(fps) = val.parse::<u16>() {
                self.fps = fps.clamp(30, 120);
            }
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_BITRATE") {
            if let Ok(mbps) = val.parse::<u16>() {
                self.bitrate_mbps = mbps.clamp(2, 100);
            }
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_FEC") {
            if let Ok(pct) = val.parse::<u8>() {
                self.fec_percent = pct.min(50);
            }
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_AUDIO") {
            let v = val.trim().to_ascii_lowercase();
            self.audio_enabled = !matches!(v.as_str(), "0" | "false" | "off" | "no");
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_AUDIO_CODEC") {
            self.audio_codec = AudioCodecChoice::parse(&val);
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_LOCK_GRACE_SECS") {
            if let Ok(secs) = val.parse::<u16>() {
                self.disconnect_lock_grace_secs = secs.min(600);
            }
        }
        if let Ok(val) = std::env::var("COMPUTER_MIRROR_LANG") {
            if !val.trim().is_empty() {
                self.language = crate::i18n::normalize_setting(&val).into();
            }
        }
        if let Ok(val) = std::env::var("CM_LANG") {
            if !val.trim().is_empty() {
                self.language = crate::i18n::normalize_setting(&val).into();
            }
        }
    }

    pub fn apply_toml(&mut self, text: &str) {
        let mut section = String::new();
        let mut custom_targets: Vec<HostTarget> = Vec::new();
        let mut saw_targets_block = false;
        let mut saw_control_port = false;
        let mut saw_file_port = false;
        let mut saw_rescue_port = false;
        let mut pending_peers: Option<String> = None;

        for raw_line in text.lines() {
            let line = strip_toml_comment(raw_line);
            if line.is_empty() {
                continue;
            }
            if let Some(ref mut acc) = pending_peers {
                acc.push(' ');
                acc.push_str(line);
                if line.contains(']') {
                    let full = pending_peers.take().unwrap();
                    let (list, explicit) = parse_allowed_peers_array(&full);
                    self.allowed_peers = list;
                    self.allowed_peers_explicit = explicit;
                }
                continue;
            }
            if line == "[[targets]]" {
                section = "target".into();
                saw_targets_block = true;
                custom_targets.push(HostTarget {
                    id: format!("host-{}", custom_targets.len() + 1),
                    name: "Remote PC".into(),
                    os: "Windows".into(),
                    ip: Ipv4Addr::LOCALHOST,
                    lan_ip: None,
                    port: self.video_port,
                    codec: self.codec,
                    fps: self.fps,
                    bitrate_mbps: self.bitrate_mbps,
                    match_viewer_resolution: true,
                    auth_psk: String::new(),
                });
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_ascii_lowercase();
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = unescape_toml_value(v);
            if section == "target" {
                if let Some(t) = custom_targets.last_mut() {
                    match key {
                        "id" => t.id = val,
                        "name" => t.name = val,
                        "os" => t.os = val,
                        "ip" => {
                            if let Ok(ip) = val.parse() {
                                t.ip = ip;
                            }
                        }
                        "lan_ip" => t.lan_ip = val.parse().ok(),
                        "port" => {
                            if let Ok(p) = val.parse() {
                                t.port = p;
                            }
                        }
                        "codec" => t.codec = CodecChoice::parse(&val),
                        "fps" => {
                            if let Ok(f) = val.parse::<u16>() {
                                t.fps = f.clamp(30, 120);
                            }
                        }
                        "bitrate_mbps" => {
                            if let Ok(b) = val.parse::<u16>() {
                                t.bitrate_mbps = b.clamp(2, 100);
                            }
                        }
                        "match_viewer_resolution" => {
                            t.match_viewer_resolution = val.eq_ignore_ascii_case("true");
                        }
                        "auth_psk" => t.auth_psk = val,
                        _ => {}
                    }
                }
                continue;
            }
            match key {
                "bind_ip" => {
                    if let Ok(ip) = val.parse() {
                        self.bind_ip = ip;
                    }
                }
                "video_port" => {
                    if let Ok(p) = val.parse::<u16>() {
                        self.video_port = p;
                        if !saw_control_port {
                            self.control_port = p.saturating_add(1);
                        }
                        if !saw_file_port {
                            self.file_port = p.saturating_add(2);
                        }
                        if !saw_rescue_port {
                            self.rescue_port = p.saturating_add(3);
                        }
                    }
                }
                "control_port" => {
                    if let Ok(p) = val.parse() {
                        self.control_port = p;
                        saw_control_port = true;
                    }
                }
                "file_port" => {
                    if let Ok(p) = val.parse() {
                        self.file_port = p;
                        saw_file_port = true;
                    }
                }
                "rescue_port" => {
                    if let Ok(p) = val.parse() {
                        self.rescue_port = p;
                        saw_rescue_port = true;
                    }
                }
                "allowed_peers" => {
                    let trimmed_v = v.trim();
                    if trimmed_v.starts_with('[') && !trimmed_v.contains(']') {
                        pending_peers = Some(trimmed_v.to_owned());
                    } else {
                        let (list, explicit) = parse_allowed_peers_array(trimmed_v);
                        self.allowed_peers = list;
                        self.allowed_peers_explicit = explicit;
                    }
                }
                "auth_psk" => self.auth_psk = val,
                "rescue_psk" => self.rescue_psk = val,
                "allow_remote_rescue" => {
                    self.allow_remote_rescue = val.eq_ignore_ascii_case("true");
                }
                "allow_remote_reboot" => {
                    self.allow_remote_reboot = val.eq_ignore_ascii_case("true");
                }
                "enable_agent_ipc" => {
                    self.enable_agent_ipc = val.eq_ignore_ascii_case("true");
                }
                "agent_port" => {
                    if let Ok(p) = val.parse::<u16>() {
                        if p >= 1024 {
                            self.agent_port = p;
                        }
                    }
                }
                "agent_token" => {
                    self.agent_token = val;
                }
                "rescue_host_service" => self.rescue_host_service = val,
                "rescue_host_user" => self.rescue_host_user = val,
                "codec" => self.codec = CodecChoice::parse(&val),
                "fps" => {
                    if let Ok(f) = val.parse::<u16>() {
                        self.fps = f.clamp(30, 120);
                    }
                }
                "bitrate_mbps" => {
                    if let Ok(b) = val.parse::<u16>() {
                        self.bitrate_mbps = b.clamp(2, 100);
                    }
                }
                "max_bitrate_mbps" => {
                    if let Ok(b) = val.parse::<u16>() {
                        self.max_bitrate_mbps = b.clamp(4, 150);
                    }
                }
                "fec_percent" => {
                    if let Ok(f) = val.parse::<u8>() {
                        self.fec_percent = f.min(50);
                    }
                }
                "monitor_index" => {
                    if let Ok(m) = val.parse::<u8>() {
                        self.monitor_index = m;
                    }
                }
                "privacy_curtain" => self.privacy_curtain = val.eq_ignore_ascii_case("true"),
                "lock_on_disconnect" => self.lock_on_disconnect = val.eq_ignore_ascii_case("true"),
                "disconnect_lock_grace_secs" => {
                    if let Ok(secs) = val.parse::<u16>() {
                        self.disconnect_lock_grace_secs = secs.min(600);
                    }
                }
                "audio_enabled" => self.audio_enabled = val.eq_ignore_ascii_case("true"),
                "audio_codec" => self.audio_codec = AudioCodecChoice::parse(&val),
                "language" => self.language = crate::i18n::normalize_setting(&val).into(),
                "allow_tearing" => self.allow_tearing = val.eq_ignore_ascii_case("true"),
                "show_hud" => self.show_hud = val.eq_ignore_ascii_case("true"),
                "show_toolbar" => self.show_toolbar = val.eq_ignore_ascii_case("true"),
                _ => {}
            }
        }
        // Fail closed if a multiline `allowed_peers = [` array was left unclosed!
        if let Some(unclosed) = pending_peers {
            let (list, _) = parse_allowed_peers_array(&unclosed);
            self.allowed_peers = list;
            self.allowed_peers_explicit = true;
        }
        if saw_targets_block {
            self.targets = custom_targets;
        }
    }

    pub fn peer_policy(&self) -> PeerPolicy {
        PeerPolicy {
            allowed_peers: self.allowed_peers.clone(),
            explicit: self.allowed_peers_explicit,
        }
    }

    pub fn is_peer_allowed(&self, ip: Ipv4Addr) -> bool {
        self.peer_policy().is_allowed(ip)
    }

    /// Returns the effective PSK used for Out-of-Band Rescue (`CMR2`) authentication:
    /// prefers dedicated `rescue_psk` if set, otherwise falls back to `auth_psk`.
    pub fn effective_rescue_psk(&self) -> &str {
        if !self.rescue_psk.is_empty() {
            &self.rescue_psk
        } else {
            &self.auth_psk
        }
    }

    pub fn save_path() -> PathBuf {
        let existing = Self::default_path();
        if existing.exists() {
            return existing;
        }
        // On macOS (especially inside signed `.app/Contents/MacOS/` bundles), NEVER write
        // computer-mirror.toml inside the executable bundle — always default to Application Support!
        if cfg!(target_os = "macos") {
            if let Some(user_p) = Self::user_config_path() {
                return user_p;
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let is_macos_bundle = dir
                    .to_string_lossy()
                    .replace('\\', "/")
                    .ends_with(".app/Contents/MacOS");
                if !is_macos_bundle {
                    return dir.join("computer-mirror.toml");
                }
            }
        }
        Self::user_config_path().unwrap_or_else(|| PathBuf::from("computer-mirror.toml"))
    }

    pub fn to_toml(&self) -> String {
        let peers = self
            .allowed_peers
            .iter()
            .map(|ip| format!("\"{ip}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let mut out = format!(
            "# Computer Mirror v2.0 Configuration\n\
# Place computer-mirror.toml next to the executable or in your user config directory.\n\n\
[host]\n\
bind_ip = \"{}\"\n\
video_port = {}\n\
control_port = {}\n\
file_port = {}\n\
rescue_port = {}\n\
allowed_peers = [{}]\n\
auth_psk = {}\n\
allow_remote_rescue = {}\n\
allow_remote_reboot = {}\n\
codec = \"{}\"\n\
fps = {}\n\
bitrate_mbps = {}\n\
max_bitrate_mbps = {}\n\
fec_percent = {}\n\
monitor_index = {}\n\
privacy_curtain = {}\n\
lock_on_disconnect = {}\n\
disconnect_lock_grace_secs = {}\n\
audio_enabled = {}\n\
audio_codec = \"{}\"\n",
            self.bind_ip,
            self.video_port,
            self.control_port,
            self.file_port,
            self.rescue_port,
            peers,
            escape_toml_string(&self.auth_psk),
            self.allow_remote_rescue,
            self.allow_remote_reboot,
            self.codec.as_str(),
            self.fps,
            self.bitrate_mbps,
            self.max_bitrate_mbps,
            self.fec_percent,
            self.monitor_index,
            self.privacy_curtain,
            self.lock_on_disconnect,
            self.disconnect_lock_grace_secs,
            self.audio_enabled,
            self.audio_codec.as_str(),
        );
        if !self.rescue_psk.is_empty() {
            out.push_str(&format!(
                "rescue_psk = {}\n",
                escape_toml_string(&self.rescue_psk)
            ));
        }
        if !self.rescue_host_service.is_empty()
            && self.rescue_host_service != "computer-mirror-host.service"
        {
            out.push_str(&format!(
                "rescue_host_service = {}\n",
                escape_toml_string(&self.rescue_host_service)
            ));
        }
        if !self.rescue_host_user.is_empty() {
            out.push_str(&format!(
                "rescue_host_user = {}\n",
                escape_toml_string(&self.rescue_host_user)
            ));
        }
        out.push_str(&format!(
            "\n[viewer]\n\
language = \"{}\"\n\
allow_tearing = {}\n\
show_hud = {}\n\
show_toolbar = {}\n",
            crate::i18n::normalize_setting(&self.language),
            self.allow_tearing,
            self.show_hud,
            self.show_toolbar,
        ));
        for t in &self.targets {
            out.push_str(&format!(
                "\n[[targets]]\nid = {}\nname = {}\nos = {}\nip = \"{}\"\n",
                escape_toml_string(&t.id),
                escape_toml_string(&t.name),
                escape_toml_string(&t.os),
                t.ip
            ));
            if let Some(lan) = t.lan_ip {
                out.push_str(&format!("lan_ip = \"{lan}\"\n"));
            }
            out.push_str(&format!(
                "port = {}\ncodec = \"{}\"\nfps = {}\nbitrate_mbps = {}\nmatch_viewer_resolution = {}\n",
                t.port,
                t.codec.as_str(),
                t.fps,
                t.bitrate_mbps,
                t.match_viewer_resolution
            ));
            if !t.auth_psk.is_empty() {
                out.push_str(&format!("auth_psk = {}\n", escape_toml_string(&t.auth_psk)));
            }
        }
        out
    }

    fn write_restricted(path: &Path, content: &str) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)?;
            f.write_all(content.as_bytes())?;
            let _ = fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
            return Ok(());
        }
        #[cfg(not(unix))]
        {
            fs::write(path, content)
        }
    }

    pub fn save(&self, path: Option<&Path>) -> std::io::Result<PathBuf> {
        let content = self.to_toml();
        let dest = path.map(PathBuf::from).unwrap_or_else(Self::save_path);
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        match Self::write_restricted(&dest, &content) {
            Ok(()) => Ok(dest),
            Err(e) if path.is_none() => {
                if let Some(fallback) = Self::user_config_path() {
                    if fallback != dest {
                        if let Some(parent) = fallback.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        Self::write_restricted(&fallback, &content)?;
                        return Ok(fallback);
                    }
                }
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    pub fn sample_toml() -> &'static str {
        include_str!("../packaging/computer-mirror.example.toml")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sample_toml_cleanly() {
        let mut cfg = AppConfig::default();
        cfg.apply_toml(AppConfig::sample_toml());
        assert_eq!(cfg.bind_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(cfg.video_port, 48760);
        assert_eq!(cfg.control_port, 48761);
        assert_eq!(cfg.file_port, 48762);
        assert_eq!(cfg.rescue_port, 48763);
        assert!(cfg.allow_remote_rescue);
        assert!(!cfg.allow_remote_reboot);
        assert_eq!(cfg.bitrate_mbps, 20);
        assert_eq!(cfg.fec_percent, 20);
        assert_eq!(cfg.targets.len(), 3);
        assert_eq!(cfg.targets[0].id, "windows-pc");
        assert_eq!(cfg.targets[1].id, "my-mac");
        assert_eq!(cfg.targets[2].id, "ubuntu-pc");
        assert!(cfg.allowed_peers.is_empty());
        assert!(!cfg.allowed_peers_explicit);
        assert!(cfg.privacy_curtain);
        assert!(cfg.lock_on_disconnect);
        assert_eq!(cfg.disconnect_lock_grace_secs, 60);
        assert!(cfg.audio_enabled);
        assert_eq!(cfg.audio_codec, AudioCodecChoice::Pcm);
        assert_eq!(cfg.language, "auto");
        assert!(cfg.show_toolbar);
    }

    #[test]
    fn default_peer_policy_allows_private_and_vpn_but_blocks_public_wan() {
        let cfg = AppConfig::default();
        assert!(cfg.allowed_peers.is_empty());
        assert!(cfg.is_peer_allowed(Ipv4Addr::LOCALHOST));
        assert!(cfg.is_peer_allowed(Ipv4Addr::new(192, 168, 1, 50)));
        assert!(cfg.is_peer_allowed(Ipv4Addr::new(10, 0, 0, 42)));
        assert!(cfg.is_peer_allowed(Ipv4Addr::new(172, 16, 5, 9)));
        assert!(cfg.is_peer_allowed(Ipv4Addr::new(100, 64, 0, 10)));
        assert!(cfg.is_peer_allowed(Ipv4Addr::new(100, 127, 255, 254)));
        assert!(!cfg.is_peer_allowed(Ipv4Addr::new(8, 8, 8, 8)));
        assert!(!cfg.is_peer_allowed(Ipv4Addr::new(1, 1, 1, 1)));
        assert!(!cfg.is_peer_allowed(Ipv4Addr::new(100, 63, 255, 254)));
        assert!(!cfg.is_peer_allowed(Ipv4Addr::new(100, 128, 0, 1)));

        let mut restricted = AppConfig::default();
        restricted.allowed_peers = vec![Ipv4Addr::new(100, 64, 0, 5)];
        restricted.allowed_peers_explicit = true;
        assert!(restricted.is_peer_allowed(Ipv4Addr::new(100, 64, 0, 5)));
        assert!(restricted.is_peer_allowed(Ipv4Addr::LOCALHOST));
        assert!(!restricted.is_peer_allowed(Ipv4Addr::new(192, 168, 1, 50)));
        assert!(!restricted.is_peer_allowed(Ipv4Addr::new(100, 64, 0, 6)));
    }

    #[test]
    fn multiline_and_malformed_allowed_peers_fail_closed() {
        let mut multi = AppConfig::default();
        multi.apply_toml(
            r#"
            [host]
            allowed_peers = [
                "100.64.0.10",
                "192.168.1.50", # laptop
            ]
            "#,
        );
        assert!(multi.allowed_peers_explicit);
        assert_eq!(
            multi.allowed_peers,
            vec![Ipv4Addr::new(100, 64, 0, 10), Ipv4Addr::new(192, 168, 1, 50)]
        );
        assert!(multi.is_peer_allowed(Ipv4Addr::new(100, 64, 0, 10)));
        assert!(!multi.is_peer_allowed(Ipv4Addr::new(192, 168, 1, 99)));

        // Typo in explicit allowlist must fail CLOSED (NOT open all LAN/VPN!)
        let mut typo = AppConfig::default();
        typo.apply_toml(
            r#"
            [host]
            allowed_peers = ["100.64.0.999"]
            "#,
        );
        assert!(typo.allowed_peers_explicit);
        assert!(typo.allowed_peers.is_empty());
        assert!(!typo.is_peer_allowed(Ipv4Addr::new(192, 168, 1, 50)));
        assert!(!typo.is_peer_allowed(Ipv4Addr::new(100, 64, 0, 10)));
        assert!(typo.is_peer_allowed(Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn roundtrips_preferences_and_special_psk_chars_through_to_toml() {
        let mut cfg = AppConfig::default();
        cfg.auth_psk = r#"P@ss#word "quoted" \slash"#.into();
        cfg.rescue_psk = "rescue#key".into();
        cfg.allow_remote_rescue = true;
        cfg.allow_remote_reboot = true;
        cfg.rescue_port = 49103;
        cfg.rescue_host_user = "desktop-user".into();
        cfg.rescue_host_service = "custom-mirror.service".into();
        cfg.privacy_curtain = false;
        cfg.lock_on_disconnect = false;
        cfg.disconnect_lock_grace_secs = 120;
        cfg.audio_enabled = false;
        cfg.audio_codec = AudioCodecChoice::Adpcm;
        cfg.language = "en".into();
        cfg.show_toolbar = false;
        cfg.show_hud = false;
        cfg.allow_tearing = false;
        cfg.targets.push(HostTarget {
            id: "dev-box".into(),
            name: "Work #1 \"Main\"".into(),
            os: "Windows".into(),
            ip: Ipv4Addr::new(100, 64, 1, 2),
            lan_ip: Some(Ipv4Addr::new(192, 168, 1, 20)),
            port: 48760,
            codec: CodecChoice::Hevc,
            fps: 120,
            bitrate_mbps: 30,
            match_viewer_resolution: false,
            auth_psk: "target#secret\"!".into(),
        });

        let serialized = cfg.to_toml();
        let mut reloaded = AppConfig::default();
        reloaded.apply_toml(&serialized);

        assert_eq!(reloaded.auth_psk, cfg.auth_psk);
        assert_eq!(reloaded.rescue_psk, cfg.rescue_psk);
        assert_eq!(reloaded.rescue_port, cfg.rescue_port);
        assert!(reloaded.allow_remote_rescue);
        assert!(reloaded.allow_remote_reboot);
        assert_eq!(reloaded.rescue_host_user, "desktop-user");
        assert_eq!(reloaded.rescue_host_service, "custom-mirror.service");
        assert!(!reloaded.privacy_curtain);
        assert!(!reloaded.lock_on_disconnect);
        assert_eq!(reloaded.disconnect_lock_grace_secs, 120);
        assert!(!reloaded.audio_enabled);
        assert_eq!(reloaded.audio_codec, AudioCodecChoice::Adpcm);
        assert_eq!(reloaded.language, "en");
        assert!(!reloaded.show_toolbar);
        assert!(!reloaded.show_hud);
        assert!(!reloaded.allow_tearing);
        assert_eq!(reloaded.targets, cfg.targets);
    }

    #[test]
    fn is_local_ipv4_excludes_loopback_and_unowned_ips() {
        assert!(!is_local_ipv4(Ipv4Addr::LOCALHOST));
        assert!(!is_local_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(!is_local_ipv4(Ipv4Addr::BROADCAST));
        assert!(!is_local_ipv4(Ipv4Addr::new(224, 0, 0, 1)));
        assert!(!is_local_ipv4(Ipv4Addr::new(192, 0, 2, 42)));
        assert!(!is_local_ipv4(Ipv4Addr::new(198, 51, 100, 7)));
    }

    #[test]
    fn remote_target_indices_hides_self_without_false_positive_on_travel_lan_collision() {
        let mk = |id: &str, ip: Ipv4Addr, lan_ip: Option<Ipv4Addr>| HostTarget {
            id: id.into(),
            name: id.into(),
            os: "Windows".into(),
            ip,
            lan_ip,
            port: 48760,
            codec: CodecChoice::Auto,
            fps: 60,
            bitrate_mbps: 20,
            match_viewer_resolution: true,
            auth_psk: String::new(),
        };
        let targets = vec![
            mk("home-pc", Ipv4Addr::new(100, 64, 0, 10), Some(Ipv4Addr::new(192, 168, 1, 50))),
            mk("mac", Ipv4Addr::new(100, 64, 0, 20), Some(Ipv4Addr::new(192, 168, 1, 60))),
            mk("laptop", Ipv4Addr::new(100, 64, 0, 30), Some(Ipv4Addr::new(192, 168, 1, 70))),
            mk("loopback", Ipv4Addr::LOCALHOST, None),
        ];

        // Laptop is on hotel Wi-Fi that assigned 192.168.1.50 (same as home-pc's home LAN IP),
        // while Tailscale identifies it unambiguously as 100.64.0.30.
        let local_ips = [Ipv4Addr::new(100, 64, 0, 30), Ipv4Addr::new(192, 168, 1, 50)];
        let kept = AppConfig::filter_remote_target_indices(&targets, |ip| local_ips.contains(&ip));
        // Only "laptop" (index 2) is hidden; "home-pc" (0), "mac" (1), and "loopback" (3) stay visible!
        assert_eq!(kept, vec![0, 1, 3]);

        // When Tailscale is offline on home LAN (only 192.168.1.70 is local), lan_ip still hides self!
        let lan_only = [Ipv4Addr::new(192, 168, 1, 70)];
        let kept_lan = AppConfig::filter_remote_target_indices(&targets, |ip| lan_only.contains(&ip));
        assert_eq!(kept_lan, vec![0, 1, 3]);
    }
}
