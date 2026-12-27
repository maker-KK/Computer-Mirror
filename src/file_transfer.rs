//! Authenticated Bidirectional TCP File Transfer Engine (`CMF2`) for Computer Mirror v2.0.
//!
//! Architecture:
//! - Runs on a dedicated TCP port (`file_port = video_port + 2`, default `48762`) so large
//!   multi-GB file transfers NEVER introduce Head-of-Line blocking or frame drops on the
//!   low-latency Video/Audio UDP (`48760`) or Input Control UDP (`48761`) channels.
//! - Every TCP connection MUST authenticate with the active session's CSPRNG 128-bit `nonce`
//!   and `session_id` (negotiated via UDP `HelloAck`), plus peer IP allowlist validation.
//! - Security hardening:
//!   - Strict path validation blocking UNC (`\\server\share`), Win32 device prefixes (`\\.\`, `\\?\`),
//!     relative paths, `..` traversal, Windows reserved names, and >32-level nesting.
//!   - Canonical base-directory containment checks preventing symlink / NTFS junction escapes.
//!   - Fail-closed Windows `SYSTEM` service isolation: refuses all file access while on `Winlogon`
//!     (locked screen) or without a logged-on interactive user, and enforces the user's own ACLs
//!     via `ImpersonateLoggedOnUser` (resolving profile dir prior to impersonation).
//!   - Mid-transfer session re-validation, `expected_size` upper-bound enforcement, RAII `.cm2part`
//!     cleanup on every error/cancel path, and non-overwriting atomic file commit (`hard_link`
//!     with `AlreadyExists` collision bump).

use socket2::SockRef;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const FILE_MAGIC: [u8; 4] = *b"CMF2";
pub const FILE_PROTOCOL_VERSION: u8 = 2;
pub const FILE_CHUNK_SIZE: usize = 64 * 1024;
const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;
const MAX_PREAUTH_FRAME_LEN: usize = 1024;
const MAX_LISTING_FRAME_BYTES: usize = MAX_FRAME_LEN - 4096;
const MAX_CONCURRENT_CONNS: usize = 8;
const MAX_WALK_DEPTH: usize = 32;
const MAX_BATCH_FILES: usize = 50_000;
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(30);

const OP_AUTH_REQ: u8 = 0x01;
const OP_AUTH_ACK: u8 = 0x02;
const OP_LIST_DIR_REQ: u8 = 0x10;
const OP_LIST_DIR_RESP: u8 = 0x11;
const OP_UPLOAD_START: u8 = 0x20;
const OP_UPLOAD_READY: u8 = 0x21;
const OP_FILE_CHUNK: u8 = 0x22;
const OP_UPLOAD_FINISH: u8 = 0x23;
const OP_UPLOAD_ACK: u8 = 0x24;
const OP_DOWNLOAD_REQ: u8 = 0x30;
const OP_DOWNLOAD_START: u8 = 0x31;
const OP_DOWNLOAD_FILE_HEADER: u8 = 0x32;
const OP_DOWNLOAD_FILE_END: u8 = 0x33;
const OP_DOWNLOAD_COMPLETE: u8 = 0x34;
const OP_MAKE_DIR_REQ: u8 = 0x40;
const OP_STATUS_RESP: u8 = 0x41;
const OP_CANCEL: u8 = 0x50;

pub const PLATFORM_WINDOWS: u8 = 1;
pub const PLATFORM_MACOS: u8 = 2;
pub const PLATFORM_OTHER: u8 = 3;

#[derive(Debug, Clone)]
pub struct HostDirs {
    pub platform: u8,
    pub default_recv_dir: String,
    pub downloads_dir: String,
    pub desktop_dir: String,
    pub documents_dir: String,
    pub home_dir: String,
}

#[derive(Debug, Clone)]
pub struct RemoteDirEntry {
    pub name: String,
    pub full_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_unix: u64,
}

#[derive(Debug, Clone)]
pub struct DirListing {
    pub resolved_path: String,
    pub parent_path: String,
    pub entries: Vec<RemoteDirEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Debug, Clone)]
pub struct TransferProgress {
    pub direction: TransferDirection,
    pub current_name: String,
    pub file_index: usize,
    pub total_files: usize,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub bytes_per_sec: u64,
}

#[derive(Debug, Clone)]
pub struct TransferSummary {
    pub direction: TransferDirection,
    pub files_transferred: usize,
    pub total_bytes: u64,
    pub elapsed: Duration,
    pub last_saved_path: String,
}

#[derive(Debug, Clone)]
pub struct ActiveFileAuth {
    pub session_id: u64,
    pub nonce: [u8; 16],
    pub peer_ip: Ipv4Addr,
}

/// Shared handle held by the host session loop to authorize the active viewer's TCP file transfers.
#[derive(Clone)]
pub struct FileServerControl {
    auth: Arc<Mutex<Option<ActiveFileAuth>>>,
    stop: Arc<AtomicBool>,
    bound_port: u16,
}

impl FileServerControl {
    pub fn set_session(&self, session_id: u64, nonce: [u8; 16], peer_ip: Ipv4Addr) {
        *self.auth.lock().unwrap() = Some(ActiveFileAuth {
            session_id,
            nonce,
            peer_ip,
        });
    }

    pub fn clear_session(&self, session_id: u64) {
        let mut guard = self.auth.lock().unwrap();
        if guard.as_ref().is_some_and(|a| a.session_id == session_id) {
            *guard = None;
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }
}

/// Streaming 64-bit FNV-1a hasher (matches `protocol::fnv1a_64`).
#[derive(Debug, Clone, Copy)]
pub struct Fnv1a64(u64);

impl Fnv1a64 {
    pub fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    pub fn update(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = h;
    }

    pub fn finish(&self) -> u64 {
        self.0
    }
}

impl Default for Fnv1a64 {
    fn default() -> Self {
        Self::new()
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn is_session_still_valid(auth: &Mutex<Option<ActiveFileAuth>>, sid: u64, nonce: &[u8; 16]) -> bool {
    let guard = auth.lock().unwrap();
    guard
        .as_ref()
        .is_some_and(|a| a.session_id == sid && crate::auth::ct_eq(&a.nonce, nonce))
}

fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment).trim_end();
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Validates a client-supplied absolute host path, blocking UNC shares (`\\host\share`, `//host/share`),
/// Win32 device/extended namespaces (`\\.\`, `\\?\`), NUL bytes, relative paths, and `..` traversal.
pub fn validate_host_abs_path(raw: &str) -> io::Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            crate::i18n::tr("Invalid path", "유효하지 않은 경로입니다"),
        ));
    }
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            crate::i18n::tr(
                "Network UNC and device paths are not allowed",
                "네트워크 UNC 및 장치 경로는 허용되지 않습니다",
            ),
        ));
    }
    let p = PathBuf::from(trimmed);
    if !p.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            crate::i18n::tr("Only absolute paths are allowed", "절대 경로만 허용됩니다"),
        ));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            crate::i18n::tr(
                "Parent directory (..) traversal is not allowed",
                "상위 경로(..) 이동은 허용되지 않습니다",
            ),
        ));
    }
    Ok(p)
}

/// Strictly validates and normalizes a relative upload/download path (`a/b/c.txt`),
/// blocking traversal (`..`), absolute paths, drive prefixes, NUL/control characters,
/// Windows reserved device names, and excessive nesting depth (`> MAX_WALK_DEPTH`).
pub fn sanitize_rel_path(raw: &str) -> io::Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            crate::i18n::tr("Empty file path", "빈 파일 경로입니다"),
        ));
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') || normalized.starts_with("//") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            crate::i18n::tr("Absolute paths are not allowed", "절대 경로는 허용되지 않습니다"),
        ));
    }
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                crate::i18n::tr(
                    "Parent directory (..) traversal is not allowed",
                    "상위 경로(..) 이동은 허용되지 않습니다",
                ),
            ));
        }
        depth += 1;
        if depth > MAX_WALK_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                if crate::i18n::is_korean() {
                    format!("폴더 중첩 깊이 한도({MAX_WALK_DEPTH})를 초과했습니다")
                } else {
                    format!("Directory nesting depth limit ({MAX_WALK_DEPTH}) exceeded")
                },
            ));
        }
        if seg.contains(':')
            || seg
                .chars()
                .any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                if crate::i18n::is_korean() {
                    format!("허용되지 않는 문자가 포함된 파일 이름: {seg}")
                } else {
                    format!("Filename contains disallowed characters: {seg}")
                },
            ));
        }
        let cleaned = seg.trim_end_matches([' ', '.']);
        if cleaned.is_empty() || is_windows_reserved_name(cleaned) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                if crate::i18n::is_korean() {
                    format!("사용할 수 없는 파일 이름: {seg}")
                } else {
                    format!("Reserved or invalid filename: {seg}")
                },
            ));
        }
        out.push(cleaned);
    }
    if out.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            crate::i18n::tr("No valid filename provided", "유효한 파일 이름이 없습니다"),
        ));
    }
    Ok(out)
}

/// Validates a single folder name for `MakeDirReq`.
pub fn sanitize_single_name(name: &str) -> io::Result<String> {
    let trimmed = name.trim();
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            crate::i18n::tr(
                "Folder name cannot contain path separators",
                "폴더 이름에 경로 구분자를 넣을 수 없습니다",
            ),
        ));
    }
    let p = sanitize_rel_path(trimmed)?;
    Ok(p.to_string_lossy().into_owned())
}

/// Ensures `child_dir` resolves strictly inside `base_dir` after following all symlinks/junctions.
fn verify_contained_dir(base_dir: &Path, child_dir: &Path) -> io::Result<()> {
    let canon_base = fs::canonicalize(base_dir)?;
    let canon_child = fs::canonicalize(child_dir)?;
    if !canon_child.starts_with(&canon_base) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            crate::i18n::tr(
                "Symlinks or junctions pointing outside the target directory are not allowed",
                "대상 폴더 밖을 가리키는 심볼릭 링크/정션은 허용되지 않습니다",
            ),
        ));
    }
    Ok(())
}

/// Returns a non-colliding file path (`report.pdf` -> `report (1).pdf` -> `report (2).pdf`).
/// Uses `symlink_metadata` so broken symlinks are NOT treated as free slots.
pub fn unique_dest_path(target: &Path) -> PathBuf {
    if fs::symlink_metadata(target).is_err() {
        return target.to_path_buf();
    }
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let stem = target
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let ext = target
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for idx in 1..=9999u32 {
        let cand = parent.join(format!("{stem} ({idx}){ext}"));
        if fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    parent.join(format!("{stem}_{ts}{ext}"))
}

fn temp_part_path(parent: &Path, stem_hint: &str) -> PathBuf {
    let mut rnd = [0u8; 6];
    let _ = getrandom::fill(&mut rnd);
    let hex = format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        rnd[0], rnd[1], rnd[2], rnd[3], rnd[4], rnd[5]
    );
    let short: String = stem_hint
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .take(24)
        .collect();
    let tag = if short.is_empty() { "file" } else { short.as_str() };
    parent.join(format!(".{tag}.{hex}.cm2part"))
}

/// RAII cleanup guard for `.cm2part` temp files. MUST be declared BEFORE `File::create`
/// so Rust's reverse drop order closes the file handle before `remove_file` runs on Windows!
struct PartFileGuard {
    path: PathBuf,
    armed: bool,
}

impl PartFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Atomically commits `part_path` to `desired_target` without overwriting any pre-existing file
/// or symlink, even under concurrent uploads (eliminates `unique_dest_path` + `rename` TOCTOU).
fn commit_part_non_destructive(part_path: &Path, desired_target: &Path) -> io::Result<PathBuf> {
    let parent = desired_target.parent().unwrap_or_else(|| Path::new("."));
    let stem = desired_target
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let ext = desired_target
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();

    for idx in 0..=9999u32 {
        let cand = if idx == 0 {
            desired_target.to_path_buf()
        } else {
            parent.join(format!("{stem} ({idx}){ext}"))
        };
        match fs::hard_link(part_path, &cand) {
            Ok(()) => {
                let _ = fs::remove_file(part_path);
                return Ok(cand);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                // Filesystems without hard links (e.g. FAT32/exFAT): fallback to unique + rename.
                let fallback = unique_dest_path(desired_target);
                fs::rename(part_path, &fallback)?;
                return Ok(fallback);
            }
            Err(e) => {
                // On some Windows filesystems (e.g. exFAT), CreateHardLinkW returns ERROR_INVALID_FUNCTION (1).
                if e.raw_os_error() == Some(1) || e.raw_os_error() == Some(50) {
                    let fallback = unique_dest_path(desired_target);
                    fs::rename(part_path, &fallback)?;
                    return Ok(fallback);
                }
                return Err(e);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        crate::i18n::tr(
            "Too many files with the same name",
            "동일한 이름의 파일이 너무 많습니다",
        ),
    ))
}

// -----------------------------------------------------------------------------
// Platform User Profile & Impersonation Helpers (Windows Tray + SYSTEM Service + macOS)
// -----------------------------------------------------------------------------

fn build_host_dirs_from_home(home: PathBuf) -> HostDirs {
    let downloads = home.join("Downloads");
    let recv = downloads.join("ComputerMirror");
    let desktop = pick_existing_dir(&[
        home.join("Desktop"),
        home.join("OneDrive").join("Desktop"),
        home.join("OneDrive").join("바탕 화면"),
    ])
    .unwrap_or_else(|| home.join("Desktop"));
    let documents = pick_existing_dir(&[
        home.join("Documents"),
        home.join("OneDrive").join("Documents"),
        home.join("OneDrive").join("문서"),
    ])
    .unwrap_or_else(|| home.join("Documents"));

    let platform = if cfg!(windows) {
        PLATFORM_WINDOWS
    } else if cfg!(target_os = "macos") {
        PLATFORM_MACOS
    } else {
        PLATFORM_OTHER
    };

    HostDirs {
        platform,
        default_recv_dir: recv.to_string_lossy().into_owned(),
        downloads_dir: downloads.to_string_lossy().into_owned(),
        desktop_dir: desktop.to_string_lossy().into_owned(),
        documents_dir: documents.to_string_lossy().into_owned(),
        home_dir: home.to_string_lossy().into_owned(),
    }
}

fn pick_existing_dir(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.is_dir()).cloned()
}

#[cfg(windows)]
mod win_user {
    use super::{build_host_dirs_from_home, HostDirs};
    use std::io;
    use std::path::PathBuf;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{ImpersonateLoggedOnUser, RevertToSelf};
    use windows_sys::Win32::System::RemoteDesktop::{
        WTSGetActiveConsoleSessionId, WTSQueryUserToken,
    };

    #[link(name = "userenv")]
    extern "system" {
        fn GetUserProfileDirectoryW(
            hToken: HANDLE,
            lpProfileDir: *mut u16,
            lpcchSize: *mut u32,
        ) -> i32;
    }

    unsafe fn profile_dir_from_token(token: HANDLE) -> Option<PathBuf> {
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        let ok = GetUserProfileDirectoryW(token, buf.as_mut_ptr(), &mut len);
        if ok != 0 && len > 1 {
            let actual = buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or((len - 1) as usize);
            let dir = PathBuf::from(String::from_utf16_lossy(&buf[..actual]));
            if dir.exists() {
                return Some(dir);
            }
        }
        None
    }

    /// Resolves the active interactive console user's home directory (safe before impersonation).
    pub fn active_user_home_dir() -> PathBuf {
        if crate::win_service::is_service_or_system_context() {
            unsafe {
                let sid = WTSGetActiveConsoleSessionId();
                if sid != 0 && sid != u32::MAX {
                    let mut token: HANDLE = null_mut();
                    if WTSQueryUserToken(sid, &mut token) != 0 && !token.is_null() {
                        let res = profile_dir_from_token(token);
                        let _ = CloseHandle(token);
                        if let Some(dir) = res {
                            return dir;
                        }
                    }
                }
            }
            let pub_dir = PathBuf::from(r"C:\Users\Public");
            if pub_dir.exists() {
                return pub_dir;
            }
        }
        std::env::var("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(r"C:\Users\Public"))
    }

    /// RAII guard that enforces fail-closed interactive user impersonation in `SYSTEM` mode:
    /// 1. Refuses access while the workstation is locked (`Winlogon` / `Screen-saver` / unknown desktop).
    /// 2. Queries the user's real profile directory BEFORE impersonating (while `SeTcbPrivilege` is active).
    /// 3. Impersonates the logged-on user's token so ALL filesystem ops run under user ACLs only.
    pub struct UserFileContext {
        token: HANDLE,
        impersonating: bool,
        home_dir: PathBuf,
    }

    impl UserFileContext {
        pub fn enter() -> io::Result<Self> {
            if !crate::win_service::is_service_or_system_context() {
                return Ok(Self {
                    token: null_mut(),
                    impersonating: false,
                    home_dir: active_user_home_dir(),
                });
            }

            // Security gate: NEVER expose user files while Windows is on the Lock / Winlogon screen!
            let desk = crate::win_service::current_input_desktop_name();
            if !desk
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("Default"))
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    crate::i18n::tr(
                        "Host is locked. Unlock the host to transfer files",
                        "호스트가 잠금 상태이므로 잠금 해제 후 파일 전송이 가능합니다",
                    ),
                ));
            }

            unsafe {
                let sid = WTSGetActiveConsoleSessionId();
                if sid == 0 || sid == u32::MAX {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        crate::i18n::tr(
                            "File transfer denied because no user is signed in on the host",
                            "호스트에 로그인된 사용자가 없어 파일 전송이 거부되었습니다",
                        ),
                    ));
                }
                let mut token: HANDLE = null_mut();
                if WTSQueryUserToken(sid, &mut token) != 0 && !token.is_null() {
                    let home_dir = profile_dir_from_token(token)
                        .unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"));
                    if ImpersonateLoggedOnUser(token) != 0 {
                        return Ok(Self {
                            token,
                            impersonating: true,
                            home_dir,
                        });
                    }
                    let _ = CloseHandle(token);
                }
            }
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                crate::i18n::tr(
                    "File transfer denied because user impersonation failed",
                    "로그인 사용자 권한으로 전환할 수 없어 파일 전송이 거부되었습니다",
                ),
            ))
        }

        pub fn host_dirs(&self) -> HostDirs {
            build_host_dirs_from_home(self.home_dir.clone())
        }
    }

    impl Drop for UserFileContext {
        fn drop(&mut self) {
            unsafe {
                if self.impersonating {
                    let _ = RevertToSelf();
                }
                if !self.token.is_null() {
                    let _ = CloseHandle(self.token);
                }
            }
        }
    }

    pub fn list_drives() -> Vec<PathBuf> {
        let mut out = Vec::new();
        for ch in b'A'..=b'Z' {
            let p = PathBuf::from(format!("{}:\\", ch as char));
            if p.exists() {
                out.push(p);
            }
        }
        out
    }
}

#[cfg(not(windows))]
mod win_user {
    use super::{build_host_dirs_from_home, HostDirs};
    use std::io;
    use std::path::PathBuf;

    pub fn active_user_home_dir() -> PathBuf {
        std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir())
    }

    pub struct UserFileContext {
        home_dir: PathBuf,
    }

    impl UserFileContext {
        pub fn enter() -> io::Result<Self> {
            Ok(Self {
                home_dir: active_user_home_dir(),
            })
        }

        pub fn host_dirs(&self) -> HostDirs {
            build_host_dirs_from_home(self.home_dir.clone())
        }
    }
}

/// Resolves standard user directories on the current machine (safe for non-impersonated callers).
pub fn resolve_host_dirs() -> HostDirs {
    build_host_dirs_from_home(win_user::active_user_home_dir())
}

/// Default local save folder for downloaded files (`<Downloads>/ComputerMirror`).
pub fn default_local_download_dir() -> PathBuf {
    PathBuf::from(resolve_host_dirs().default_recv_dir)
}

// -----------------------------------------------------------------------------
// Binary Wire Framing Helpers
// -----------------------------------------------------------------------------

fn configure_tcp_stream(stream: &TcpStream) {
    // Crucial on Windows: sockets accepted from a non-blocking TcpListener inherit non-blocking mode!
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let sock = SockRef::from(stream);
    let _ = sock.set_send_buffer_size(1024 * 1024);
    let _ = sock.set_recv_buffer_size(1024 * 1024);
}

fn write_frame(stream: &mut TcpStream, op: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            crate::i18n::tr(
                "Frame size exceeded maximum limit",
                "프레임 크기가 허용 한도를 초과했습니다",
            ),
        ));
    }
    let mut hdr = [0u8; 5];
    hdr[0] = op;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    stream.write_all(&hdr)?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    Ok(())
}

fn read_frame(stream: &mut TcpStream) -> io::Result<(u8, Vec<u8>)> {
    read_frame_limited(stream, MAX_FRAME_LEN)
}

fn read_frame_limited(stream: &mut TcpStream, max_len: usize) -> io::Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr)?;
    let op = hdr[0];
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            if crate::i18n::is_korean() {
                format!("비정상적인 프레임 길이: {len} (한도 {max_len})")
            } else {
                format!("Invalid frame length: {len} (limit {max_len})")
            },
        ));
    }
    let mut buf = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut buf)?;
    }
    Ok((op, buf))
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len() as u32).to_be_bytes());
    out.extend_from_slice(b);
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn u8(&mut self) -> io::Result<u8> {
        if self.pos >= self.buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated u8"));
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }

    fn u32(&mut self) -> io::Result<u32> {
        if 4 > self.buf.len().saturating_sub(self.pos) {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated u32"));
        }
        let v = u32::from_be_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(v)
    }

    fn u64(&mut self) -> io::Result<u64> {
        if 8 > self.buf.len().saturating_sub(self.pos) {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated u64"));
        }
        let v = u64::from_be_bytes(self.buf[self.pos..self.pos + 8].try_into().unwrap());
        self.pos += 8;
        Ok(v)
    }

    fn bytes_exact(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if n > self.buf.len().saturating_sub(self.pos) {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated bytes",
            ));
        }
        let slice = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn string(&mut self) -> io::Result<String> {
        let len = self.u32()? as usize;
        let bytes = self.bytes_exact(len)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 string"))
    }
}

// -----------------------------------------------------------------------------
// Recursive File Enumeration (Safe against symlinks & infinite loops)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct WalkItem {
    src_path: PathBuf,
    rel_path: String,
    is_dir: bool,
    size: u64,
}

fn collect_walk_items(paths: &[PathBuf]) -> io::Result<(Vec<WalkItem>, usize, u64)> {
    let mut items = Vec::new();
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;

    for raw in paths {
        let meta = fs::symlink_metadata(raw)?;
        let base_name = raw
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    crate::i18n::tr(
                        "Cannot transfer a root directory directly",
                        "루트 경로는 직접 전송할 수 없습니다",
                    ),
                )
            })?;
        if meta.file_type().is_symlink() {
            if paths.len() == 1 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    crate::i18n::tr(
                        "Symlinks cannot be transferred for security reasons",
                        "심볼릭 링크는 보안상 전송할 수 없습니다",
                    ),
                ));
            }
            continue;
        }
        if meta.is_file() {
            items.push(WalkItem {
                src_path: raw.clone(),
                rel_path: base_name,
                is_dir: false,
                size: meta.len(),
            });
            file_count += 1;
            total_bytes = total_bytes.saturating_add(meta.len());
        } else if meta.is_dir() {
            walk_dir_recursive(
                raw,
                &base_name,
                0,
                &mut items,
                &mut file_count,
                &mut total_bytes,
            )?;
        }
        if file_count > MAX_BATCH_FILES {
            return Err(io::Error::other(if crate::i18n::is_korean() {
                format!("한 번에 전송 가능한 최대 파일 수({MAX_BATCH_FILES})를 초과했습니다")
            } else {
                format!("Maximum files per batch ({MAX_BATCH_FILES}) exceeded")
            }));
        }
    }
    Ok((items, file_count, total_bytes))
}

fn walk_dir_recursive(
    dir: &Path,
    rel_prefix: &str,
    depth: usize,
    items: &mut Vec<WalkItem>,
    file_count: &mut usize,
    total_bytes: &mut u64,
) -> io::Result<()> {
    if depth >= MAX_WALK_DEPTH {
        return Ok(());
    }
    let mut child_count = 0usize;
    let Ok(rd) = fs::read_dir(dir) else {
        return Ok(());
    };
    let mut entries: Vec<fs::DirEntry> = rd.filter_map(Result::ok).collect();
    entries.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

    for entry in entries {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() {
            continue;
        }
        let rel = format!("{rel_prefix}/{name}");
        child_count += 1;
        if ft.is_file() {
            *file_count += 1;
            if *file_count > MAX_BATCH_FILES {
                return Err(io::Error::other(if crate::i18n::is_korean() {
                    format!("한 번에 전송 가능한 최대 파일 수({MAX_BATCH_FILES})를 초과했습니다")
                } else {
                    format!("Maximum files per batch ({MAX_BATCH_FILES}) exceeded")
                }));
            }
            *total_bytes = total_bytes.saturating_add(meta.len());
            items.push(WalkItem {
                src_path: entry.path(),
                rel_path: rel,
                is_dir: false,
                size: meta.len(),
            });
        } else if ft.is_dir() {
            walk_dir_recursive(
                &entry.path(),
                &rel,
                depth + 1,
                items,
                file_count,
                total_bytes,
            )?;
        }
    }
    if child_count == 0 {
        items.push(WalkItem {
            src_path: dir.to_path_buf(),
            rel_path: rel_prefix.to_owned(),
            is_dir: true,
            size: 0,
        });
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Host-Side Authenticated TCP File Transfer Server
// -----------------------------------------------------------------------------

pub fn spawn_file_server<F>(
    bind_ip: Ipv4Addr,
    file_port: u16,
    peer_policy: crate::config::PeerPolicy,
    loopback: bool,
    stop: Arc<AtomicBool>,
    log_fn: F,
) -> io::Result<FileServerControl>
where
    F: Fn(&str) + Send + Sync + 'static,
{
    let listener = TcpListener::bind((bind_ip, file_port))?;
    let bound_port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;

    let auth: Arc<Mutex<Option<ActiveFileAuth>>> = Arc::new(Mutex::new(None));
    let active_conns = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(log_fn);

    let ctrl = FileServerControl {
        auth: auth.clone(),
        stop: stop.clone(),
        bound_port,
    };

    std::thread::spawn(move || {
        log(&format!(
            "[file-server] Listening on TCP {bind_ip}:{bound_port} (loopback={loopback})"
        ));
        while !stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, peer)) => {
                    let SocketAddr::V4(v4) = peer else {
                        continue;
                    };
                    let peer_ip = *v4.ip();
                    let ip_allowed = loopback || peer_policy.is_allowed(peer_ip);
                    if !ip_allowed {
                        log(&format!(
                            "[file-server] Rejected unauthorized peer {peer_ip}"
                        ));
                        continue;
                    }
                    if active_conns.load(Ordering::Acquire) >= MAX_CONCURRENT_CONNS {
                        log("[file-server] Too many concurrent file connections; dropping new peer");
                        continue;
                    }
                    let auth_c = auth.clone();
                    let conns_c = active_conns.clone();
                    let stop_c = stop.clone();
                    let log_c = log.clone();
                    conns_c.fetch_add(1, Ordering::AcqRel);
                    std::thread::spawn(move || {
                        struct ConnGuard(Arc<AtomicUsize>);
                        impl Drop for ConnGuard {
                            fn drop(&mut self) {
                                self.0.fetch_sub(1, Ordering::AcqRel);
                            }
                        }
                        let _g = ConnGuard(conns_c);
                        if let Err(e) = handle_file_connection(
                            stream, peer_ip, loopback, &auth_c, &stop_c, &*log_c,
                        ) {
                            if e.kind() != io::ErrorKind::UnexpectedEof
                                && e.kind() != io::ErrorKind::ConnectionReset
                                && e.kind() != io::ErrorKind::BrokenPipe
                            {
                                log_c(&format!("[file-server] Connection {peer_ip} ended: {e}"));
                            }
                        }
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(60));
                }
                Err(e) => {
                    log(&format!("[file-server] accept error: {e}"));
                    std::thread::sleep(Duration::from_millis(120));
                }
            }
        }
        log("[file-server] Stopped cleanly.");
    });

    Ok(ctrl)
}

fn handle_file_connection(
    mut stream: TcpStream,
    peer_ip: Ipv4Addr,
    loopback: bool,
    auth: &Mutex<Option<ActiveFileAuth>>,
    stop: &AtomicBool,
    log: &dyn Fn(&str),
) -> io::Result<()> {
    configure_tcp_stream(&stream);

    // Step 1: Pre-auth handshake with tight timeout (5s) and tight frame cap (1 KiB).
    let _ = stream.set_read_timeout(Some(AUTH_TIMEOUT));
    let (op, payload) = read_frame_limited(&mut stream, MAX_PREAUTH_FRAME_LEN)?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    if op != OP_AUTH_REQ || payload.len() < 29 {
        send_auth_err(&mut stream, crate::i18n::tr("Invalid auth request", "잘못된 인증 요청입니다"))?;
        return Ok(());
    }
    if payload[0..4] != FILE_MAGIC || payload[4] != FILE_PROTOCOL_VERSION {
        send_auth_err(
            &mut stream,
            crate::i18n::tr(
                "File transfer protocol version mismatch",
                "파일 전송 프로토콜 버전이 일치하지 않습니다",
            ),
        )?;
        return Ok(());
    }
    let req_sid = u64::from_be_bytes(payload[5..13].try_into().unwrap());
    let req_nonce: [u8; 16] = payload[13..29].try_into().unwrap();

    let authorized = {
        let guard = auth.lock().unwrap();
        guard.as_ref().is_some_and(|a| {
            a.session_id == req_sid
                && crate::auth::ct_eq(&a.nonce, &req_nonce)
                && (a.peer_ip == peer_ip || (loopback && peer_ip.is_loopback()))
        })
    };
    if !authorized {
        log(&format!(
            "[file-server] Auth failed from {peer_ip} (session={req_sid:016x})"
        ));
        send_auth_err(
            &mut stream,
            crate::i18n::tr("Remote session authentication failed", "원격 세션 인증에 실패했습니다"),
        )?;
        return Ok(());
    }

    // Fail-closed check right at handshake: if SYSTEM host is currently locked on Winlogon, reject!
    let dirs = match win_user::UserFileContext::enter() {
        Ok(ctx) => ctx.host_dirs(),
        Err(e) => {
            send_auth_err(&mut stream, &e.to_string())?;
            return Ok(());
        }
    };

    let mut ack = Vec::with_capacity(256);
    ack.push(1);
    ack.push(dirs.platform);
    put_str(&mut ack, &dirs.default_recv_dir);
    put_str(&mut ack, &dirs.downloads_dir);
    put_str(&mut ack, &dirs.desktop_dir);
    put_str(&mut ack, &dirs.documents_dir);
    put_str(&mut ack, &dirs.home_dir);
    put_str(&mut ack, "");
    write_frame(&mut stream, OP_AUTH_ACK, &ack)?;

    // Step 2: Command loop on this authenticated connection.
    while !stop.load(Ordering::Acquire) {
        // Poll 1st byte with short timeout so idle connections exit cleanly on stop/disconnect
        // without ever splitting a 5-byte frame header across timeouts.
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        let mut first_byte = [0u8; 1];
        match stream.read(&mut first_byte) {
            Ok(0) => return Ok(()),
            Ok(1) => {}
            Ok(_) => unreachable!(),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if !is_session_still_valid(auth, req_sid, &req_nonce) {
                    return Ok(());
                }
                continue;
            }
            Err(e) => return Err(e),
        }
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let mut len_bytes = [0u8; 4];
        stream.read_exact(&mut len_bytes)?;
        let op = first_byte[0];
        let len = u32::from_be_bytes(len_bytes) as usize;
        if len > MAX_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                if crate::i18n::is_korean() {
                    format!("비정상적인 프레임 길이: {len}")
                } else {
                    format!("Invalid frame length: {len}")
                },
            ));
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            stream.read_exact(&mut payload)?;
        }

        if !is_session_still_valid(auth, req_sid, &req_nonce) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                crate::i18n::tr("Remote session ended", "원격 세션이 종료되었습니다"),
            ));
        }

        match op {
            OP_LIST_DIR_REQ => handle_list_dir(&mut stream, &payload)?,
            OP_UPLOAD_START => {
                handle_upload(&mut stream, &payload, auth, req_sid, &req_nonce, stop, log)?
            }
            OP_DOWNLOAD_REQ => {
                handle_download(&mut stream, &payload, auth, req_sid, &req_nonce, stop, log)?
            }
            OP_MAKE_DIR_REQ => handle_make_dir(&mut stream, &payload)?,
            OP_CANCEL => {}
            _ => {
                let mut err = vec![0u8];
                put_str(
                    &mut err,
                    &if crate::i18n::is_korean() {
                        format!("지원하지 않는 파일 명령: 0x{op:02x}")
                    } else {
                        format!("Unsupported file command: 0x{op:02x}")
                    },
                );
                write_frame(&mut stream, OP_STATUS_RESP, &err)?;
            }
        }
    }
    Ok(())
}

fn send_auth_err(stream: &mut TcpStream, msg: &str) -> io::Result<()> {
    let mut ack = vec![0u8, PLATFORM_OTHER];
    put_str(&mut ack, "");
    put_str(&mut ack, "");
    put_str(&mut ack, "");
    put_str(&mut ack, "");
    put_str(&mut ack, "");
    put_str(&mut ack, msg);
    write_frame(stream, OP_AUTH_ACK, &ack)
}

fn handle_list_dir(stream: &mut TcpStream, payload: &[u8]) -> io::Result<()> {
    let mut rd = Reader::new(payload);
    let req_path = rd.string()?;
    let trimmed = req_path.trim();

    let listing = if trimmed.is_empty() || trimmed == "__ROOT__" {
        build_root_listing()
    } else {
        match validate_host_abs_path(trimmed) {
            Ok(abs) => build_fs_listing(&abs),
            Err(e) => Err(e),
        }
    };

    let mut out = Vec::with_capacity(4096);
    match listing {
        Ok(dl) => {
            out.push(1);
            put_str(&mut out, &dl.resolved_path);
            put_str(&mut out, &dl.parent_path);
            put_str(&mut out, "");
            let count_pos = out.len();
            out.extend_from_slice(&0u32.to_be_bytes());
            let mut written_count = 0u32;
            for e in dl.entries {
                let entry_wire_len = 4 + e.name.len() + 4 + e.full_path.len() + 1 + 8 + 8;
                if out.len().saturating_add(entry_wire_len) > MAX_LISTING_FRAME_BYTES {
                    break;
                }
                put_str(&mut out, &e.name);
                put_str(&mut out, &e.full_path);
                out.push(e.is_dir as u8);
                out.extend_from_slice(&e.size.to_be_bytes());
                out.extend_from_slice(&e.modified_unix.to_be_bytes());
                written_count += 1;
            }
            out[count_pos..count_pos + 4].copy_from_slice(&written_count.to_be_bytes());
        }
        Err(e) => {
            out.push(0);
            put_str(&mut out, trimmed);
            put_str(&mut out, "");
            put_str(&mut out, &e.to_string());
            out.extend_from_slice(&0u32.to_be_bytes());
        }
    }
    write_frame(stream, OP_LIST_DIR_RESP, &out)
}

fn build_root_listing() -> io::Result<DirListing> {
    let ctx = win_user::UserFileContext::enter()?;
    let dirs = ctx.host_dirs();
    let mut entries = Vec::new();
    let quick = [
        (
            crate::i18n::tr("📥 Received Files (ComputerMirror)", "📥 받은 파일 (ComputerMirror)"),
            &dirs.default_recv_dir,
        ),
        (crate::i18n::tr("⬇ Downloads", "⬇ 다운로드"), &dirs.downloads_dir),
        (crate::i18n::tr("🖥 Desktop", "🖥 바탕 화면"), &dirs.desktop_dir),
        (crate::i18n::tr("📄 Documents", "📄 문서"), &dirs.documents_dir),
        (crate::i18n::tr("🏠 User Home", "🏠 사용자 홈"), &dirs.home_dir),
    ];
    for (label, p) in quick {
        let pb = PathBuf::from(p);
        if p == &dirs.default_recv_dir {
            let _ = fs::create_dir_all(&pb);
        }
        if pb.exists() {
            entries.push(RemoteDirEntry {
                name: label.to_owned(),
                full_path: p.clone(),
                is_dir: true,
                size: 0,
                modified_unix: 0,
            });
        }
    }

    #[cfg(windows)]
    {
        for drv in win_user::list_drives() {
            let s = drv.to_string_lossy().into_owned();
            entries.push(RemoteDirEntry {
                name: format!("{} ({s})", crate::i18n::tr("💾 Drive", "💾 드라이브")),
                full_path: s,
                is_dir: true,
                size: 0,
                modified_unix: 0,
            });
        }
    }
    #[cfg(not(windows))]
    {
        entries.push(RemoteDirEntry {
            name: crate::i18n::tr("💾 Root (/)", "💾 루트 (/)").to_owned(),
            full_path: "/".to_owned(),
            is_dir: true,
            size: 0,
            modified_unix: 0,
        });
    }

    Ok(DirListing {
        resolved_path: String::new(),
        parent_path: String::new(),
        entries,
    })
}

fn build_fs_listing(dir: &Path) -> io::Result<DirListing> {
    let _ctx = win_user::UserFileContext::enter()?;
    let resolved = dir.to_string_lossy().into_owned();
    let parent = match dir.parent() {
        Some(p) if !p.as_os_str().is_empty() && p != dir => p.to_string_lossy().into_owned(),
        _ => String::new(),
    };

    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { meta.len() };
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        entries.push(RemoteDirEntry {
            name,
            full_path: entry.path().to_string_lossy().into_owned(),
            is_dir,
            size,
            modified_unix,
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    Ok(DirListing {
        resolved_path: resolved,
        parent_path: parent,
        entries,
    })
}

fn handle_make_dir(stream: &mut TcpStream, payload: &[u8]) -> io::Result<()> {
    let mut rd = Reader::new(payload);
    let parent = rd.string()?;
    let folder = rd.string()?;

    let res: io::Result<String> = (|| {
        let clean_name = sanitize_single_name(&folder)?;
        let ctx = win_user::UserFileContext::enter()?;
        let base = if parent.trim().is_empty() {
            PathBuf::from(ctx.host_dirs().default_recv_dir)
        } else {
            validate_host_abs_path(&parent)?
        };
        fs::create_dir_all(&base)?;
        let target = base.join(&clean_name);
        fs::create_dir_all(&target)?;
        verify_contained_dir(&base, &target)?;
        Ok(target.to_string_lossy().into_owned())
    })();

    let mut out = Vec::new();
    match res {
        Ok(p) => {
            out.push(1);
            put_str(&mut out, &p);
        }
        Err(e) => {
            out.push(0);
            put_str(&mut out, &e.to_string());
        }
    }
    write_frame(stream, OP_STATUS_RESP, &out)
}

#[allow(clippy::too_many_arguments)]
fn handle_upload(
    stream: &mut TcpStream,
    payload: &[u8],
    auth: &Mutex<Option<ActiveFileAuth>>,
    req_sid: u64,
    req_nonce: &[u8; 16],
    stop: &AtomicBool,
    log: &dyn Fn(&str),
) -> io::Result<()> {
    let mut rd = Reader::new(payload);
    let dest_dir_raw = rd.string()?;
    let rel_raw = rd.string()?;
    let expected_size = rd.u64()?;
    let is_dir_only = if rd.pos < payload.len() {
        rd.u8()? != 0
    } else {
        false
    };

    let rel_clean = match sanitize_rel_path(&rel_raw) {
        Ok(p) => p,
        Err(e) => {
            send_upload_ready_err(stream, &e.to_string())?;
            return Ok(());
        }
    };

    let ctx = match win_user::UserFileContext::enter() {
        Ok(c) => c,
        Err(e) => {
            send_upload_ready_err(stream, &e.to_string())?;
            return Ok(());
        }
    };

    let base_dir = if dest_dir_raw.trim().is_empty() {
        PathBuf::from(ctx.host_dirs().default_recv_dir)
    } else {
        match validate_host_abs_path(&dest_dir_raw) {
            Ok(p) => p,
            Err(e) => {
                send_upload_ready_err(stream, &e.to_string())?;
                return Ok(());
            }
        }
    };

    if let Err(e) = fs::create_dir_all(&base_dir) {
        send_upload_ready_err(
            stream,
            &format!("{}: {e}", crate::i18n::tr("Failed to create target folder", "대상 폴더 생성 실패")),
        )?;
        return Ok(());
    }

    let raw_target = base_dir.join(&rel_clean);
    if is_dir_only {
        let dir_res = fs::create_dir_all(&raw_target)
            .and_then(|_| verify_contained_dir(&base_dir, &raw_target));
        match dir_res {
            Ok(()) => {
                let mut resp = vec![1u8];
                put_str(&mut resp, &raw_target.to_string_lossy());
                put_str(&mut resp, "");
                write_frame(stream, OP_UPLOAD_READY, &resp)?;
            }
            Err(e) => {
                send_upload_ready_err(stream, &e.to_string())?;
            }
        }
        return Ok(());
    }

    let parent_dir = raw_target.parent().unwrap_or(&base_dir);
    if let Err(e) = fs::create_dir_all(parent_dir)
        .and_then(|_| verify_contained_dir(&base_dir, parent_dir))
    {
        send_upload_ready_err(
            stream,
            &format!("{}: {e}", crate::i18n::tr("Failed to validate/create subfolder", "하위 폴더 검증/생성 실패")),
        )?;
        return Ok(());
    }

    let stem_hint = raw_target
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "upload".into());
    let part_path = temp_part_path(parent_dir, &stem_hint);

    // Declare PartFileGuard BEFORE File::create so File always drops before remove_file!
    let mut part_guard = PartFileGuard::new(part_path.clone());
    let mut file = match File::create(&part_path) {
        Ok(f) => f,
        Err(e) => {
            send_upload_ready_err(
                stream,
                &format!("{}: {e}", crate::i18n::tr("Failed to create file", "파일 생성 실패")),
            )?;
            return Ok(());
        }
    };

    let mut ready = vec![1u8];
    put_str(&mut ready, &raw_target.to_string_lossy());
    put_str(&mut ready, "");
    write_frame(stream, OP_UPLOAD_READY, &ready)?;

    let mut hasher = Fnv1a64::new();
    let mut written = 0u64;
    let mut chunk_counter = 0u32;

    loop {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                crate::i18n::tr("Host shutting down", "호스트 종료"),
            ));
        }
        chunk_counter = chunk_counter.wrapping_add(1);
        if (chunk_counter & 0x0F) == 0 && !is_session_still_valid(auth, req_sid, req_nonce) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                crate::i18n::tr(
                    "Remote session ended during transfer",
                    "전송 중 원격 세션이 종료되었습니다",
                ),
            ));
        }
        let (op, chunk) = read_frame(stream)?;
        match op {
            OP_FILE_CHUNK => {
                let next_written = written.saturating_add(chunk.len() as u64);
                if next_written > expected_size {
                    drop(file);
                    drop(part_guard);
                    drop(ctx);
                    send_upload_ack_err(
                        stream,
                        written,
                        &if crate::i18n::is_korean() {
                            format!("전송 크기가 선언된 파일 크기({expected_size} B)를 초과했습니다")
                        } else {
                            format!("Transferred size exceeded declared file size ({expected_size} B)")
                        },
                    )?;
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "uploaded bytes exceeded expected_size",
                    ));
                }
                if let Err(e) = file.write_all(&chunk) {
                    drop(file);
                    drop(part_guard);
                    drop(ctx);
                    send_upload_ack_err(
                        stream,
                        written,
                        &format!("{}: {e}", crate::i18n::tr("Disk write error", "디스크 쓰기 오류")),
                    )?;
                    return Err(e);
                }
                hasher.update(&chunk);
                written = next_written;
            }
            OP_UPLOAD_FINISH => {
                let mut fr = Reader::new(&chunk);
                let client_size = fr.u64()?;
                let client_hash = fr.u64()?;
                let flush_res = file.flush();
                drop(file);

                let final_res: Result<String, String> = if let Err(e) = flush_res {
                    Err(format!("{}: {e}", crate::i18n::tr("Disk flush failed", "디스크 플러시 실패")))
                } else if written != expected_size || written != client_size {
                    Err(if crate::i18n::is_korean() {
                        format!("파일 크기 불일치 (수신={written}, 예상={expected_size})")
                    } else {
                        format!("File size mismatch (received={written}, expected={expected_size})")
                    })
                } else if hasher.finish() != client_hash {
                    Err(crate::i18n::tr("File integrity hash mismatch", "파일 무결성 해시 불일치").into())
                } else if let Err(e) = verify_contained_dir(&base_dir, parent_dir) {
                    Err(format!(
                        "{}: {e}",
                        crate::i18n::tr("Target path security verification failed", "저장 경로 보안 검증 실패")
                    ))
                } else {
                    match commit_part_non_destructive(&part_path, &raw_target) {
                        Ok(saved) => {
                            part_guard.disarm();
                            Ok(saved.to_string_lossy().into_owned())
                        }
                        Err(e) => Err(format!(
                            "{}: {e}",
                            crate::i18n::tr("Failed to finalize saved file", "파일 저장 마무리 실패")
                        )),
                    }
                };

                // Drop impersonation BEFORE calling host_log so ProgramData log stays writable!
                drop(part_guard);
                drop(ctx);

                match final_res {
                    Ok(saved) => {
                        log(&format!(
                            "[file-server] Received {} ({})",
                            saved,
                            format_bytes(written)
                        ));
                        let mut ack = vec![1u8];
                        put_str(&mut ack, &saved);
                        ack.extend_from_slice(&written.to_be_bytes());
                        put_str(&mut ack, "");
                        write_frame(stream, OP_UPLOAD_ACK, &ack)?;
                    }
                    Err(msg) => {
                        send_upload_ack_err(stream, written, &msg)?;
                    }
                }
                return Ok(());
            }
            OP_CANCEL => {
                drop(file);
                drop(part_guard);
                drop(ctx);
                send_upload_ack_err(
                    stream,
                    written,
                    crate::i18n::tr("Transfer cancelled by user", "사용자가 전송을 취소했습니다"),
                )?;
                return Ok(());
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{}: 0x{op:02x}",
                        crate::i18n::tr("Unexpected frame during upload", "업로드 중 예기치 않은 프레임")
                    ),
                ));
            }
        }
    }
}

fn send_upload_ready_err(stream: &mut TcpStream, msg: &str) -> io::Result<()> {
    let mut resp = vec![0u8];
    put_str(&mut resp, "");
    put_str(&mut resp, msg);
    write_frame(stream, OP_UPLOAD_READY, &resp)
}

fn send_upload_ack_err(stream: &mut TcpStream, written: u64, msg: &str) -> io::Result<()> {
    let mut ack = vec![0u8];
    put_str(&mut ack, "");
    ack.extend_from_slice(&written.to_be_bytes());
    put_str(&mut ack, msg);
    write_frame(stream, OP_UPLOAD_ACK, &ack)
}

#[allow(clippy::too_many_arguments)]
fn handle_download(
    stream: &mut TcpStream,
    payload: &[u8],
    auth: &Mutex<Option<ActiveFileAuth>>,
    req_sid: u64,
    req_nonce: &[u8; 16],
    stop: &AtomicBool,
    log: &dyn Fn(&str),
) -> io::Result<()> {
    let mut rd = Reader::new(payload);
    let remote_raw = rd.string()?;

    let target = match validate_host_abs_path(&remote_raw) {
        Ok(p) => p,
        Err(e) => {
            send_download_start_err(stream, &e.to_string())?;
            return Ok(());
        }
    };

    let ctx = match win_user::UserFileContext::enter() {
        Ok(c) => c,
        Err(e) => {
            send_download_start_err(stream, &e.to_string())?;
            return Ok(());
        }
    };

    let (items, total_files, total_bytes) = match collect_walk_items(std::slice::from_ref(&target)) {
        Ok(x) => x,
        Err(e) => {
            send_download_start_err(stream, &e.to_string())?;
            return Ok(());
        }
    };

    let root_name = target
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut start_msg = vec![1u8];
    start_msg.extend_from_slice(&(total_files as u32).to_be_bytes());
    start_msg.extend_from_slice(&total_bytes.to_be_bytes());
    put_str(&mut start_msg, &root_name);
    put_str(&mut start_msg, "");
    write_frame(stream, OP_DOWNLOAD_START, &start_msg)?;

    let mut chunk_buf = vec![0u8; FILE_CHUNK_SIZE];
    let mut sent_files = 0u32;
    let mut sent_bytes_total = 0u64;
    let mut chunk_counter = 0u32;

    for item in items {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                crate::i18n::tr("Host shutting down", "호스트 종료"),
            ));
        }
        if !is_session_still_valid(auth, req_sid, req_nonce) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                crate::i18n::tr(
                    "Remote session ended during transfer",
                    "전송 중 원격 세션이 종료되었습니다",
                ),
            ));
        }

        if item.is_dir {
            let mut hdr = vec![1u8];
            put_str(&mut hdr, &item.rel_path);
            hdr.extend_from_slice(&0u64.to_be_bytes());
            write_frame(stream, OP_DOWNLOAD_FILE_HEADER, &hdr)?;
            continue;
        }

        // Open file BEFORE sending OP_DOWNLOAD_FILE_HEADER so locked/unreadable files fail cleanly!
        let mut f = match File::open(&item.src_path) {
            Ok(f) => f,
            Err(e) => {
                let mut done = vec![0u8];
                done.extend_from_slice(&sent_files.to_be_bytes());
                done.extend_from_slice(&sent_bytes_total.to_be_bytes());
                put_str(
                    &mut done,
                    &format!(
                        "{} ({}): {e}",
                        crate::i18n::tr("Failed to open file", "파일 열기 실패"),
                        item.rel_path
                    ),
                );
                write_frame(stream, OP_DOWNLOAD_COMPLETE, &done)?;
                return Ok(());
            }
        };

        let mut hdr = vec![0u8];
        put_str(&mut hdr, &item.rel_path);
        hdr.extend_from_slice(&item.size.to_be_bytes());
        write_frame(stream, OP_DOWNLOAD_FILE_HEADER, &hdr)?;

        let mut hasher = Fnv1a64::new();
        let mut sent_this = 0u64;
        loop {
            chunk_counter = chunk_counter.wrapping_add(1);
            if (chunk_counter & 0x0F) == 0 && !is_session_still_valid(auth, req_sid, req_nonce) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    crate::i18n::tr(
                        "Remote session ended during transfer",
                        "전송 중 원격 세션이 종료되었습니다",
                    ),
                ));
            }
            let n = f.read(&mut chunk_buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&chunk_buf[..n]);
            write_frame(stream, OP_FILE_CHUNK, &chunk_buf[..n])?;
            sent_this = sent_this.saturating_add(n as u64);
        }

        let mut end = Vec::with_capacity(16);
        end.extend_from_slice(&sent_this.to_be_bytes());
        end.extend_from_slice(&hasher.finish().to_be_bytes());
        write_frame(stream, OP_DOWNLOAD_FILE_END, &end)?;
        sent_files += 1;
        sent_bytes_total = sent_bytes_total.saturating_add(sent_this);
    }

    drop(ctx);
    log(&format!(
        "[file-server] Sent {} ({} files, {})",
        target.display(),
        sent_files,
        format_bytes(sent_bytes_total)
    ));

    let mut done = vec![1u8];
    done.extend_from_slice(&sent_files.to_be_bytes());
    done.extend_from_slice(&sent_bytes_total.to_be_bytes());
    put_str(&mut done, "");
    write_frame(stream, OP_DOWNLOAD_COMPLETE, &done)
}

fn send_download_start_err(stream: &mut TcpStream, msg: &str) -> io::Result<()> {
    let mut resp = vec![0u8];
    resp.extend_from_slice(&0u32.to_be_bytes());
    resp.extend_from_slice(&0u64.to_be_bytes());
    put_str(&mut resp, "");
    put_str(&mut resp, msg);
    write_frame(stream, OP_DOWNLOAD_START, &resp)
}

// -----------------------------------------------------------------------------
// Viewer-Side Authenticated TCP File Transfer Client
// -----------------------------------------------------------------------------

pub struct FileTransferClient {
    stream: TcpStream,
    pub host_dirs: HostDirs,
}

impl FileTransferClient {
    pub fn connect(
        host_ip: Ipv4Addr,
        file_port: u16,
        session_id: u64,
        nonce: [u8; 16],
    ) -> io::Result<Self> {
        let addr = SocketAddr::from((host_ip, file_port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        configure_tcp_stream(&stream);

        let mut auth = Vec::with_capacity(29);
        auth.extend_from_slice(&FILE_MAGIC);
        auth.push(FILE_PROTOCOL_VERSION);
        auth.extend_from_slice(&session_id.to_be_bytes());
        auth.extend_from_slice(&nonce);
        write_frame(&mut stream, OP_AUTH_REQ, &auth)?;

        let (op, resp) = read_frame(&mut stream)?;
        if op != OP_AUTH_ACK {
            return Err(io::Error::other(crate::i18n::tr(
                "Invalid response from host file server",
                "호스트 파일 서버 응답이 올바르지 않습니다",
            )));
        }
        let mut rd = Reader::new(&resp);
        let ok = rd.u8()? != 0;
        let platform = rd.u8()?;
        let default_recv_dir = rd.string()?;
        let downloads_dir = rd.string()?;
        let desktop_dir = rd.string()?;
        let documents_dir = rd.string()?;
        let home_dir = rd.string()?;
        let err_msg = rd.string()?;
        if !ok {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                if err_msg.is_empty() {
                    crate::i18n::tr("File transfer authentication failed", "파일 전송 인증 실패").into()
                } else {
                    err_msg
                },
            ));
        }

        Ok(Self {
            stream,
            host_dirs: HostDirs {
                platform,
                default_recv_dir,
                downloads_dir,
                desktop_dir,
                documents_dir,
                home_dir,
            },
        })
    }

    pub fn list_dir(&mut self, path: &str) -> io::Result<DirListing> {
        let mut req = Vec::with_capacity(path.len() + 4);
        put_str(&mut req, path);
        write_frame(&mut self.stream, OP_LIST_DIR_REQ, &req)?;

        let (op, resp) = read_frame(&mut self.stream)?;
        if op != OP_LIST_DIR_RESP {
            return Err(io::Error::other(crate::i18n::tr(
                "Invalid directory listing response",
                "폴더 목록 응답 오류",
            )));
        }
        let mut rd = Reader::new(&resp);
        let ok = rd.u8()? != 0;
        let resolved_path = rd.string()?;
        let parent_path = rd.string()?;
        let err_msg = rd.string()?;
        let count = rd.u32()? as usize;
        if !ok {
            return Err(io::Error::other(if err_msg.is_empty() {
                crate::i18n::tr("Failed to open folder", "폴더를 열 수 없습니다").into()
            } else {
                err_msg
            }));
        }
        let mut entries = Vec::with_capacity(count.min(65536));
        for _ in 0..count {
            let name = rd.string()?;
            let full_path = rd.string()?;
            let is_dir = rd.u8()? != 0;
            let size = rd.u64()?;
            let modified_unix = rd.u64()?;
            entries.push(RemoteDirEntry {
                name,
                full_path,
                is_dir,
                size,
                modified_unix,
            });
        }
        Ok(DirListing {
            resolved_path,
            parent_path,
            entries,
        })
    }

    pub fn make_dir(&mut self, parent_dir: &str, name: &str) -> io::Result<String> {
        let mut req = Vec::with_capacity(parent_dir.len() + name.len() + 8);
        put_str(&mut req, parent_dir);
        put_str(&mut req, name);
        write_frame(&mut self.stream, OP_MAKE_DIR_REQ, &req)?;

        let (op, resp) = read_frame(&mut self.stream)?;
        if op != OP_STATUS_RESP {
            return Err(io::Error::other(crate::i18n::tr(
                "Invalid folder creation response",
                "폴더 생성 응답 오류",
            )));
        }
        let mut rd = Reader::new(&resp);
        let ok = rd.u8()? != 0;
        let msg = rd.string()?;
        if ok {
            Ok(msg)
        } else {
            Err(io::Error::other(msg))
        }
    }

    /// Uploads one or more local files and/or directories to `remote_dest_dir`
    /// (empty string uses host's default `Downloads/ComputerMirror` folder).
    pub fn upload_paths(
        &mut self,
        local_paths: &[PathBuf],
        remote_dest_dir: &str,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(TransferProgress),
    ) -> io::Result<TransferSummary> {
        let (items, total_files, total_bytes) = collect_walk_items(local_paths)?;
        if items.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                crate::i18n::tr("No files to transfer", "전송할 파일이 없습니다"),
            ));
        }

        let t0 = Instant::now();
        let mut done_bytes = 0u64;
        let mut done_files = 0usize;
        let mut last_saved = String::new();
        let mut buf = vec![0u8; FILE_CHUNK_SIZE];
        let mut last_cb = Instant::now() - Duration::from_secs(1);

        for item in items {
            if cancel.load(Ordering::Acquire) {
                let _ = write_frame(&mut self.stream, OP_CANCEL, &[]);
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    crate::i18n::tr("Transfer cancelled", "전송이 취소되었습니다"),
                ));
            }

            // Open local file BEFORE sending OP_UPLOAD_START so unreadable local files never desync the stream!
            let mut opened_file = if item.is_dir {
                None
            } else {
                Some(File::open(&item.src_path)?)
            };
            let exact_size = if let Some(ref f) = opened_file {
                f.metadata().map(|m| m.len()).unwrap_or(item.size)
            } else {
                0
            };

            let mut start = Vec::with_capacity(remote_dest_dir.len() + item.rel_path.len() + 20);
            put_str(&mut start, remote_dest_dir);
            put_str(&mut start, &item.rel_path);
            start.extend_from_slice(&exact_size.to_be_bytes());
            start.push(item.is_dir as u8);
            write_frame(&mut self.stream, OP_UPLOAD_START, &start)?;

            let (op, ready) = read_frame(&mut self.stream)?;
            if op != OP_UPLOAD_READY {
                return Err(io::Error::other(crate::i18n::tr(
                    "Invalid host upload-ready response",
                    "호스트 업로드 준비 응답 오류",
                )));
            }
            let mut rd = Reader::new(&ready);
            let ok = rd.u8()? != 0;
            let final_path = rd.string()?;
            let err_msg = rd.string()?;
            if !ok {
                return Err(io::Error::other(if err_msg.is_empty() {
                    crate::i18n::tr(
                        "Host rejected file creation",
                        "호스트에서 파일 생성을 거부했습니다",
                    )
                    .into()
                } else {
                    err_msg
                }));
            }
            if item.is_dir {
                last_saved = final_path;
                continue;
            }

            let file_idx = done_files + 1;
            let f = opened_file.as_mut().unwrap();
            let mut hasher = Fnv1a64::new();
            let mut sent_this = 0u64;

            loop {
                if cancel.load(Ordering::Acquire) {
                    let _ = write_frame(&mut self.stream, OP_CANCEL, &[]);
                    let _ = read_frame(&mut self.stream);
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        crate::i18n::tr("Transfer cancelled", "전송이 취소되었습니다"),
                    ));
                }
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                write_frame(&mut self.stream, OP_FILE_CHUNK, &buf[..n])?;
                sent_this = sent_this.saturating_add(n as u64);
                done_bytes = done_bytes.saturating_add(n as u64);

                if last_cb.elapsed() >= Duration::from_millis(50) || sent_this == exact_size {
                    let secs = t0.elapsed().as_secs_f64().max(0.001);
                    on_progress(TransferProgress {
                        direction: TransferDirection::Upload,
                        current_name: item.rel_path.clone(),
                        file_index: file_idx,
                        total_files: total_files.max(1),
                        done_bytes,
                        total_bytes: total_bytes.max(1),
                        bytes_per_sec: (done_bytes as f64 / secs) as u64,
                    });
                    last_cb = Instant::now();
                }
            }

            let mut fin = Vec::with_capacity(16);
            fin.extend_from_slice(&sent_this.to_be_bytes());
            fin.extend_from_slice(&hasher.finish().to_be_bytes());
            write_frame(&mut self.stream, OP_UPLOAD_FINISH, &fin)?;

            let (op, ack) = read_frame(&mut self.stream)?;
            if op != OP_UPLOAD_ACK {
                return Err(io::Error::other(crate::i18n::tr(
                    "Invalid host upload-finish response",
                    "호스트 업로드 완료 응답 오류",
                )));
            }
            let mut ar = Reader::new(&ack);
            let ok = ar.u8()? != 0;
            let saved_path = ar.string()?;
            let _bytes_written = ar.u64()?;
            let err_msg = ar.string()?;
            if !ok {
                return Err(io::Error::other(if err_msg.is_empty() {
                    crate::i18n::tr(
                        "Host storage verification failed",
                        "호스트 저장 검증 실패",
                    )
                    .into()
                } else {
                    err_msg
                }));
            }
            done_files += 1;
            last_saved = saved_path;

            let secs = t0.elapsed().as_secs_f64().max(0.001);
            on_progress(TransferProgress {
                direction: TransferDirection::Upload,
                current_name: item.rel_path,
                file_index: done_files,
                total_files: total_files.max(1),
                done_bytes,
                total_bytes: total_bytes.max(1),
                bytes_per_sec: (done_bytes as f64 / secs) as u64,
            });
            last_cb = Instant::now();
        }

        Ok(TransferSummary {
            direction: TransferDirection::Upload,
            files_transferred: done_files,
            total_bytes: done_bytes,
            elapsed: t0.elapsed(),
            last_saved_path: last_saved,
        })
    }

    /// Downloads one or more remote files and/or folders into `local_dest_dir`.
    pub fn download_paths(
        &mut self,
        remote_paths: &[String],
        local_dest_dir: &Path,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(TransferProgress),
    ) -> io::Result<TransferSummary> {
        if remote_paths.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                crate::i18n::tr("Select an item to download", "다운로드할 항목을 선택하세요"),
            ));
        }
        fs::create_dir_all(local_dest_dir)?;

        let t0 = Instant::now();
        let mut total_done_files = 0usize;
        let mut total_done_bytes = 0u64;
        let mut last_saved = String::new();
        let mut last_cb = Instant::now() - Duration::from_secs(1);

        for remote_path in remote_paths {
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    crate::i18n::tr("Download cancelled", "다운로드가 취소되었습니다"),
                ));
            }

            let mut req = Vec::with_capacity(remote_path.len() + 4);
            put_str(&mut req, remote_path);
            write_frame(&mut self.stream, OP_DOWNLOAD_REQ, &req)?;

            let (op, start_p) = read_frame(&mut self.stream)?;
            if op != OP_DOWNLOAD_START {
                return Err(io::Error::other(crate::i18n::tr(
                    "Invalid download-start response",
                    "다운로드 시작 응답 오류",
                )));
            }
            let mut sr = Reader::new(&start_p);
            let ok = sr.u8()? != 0;
            let batch_files = (sr.u32()? as usize).max(1);
            let batch_bytes = sr.u64()?.max(1);
            let _root_name = sr.string()?;
            let err_msg = sr.string()?;
            if !ok {
                return Err(io::Error::other(if err_msg.is_empty() {
                    crate::i18n::tr(
                        "Cannot access remote file",
                        "원격 파일에 접근할 수 없습니다",
                    )
                    .into()
                } else {
                    err_msg
                }));
            }

            let mut batch_done_files = 0usize;
            let mut batch_done_bytes = 0u64;

            loop {
                if cancel.load(Ordering::Acquire) {
                    let _ = self.stream.shutdown(std::net::Shutdown::Both);
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        crate::i18n::tr("Download cancelled", "다운로드가 취소되었습니다"),
                    ));
                }
                let (op, frame) = read_frame(&mut self.stream)?;
                match op {
                    OP_DOWNLOAD_FILE_HEADER => {
                        let mut hr = Reader::new(&frame);
                        let is_dir = hr.u8()? != 0;
                        let rel_raw = hr.string()?;
                        let file_size = hr.u64()?;
                        let rel_clean = sanitize_rel_path(&rel_raw)?;
                        let raw_target = local_dest_dir.join(&rel_clean);

                        if is_dir {
                            fs::create_dir_all(&raw_target)?;
                            verify_contained_dir(local_dest_dir, &raw_target)?;
                            last_saved = raw_target.to_string_lossy().into_owned();
                            continue;
                        }

                        let parent_dir = raw_target.parent().unwrap_or(local_dest_dir);
                        fs::create_dir_all(parent_dir)?;
                        verify_contained_dir(local_dest_dir, parent_dir)?;

                        let stem_hint = raw_target
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "download".into());
                        let part_path = temp_part_path(parent_dir, &stem_hint);
                        // Declare PartFileGuard BEFORE File::create so any `?` error removes `.cm2part` cleanly!
                        let mut part_guard = PartFileGuard::new(part_path.clone());
                        let mut f = File::create(&part_path)?;
                        let mut hasher = Fnv1a64::new();
                        let mut recv_this = 0u64;

                        loop {
                            if cancel.load(Ordering::Acquire) {
                                drop(f);
                                let _ = self.stream.shutdown(std::net::Shutdown::Both);
                                return Err(io::Error::new(
                                    io::ErrorKind::Interrupted,
                                    crate::i18n::tr("Download cancelled", "다운로드가 취소되었습니다"),
                                ));
                            }
                            let (cop, cdata) = read_frame(&mut self.stream)?;
                            match cop {
                                OP_FILE_CHUNK => {
                                    f.write_all(&cdata)?;
                                    hasher.update(&cdata);
                                    recv_this = recv_this.saturating_add(cdata.len() as u64);
                                    batch_done_bytes =
                                        batch_done_bytes.saturating_add(cdata.len() as u64);
                                    total_done_bytes =
                                        total_done_bytes.saturating_add(cdata.len() as u64);

                                    if last_cb.elapsed() >= Duration::from_millis(50)
                                        || recv_this >= file_size
                                    {
                                        let secs = t0.elapsed().as_secs_f64().max(0.001);
                                        on_progress(TransferProgress {
                                            direction: TransferDirection::Download,
                                            current_name: rel_raw.clone(),
                                            file_index: batch_done_files + 1,
                                            total_files: batch_files,
                                            done_bytes: batch_done_bytes,
                                            total_bytes: batch_bytes,
                                            bytes_per_sec: (total_done_bytes as f64 / secs) as u64,
                                        });
                                        last_cb = Instant::now();
                                    }
                                }
                                OP_DOWNLOAD_FILE_END => {
                                    let mut er = Reader::new(&cdata);
                                    let host_sent = er.u64()?;
                                    let host_hash = er.u64()?;
                                    f.flush()?;
                                    drop(f);
                                    if recv_this != host_sent || hasher.finish() != host_hash {
                                        return Err(io::Error::new(
                                            io::ErrorKind::InvalidData,
                                            format!(
                                                "{}: {rel_raw}",
                                                crate::i18n::tr("Downloaded file integrity error", "다운로드 파일 무결성 오류")
                                            ),
                                        ));
                                    }
                                    verify_contained_dir(local_dest_dir, parent_dir)?;
                                    let saved =
                                        commit_part_non_destructive(&part_path, &raw_target)?;
                                    part_guard.disarm();
                                    batch_done_files += 1;
                                    total_done_files += 1;
                                    last_saved = saved.to_string_lossy().into_owned();

                                    let secs = t0.elapsed().as_secs_f64().max(0.001);
                                    on_progress(TransferProgress {
                                        direction: TransferDirection::Download,
                                        current_name: rel_raw,
                                        file_index: batch_done_files,
                                        total_files: batch_files,
                                        done_bytes: batch_done_bytes,
                                        total_bytes: batch_bytes,
                                        bytes_per_sec: (total_done_bytes as f64 / secs) as u64,
                                    });
                                    last_cb = Instant::now();
                                    break;
                                }
                                _ => {
                                    return Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        format!(
                                            "{}: 0x{cop:02x}",
                                            crate::i18n::tr("Unexpected frame during download", "다운로드 중 예기치 않은 프레임")
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                    OP_DOWNLOAD_COMPLETE => {
                        let mut cr = Reader::new(&frame);
                        let ok = cr.u8()? != 0;
                        let _files = cr.u32()?;
                        let _bytes = cr.u64()?;
                        let err_msg = cr.string()?;
                        if !ok {
                            return Err(io::Error::other(err_msg));
                        }
                        break;
                    }
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "{}: 0x{op:02x}",
                                crate::i18n::tr("Download protocol error", "다운로드 프로토콜 오류")
                            ),
                        ));
                    }
                }
            }
        }

        Ok(TransferSummary {
            direction: TransferDirection::Download,
            files_transferred: total_done_files,
            total_bytes: total_done_bytes,
            elapsed: t0.elapsed(),
            last_saved_path: last_saved,
        })
    }
}

/// Checks if a path has any `ParentDir` (`..`) components (helper for unit tests / validation).
pub fn has_parent_traversal(p: &Path) -> bool {
    p.components().any(|c| matches!(c, Component::ParentDir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let mut rnd = [0u8; 4];
        let _ = getrandom::fill(&mut rnd);
        let dir = std::env::temp_dir().join(format!(
            "cm2_ft_{tag}_{:08x}",
            u32::from_be_bytes(rnd)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn count_part_files(dir: &Path) -> usize {
        let mut n = 0;
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    n += count_part_files(&p);
                } else if e
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".cm2part")
                {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn sanitize_and_abs_path_validators_block_attacks() {
        // Relative path attacks
        assert!(sanitize_rel_path("../secret.txt").is_err());
        assert!(sanitize_rel_path("a/../../etc/passwd").is_err());
        assert!(sanitize_rel_path("/abs/path.txt").is_err());
        assert!(sanitize_rel_path(r"C:\Windows\win.ini").is_err());
        assert!(sanitize_rel_path("CON.txt").is_err());
        assert!(sanitize_rel_path("bad\0name.txt").is_err());
        // Excessive nesting depth (> MAX_WALK_DEPTH)
        let too_deep = (0..40).map(|i| format!("d{i}")).collect::<Vec<_>>().join("/");
        assert!(sanitize_rel_path(&too_deep).is_err());

        // Host absolute path attacks (UNC, device namespaces, relative, ..)
        assert!(validate_host_abs_path(r"\\attacker\share\file.txt").is_err());
        assert!(validate_host_abs_path("//attacker/share/file.txt").is_err());
        assert!(validate_host_abs_path(r"\\.\PhysicalDrive0").is_err());
        assert!(validate_host_abs_path(r"\\?\C:\Windows").is_err());
        assert!(validate_host_abs_path("relative/path").is_err());
        assert!(validate_host_abs_path("bad\0path").is_err());

        let clean = sanitize_rel_path("프로젝트/2026 보고서 (최종).pdf").unwrap();
        assert!(!has_parent_traversal(&clean));
        assert_eq!(clean, PathBuf::from("프로젝트").join("2026 보고서 (최종).pdf"));
    }

    #[test]
    fn unique_dest_path_avoids_overwriting_existing_files() {
        let dir = temp_test_dir("uniq");
        let p = dir.join("sample.txt");
        assert_eq!(unique_dest_path(&p), p);
        fs::write(&p, b"first").unwrap();
        let p1 = unique_dest_path(&p);
        assert_eq!(p1, dir.join("sample (1).txt"));
        fs::write(&p1, b"second").unwrap();
        let p2 = unique_dest_path(&p);
        assert_eq!(p2, dir.join("sample (2).txt"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_fnv1a_matches_protocol_fnv1a() {
        let data: Vec<u8> = (0..150_000).map(|i| (i * 31 % 251) as u8).collect();
        let mut h = Fnv1a64::new();
        for chunk in data.chunks(4096) {
            h.update(chunk);
        }
        assert_eq!(h.finish(), crate::protocol::fnv1a_64(&data));
    }

    #[test]
    fn loopback_tcp_auth_list_upload_download_zero_byte_empty_dir_and_cancel_cleanup() {
        let src_dir = temp_test_dir("src");
        let host_dest = temp_test_dir("host_dest");
        let local_dl = temp_test_dir("local_dl");

        // Build test payload: 256 KiB binary + 0-byte file + nested Korean folder + empty folder!
        let big_file = src_dir.join("영상_샘플.bin");
        let big_bytes: Vec<u8> = (0..(256 * 1024 + 137))
            .map(|i| ((i * 73 + 19) & 0xFF) as u8)
            .collect();
        fs::write(&big_file, &big_bytes).unwrap();

        let zero_file = src_dir.join("빈파일.txt");
        fs::write(&zero_file, b"").unwrap();

        let empty_dir = src_dir.join("빈폴더");
        fs::create_dir_all(&empty_dir).unwrap();

        let sub = src_dir.join("작업폴더").join("하위");
        fs::create_dir_all(&sub).unwrap();
        let nested_file = sub.join("메모.txt");
        fs::write(&nested_file, "Computer Mirror v2 양방향 전송 테스트!".as_bytes()).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let ctrl = spawn_file_server(
            Ipv4Addr::LOCALHOST,
            0,
            crate::config::PeerPolicy {
                allowed_peers: vec![Ipv4Addr::LOCALHOST],
                explicit: true,
            },
            true,
            stop.clone(),
            |_| {},
        )
        .unwrap();
        let port = ctrl.bound_port();
        let sid = 0x1122_3344_5566_7788u64;
        let nonce = [0x5Au8; 16];

        // 1. Must reject when no active session exists.
        assert!(FileTransferClient::connect(Ipv4Addr::LOCALHOST, port, sid, nonce).is_err());

        // 2. Authorize active session, reject wrong nonce, accept right nonce.
        ctrl.set_session(sid, nonce, Ipv4Addr::LOCALHOST);
        assert!(FileTransferClient::connect(Ipv4Addr::LOCALHOST, port, sid, [0x99u8; 16]).is_err());

        let mut client =
            FileTransferClient::connect(Ipv4Addr::LOCALHOST, port, sid, nonce).unwrap();

        // 3. Reject UNC path in list_dir cleanly without dropping connection.
        assert!(client.list_dir(r"\\attacker\share").is_err());

        // 4. MakeDir & ListDir
        let created = client
            .make_dir(&host_dest.to_string_lossy(), "받은폴더")
            .unwrap();
        assert!(Path::new(&created).is_dir());

        let listing = client.list_dir(&host_dest.to_string_lossy()).unwrap();
        assert!(listing.entries.iter().any(|e| e.name == "받은폴더" && e.is_dir));

        // 5. Upload binary + 0-byte file + nested folder + empty folder into `created`
        let cancel = AtomicBool::new(false);
        let mut progress_ticks = 0usize;
        let up = client
            .upload_paths(
                &[
                    big_file.clone(),
                    zero_file.clone(),
                    empty_dir.clone(),
                    src_dir.join("작업폴더"),
                ],
                &created,
                &cancel,
                &mut |_| progress_ticks += 1,
            )
            .unwrap();
        assert_eq!(up.files_transferred, 3);
        assert!(progress_ticks >= 3);
        assert_eq!(
            fs::read(Path::new(&created).join("영상_샘플.bin")).unwrap(),
            big_bytes
        );
        assert_eq!(
            fs::read(Path::new(&created).join("빈파일.txt")).unwrap(),
            Vec::<u8>::new()
        );
        assert!(Path::new(&created).join("빈폴더").is_dir());
        assert_eq!(
            fs::read_to_string(
                Path::new(&created)
                    .join("작업폴더")
                    .join("하위")
                    .join("메모.txt")
            )
            .unwrap(),
            "Computer Mirror v2 양방향 전송 테스트!"
        );

        // 6. Upload same file again -> verify atomic non-destructive collision rename!
        let up2 = client
            .upload_paths(&[big_file.clone()], &created, &cancel, &mut |_| {})
            .unwrap();
        assert_eq!(up2.files_transferred, 1);
        assert!(Path::new(&created).join("영상_샘플 (1).bin").exists());

        // 7. Download entire remote folder back into `local_dl`
        let dl = client
            .download_paths(&[created.clone()], &local_dl, &cancel, &mut |_| {})
            .unwrap();
        assert_eq!(dl.files_transferred, 4);
        assert_eq!(
            fs::read(local_dl.join("받은폴더").join("영상_샘플.bin")).unwrap(),
            big_bytes
        );
        assert_eq!(
            fs::read(local_dl.join("받은폴더").join("빈파일.txt")).unwrap(),
            Vec::<u8>::new()
        );
        assert!(local_dl.join("받은폴더").join("빈폴더").is_dir());

        // 8. Mid-upload cancellation leaves ZERO `.cm2part` temp files behind!
        let cancel_mid = AtomicBool::new(false);
        let cancel_res = client.upload_paths(
            &[big_file.clone()],
            &created,
            &cancel_mid,
            &mut |_| cancel_mid.store(true, Ordering::Release),
        );
        assert!(cancel_res.is_err());
        assert_eq!(count_part_files(&host_dest), 0);
        assert_eq!(count_part_files(&local_dl), 0);

        // 9. Oversized upload payload (> expected_size) must be rejected & leave ZERO `.cm2part`!
        let mut raw_stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        configure_tcp_stream(&raw_stream);
        let mut auth_p = Vec::with_capacity(29);
        auth_p.extend_from_slice(&FILE_MAGIC);
        auth_p.push(FILE_PROTOCOL_VERSION);
        auth_p.extend_from_slice(&sid.to_be_bytes());
        auth_p.extend_from_slice(&nonce);
        write_frame(&mut raw_stream, OP_AUTH_REQ, &auth_p).unwrap();
        let (ack_op, _) = read_frame(&mut raw_stream).unwrap();
        assert_eq!(ack_op, OP_AUTH_ACK);

        let mut fake_start = Vec::new();
        put_str(&mut fake_start, &created);
        put_str(&mut fake_start, "oversized.bin");
        fake_start.extend_from_slice(&10u64.to_be_bytes()); // claims 10 bytes
        fake_start.push(0);
        write_frame(&mut raw_stream, OP_UPLOAD_START, &fake_start).unwrap();
        let (r_op, _) = read_frame(&mut raw_stream).unwrap();
        assert_eq!(r_op, OP_UPLOAD_READY);
        write_frame(&mut raw_stream, OP_FILE_CHUNK, &[0xAAu8; 64]).unwrap(); // sends 64 bytes > 10!
        let (err_op, err_body) = read_frame(&mut raw_stream).unwrap();
        assert_eq!(err_op, OP_UPLOAD_ACK);
        assert_eq!(err_body[0], 0);
        drop(raw_stream);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(count_part_files(&host_dest), 0);
        assert!(!Path::new(&created).join("oversized.bin").exists());

        ctrl.clear_session(sid);
        ctrl.stop();
        let _ = fs::remove_dir_all(&src_dir);
        let _ = fs::remove_dir_all(&host_dest);
        let _ = fs::remove_dir_all(&local_dl);
    }
}
