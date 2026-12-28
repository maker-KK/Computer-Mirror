//! Out-of-Band Rescue & Remote Recovery Protocol (`CMR2`) for Computer Mirror v2.
//!
//! Runs on a dedicated lightweight UDP port (default `48763` = `video_port + 3`) inside an
//! independent privileged supervisor (`ComputerMirrorService` Session 0 on Windows,
//! `computer-mirror-rescue.service` root systemd daemon on Ubuntu/Linux, or in-process fallback)
//! so remote recovery (`StatusPing`, `RestartHost`, `RebootGraceful`, `RebootForce`) continues
//! to work even when the display capture / GPU encoder / host session worker is completely hung.
//!
//! Security model (fail-closed, zero external crypto dependencies):
//! - Reuses `crate::auth` FIPS 180-4 SHA-256 + RFC 2104 HMAC-SHA256 with a dedicated domain
//!   separator (`ComputerMirror-v2-RescueAuth-v2\0`), 128-bit CSPRNG salt, ±120s timestamp window,
//!   and a 270s `ReplayGuard`.
//! - Enforces the same `PeerPolicy` (private LAN / Tailscale `100.64.0.0/10` / explicit
//!   `allowed_peers` / loopback; public WAN dropped silently).
//! - Remote OS reboot (`RebootGraceful`, `RebootForce`) is **opt-in** (`allow_remote_reboot = true`)
//!   and **fails closed** unless either a PSK (`rescue_psk` or `auth_psk`) is configured, or the
//!   caller is explicitly listed in `allowed_peers` (or loopback).
//! - Exactly-once execution over UDP via a bounded idempotent ACK cache keyed by `(peer_ip, salt)`:
//!   duplicate retransmissions receive the cached ACK without re-triggering the action.

use crate::auth::{
    ct_eq, hmac_sha256, unix_timestamp_secs, ReplayGuard, HELLO_AUTH_MAX_SKEW_SECS,
};
use crate::config::AppConfig;
use crate::i18n::{is_korean, tr};
use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub const RESCUE_MAGIC: [u8; 4] = *b"CMR2";
pub const RESCUE_VERSION: u8 = 2;
pub const RESCUE_REQ_LEN: usize = 56;
pub const RESCUE_RESP_MIN_LEN: usize = 26;
pub const RESCUE_MAX_MSG_LEN: usize = 160;

const RESCUE_AUTH_DOMAIN: &[u8] = b"ComputerMirror-v2-RescueAuth-v2\0";
const ACK_CACHE_TTL: Duration = Duration::from_secs(30);
const ACK_CACHE_CAPACITY: usize = 64;
const RESTART_COOLDOWN: Duration = Duration::from_secs(10);
const REBOOT_COOLDOWN: Duration = Duration::from_secs(30);
const CONFIG_RELOAD_INTERVAL: Duration = Duration::from_secs(2);

/// Capability / live-status bitflags carried in `RescueResponse::caps`.
pub const CAP_WORKER_ALIVE: u8 = 1 << 0;
pub const CAP_WORKER_HEALTHY: u8 = 1 << 1;
pub const CAP_PRIVILEGED: u8 = 1 << 2;
pub const CAP_REBOOT_ALLOWED: u8 = 1 << 3;
pub const CAP_PSK_CONFIGURED: u8 = 1 << 4;
pub const CAP_IS_SUPERVISOR: u8 = 1 << 5;

/// Derives the default Out-of-Band Rescue UDP port from a host's video port (`video_port + 3`).
pub fn rescue_port_for_video_port(video_port: u16) -> u16 {
    video_port.saturating_add(3)
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RescueOp {
    /// Read-only health/status probe (worker liveness, supervisor status, uptime, capabilities).
    StatusPing = 0x01,
    /// Restart the host streaming worker/service without rebooting the OS.
    RestartHost = 0x10,
    /// Graceful OS reboot (`systemctl reboot` / `InitiateSystemShutdownExW(force=false)`).
    RebootGraceful = 0x20,
    /// Emergency forced OS reboot (`systemctl --force` -> `reboot -f` -> SysRq / `force=true`).
    RebootForce = 0x21,
}

impl RescueOp {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::StatusPing),
            0x10 => Some(Self::RestartHost),
            0x20 => Some(Self::RebootGraceful),
            0x21 => Some(Self::RebootForce),
            _ => None,
        }
    }

    pub fn is_reboot(self) -> bool {
        matches!(self, Self::RebootGraceful | Self::RebootForce)
    }

    pub fn is_mutating(self) -> bool {
        !matches!(self, Self::StatusPing)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::StatusPing => tr("Status check", "상태 진단"),
            Self::RestartHost => tr("Restart host", "호스트 재시작"),
            Self::RebootGraceful => tr("Remote OS reboot (graceful)", "원격 OS 재부팅 (안전)"),
            Self::RebootForce => tr("Remote OS force reboot", "원격 OS 강제 재부팅"),
        }
    }

    pub fn label_ko(self) -> &'static str {
        self.label()
    }

    pub fn cli_name(self) -> &'static str {
        match self {
            Self::StatusPing => "status",
            Self::RestartHost => "restart",
            Self::RebootGraceful => "reboot",
            Self::RebootForce => "force-reboot",
        }
    }

    pub fn parse_cli(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "status" | "ping" | "check" => Some(Self::StatusPing),
            "restart" | "restart-host" | "worker" => Some(Self::RestartHost),
            "reboot" | "reboot-graceful" | "soft-reboot" => Some(Self::RebootGraceful),
            "force-reboot" | "reboot-force" | "hard-reboot" | "force" => Some(Self::RebootForce),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RescueStatus {
    Ok = 0,
    Disabled = 1,
    AuthRequired = 2,
    ReplayOrSkew = 3,
    RateLimited = 4,
    PermissionDenied = 5,
    Failed = 6,
}

impl RescueStatus {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Ok),
            1 => Some(Self::Disabled),
            2 => Some(Self::AuthRequired),
            3 => Some(Self::ReplayOrSkew),
            4 => Some(Self::RateLimited),
            5 => Some(Self::PermissionDenied),
            6 => Some(Self::Failed),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => tr("OK", "성공"),
            Self::Disabled => tr("Disabled", "비활성화됨"),
            Self::AuthRequired => tr("Authentication required/failed", "인증 필요/실패"),
            Self::ReplayOrSkew => tr("Clock skew or replay rejected", "시간 오차/재전송 거부"),
            Self::RateLimited => tr("Cooldown active", "쿨다운 대기 중"),
            Self::PermissionDenied => tr("Insufficient OS privileges", "OS 권한 부족"),
            Self::Failed => tr("Execution failed", "실행 실패"),
        }
    }

    pub fn label_ko(self) -> &'static str {
        self.label()
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RescueOsKind {
    Unknown = 0,
    Windows = 1,
    MacOs = 2,
    Linux = 3,
}

impl RescueOsKind {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Windows,
            2 => Self::MacOs,
            3 => Self::Linux,
            _ => Self::Unknown,
        }
    }

    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::Unknown
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::MacOs => "macOS",
            Self::Linux => "Linux/Ubuntu",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RescueRequest {
    pub op: RescueOp,
    pub flags: u8,
    pub req_id: u64,
    pub timestamp_secs: u64,
    pub salt: [u8; 16],
    pub hmac_tag: [u8; 16],
}

fn compute_rescue_tag(psk: &str, prefix_40: &[u8]) -> [u8; 16] {
    debug_assert_eq!(prefix_40.len(), 40);
    let mut msg = Vec::with_capacity(RESCUE_AUTH_DOMAIN.len() + 40);
    msg.extend_from_slice(RESCUE_AUTH_DOMAIN);
    msg.extend_from_slice(prefix_40);
    let mac = hmac_sha256(psk.as_bytes(), &msg);
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&mac[..16]);
    tag
}

impl RescueRequest {
    pub fn new_signed(op: RescueOp, psk: &str) -> io::Result<Self> {
        let mut rand_buf = [0u8; 24];
        getrandom::fill(&mut rand_buf).map_err(|_| io::Error::other("CSPRNG failed"))?;
        let req_id = u64::from_be_bytes(rand_buf[0..8].try_into().unwrap());
        let salt: [u8; 16] = rand_buf[8..24].try_into().unwrap();
        let timestamp_secs = unix_timestamp_secs();
        Ok(Self::build_with_parts(op, 0, req_id, timestamp_secs, salt, psk))
    }

    pub fn build_with_parts(
        op: RescueOp,
        flags: u8,
        req_id: u64,
        timestamp_secs: u64,
        salt: [u8; 16],
        psk: &str,
    ) -> Self {
        let mut req = Self {
            op,
            flags,
            req_id,
            timestamp_secs,
            salt,
            hmac_tag: [0u8; 16],
        };
        if !psk.is_empty() {
            let wire = req.encode();
            req.hmac_tag = compute_rescue_tag(psk, &wire[..40]);
        }
        req
    }

    pub fn encode(&self) -> [u8; RESCUE_REQ_LEN] {
        let mut out = [0u8; RESCUE_REQ_LEN];
        out[0..4].copy_from_slice(&RESCUE_MAGIC);
        out[4] = RESCUE_VERSION;
        out[5] = self.op as u8;
        out[6] = self.flags;
        out[7] = 0;
        out[8..16].copy_from_slice(&self.req_id.to_be_bytes());
        out[16..24].copy_from_slice(&self.timestamp_secs.to_be_bytes());
        out[24..40].copy_from_slice(&self.salt);
        out[40..56].copy_from_slice(&self.hmac_tag);
        out
    }

    pub fn decode(pkt: &[u8]) -> Option<Self> {
        if pkt.len() < RESCUE_REQ_LEN || pkt[0..4] != RESCUE_MAGIC || pkt[4] != RESCUE_VERSION {
            return None;
        }
        let op = RescueOp::from_u8(pkt[5])?;
        Some(Self {
            op,
            flags: pkt[6],
            req_id: u64::from_be_bytes(pkt[8..16].try_into().ok()?),
            timestamp_secs: u64::from_be_bytes(pkt[16..24].try_into().ok()?),
            salt: pkt[24..40].try_into().ok()?,
            hmac_tag: pkt[40..56].try_into().ok()?,
        })
    }

    /// Verifies the HMAC-SHA256 tag and wall-clock skew against `psk`.
    pub fn verify_psk(&self, psk: &str, now_unix_secs: u64) -> Result<(), RescueStatus> {
        if psk.is_empty() {
            return Ok(());
        }
        if now_unix_secs == 0 || self.timestamp_secs == 0 {
            return Err(RescueStatus::ReplayOrSkew);
        }
        if now_unix_secs.abs_diff(self.timestamp_secs) > HELLO_AUTH_MAX_SKEW_SECS {
            return Err(RescueStatus::ReplayOrSkew);
        }
        let wire = self.encode();
        let expected = compute_rescue_tag(psk, &wire[..40]);
        if !ct_eq(&expected, &self.hmac_tag) {
            return Err(RescueStatus::AuthRequired);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RescueResponse {
    pub op: RescueOp,
    pub status: RescueStatus,
    pub caps: u8,
    pub req_id: u64,
    pub os_kind: RescueOsKind,
    pub uptime_secs: u64,
    pub message: String,
}

impl RescueResponse {
    pub fn worker_alive(&self) -> bool {
        (self.caps & CAP_WORKER_ALIVE) != 0
    }

    pub fn worker_healthy(&self) -> bool {
        (self.caps & CAP_WORKER_HEALTHY) != 0
    }

    pub fn privileged(&self) -> bool {
        (self.caps & CAP_PRIVILEGED) != 0
    }

    pub fn reboot_allowed(&self) -> bool {
        (self.caps & CAP_REBOOT_ALLOWED) != 0
    }

    pub fn psk_configured(&self) -> bool {
        (self.caps & CAP_PSK_CONFIGURED) != 0
    }

    pub fn is_supervisor(&self) -> bool {
        (self.caps & CAP_IS_SUPERVISOR) != 0
    }

    pub fn encode(&self) -> Vec<u8> {
        let msg_bytes = truncate_utf8(&self.message, RESCUE_MAX_MSG_LEN);
        let mut out = Vec::with_capacity(RESCUE_RESP_MIN_LEN + msg_bytes.len());
        out.extend_from_slice(&RESCUE_MAGIC);
        out.push(RESCUE_VERSION);
        out.push(self.op as u8);
        out.push(self.status as u8);
        out.push(self.caps);
        out.extend_from_slice(&self.req_id.to_be_bytes());
        out.push(self.os_kind as u8);
        out.push(msg_bytes.len() as u8);
        out.extend_from_slice(&self.uptime_secs.to_be_bytes());
        out.extend_from_slice(msg_bytes);
        out
    }

    pub fn decode(pkt: &[u8]) -> Option<Self> {
        if pkt.len() < RESCUE_RESP_MIN_LEN
            || pkt[0..4] != RESCUE_MAGIC
            || pkt[4] != RESCUE_VERSION
        {
            return None;
        }
        let op = RescueOp::from_u8(pkt[5])?;
        let status = RescueStatus::from_u8(pkt[6])?;
        let caps = pkt[7];
        let req_id = u64::from_be_bytes(pkt[8..16].try_into().ok()?);
        let os_kind = RescueOsKind::from_u8(pkt[16]);
        let msg_len = usize::from(pkt[17]);
        let uptime_secs = u64::from_be_bytes(pkt[18..26].try_into().ok()?);
        if msg_len > RESCUE_MAX_MSG_LEN || pkt.len() < RESCUE_RESP_MIN_LEN + msg_len {
            return None;
        }
        let message =
            String::from_utf8_lossy(&pkt[RESCUE_RESP_MIN_LEN..RESCUE_RESP_MIN_LEN + msg_len])
                .into_owned();
        Some(Self {
            op,
            status,
            caps,
            req_id,
            os_kind,
            uptime_secs,
            message,
        })
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &[u8] {
    let bytes = s.as_bytes();
    if bytes.len() <= max_bytes {
        return bytes;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &bytes[..end]
}

/// Live health snapshot reported by a platform-specific Rescue backend.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkerHealthSnapshot {
    pub worker_alive: bool,
    pub worker_healthy: bool,
    pub privileged: bool,
    pub is_supervisor: bool,
}

/// Platform-specific hooks plugged into the shared `RescueServer`.
pub trait RescueBackend: Send + Sync + 'static {
    fn os_kind(&self) -> RescueOsKind {
        RescueOsKind::current()
    }

    fn health_snapshot(&self) -> WorkerHealthSnapshot;

    fn uptime_secs(&self) -> u64 {
        os_uptime_secs()
    }

    /// Whether this process currently has sufficient OS privileges to reboot the machine.
    fn can_reboot(&self) -> bool {
        self.health_snapshot().privileged
    }

    /// Triggers a host worker/service restart (must be quick or spawn a detached task).
    fn restart_host(&self, cfg: &AppConfig) -> Result<String, String>;

    /// Triggers an OS reboot (`force = true` uses forceful / emergency escalation).
    fn reboot_os(&self, force: bool, cfg: &AppConfig) -> Result<String, String>;

    fn log(&self, msg: &str) {
        eprintln!("{msg}");
    }
}

/// Best-effort OS uptime in seconds (used by viewers to verify reboot completion).
pub fn os_uptime_secs() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = std::fs::read_to_string("/proc/uptime") {
            if let Some(first) = raw.split_whitespace().next() {
                if let Ok(secs) = first.parse::<f64>() {
                    return secs.max(0.0) as u64;
                }
            }
        }
        return 0;
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetTickCount64() -> u64;
        }
        return unsafe { GetTickCount64() / 1000 };
    }
    #[cfg(target_os = "macos")]
    {
        // Use sysctl kern.boottime via `sysctl -n kern.boottime` fallback-free minimal parser,
        // or return 0 if unavailable.
        if let Ok(out) = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.boottime"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(pos) = text.find("sec = ") {
                let rest = &text[pos + 6..];
                let num_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(boot_sec) = num_str.parse::<u64>() {
                    return unix_timestamp_secs().saturating_sub(boot_sec);
                }
            }
        }
        return 0;
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        0
    }
}

/// Overrides applied on top of disk config reloads (for CLI flags / loopback tests).
#[derive(Debug, Clone, Default)]
pub struct RescueConfigOverrides {
    pub config_path: Option<PathBuf>,
    pub bind_ip: Option<Ipv4Addr>,
    pub rescue_port: Option<u16>,
    pub auth_psk: Option<String>,
    pub rescue_psk: Option<String>,
    pub allow_remote_rescue: Option<bool>,
    pub allow_remote_reboot: Option<bool>,
    pub loopback_only: bool,
}

impl RescueConfigOverrides {
    fn apply(&self, cfg: &mut AppConfig) {
        if let Some(ip) = self.bind_ip {
            cfg.bind_ip = ip;
        }
        if let Some(p) = self.rescue_port {
            cfg.rescue_port = p;
        }
        if let Some(ref psk) = self.auth_psk {
            cfg.auth_psk = psk.clone();
        }
        if let Some(ref rpsk) = self.rescue_psk {
            cfg.rescue_psk = rpsk.clone();
        }
        if let Some(v) = self.allow_remote_rescue {
            cfg.allow_remote_rescue = v;
        }
        if let Some(v) = self.allow_remote_reboot {
            cfg.allow_remote_reboot = v;
        }
        if self.loopback_only {
            cfg.bind_ip = Ipv4Addr::LOCALHOST;
        }
    }
}

struct LiveConfig {
    cfg: AppConfig,
    overrides: RescueConfigOverrides,
    resolved_path: PathBuf,
    last_mtime: Option<SystemTime>,
    last_checked: Instant,
}

impl LiveConfig {
    fn new(initial: AppConfig, overrides: RescueConfigOverrides) -> Self {
        let resolved_path = overrides
            .config_path
            .clone()
            .unwrap_or_else(AppConfig::default_path);
        let last_mtime = std::fs::metadata(&resolved_path)
            .ok()
            .and_then(|m| m.modified().ok());
        let mut cfg = initial;
        overrides.apply(&mut cfg);
        Self {
            cfg,
            overrides,
            resolved_path,
            last_mtime,
            last_checked: Instant::now(),
        }
    }

    fn current(&mut self, backend: &dyn RescueBackend) -> &AppConfig {
        if self.overrides.loopback_only || self.last_checked.elapsed() < CONFIG_RELOAD_INTERVAL {
            return &self.cfg;
        }
        self.last_checked = Instant::now();
        let new_mtime = std::fs::metadata(&self.resolved_path)
            .ok()
            .and_then(|m| m.modified().ok());
        if new_mtime != self.last_mtime && new_mtime.is_some() {
            let mut reloaded = AppConfig::load(Some(&self.resolved_path));
            self.overrides.apply(&mut reloaded);
            self.last_mtime = new_mtime;
            self.cfg = reloaded;
            backend.log(&format!(
                "[rescue] Reloaded config from {} (allow_remote_rescue={}, allow_remote_reboot={}, psk={})",
                self.resolved_path.display(),
                self.cfg.allow_remote_rescue,
                self.cfg.allow_remote_reboot,
                if self.cfg.effective_rescue_psk().is_empty() { "off" } else { "set" }
            ));
        }
        &self.cfg
    }
}

struct IdempotentAckCache {
    entries: VecDeque<(Ipv4Addr, [u8; 16], RescueOp, [u8; 16], Vec<u8>, Instant)>,
}

impl IdempotentAckCache {
    fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(ACK_CACHE_CAPACITY),
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some((_, _, _, _, _, ts)) = self.entries.front() {
            if now.saturating_duration_since(*ts) > ACK_CACHE_TTL {
                self.entries.pop_front();
            } else {
                break;
            }
        }
    }

    fn get(
        &mut self,
        ip: Ipv4Addr,
        salt: &[u8; 16],
        op: RescueOp,
        hmac_tag: &[u8; 16],
    ) -> Option<Vec<u8>> {
        let now = Instant::now();
        self.prune(now);
        self.entries
            .iter()
            .find(|(e_ip, e_salt, e_op, e_tag, _, _)| {
                *e_ip == ip && *e_op == op && ct_eq(e_salt, salt) && ct_eq(e_tag, hmac_tag)
            })
            .map(|(_, _, _, _, resp, _)| resp.clone())
    }

    fn insert(
        &mut self,
        ip: Ipv4Addr,
        salt: [u8; 16],
        op: RescueOp,
        hmac_tag: [u8; 16],
        wire_resp: Vec<u8>,
    ) {
        let now = Instant::now();
        self.prune(now);
        if self.entries.len() >= ACK_CACHE_CAPACITY {
            self.entries.pop_front();
        }
        self.entries
            .push_back((ip, salt, op, hmac_tag, wire_resp, now));
    }
}

fn build_caps(health: WorkerHealthSnapshot, cfg: &AppConfig) -> u8 {
    let mut caps = 0u8;
    if health.worker_alive {
        caps |= CAP_WORKER_ALIVE;
    }
    if health.worker_healthy {
        caps |= CAP_WORKER_HEALTHY;
    }
    if health.privileged {
        caps |= CAP_PRIVILEGED;
    }
    if cfg.allow_remote_reboot {
        caps |= CAP_REBOOT_ALLOWED;
    }
    if !cfg.effective_rescue_psk().is_empty() {
        caps |= CAP_PSK_CONFIGURED;
    }
    if health.is_supervisor {
        caps |= CAP_IS_SUPERVISOR;
    }
    caps
}

/// Evaluates whether a decoded `RescueRequest` from `peer_ip` is authorized under `cfg`.
fn authorize_request(
    req: &RescueRequest,
    peer_ip: Ipv4Addr,
    cfg: &AppConfig,
    loopback_only: bool,
    now_unix_secs: u64,
    replay: &mut ReplayGuard,
) -> Result<(), (RescueStatus, String)> {
    if !cfg.allow_remote_rescue {
        return Err((
            RescueStatus::Disabled,
            "Remote rescue is disabled in computer-mirror.toml (allow_remote_rescue = false)"
                .into(),
        ));
    }

    let psk = cfg.effective_rescue_psk();

    if req.op.is_reboot() && !cfg.allow_remote_reboot {
        return Err((
            RescueStatus::Disabled,
            "Remote reboot is disabled. Set allow_remote_reboot = true in host computer-mirror.toml"
                .into(),
        ));
    }

    // Verify PSK HMAC + timestamp whenever a PSK is configured on the host.
    if !psk.is_empty() {
        if let Err(st) = req.verify_psk(psk, now_unix_secs) {
            let msg = match st {
                RescueStatus::ReplayOrSkew => {
                    "Clock skew (>120s) or invalid timestamp in Rescue request".into()
                }
                _ => "Invalid or missing Rescue PSK (HMAC-SHA256 mismatch)".into(),
            };
            return Err((st, msg));
        }
    } else if req.op.is_reboot() && !loopback_only && !peer_ip.is_loopback() {
        // Fail closed for unauthenticated remote reboots unless the host explicitly pinned
        // trusted peers in `allowed_peers`!
        let explicitly_pinned = cfg.allowed_peers_explicit && cfg.allowed_peers.contains(&peer_ip);
        if !explicitly_pinned {
            return Err((
                RescueStatus::AuthRequired,
                "Remote reboot requires auth_psk/rescue_psk or explicit allowed_peers in host computer-mirror.toml"
                    .into(),
            ));
        }
    }

    // Mutating operations are additionally protected by the 270s ReplayGuard.
    if req.op.is_mutating() && !replay.check_and_record(req.salt) {
        return Err((
            RescueStatus::ReplayOrSkew,
            "Duplicate or replayed Rescue nonce rejected".into(),
        ));
    }

    Ok(())
}

/// Handle to a background Rescue UDP server thread.
pub struct RescueServerHandle {
    stop: Arc<AtomicBool>,
    local_addr: SocketAddr,
    join: Option<std::thread::JoinHandle<()>>,
}

impl RescueServerHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for RescueServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Binds the Rescue UDP socket and starts serving `CMR2` requests in a dedicated background thread.
pub fn spawn_rescue_server<B: RescueBackend>(
    initial_cfg: AppConfig,
    overrides: RescueConfigOverrides,
    backend: Arc<B>,
    external_stop: Option<Arc<AtomicBool>>,
) -> io::Result<RescueServerHandle> {
    let mut effective_cfg = initial_cfg.clone();
    overrides.apply(&mut effective_cfg);
    let bind_addr = (effective_cfg.bind_ip, effective_cfg.rescue_port);
    let sock = UdpSocket::bind(bind_addr)?;
    sock.set_read_timeout(Some(Duration::from_millis(200)))?;
    let local_addr = sock.local_addr()?;

    let stop = external_stop.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let thread_stop = stop.clone();

    let join = std::thread::Builder::new()
        .name("cm-rescue-srv".into())
        .spawn(move || {
            run_rescue_loop(sock, initial_cfg, overrides, backend, thread_stop);
        })?;

    Ok(RescueServerHandle {
        stop,
        local_addr,
        join: Some(join),
    })
}

/// Spawns the Rescue UDP server in a background thread, retrying `UdpSocket::bind` until the
/// interface/port becomes available or `stop` is signaled. Use this for boot-time system services
/// (such as Windows `ComputerMirrorService`) so transient boot/restart bind races never leave
/// Out-of-Band Rescue permanently disabled.
pub fn spawn_rescue_server_with_retry<B: RescueBackend>(
    initial_cfg: AppConfig,
    overrides: RescueConfigOverrides,
    backend: Arc<B>,
    external_stop: Option<Arc<AtomicBool>>,
) -> io::Result<RescueServerHandle> {
    let mut effective_cfg = initial_cfg.clone();
    overrides.apply(&mut effective_cfg);
    let bind_addr = (effective_cfg.bind_ip, effective_cfg.rescue_port);
    let stop = external_stop.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let thread_stop = stop.clone();

    let join = std::thread::Builder::new()
        .name("cm-rescue-srv".into())
        .spawn(move || {
            let sock =
                match bind_udp_with_retry_simple(bind_addr, &thread_stop, backend.as_ref()) {
                    Ok(s) => s,
                    Err(e) => {
                        if !thread_stop.load(Ordering::Acquire) {
                            backend.log(&format!(
                                "[rescue] Rescue UDP server exiting before bind: {e}"
                            ));
                        }
                        return;
                    }
                };
            if let Err(e) = sock.set_read_timeout(Some(Duration::from_millis(200))) {
                backend.log(&format!(
                    "[rescue] Failed to set read timeout on UDP socket: {e}"
                ));
                return;
            }
            run_rescue_loop(sock, initial_cfg, overrides, backend, thread_stop);
        })?;

    Ok(RescueServerHandle {
        stop,
        local_addr: SocketAddr::from(bind_addr),
        join: Some(join),
    })
}

/// Runs the Rescue UDP server loop synchronously on the current thread until `stop` is signaled.
pub fn run_rescue_server_blocking<B: RescueBackend>(
    initial_cfg: AppConfig,
    overrides: RescueConfigOverrides,
    backend: Arc<B>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    let mut effective_cfg = initial_cfg.clone();
    overrides.apply(&mut effective_cfg);
    let bind_addr = (effective_cfg.bind_ip, effective_cfg.rescue_port);
    let sock = bind_udp_with_retry_simple(bind_addr, &stop, backend.as_ref())?;
    sock.set_read_timeout(Some(Duration::from_millis(200)))?;
    run_rescue_loop(sock, initial_cfg, overrides, backend, stop);
    Ok(())
}

fn bind_udp_with_retry_simple(
    addr: (Ipv4Addr, u16),
    stop: &AtomicBool,
    backend: &dyn RescueBackend,
) -> io::Result<UdpSocket> {
    let mut attempts = 0u32;
    loop {
        match UdpSocket::bind(addr) {
            Ok(s) => return Ok(s),
            Err(e) => {
                if stop.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Rescue server stop requested while binding UDP socket",
                    ));
                }
                attempts = attempts.saturating_add(1);
                if attempts == 1 || attempts % 10 == 0 {
                    backend.log(&format!(
                        "[rescue] Waiting to bind UDP {}:{} ({e}); retrying...",
                        addr.0, addr.1
                    ));
                }
                for _ in 0..5 {
                    if stop.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "Rescue server stop requested while binding UDP socket",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
}

fn run_rescue_loop<B: RescueBackend>(
    sock: UdpSocket,
    initial_cfg: AppConfig,
    overrides: RescueConfigOverrides,
    backend: Arc<B>,
    stop: Arc<AtomicBool>,
) {
    let loopback_only = overrides.loopback_only;
    let mut live_cfg = LiveConfig::new(initial_cfg, overrides);
    let mut replay = ReplayGuard::new();
    let mut ack_cache = IdempotentAckCache::new();
    let last_restart = Arc::new(Mutex::new(None::<Instant>));
    let last_reboot = Arc::new(Mutex::new(None::<Instant>));
    let mut buf = [0u8; 512];

    {
        let cfg = &live_cfg.cfg;
        let local = sock
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| format!("{}:{}", cfg.bind_ip, cfg.rescue_port));
        let health = backend.health_snapshot();
        backend.log(&format!(
            "[rescue] Out-of-Band Rescue listening on UDP {local} (supervisor={}, privileged={}, allow_rescue={}, allow_reboot={}, psk={})",
            health.is_supervisor,
            health.privileged,
            cfg.allow_remote_rescue,
            cfg.allow_remote_reboot,
            if cfg.effective_rescue_psk().is_empty() { "off" } else { "hmac-sha256" }
        ));
    }

    while !stop.load(Ordering::Acquire) {
        let (n, peer) = match sock.recv_from(&mut buf) {
            Ok(x) => x,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
            Err(e) => {
                backend.log(&format!("[rescue] UDP recv error: {e}"));
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };

        let SocketAddr::V4(peer_v4) = peer else {
            continue;
        };
        let peer_ip = *peer_v4.ip();
        let cfg = live_cfg.current(backend.as_ref()).clone();

        // Fail-closed peer boundary: drop disallowed WAN/unknown peers silently.
        if !loopback_only && !cfg.is_peer_allowed(peer_ip) {
            continue;
        }
        if loopback_only && !peer_ip.is_loopback() {
            continue;
        }

        let Some(req) = RescueRequest::decode(&buf[..n]) else {
            continue;
        };

        // Exactly-once UDP delivery: retransmit cached ACK without re-executing!
        if req.op.is_mutating() {
            if let Some(cached) = ack_cache.get(peer_ip, &req.salt, req.op, &req.hmac_tag) {
                let _ = sock.send_to(&cached, peer);
                continue;
            }
        }

        if let Err((status, reason)) = authorize_request(
            &req,
            peer_ip,
            &cfg,
            loopback_only,
            unix_timestamp_secs(),
            &mut replay,
        ) {
            backend.log(&format!(
                "[rescue] Rejected {:?} from {peer}: {:?} ({reason})",
                req.op, status
            ));
            // Mask host telemetry/capabilities on unauthenticated or rejected responses
            // so unauthorized peers cannot fingerprint OS, uptime, or privilege state.
            let wire = RescueResponse {
                op: req.op,
                status,
                caps: 0,
                req_id: req.req_id,
                os_kind: RescueOsKind::Unknown,
                uptime_secs: 0,
                message: reason,
            }
            .encode();
            let _ = sock.send_to(&wire, peer);
            continue;
        }

        let health = backend.health_snapshot();
        let caps = build_caps(health, &cfg);
        let os_kind = backend.os_kind();
        let uptime_secs = backend.uptime_secs();

        let make_resp = |status: RescueStatus, message: String| RescueResponse {
            op: req.op,
            status,
            caps,
            req_id: req.req_id,
            os_kind,
            uptime_secs,
            message,
        };

        match req.op {
            RescueOp::StatusPing => {
                let summary = match (health.worker_alive, health.worker_healthy) {
                    (true, true) => "Host worker healthy".to_owned(),
                    (true, false) => "Host worker alive but heartbeat stalled".to_owned(),
                    (false, _) => "Host worker not running (rescue supervisor online)".to_owned(),
                };
                let wire = make_resp(RescueStatus::Ok, summary).encode();
                let _ = sock.send_to(&wire, peer);
            }
            RescueOp::RestartHost => {
                let mut guard = last_restart.lock().unwrap();
                if let Some(prev) = *guard {
                    if prev.elapsed() < RESTART_COOLDOWN {
                        let rem = RESTART_COOLDOWN
                            .saturating_sub(prev.elapsed())
                            .as_secs()
                            .max(1);
                        let wire = make_resp(
                            RescueStatus::RateLimited,
                            format!("Host restart cooldown active ({rem}s remaining)"),
                        )
                        .encode();
                        let _ = sock.send_to(&wire, peer);
                        continue;
                    }
                }
                *guard = Some(Instant::now());
                drop(guard);

                backend.log(&format!(
                    "[rescue] Accepted RestartHost from {peer} (req_id={:#018x})",
                    req.req_id
                ));

                // Always ACK immediately and run the actual restart asynchronously so slow
                // systemd/process teardowns never stall the Rescue UDP listener or time out viewers!
                let ack_msg = if health.is_supervisor {
                    "Host worker restart initiated by supervisor".to_owned()
                } else {
                    "Host restart scheduled (in-process mode)".to_owned()
                };
                let wire = make_resp(RescueStatus::Ok, ack_msg).encode();
                ack_cache.insert(peer_ip, req.salt, req.op, req.hmac_tag, wire.clone());
                let _ = sock.send_to(&wire, peer);
                std::thread::sleep(Duration::from_millis(30));
                let _ = sock.send_to(&wire, peer);

                let b = backend.clone();
                let cfg_clone = cfg.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(120));
                    match b.restart_host(&cfg_clone) {
                        Ok(note) => b.log(&format!("[rescue] RestartHost completed: {note}")),
                        Err(e) => b.log(&format!("[rescue] RestartHost failed: {e}")),
                    }
                });
            }
            RescueOp::RebootGraceful | RescueOp::RebootForce => {
                let force = req.op == RescueOp::RebootForce;
                if !backend.can_reboot() {
                    let msg = "Host Rescue daemon lacks OS reboot privileges (install system service/daemon)".to_owned();
                    backend.log(&format!(
                        "[rescue] Denied {:?} from {peer}: {msg}",
                        req.op
                    ));
                    let wire = make_resp(RescueStatus::PermissionDenied, msg).encode();
                    let _ = sock.send_to(&wire, peer);
                    continue;
                }

                let mut guard = last_reboot.lock().unwrap();
                if let Some(prev) = *guard {
                    if prev.elapsed() < REBOOT_COOLDOWN {
                        let rem = REBOOT_COOLDOWN
                            .saturating_sub(prev.elapsed())
                            .as_secs()
                            .max(1);
                        let wire = make_resp(
                            RescueStatus::RateLimited,
                            format!("Reboot cooldown active ({rem}s remaining)"),
                        )
                        .encode();
                        let _ = sock.send_to(&wire, peer);
                        continue;
                    }
                }
                *guard = Some(Instant::now());
                drop(guard);

                backend.log(&format!(
                    "[rescue] Accepted {:?} from {peer} (req_id={:#018x}, force={force})",
                    req.op, req.req_id
                ));

                let ack_msg = if force {
                    "Forced OS reboot initiated".to_owned()
                } else {
                    "Graceful OS reboot initiated".to_owned()
                };
                let wire = make_resp(RescueStatus::Ok, ack_msg).encode();
                ack_cache.insert(peer_ip, req.salt, req.op, req.hmac_tag, wire.clone());
                let _ = sock.send_to(&wire, peer);
                std::thread::sleep(Duration::from_millis(40));
                let _ = sock.send_to(&wire, peer);

                let b = backend.clone();
                let cfg_clone = cfg.clone();
                std::thread::spawn(move || {
                    // Brief pause so both UDP ACK datagrams leave the NIC / Tailscale tunnel.
                    std::thread::sleep(Duration::from_millis(180));
                    match b.reboot_os(force, &cfg_clone) {
                        Ok(note) => b.log(&format!("[rescue] Reboot dispatched: {note}")),
                        Err(e) => b.log(&format!("[rescue] Reboot failed: {e}")),
                    }
                });
            }
        }
    }

    backend.log("[rescue] Out-of-Band Rescue server stopped.");
}

// -----------------------------------------------------------------------------
// Cross-platform Rescue Client (used by Windows/macOS/Linux Viewers & CLI)
// -----------------------------------------------------------------------------

/// Sends a single `CMR2` Rescue request to `host_ip:rescue_port`, retrying the exact same
/// signed packet up to 3 times over `timeout` (safe because the server deduplicates by salt).
pub fn send_rescue_request(
    host_ip: Ipv4Addr,
    rescue_port: u16,
    op: RescueOp,
    psk: &str,
    timeout: Duration,
) -> io::Result<(RescueResponse, u32)> {
    let bind_ip = if host_ip.is_loopback() {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    let sock = UdpSocket::bind((bind_ip, 0))?;
    let target = SocketAddr::from((host_ip, rescue_port));
    sock.connect(target)?;

    let req = RescueRequest::new_signed(op, psk)?;
    let wire = req.encode();

    let total_deadline = Instant::now() + timeout.max(Duration::from_millis(120));
    let attempts = if op.is_mutating() { 3 } else { 2 };
    let slice = (timeout / attempts).clamp(Duration::from_millis(100), Duration::from_millis(900));
    let mut buf = [0u8; 512];
    let started = Instant::now();
    let mut saw_port_unreachable = false;

    for attempt in 0..attempts {
        if attempt > 0 && Instant::now() >= total_deadline {
            break;
        }
        let _ = sock.send(&wire);
        let attempt_deadline = (Instant::now() + slice).min(total_deadline);
        loop {
            let now = Instant::now();
            if now >= attempt_deadline {
                break;
            }
            let _ = sock.set_read_timeout(Some(attempt_deadline - now));
            match sock.recv(&mut buf) {
                Ok(n) => {
                    if let Some(resp) = RescueResponse::decode(&buf[..n]) {
                        if resp.req_id == req.req_id && resp.op == op {
                            let rtt_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                            return Ok((resp, rtt_ms));
                        }
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    saw_port_unreachable = true;
                    // Brief pause before retrying in case the host Rescue daemon is mid-restart.
                    let pause = Duration::from_millis(80)
                        .min(total_deadline.saturating_duration_since(Instant::now()));
                    if !pause.is_zero() {
                        std::thread::sleep(pause);
                    }
                    break;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e) => return Err(e),
            }
        }
    }

    if saw_port_unreachable {
        let refused_msg = if is_korean() {
            format!(
                "호스트에 네트워크는 연결되어 있으나 Rescue 데몬이 실행 중이 아닙니다 ({host_ip}:{rescue_port} UDP).\n호스트를 최신 버전으로 업데이트하거나 Rescue 서비스(UDP {rescue_port})를 실행해 주세요."
            )
        } else {
            format!(
                "Host is reachable on the network, but no Rescue daemon is listening ({host_ip}:{rescue_port} UDP).\nPlease update the host to the latest version or ensure the Rescue service is running on UDP {rescue_port}."
            )
        };
        return Err(io::Error::new(io::ErrorKind::ConnectionRefused, refused_msg));
    }

    let timeout_msg = if is_korean() {
        format!(
            "Rescue 데몬 응답 없음 ({host_ip}:{rescue_port} UDP)\n대상 PC가 전원 꺼짐·절전·Tailscale/네트워크 오프라인 상태이거나, 방화벽(UDP {rescue_port}) 차단 또는 Rescue 서비스 미실행 상태입니다.\n(OS/네트워크가 꺼져 있거나 완전히 멈춘 경우 소프트웨어 원격 복구 패킷이 도달할 수 없습니다.)"
        )
    } else {
        format!(
            "No response from Rescue daemon ({host_ip}:{rescue_port} UDP)\nThe target PC may be powered off, asleep, or offline on Tailscale/LAN, or UDP {rescue_port} may be blocked by a firewall.\n(Software remote rescue cannot reach a host whose OS or network stack is offline.)"
        )
    };
    Err(io::Error::new(io::ErrorKind::TimedOut, timeout_msg))
}

/// Sends a Rescue command trying `lan_ip` quickly first (when configured) and falling back to `ip`.
pub fn send_rescue_with_fallback(
    ip: Ipv4Addr,
    lan_ip: Option<Ipv4Addr>,
    video_port: u16,
    op: RescueOp,
    psk: &str,
    timeout: Duration,
) -> io::Result<(RescueResponse, u32, Ipv4Addr)> {
    let rescue_port = rescue_port_for_video_port(video_port);
    if let Some(lan) = lan_ip {
        if lan != ip {
            let lan_timeout = timeout.min(Duration::from_millis(350));
            if let Ok((resp, rtt)) = send_rescue_request(lan, rescue_port, op, psk, lan_timeout) {
                return Ok((resp, rtt, lan));
            }
        }
    }
    let (resp, rtt) = send_rescue_request(ip, rescue_port, op, psk, timeout)?;
    Ok((resp, rtt, ip))
}

/// Fast non-blocking-friendly Rescue status probe used by the Launcher when normal host ping fails.
pub fn probe_rescue_status(
    ip: Ipv4Addr,
    lan_ip: Option<Ipv4Addr>,
    video_port: u16,
    psk: &str,
    timeout: Duration,
) -> Option<(RescueResponse, u32, Ipv4Addr)> {
    send_rescue_with_fallback(ip, lan_ip, video_port, RescueOp::StatusPing, psk, timeout).ok()
}

/// Formats an OS uptime in seconds into a localized duration string.
pub fn format_uptime_ko(secs: u64) -> String {
    if secs == 0 {
        return tr("Unknown", "알 수 없음").into();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    let rem = secs % 60;
    if is_korean() {
        if days > 0 {
            format!("{days}일 {hours}시간 {mins}분")
        } else if hours > 0 {
            format!("{hours}시간 {mins}분")
        } else if mins > 0 {
            format!("{mins}분 {rem}초")
        } else {
            format!("{rem}초")
        }
    } else if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {rem}s")
    } else {
        format!("{rem}s")
    }
}

/// Formats a detailed localized diagnostic summary for UI modals and CLI output.
pub fn format_status_report(
    host_name: &str,
    used_ip: Ipv4Addr,
    rtt_ms: u32,
    resp: &RescueResponse,
) -> String {
    let worker_text = match (resp.worker_alive(), resp.worker_healthy()) {
        (true, true) => tr("Running normally (heartbeat OK)", "정상 실행 중 (Heartbeat 정상)"),
        (true, false) => tr(
            "Process unresponsive / possible hang — [Restart Host] recommended",
            "프로세스 응답 없음 / 행(Hang) 의심 — [호스트 재시작] 권장",
        ),
        (false, _) => tr(
            "Stopped — [Restart Host] or [Remote Reboot] recommended",
            "중단됨 — [호스트 재시작] 또는 [원격 재부팅] 권장",
        ),
    };
    let supervisor_text = if resp.is_supervisor() {
        tr(
            "Independent Supervisor daemon (survives host worker freezes)",
            "독립 Supervisor 데몬 (워커 먹통 시에도 생존)",
        )
    } else {
        tr("In-process host fallback mode", "호스트 내장 폴백 모드")
    };
    let reboot_text = if resp.reboot_allowed() && resp.privileged() {
        tr("Allowed (OS privileges available)", "허용됨 (OS 권한 보유)")
    } else if resp.reboot_allowed() && !resp.privileged() {
        tr(
            "Enabled in config (insufficient OS privileges — install system service)",
            "설정 허용됨 (단, OS 권한 부족 — 시스템 서비스 설치 필요)",
        )
    } else {
        tr(
            "Disabled (set allow_remote_reboot = true in host computer-mirror.toml)",
            "비활성화됨 (호스트 computer-mirror.toml에서 allow_remote_reboot = true 필요)",
        )
    };
    let auth_text = if resp.psk_configured() {
        tr("HMAC-SHA256 PSK protection active", "HMAC-SHA256 PSK 보호 활성")
    } else {
        tr(
            "No PSK configured (remote reboot requires auth_psk or explicit allowed_peers)",
            "PSK 미설정 (원격 재부팅 시 auth_psk 또는 allowed_peers 필요)",
        )
    };

    if is_korean() {
        format!(
            "대상 호스트: {host_name} ({used_ip}, RTT {rtt_ms} ms)\n\
OS: {} · 가동 시간: {}\n\
응답 상태: {:?} ({})\n\
Rescue 모드: {supervisor_text}\n\
스트리밍 워커: {worker_text}\n\
원격 재부팅: {reboot_text}\n\
인증 상태: {auth_text}\n\
세부 메시지: {}",
            resp.os_kind.name(),
            format_uptime_ko(resp.uptime_secs),
            resp.status,
            resp.status.label(),
            resp.message
        )
    } else {
        format!(
            "Target Host: {host_name} ({used_ip}, RTT {rtt_ms} ms)\n\
OS: {} · Uptime: {}\n\
Status: {:?} ({})\n\
Rescue Mode: {supervisor_text}\n\
Streaming Worker: {worker_text}\n\
Remote Reboot: {reboot_text}\n\
Authentication: {auth_text}\n\
Details: {}",
            resp.os_kind.name(),
            format_uptime_ko(resp.uptime_secs),
            resp.status,
            resp.status.label(),
            resp.message
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    struct MockBackend {
        health: Mutex<WorkerHealthSnapshot>,
        restart_calls: AtomicU32,
        reboot_calls: AtomicU32,
        last_force: AtomicBool,
    }

    impl MockBackend {
        fn new(privileged: bool, is_supervisor: bool) -> Self {
            Self {
                health: Mutex::new(WorkerHealthSnapshot {
                    worker_alive: true,
                    worker_healthy: true,
                    privileged,
                    is_supervisor,
                }),
                restart_calls: AtomicU32::new(0),
                reboot_calls: AtomicU32::new(0),
                last_force: AtomicBool::new(false),
            }
        }
    }

    impl RescueBackend for MockBackend {
        fn os_kind(&self) -> RescueOsKind {
            RescueOsKind::Linux
        }

        fn health_snapshot(&self) -> WorkerHealthSnapshot {
            *self.health.lock().unwrap()
        }

        fn uptime_secs(&self) -> u64 {
            3661
        }

        fn restart_host(&self, _cfg: &AppConfig) -> Result<String, String> {
            self.restart_calls.fetch_add(1, Ordering::SeqCst);
            Ok("Mock host restarted".into())
        }

        fn reboot_os(&self, force: bool, _cfg: &AppConfig) -> Result<String, String> {
            self.reboot_calls.fetch_add(1, Ordering::SeqCst);
            self.last_force.store(force, Ordering::SeqCst);
            Ok(format!("Mock reboot force={force}"))
        }

        fn log(&self, _msg: &str) {}
    }

    #[test]
    fn rescue_request_response_roundtrip_and_tamper_rejection() {
        let now = 1_760_000_000u64;
        let salt = [0xAB; 16];
        let req = RescueRequest::build_with_parts(
            RescueOp::RebootForce,
            0,
            0x1122_3344_5566_7788,
            now,
            salt,
            "super-secret-psk",
        );
        let mut wire = req.encode();
        let decoded = RescueRequest::decode(&wire).expect("decode request");
        assert_eq!(decoded, req);
        assert!(decoded.verify_psk("super-secret-psk", now).is_ok());
        assert_eq!(
            decoded.verify_psk("wrong-psk", now),
            Err(RescueStatus::AuthRequired)
        );
        assert_eq!(
            decoded.verify_psk("super-secret-psk", now + 121),
            Err(RescueStatus::ReplayOrSkew)
        );

        // Tampering with opcode byte must invalidate HMAC!
        wire[5] = RescueOp::RestartHost as u8;
        let tampered = RescueRequest::decode(&wire).unwrap();
        assert_eq!(
            tampered.verify_psk("super-secret-psk", now),
            Err(RescueStatus::AuthRequired)
        );

        let resp = RescueResponse {
            op: RescueOp::StatusPing,
            status: RescueStatus::Ok,
            caps: CAP_WORKER_ALIVE | CAP_PRIVILEGED | CAP_IS_SUPERVISOR,
            req_id: 42,
            os_kind: RescueOsKind::Linux,
            uptime_secs: 9001,
            message: "Ubuntu Host 정상 (한글 테스트)".into(),
        };
        let encoded_resp = resp.encode();
        let decoded_resp = RescueResponse::decode(&encoded_resp).expect("decode response");
        assert_eq!(decoded_resp, resp);
        assert!(decoded_resp.worker_alive());
        assert!(!decoded_resp.worker_healthy());
        assert!(decoded_resp.privileged());
        assert!(decoded_resp.is_supervisor());
    }

    #[test]
    fn authorize_reboot_fails_closed_without_psk_or_explicit_peer() {
        let now = 1_760_000_000u64;
        let mut replay = ReplayGuard::new();
        let req = RescueRequest::build_with_parts(RescueOp::RebootForce, 0, 1, now, [1; 16], "");

        // 1. Default config has allow_remote_reboot = false -> Disabled
        let mut cfg = AppConfig::default();
        let err = authorize_request(&req, Ipv4Addr::new(100, 90, 1, 2), &cfg, false, now, &mut replay)
            .unwrap_err();
        assert_eq!(err.0, RescueStatus::Disabled);

        // 2. allow_remote_reboot = true, but no PSK and no explicit allowed_peers -> AuthRequired!
        cfg.allow_remote_reboot = true;
        let err = authorize_request(&req, Ipv4Addr::new(100, 90, 1, 2), &cfg, false, now, &mut replay)
            .unwrap_err();
        assert_eq!(err.0, RescueStatus::AuthRequired);

        // 3. Explicit allowed_peers matches caller -> Allowed once, then ReplayOrSkew on replay!
        cfg.allowed_peers = vec![Ipv4Addr::new(100, 90, 1, 2)];
        cfg.allowed_peers_explicit = true;
        assert!(authorize_request(
            &req,
            Ipv4Addr::new(100, 90, 1, 2),
            &cfg,
            false,
            now,
            &mut replay
        )
        .is_ok());
        let replay_err = authorize_request(
            &req,
            Ipv4Addr::new(100, 90, 1, 2),
            &cfg,
            false,
            now,
            &mut replay,
        )
        .unwrap_err();
        assert_eq!(replay_err.0, RescueStatus::ReplayOrSkew);
    }

    #[test]
    fn loopback_server_handles_ping_exactly_once_restart_and_reboot() {
        let backend = Arc::new(MockBackend::new(true, true));
        let mut cfg = AppConfig::default();
        cfg.bind_ip = Ipv4Addr::LOCALHOST;
        cfg.rescue_port = 0; // ephemeral OS port
        cfg.auth_psk = "test-rescue-secret".into();
        cfg.allow_remote_rescue = true;
        cfg.allow_remote_reboot = true;

        let overrides = RescueConfigOverrides {
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            rescue_port: Some(0),
            loopback_only: true,
            ..Default::default()
        };

        let mut handle =
            spawn_rescue_server(cfg, overrides, backend.clone(), None).expect("spawn rescue");
        let port = handle.local_addr().port();

        // 1. StatusPing with wrong PSK -> AuthRequired AND masked telemetry/caps!
        let (bad, _) = send_rescue_request(
            Ipv4Addr::LOCALHOST,
            port,
            RescueOp::StatusPing,
            "wrong",
            Duration::from_millis(800),
        )
        .unwrap();
        assert_eq!(bad.status, RescueStatus::AuthRequired);
        assert_eq!(bad.caps, 0);
        assert_eq!(bad.os_kind, RescueOsKind::Unknown);
        assert_eq!(bad.uptime_secs, 0);

        // 2. StatusPing with valid PSK -> Ok + caps + uptime
        let (ok, _) = send_rescue_request(
            Ipv4Addr::LOCALHOST,
            port,
            RescueOp::StatusPing,
            "test-rescue-secret",
            Duration::from_millis(800),
        )
        .unwrap();
        assert_eq!(ok.status, RescueStatus::Ok);
        assert_eq!(ok.os_kind, RescueOsKind::Linux);
        assert_eq!(ok.uptime_secs, 3661);
        assert!(ok.worker_alive() && ok.worker_healthy() && ok.privileged() && ok.reboot_allowed());

        // 3. Duplicate UDP packets with identical salt execute RestartHost EXACTLY ONCE!
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        sock.connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(800)))
            .unwrap();
        let req = RescueRequest::new_signed(RescueOp::RestartHost, "test-rescue-secret").unwrap();
        let wire = req.encode();
        sock.send(&wire).unwrap();
        let mut buf = [0u8; 512];
        let n1 = sock.recv(&mut buf).unwrap();
        let r1 = RescueResponse::decode(&buf[..n1]).unwrap();
        assert_eq!(r1.status, RescueStatus::Ok);
        // Drain possible duplicate ACK burst
        let _ = sock.set_read_timeout(Some(Duration::from_millis(60)));
        let _ = sock.recv(&mut buf);

        // Re-send exact same datagram (simulated network retry) -> gets cached Ok ACK, NOT 2nd run!
        sock.set_read_timeout(Some(Duration::from_millis(800)))
            .unwrap();
        sock.send(&wire).unwrap();
        let n2 = sock.recv(&mut buf).unwrap();
        let r2 = RescueResponse::decode(&buf[..n2]).unwrap();
        assert_eq!(r2.status, RescueStatus::Ok);
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(backend.restart_calls.load(Ordering::SeqCst), 1);

        // 4. Fresh RestartHost within cooldown -> RateLimited
        let (rl, _) = send_rescue_request(
            Ipv4Addr::LOCALHOST,
            port,
            RescueOp::RestartHost,
            "test-rescue-secret",
            Duration::from_millis(800),
        )
        .unwrap();
        assert_eq!(rl.status, RescueStatus::RateLimited);
        assert_eq!(backend.restart_calls.load(Ordering::SeqCst), 1);

        // 5. RebootForce -> Ok and calls backend.reboot_os(true) asynchronously
        let (reb, _) = send_rescue_request(
            Ipv4Addr::LOCALHOST,
            port,
            RescueOp::RebootForce,
            "test-rescue-secret",
            Duration::from_millis(1200),
        )
        .unwrap();
        assert_eq!(reb.status, RescueStatus::Ok);
        let deadline = std::time::Instant::now() + Duration::from_millis(2000);
        while backend.reboot_calls.load(Ordering::SeqCst) == 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(backend.reboot_calls.load(Ordering::SeqCst), 1);
        assert!(backend.last_force.load(Ordering::SeqCst));

        handle.stop();
    }

    #[test]
    fn spawn_rescue_server_with_retry_recovers_after_port_release() {
        let blocker = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind blocker");
        let port = blocker.local_addr().unwrap().port();

        let backend = Arc::new(MockBackend::new(true, true));
        let mut cfg = AppConfig::default();
        cfg.bind_ip = Ipv4Addr::LOCALHOST;
        cfg.rescue_port = port;
        cfg.auth_psk = "retry-secret".into();
        cfg.allow_remote_rescue = true;

        let overrides = RescueConfigOverrides {
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            rescue_port: Some(port),
            loopback_only: true,
            ..Default::default()
        };

        let mut handle =
            spawn_rescue_server_with_retry(cfg, overrides, backend, None).expect("spawn retry");

        // Keep port occupied briefly so the first bind attempt fails, then release it.
        std::thread::sleep(Duration::from_millis(180));
        drop(blocker);

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut ok_resp = None;
        while Instant::now() < deadline {
            if let Ok((resp, _)) = send_rescue_request(
                Ipv4Addr::LOCALHOST,
                port,
                RescueOp::StatusPing,
                "retry-secret",
                Duration::from_millis(300),
            ) {
                ok_resp = Some(resp);
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }

        let resp = ok_resp.expect("retry rescue server should bind after port release");
        assert_eq!(resp.status, RescueStatus::Ok);
        handle.stop();
    }

    #[test]
    fn send_rescue_request_reports_clear_error_on_closed_port() {
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("ephemeral port");
        let closed_port = sock.local_addr().unwrap().port();
        drop(sock);

        let err = send_rescue_request(
            Ipv4Addr::LOCALHOST,
            closed_port,
            RescueOp::StatusPing,
            "",
            Duration::from_millis(300),
        )
        .expect_err("closed port must error");
        assert!(matches!(
            err.kind(),
            io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
        ));
        let text = err.to_string();
        assert!(
            text.contains(&closed_port.to_string()),
            "error message should include port {closed_port}: {text}"
        );
    }
}
