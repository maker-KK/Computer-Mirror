//! Native Win32 + Direct3D 11 Flip-Discard (`ALLOW_TEARING`) Zero-Copy Viewer.
//!
//! - Zero `mpv.exe`, zero Lua, zero stdout/stdin text pipes!
//! - Direct `ID3D11VideoProcessorBlt` from D3D11VA Hardware Decoder Texture2DArray slice
//!   straight to SwapChain backbuffer -> `Present(0, DXGI_PRESENT_ALLOW_TEARING)`.
//! - Sub-millisecond non-blocking binary Mouse & physical-ScanCode Keyboard input (with
//!   local IME bypassed in control mode so remote Windows Korean IME composes live!).
//! - Dedicated Video & Control UDP sockets + RS FEC + instant PLI + auto-reconnect.
//! - Live translucent Moonlight-style telemetry HUD (`Ctrl+Shift+O`).

use crate::agent_ipc::{key_name_to_events, norm_f64_to_u16, unicode_text_to_events};
use crate::config::{AppConfig, CodecChoice, HostTarget};
use crate::desktop_ai::{
    local_win::encode_bgra_to_jpeg, ViewerAiBridge, ViewerBridgeHandler,
};
use crate::fec_transport::{AssembledFrame, FrameReassembler};
use crate::mobile_ai::ParsedAiAction;
use crate::mobile_ws::json_escape;
use crate::protocol::*;
use crate::rescue::{
    format_status_report, send_rescue_with_fallback, RescueOp, RescueStatus,
};
use crate::viewer_core::{resolve_host_switch, HostSwitchAction, KeyWindow, ViewerExit};
use crate::win_audio::{run_wasapi_player, ViewerAudioTelemetry};
use crate::win_clipboard::{read_clipboard, spawn_clipboard_watcher, write_clipboard, ClipboardPayload};
use crate::win_d3d::{win_err, D3dContext, GpuVideoProcessor, HighResTimer, MfGuard};
use crate::win_decoder::HwDecoder;
use crate::win_file_ui::{enable_drag_drop, extract_dropped_paths, FileTransferController};
use crate::win_input::{CM_SYNTHETIC_EXTRA_INFO, CURSOR_IDS};
use socket2::SockRef;
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::{HWND as WinHWND, RECT as WinRECT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::*;
use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId, OpenProcess,
    OpenProcessToken, SetThreadPriority, PROCESS_QUERY_LIMITED_INFORMATION,
    THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::HDROP;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_APP_CURSOR: u32 = WM_APP + 1;
const WM_APP_HUD: u32 = WM_APP + 2;
const WM_APP_TITLE: u32 = WM_APP + 3;
const WM_APP_AUTO_FIT: u32 = WM_APP + 4;
const WM_APP_BAR_REFRESH: u32 = WM_APP + 5;
const WM_APP_LOCAL_ACTION: u32 = WM_APP + 6;
const WM_APP_ARM_TIMERS: u32 = WM_APP + 7;
const WM_APP_REHOOK: u32 = WM_APP + 20;

const TIMER_SHIFT_SYNC: usize = 9001;
const TIMER_HOOK_WATCHDOG: usize = 9002;
const ARM_TIMER_SHIFT_SYNC: u8 = 1 << 0;
const ARM_TIMER_HOOK_WATCHDOG: u8 = 1 << 1;
const DWMWA_CLOAKED: u32 = 14;
const LL_PASSTHROUGH_RING_LEN: usize = 64;

#[link(name = "imm32")]
extern "system" {
    fn ImmAssociateContext(hwnd: HWND, himc: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    fn ImmGetVirtualKey(hwnd: HWND) -> u32;
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmGetWindowAttribute(
        hwnd: HWND,
        dwattribute: u32,
        pvattribute: *mut std::ffi::c_void,
        cbattribute: u32,
    ) -> i32;
}

const BAR_BASE_HEIGHT_PX: i32 = 34;

// Toolbar button IDs (0 = none)
const BTN_SMART_FIT: u8 = 1;
const BTN_SIZE_MENU: u8 = 2;
const BTN_TRIM_BARS: u8 = 3;
const BTN_HUD: u8 = 4;
const BTN_MONITOR: u8 = 5;
const BTN_FULLSCREEN: u8 = 6;
const BTN_CONTROL: u8 = 7;
const BTN_SETTINGS: u8 = 8;
const BTN_AUDIO: u8 = 9;
const BTN_FILES: u8 = 10;
const BTN_HOST_SWITCH: u8 = 11;
const BTN_AI: u8 = 12;

// Popup size menu command IDs
const CMD_FIT_SMART: u32 = 1001;
const CMD_FIT_MAX: u32 = 1002;
const CMD_FIT_ONE_TO_ONE: u32 = 1003;
const CMD_FIT_COMPACT: u32 = 1004;
const CMD_FIT_TRIM: u32 = 1005;
const CMD_TOGGLE_BAR: u32 = 1006;
const CMD_OPEN_SETTINGS: u32 = 1007;
const CMD_OPEN_FILES: u32 = 1008;

// Popup host switcher command IDs
const CMD_SWITCH_HOST_BASE: u32 = 2000;
const CMD_SWITCH_HOST_MAX: u32 = 2064;
const CMD_SWITCH_HOST_TOGGLE: u32 = 2098;
const CMD_OPEN_LAUNCHER: u32 = 2099;

// Popup Out-of-Band Rescue command IDs
const CMD_RESCUE_STATUS: u32 = 2101;
const CMD_RESCUE_RESTART: u32 = 2102;
const CMD_RESCUE_REBOOT: u32 = 2103;
const CMD_RESCUE_FORCE_REBOOT: u32 = 2104;

// Settings modal control IDs
const DLG_CHK_PRIVACY: i32 = 3001;
const DLG_CHK_LOCK: i32 = 3002;
const DLG_CHK_AUDIO: i32 = 3006;
const DLG_CHK_TOOLBAR: i32 = 3003;
const DLG_CHK_HUD: i32 = 3004;
const DLG_CHK_TEARING: i32 = 3005;
const DLG_BTN_SAVE: i32 = 3010;
const DLG_BTN_CANCEL: i32 = 3011;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowSizePreset {
    /// Comfortable ~90% work-area fit (or pixel-perfect 1:1 when smaller), exact aspect ratio, 0 black bars.
    SmartFit,
    /// Maximum exact-aspect-ratio fit inside monitor work area (excluding taskbar, frame & top bar).
    MaxFit,
    /// Exact 1:1 remote pixel size + frame + top bar (aspect-clamped if larger than work area).
    OneToOne,
    /// Compact ~65% work-area fit for side-by-side multitasking.
    Compact,
    /// Keeps the current window area roughly the same while trimming black letterbox/pillarbox bars.
    TrimCurrent,
}

#[derive(Debug, Clone)]
pub struct ViewerLaunchOptions {
    pub host_name: String,
    pub host_ip: Ipv4Addr,
    pub lan_ip: Option<Ipv4Addr>,
    pub video_port: u16,
    pub codec: CodecChoice,
    pub fps: u16,
    pub bitrate_mbps: u16,
    pub fec_percent: u8,
    pub match_viewer_resolution: bool,
    pub allow_tearing: bool,
    pub show_hud: bool,
    pub show_toolbar: bool,
    pub privacy_curtain: bool,
    pub lock_on_disconnect: bool,
    pub audio_enabled: bool,
    pub auth_psk: String,
    pub cfg_path: Option<PathBuf>,
    pub headless_bench_secs: Option<u64>,
    pub targets: Vec<HostTarget>,
    pub initial_target_idx: Option<usize>,
    pub global_psk: String,
    pub cli_port: Option<u16>,
    pub cli_codec: Option<CodecChoice>,
    pub cli_fps: Option<u16>,
    pub cli_bitrate: Option<u16>,
    pub cli_psk: Option<String>,
}

#[derive(Default)]
struct SharedTelemetry {
    connected: AtomicBool,
    reconnecting: AtomicBool,
    uipi_blocked: AtomicBool,
    codec: AtomicU8,
    stream_w: AtomicU32,
    stream_h: AtomicU32,
    rx_fps_x10: AtomicU32,
    encode_us: AtomicU32,
    decode_us: AtomicU32,
    render_us: AtomicU32,
    srtt_us: AtomicU32,
    jitter_us: AtomicU32,
    bitrate_kbps: AtomicU32,
    loss_permille: AtomicU32,
    fec_recovered_total: AtomicU64,
    frames_rendered: AtomicU64,
    monitor_idx: AtomicU8,
    monitor_count: AtomicU8,
    encoder_name: Mutex<String>,
    decoder_name: Mutex<String>,
    status_line: Mutex<String>,
}

struct SessionState {
    nonce: [u8; 16],
    session_id: u64,
    ctrl_sock: Arc<UdpSocket>,
}

impl SharedTelemetry {
    fn reset_for_switch(&self, status: String) {
        self.connected.store(false, Ordering::Relaxed);
        self.reconnecting.store(false, Ordering::Relaxed);
        self.uipi_blocked.store(false, Ordering::Relaxed);
        self.codec.store(0, Ordering::Relaxed);
        self.stream_w.store(0, Ordering::Relaxed);
        self.stream_h.store(0, Ordering::Relaxed);
        self.rx_fps_x10.store(0, Ordering::Relaxed);
        self.encode_us.store(0, Ordering::Relaxed);
        self.decode_us.store(0, Ordering::Relaxed);
        self.render_us.store(0, Ordering::Relaxed);
        self.srtt_us.store(0, Ordering::Relaxed);
        self.jitter_us.store(0, Ordering::Relaxed);
        self.bitrate_kbps.store(0, Ordering::Relaxed);
        self.loss_permille.store(0, Ordering::Relaxed);
        self.fec_recovered_total.store(0, Ordering::Relaxed);
        self.monitor_idx.store(0, Ordering::Relaxed);
        self.monitor_count.store(1, Ordering::Relaxed);
        self.encoder_name.lock().unwrap().clear();
        *self.status_line.lock().unwrap() = status;
    }
}

struct VideoViewRect {
    left: AtomicI32,
    top: AtomicI32,
    right: AtomicI32,
    bottom: AtomicI32,
    zoom_pct: AtomicU32, // 100 = 1.0x, up to 400 = 4.0x
    pan_x_milli: AtomicI32, // -500..500 (fraction of video width)
    pan_y_milli: AtomicI32,
}

impl Default for VideoViewRect {
    fn default() -> Self {
        Self {
            left: AtomicI32::new(0),
            top: AtomicI32::new(0),
            right: AtomicI32::new(1),
            bottom: AtomicI32::new(1),
            zoom_pct: AtomicU32::new(100),
            pan_x_milli: AtomicI32::new(0),
            pan_y_milli: AtomicI32::new(0),
        }
    }
}

#[derive(Debug, Clone)]
struct RescueEndpoint {
    ip: Ipv4Addr,
    lan_ip: Option<Ipv4Addr>,
    video_port: u16,
    psk: String,
}

struct ViewerShared {
    epoch: Instant,
    running: Arc<AtomicBool>,
    control_enabled: AtomicBool,
    hud_visible: AtomicBool,
    toolbar_visible: AtomicBool,
    privacy_curtain: AtomicBool,
    lock_on_disconnect: AtomicBool,
    audio_enabled: Arc<AtomicBool>,
    audio_session_id: Arc<AtomicU64>,
    audio_net_jitter_us: Arc<AtomicU32>,
    audio_telemetry: Arc<ViewerAudioTelemetry>,
    allow_tearing: AtomicBool,
    auto_fitted: AtomicBool,
    cursor_shape: AtomicU8,
    win_w: AtomicU32,
    win_h: AtomicU32,
    resize_needed: AtomicBool,
    is_fullscreen: AtomicBool,
    mouse_seq: AtomicU32,
    mouse_buttons: AtomicU8,
    session: Mutex<Option<SessionState>>,
    keys: Mutex<KeyWindow>,
    view: VideoViewRect,
    telemetry: SharedTelemetry,
    host_name: Mutex<String>,
    rescue_endpoint: Mutex<RescueEndpoint>,
    targets: Mutex<Vec<HostTarget>>,
    current_target_idx: Mutex<Option<usize>>,
    previous_target_idx: Mutex<Option<usize>>,
    switch_banner: Mutex<Option<(String, Instant)>>,
    switch_tx: Mutex<Option<mpsc::Sender<HostSwitchAction>>>,
    dec_reset_gen: AtomicU64,
    open_launcher_requested: AtomicBool,
    hwnd_raw: AtomicU64,
    bar_hwnd_raw: AtomicU64,
    fs_bar_hwnd_raw: AtomicU64,
    video_hwnd_raw: AtomicU64,
    hud_hwnd_raw: AtomicU64,
    bar_hover_id: AtomicU8,
    bar_tracking_hwnd: AtomicU64,
    fs_bar_revealed: AtomicBool,
    bar_popup_open: AtomicBool,
    remote_lshift_down: AtomicBool,
    remote_rshift_down: AtomicBool,
    hangul_saw_down: AtomicBool,
    hanja_saw_down: AtomicBool,
    ll_hook_active: AtomicBool,
    ll_hook_tid: AtomicU32,
    ll_last_rehook_ms: AtomicU64,
    ll_last_passthrough_ms: AtomicU64,
    ll_passthrough_idx: AtomicU32,
    ll_passthrough_ring: [AtomicU64; LL_PASSTHROUGH_RING_LEN],
    pending_timer_arm: AtomicU8,
    ll_altgr_fake_lctrl: AtomicBool,
    ll_phys_down: [AtomicU64; 4],
    ll_swallowed_down: [AtomicU64; 4],
    ll_local_down: [AtomicU64; 4],
    ll_remote_down: [AtomicU64; 4],
    fullscreen_saved_style: AtomicU32,
    fullscreen_saved_rect: Mutex<RECT>,
    alt_pan_dragging: AtomicBool,
    alt_pan_last: Mutex<(i32, i32)>,
    settings_open: AtomicBool,
    suppressed_keyups: Mutex<[bool; 256]>,
    file_ui: Arc<FileTransferController>,
    cfg_path: Option<PathBuf>,
    fatal_error: Mutex<Option<String>>,
    ai_snapshot_pending: AtomicBool,
    ai_snapshot_max_width: AtomicU32,
    ai_snapshot_req: Mutex<Option<mpsc::SyncSender<Result<Vec<u8>, String>>>>,
}

impl ViewerShared {
    fn current_host_name(&self) -> String {
        self.host_name.lock().unwrap().clone()
    }

    fn active_session_sock(&self) -> Option<([u8; 16], Arc<UdpSocket>)> {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| (s.nonce, s.ctrl_sock.clone()))
    }

    fn has_multiple_targets(&self) -> bool {
        self.targets.lock().unwrap().len() >= 2
    }

    fn set_switch_banner(&self, text: String, ttl: Duration) {
        *self.switch_banner.lock().unwrap() = Some((text, Instant::now() + ttl));
    }

    fn active_switch_banner(&self) -> Option<String> {
        let mut g = self.switch_banner.lock().unwrap();
        if let Some((ref msg, until)) = *g {
            if Instant::now() < until {
                return Some(msg.clone());
            }
            *g = None;
        }
        None
    }

    fn active_banner(&self) -> Option<String> {
        self.active_switch_banner()
            .or_else(|| self.file_ui.active_banner())
    }

    fn request_host_switch(&self, action: HostSwitchAction) -> bool {
        let can_switch = {
            let targets = self.targets.lock().unwrap();
            let cur = *self.current_target_idx.lock().unwrap();
            let prev = *self.previous_target_idx.lock().unwrap();
            resolve_host_switch(action, targets.len(), cur, prev).is_some()
        };
        if !can_switch {
            return false;
        }
        if let Some(ref tx) = *self.switch_tx.lock().unwrap() {
            tx.send(action).is_ok()
        } else {
            false
        }
    }

    /// Gracefully disconnects the active host session.
    /// When `suppress_lock` is true (KVM host switch), clears `lock_on_disconnect` BEFORE
    /// sending `Disconnect` so the host we are switching away from stays unlocked!
    fn disconnect_current(&self, suppress_lock: bool) {
        let sess = self.session.lock().unwrap().take();
        self.audio_session_id.store(0, Ordering::Release);
        self.file_ui.clear_session();
        self.mouse_buttons.store(0, Ordering::Relaxed);
        self.remote_lshift_down.store(false, Ordering::Relaxed);
        self.remote_rshift_down.store(false, Ordering::Relaxed);
        self.hangul_saw_down.store(false, Ordering::Relaxed);
        self.hanja_saw_down.store(false, Ordering::Relaxed);
        vk_bit_clear_all(&self.ll_remote_down);
        self.keys.lock().unwrap().reset();
        if let Some(s) = sess {
            if suppress_lock {
                let rel = encode_simple_ctrl(CtrlOp::ReleaseAll, &s.nonce, &[]);
                let _ = s.ctrl_sock.send(&rel);
                let mut flags = 0u8;
                if self.privacy_curtain.load(Ordering::Relaxed) {
                    flags |= HOST_POLICY_PRIVACY_CURTAIN;
                }
                if self.audio_enabled.load(Ordering::Relaxed) {
                    flags |= HOST_POLICY_AUDIO_ENABLED;
                }
                let pol = encode_simple_ctrl(CtrlOp::HostPolicy, &s.nonce, &[flags]);
                let _ = s.ctrl_sock.send(&pol);
                let _ = s.ctrl_sock.send(&pol);
                std::thread::sleep(Duration::from_millis(15));
                let disc = encode_simple_ctrl(CtrlOp::Disconnect, &s.nonce, &[]);
                let _ = s.ctrl_sock.send(&disc);
                let _ = s.ctrl_sock.send(&disc);
            } else {
                let disc = encode_simple_ctrl(CtrlOp::Disconnect, &s.nonce, &[]);
                let _ = s.ctrl_sock.send(&disc);
            }
        }
    }

    fn send_mouse_packet(&self, mut pkt: MousePacket) {
        if !self.control_enabled.load(Ordering::Relaxed) {
            return;
        }
        let Some((nonce, sock)) = self.active_session_sock() else {
            return;
        };
        let seq = self.mouse_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        pkt.seq = seq;
        let mut wire = [0u8; MousePacket::WIRE_LEN];
        pkt.encode_into(&nonce, &mut wire);
        let _ = sock.send(&wire);
        // Redundant immediate copy on button/wheel edge for near-zero loss with 0ms blocking!
        if (pkt.flags & MOUSE_FLAG_EDGE) != 0 {
            let _ = sock.send(&wire);
        }
    }

    fn send_key(&self, ev: KeyEvent) {
        if !self.control_enabled.load(Ordering::Relaxed) {
            return;
        }
        let Some((nonce, sock)) = self.active_session_sock() else {
            return;
        };
        let mut keys = self.keys.lock().unwrap();
        keys.push(ev, &nonce, &sock);
    }

    fn release_all_remote(&self) {
        self.mouse_buttons.store(0, Ordering::Relaxed);
        self.remote_lshift_down.store(false, Ordering::Relaxed);
        self.remote_rshift_down.store(false, Ordering::Relaxed);
        self.hangul_saw_down.store(false, Ordering::Relaxed);
        self.hanja_saw_down.store(false, Ordering::Relaxed);
        vk_bit_clear_all(&self.ll_remote_down);
        let Some((nonce, sock)) = self.active_session_sock() else {
            return;
        };
        self.keys.lock().unwrap().clear();
        let pkt = encode_simple_ctrl(CtrlOp::ReleaseAll, &nonce, &[]);
        let _ = sock.send(&pkt);
    }

    /// Monotonic millisecond timestamp (`>= 1`) relative to viewer startup (`0` = never observed).
    fn now_epoch_ms(&self) -> u64 {
        (self.epoch.elapsed().as_millis().min((u64::MAX - 1) as u128) as u64) + 1
    }

    /// Arms Win32 UI timers asynchronously on Thread 0 (safe and non-blocking from any thread,
    /// including the dedicated `WH_KEYBOARD_LL` hook thread).
    fn arm_timers(&self, mask: u8) {
        if mask == 0 {
            return;
        }
        let prev = self.pending_timer_arm.fetch_or(mask, Ordering::AcqRel);
        if (prev & mask) != mask {
            let hwnd = self.hwnd_raw.load(Ordering::Relaxed) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_ARM_TIMERS, 0, 0);
                }
            }
        }
    }

    fn reset_ll_hook_key_state(&self, release_remote: bool) {
        vk_bit_clear_all(&self.ll_phys_down);
        vk_bit_clear_all(&self.ll_swallowed_down);
        vk_bit_clear_all(&self.ll_local_down);
        self.ll_altgr_fake_lctrl.store(false, Ordering::Relaxed);
        if release_remote {
            self.release_all_remote();
        }
    }

    fn clear_ll_passthrough_ring(&self) {
        for slot in &self.ll_passthrough_ring {
            slot.store(0, Ordering::Relaxed);
        }
        self.ll_last_passthrough_ms.store(0, Ordering::Release);
    }

    fn record_ll_passthrough(&self, kb_time: u32, raw_scan_lo: u8, is_down: bool) {
        let token = pack_ll_passthrough_token(kb_time, raw_scan_lo, is_down);
        let idx = (self.ll_passthrough_idx.fetch_add(1, Ordering::Relaxed) as usize)
            & (LL_PASSTHROUGH_RING_LEN - 1);
        self.ll_passthrough_ring[idx].store(token, Ordering::Release);
        self.ll_last_passthrough_ms
            .store(self.now_epoch_ms(), Ordering::Release);
    }

    /// Requests the dedicated `WH_KEYBOARD_LL` hook thread to reinstall its hook (rate-limited so
    /// third-party anti-keylogger hook blockers never cause per-keypress thrashing).
    fn request_ll_rehook(&self, force: bool) {
        let tid = self.ll_hook_tid.load(Ordering::Acquire);
        if tid == 0 || !self.running.load(Ordering::Relaxed) {
            return;
        }
        let now = self.now_epoch_ms();
        let min_gap_ms = if force { 200 } else { 1500 };
        let prev = self.ll_last_rehook_ms.load(Ordering::Relaxed);
        if prev != 0 && now.saturating_sub(prev) < min_gap_ms {
            return;
        }
        if self
            .ll_last_rehook_ms
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_APP_REHOOK, usize::from(force), 0);
            }
        }
    }

    /// Invoked immediately by `viewer_wndproc` when a keyboard message arrives that `WH_KEYBOARD_LL`
    /// failed to observe (meaning Windows kernel silently evicted the low-level hook).
    fn handle_ll_hook_eviction(&self) {
        self.ll_hook_active.store(false, Ordering::Release);
        self.clear_ll_passthrough_ring();
        let had_remote = vk_bit_any(&self.ll_remote_down)
            || self.remote_lshift_down.load(Ordering::Relaxed)
            || self.remote_rshift_down.load(Ordering::Relaxed);
        self.reset_ll_hook_key_state(had_remote);
        self.request_ll_rehook(false);
    }

    fn cycle_monitor(&self) {
        let count = self.telemetry.monitor_count.load(Ordering::Relaxed).max(1);
        if count <= 1 {
            return;
        }
        let cur = self.telemetry.monitor_idx.load(Ordering::Relaxed);
        let next = (cur + 1) % count;
        let Some((nonce, sock)) = self.active_session_sock() else {
            return;
        };
        let pkt = encode_simple_ctrl(CtrlOp::SwitchMonitor, &nonce, &[next]);
        let _ = sock.send(&pkt);
    }

    fn send_host_policy(&self) {
        let Some((nonce, sock)) = self.active_session_sock() else {
            return;
        };
        let mut flags = 0u8;
        if self.privacy_curtain.load(Ordering::Relaxed) {
            flags |= HOST_POLICY_PRIVACY_CURTAIN;
        }
        if self.lock_on_disconnect.load(Ordering::Relaxed) {
            flags |= HOST_POLICY_LOCK_ON_DISCONNECT;
        }
        if self.audio_enabled.load(Ordering::Relaxed) {
            flags |= HOST_POLICY_AUDIO_ENABLED;
        }
        let pkt = encode_simple_ctrl(CtrlOp::HostPolicy, &nonce, &[flags]);
        let _ = sock.send(&pkt);
        let _ = sock.send(&pkt);
    }

    fn map_client_to_norm(&self, cx: i32, cy: i32, allow_outside: bool) -> Option<(u16, u16)> {
        let l = self.view.left.load(Ordering::Relaxed);
        let t = self.view.top.load(Ordering::Relaxed);
        let r = self.view.right.load(Ordering::Relaxed);
        let b = self.view.bottom.load(Ordering::Relaxed);
        let w = (r - l).max(1);
        let h = (b - t).max(1);
        let outside = cx < l || cx >= r || cy < t || cy >= b;
        if outside && !allow_outside {
            return None;
        }
        let rel_x = ((cx - l) as f64 / (w - 1).max(1) as f64).clamp(0.0, 1.0);
        let rel_y = ((cy - t) as f64 / (h - 1).max(1) as f64).clamp(0.0, 1.0);

        // Apply inverse zoom/pan mapping so clicking while zoomed lands on exact remote pixel!
        let zoom = (self.view.zoom_pct.load(Ordering::Relaxed).max(100) as f64) / 100.0;
        let vis = 1.0 / zoom;
        let pan_x = self.view.pan_x_milli.load(Ordering::Relaxed) as f64 / 1000.0;
        let pan_y = self.view.pan_y_milli.load(Ordering::Relaxed) as f64 / 1000.0;
        let max_off = (1.0 - vis) * 0.5;
        let center_x = (0.5 + pan_x.clamp(-max_off, max_off)).clamp(vis * 0.5, 1.0 - vis * 0.5);
        let center_y = (0.5 + pan_y.clamp(-max_off, max_off)).clamp(vis * 0.5, 1.0 - vis * 0.5);
        let src_x = ((center_x - vis * 0.5) + rel_x * vis).clamp(0.0, 1.0);
        let src_y = ((center_y - vis * 0.5) + rel_y * vis).clamp(0.0, 1.0);

        Some((
            (src_x * 65535.0).round() as u16,
            (src_y * 65535.0).round() as u16,
        ))
    }

    fn hud_text(&self) -> String {
        let fps = self.telemetry.rx_fps_x10.load(Ordering::Relaxed) as f64 / 10.0;
        let w = self.telemetry.stream_w.load(Ordering::Relaxed);
        let h = self.telemetry.stream_h.load(Ordering::Relaxed);
        let enc_ms = self.telemetry.encode_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let dec_ms = self.telemetry.decode_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let rnd_ms = self.telemetry.render_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let rtt_ms = self.telemetry.srtt_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let e2e_ms = enc_ms + (rtt_ms * 0.5) + dec_ms + rnd_ms;
        let mbps = self.telemetry.bitrate_kbps.load(Ordering::Relaxed) as f64 / 1000.0;
        let loss = self.telemetry.loss_permille.load(Ordering::Relaxed) as f64 / 10.0;
        let fec = self.telemetry.fec_recovered_total.load(Ordering::Relaxed);
        let codec = VideoCodec::from_u8(self.telemetry.codec.load(Ordering::Relaxed))
            .map(VideoCodec::name)
            .unwrap_or("...");
        let ctrl = if self.control_enabled.load(Ordering::Relaxed) {
            crate::i18n::tr("Control", "조작 중")
        } else {
            crate::i18n::tr("View-Only", "보기 전용")
        };
        let uipi = if self.telemetry.uipi_blocked.load(Ordering::Relaxed) {
            crate::i18n::tr(
                "  [⚠ Elevated window blocked — run host as Admin]",
                "  [⚠ 관리자 창 입력 차단 - 호스트 관리자 실행 필요]",
            )
        } else {
            ""
        };
        let enc_name = self.telemetry.encoder_name.lock().unwrap().clone();
        let dec_name = self.telemetry.decoder_name.lock().unwrap().clone();
        let host_name = self.current_host_name();
        if !self.telemetry.connected.load(Ordering::Relaxed) {
            let st = self.telemetry.status_line.lock().unwrap().clone();
            let base = format!("Computer Mirror v2  |  {}  |  {}", host_name, st);
            if let Some(banner) = self.active_banner() {
                return format!("{base}\n{banner}");
            }
            return base;
        }
        let audio_info = if !self.audio_enabled.load(Ordering::Relaxed) {
            crate::i18n::tr("Audio Muted", "Audio 음소거").to_string()
        } else if self.audio_telemetry.active.load(Ordering::Relaxed) {
            let ac = AudioCodec::from_u8(self.audio_telemetry.codec.load(Ordering::Relaxed))
                .map(AudioCodec::name)
                .unwrap_or("PCM16");
            let buf = self.audio_telemetry.buf_ms.load(Ordering::Relaxed);
            let afec = self.audio_telemetry.fec_recovered.load(Ordering::Relaxed);
            if afec > 0 {
                format!("Audio {ac} {buf}ms (FEC {afec})")
            } else {
                format!("Audio {ac} {buf}ms")
            }
        } else {
            crate::i18n::tr("Audio Idle", "Audio 대기").to_string()
        };
        let switch_hint = if self.has_multiple_targets() {
            crate::i18n::tr(" · Ctrl+Alt+` Switch Host", " · Ctrl+Alt+` 호스트전환")
        } else {
            ""
        };
        let shortcuts_line = if crate::i18n::is_korean() {
            format!(
                "\nHW: {} -> {}   |   F9 적정맞춤 · F10 상단바 · F8 조작 · F11 전체화면{switch_hint} · Ctrl+Shift+T 파일 · Ctrl+Shift+A 소리 · Ctrl+, 설정",
                enc_name, dec_name
            )
        } else {
            format!(
                "\nHW: {} -> {}   |   F9 Smart Fit · F10 Toolbar · F8 Control · F11 Fullscreen{switch_hint} · Ctrl+Shift+T Files · Ctrl+Shift+A Audio · Ctrl+, Settings",
                enc_name, dec_name
            )
        };
        let base = format!(
            "{} ({}x{} {:.1}fps)  {}  {:.1}Mbps  |  Enc {:.1}ms + Net {:.1}ms + Dec/Rnd {:.1}ms ≈ E2E {:.1}ms  |  Loss {:.1}%  FEC {}  |  {}  |  {}{}",
            host_name,
            w,
            h,
            fps,
            codec,
            mbps,
            enc_ms,
            rtt_ms * 0.5,
            dec_ms + rnd_ms,
            e2e_ms,
            loss,
            fec,
            audio_info,
            ctrl,
            uipi
        ) + &shortcuts_line;
        if let Some(banner) = self.active_banner() {
            if self.hud_visible.load(Ordering::Relaxed) {
                format!("{base}\n{banner}")
            } else {
                banner
            }
        } else {
            base
        }
    }
}

/// Probes whether a v2 host is reachable and measures its RTT in milliseconds.
pub fn probe_host_rtt(ip: Ipv4Addr, video_port: u16, timeout: Duration) -> Option<u32> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    sock.set_read_timeout(Some(timeout)).ok()?;
    let ctrl_port = video_port.saturating_add(1);
    let mut pkt = Vec::with_capacity(13);
    pkt.extend_from_slice(&CTRL_MAGIC);
    pkt.push(CtrlOp::ProbeReq as u8);
    let t0 = Instant::now();
    pkt.extend_from_slice(&(t0.elapsed().as_micros() as u64).to_be_bytes());
    sock.send_to(&pkt, (ip, ctrl_port)).ok()?;
    let mut buf = [0u8; 64];
    let (n, _) = sock.recv_from(&mut buf).ok()?;
    if n >= 5 && buf[0..4] == CTRL_MAGIC && buf[4] == CtrlOp::ProbeAck as u8 {
        return Some(t0.elapsed().as_millis() as u32);
    }
    None
}

/// Picks LAN IP if immediately reachable (<40ms), else falls back to Tailscale IP.
/// Uses an optional 60-second reachability cache so off-LAN KVM switches add 0ms probe delay!
fn pick_best_host_ip_cached(
    host_ip: Ipv4Addr,
    lan_ip: Option<Ipv4Addr>,
    video_port: u16,
    cache: &mut HashMap<(Ipv4Addr, u16), (bool, Instant)>,
) -> Ipv4Addr {
    if let Some(lan) = lan_ip {
        let key = (lan, video_port);
        if let Some(&(ok, ts)) = cache.get(&key) {
            if ts.elapsed() < Duration::from_secs(60) {
                return if ok { lan } else { host_ip };
            }
        }
        let ok = probe_host_rtt(lan, video_port, Duration::from_millis(45)).is_some();
        cache.insert(key, (ok, Instant::now()));
        if ok {
            return lan;
        }
    }
    host_ip
}

struct ConnSpec {
    target_ip: Ipv4Addr,
    video_port: u16,
    codec: CodecChoice,
    fps: u16,
    bitrate_mbps: u16,
    fec_percent: u8,
    req_w: u16,
    req_h: u16,
    auth_psk: String,
    push_clipboard_on_connect: bool,
    headless_bench: bool,
}

struct ActiveConnection {
    conn_running: Arc<AtomicBool>,
    ctrl_thread: std::thread::JoinHandle<()>,
    vid_thread: std::thread::JoinHandle<()>,
}

impl ActiveConnection {
    fn stop_and_join(self) {
        self.conn_running.store(false, Ordering::Release);
        let _ = self.ctrl_thread.join();
        let _ = self.vid_thread.join();
    }
}

fn open_host_sockets(
    target_ip: Ipv4Addr,
    video_port: u16,
) -> io::Result<(UdpSocket, Arc<UdpSocket>, u16)> {
    let ctrl_port = video_port.saturating_add(1);

    // Dual UDP sockets: dedicated Video socket (4MB recv buf) + dedicated Control socket (1MB buf).
    let video_sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    let _ = SockRef::from(&video_sock).set_recv_buffer_size(4 * 1024 * 1024);
    let _ = SockRef::from(&video_sock).set_send_buffer_size(512 * 1024);
    video_sock.connect((target_ip, video_port))?;
    let _ = video_sock.send(b"CMV2PUNCH");
    video_sock.set_read_timeout(Some(Duration::from_millis(8)))?;
    let local_video_port = video_sock.local_addr()?.port();

    let ctrl_sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    let _ = SockRef::from(&ctrl_sock).set_recv_buffer_size(1024 * 1024);
    let _ = SockRef::from(&ctrl_sock).set_send_buffer_size(1024 * 1024);
    ctrl_sock.connect((target_ip, ctrl_port))?;
    ctrl_sock.set_read_timeout(Some(Duration::from_millis(15)))?;
    Ok((video_sock, Arc::new(ctrl_sock), local_video_port))
}

fn spawn_host_connection_with_sockets(
    shared: &Arc<ViewerShared>,
    video_sock: UdpSocket,
    ctrl_sock: Arc<UdpSocket>,
    local_video_port: u16,
    spec: ConnSpec,
    clip_rx: Arc<Mutex<mpsc::Receiver<ClipboardPayload>>>,
    frame_tx: mpsc::SyncSender<AssembledFrame>,
    audio_tx: Option<mpsc::SyncSender<Vec<u8>>>,
) -> ActiveConnection {
    let conn_running = Arc::new(AtomicBool::new(true));

    let ctrl_shared = shared.clone();
    let ctrl_run = conn_running.clone();
    let ctrl_sock_c = ctrl_sock.clone();
    let ctrl_thread = std::thread::spawn(move || {
        control_loop(
            ctrl_sock_c,
            ctrl_shared,
            ctrl_run,
            spec,
            local_video_port,
            clip_rx,
        );
    });

    let vid_shared = shared.clone();
    let vid_run = conn_running.clone();
    let vid_thread = std::thread::spawn(move || {
        video_recv_loop(video_sock, ctrl_sock, vid_shared, vid_run, frame_tx, audio_tx);
    });

    ActiveConnection {
        conn_running,
        ctrl_thread,
        vid_thread,
    }
}

fn spawn_host_connection(
    shared: &Arc<ViewerShared>,
    spec: ConnSpec,
    clip_rx: Arc<Mutex<mpsc::Receiver<ClipboardPayload>>>,
    frame_tx: mpsc::SyncSender<AssembledFrame>,
    audio_tx: Option<mpsc::SyncSender<Vec<u8>>>,
) -> io::Result<ActiveConnection> {
    let (video_sock, ctrl_sock, local_video_port) = open_host_sockets(spec.target_ip, spec.video_port)?;
    Ok(spawn_host_connection_with_sockets(
        shared,
        video_sock,
        ctrl_sock,
        local_video_port,
        spec,
        clip_rx,
        frame_tx,
        audio_tx,
    ))
}

pub fn run_viewer(opts: ViewerLaunchOptions) -> io::Result<ViewerExit> {
    let _timer = HighResTimer::enable();
    // Main UI thread MUST initialize COM as STA so Shell dialogs (`IFileOpenDialog`, `ShellExecuteW`)
    // work reliably; `decode_and_render_loop` initializes its own MTA thread via `MfGuard::init()`.
    let _mf = MfGuard::init_sta()?;

    // Determine local display resolution for optional resolution matching.
    let (screen_w, screen_h) = unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        (
            GetSystemMetrics(SM_CXSCREEN).max(1280) as u16,
            GetSystemMetrics(SM_CYSCREEN).max(720) as u16,
        )
    };
    let (req_w, req_h) = if opts.match_viewer_resolution {
        (screen_w, screen_h)
    } else {
        (0, 0)
    };

    // Select LAN direct if reachable, else Tailscale IP, and bind/connect initial UDP sockets
    // BEFORE creating Win32 windows or spawning background threads (prevents any UAF or leak on error!).
    let mut lan_cache: HashMap<(Ipv4Addr, u16), (bool, Instant)> = HashMap::new();
    let target_ip = pick_best_host_ip_cached(opts.host_ip, opts.lan_ip, opts.video_port, &mut lan_cache);
    let (init_video_sock, init_ctrl_sock, init_local_video_port) =
        open_host_sockets(target_ip, opts.video_port)?;

    let (switch_tx, switch_rx) = mpsc::channel::<HostSwitchAction>();

    let shared = Arc::new(ViewerShared {
        epoch: Instant::now(),
        running: Arc::new(AtomicBool::new(true)),
        control_enabled: AtomicBool::new(true),
        hud_visible: AtomicBool::new(opts.show_hud),
        toolbar_visible: AtomicBool::new(opts.show_toolbar),
        privacy_curtain: AtomicBool::new(opts.privacy_curtain),
        lock_on_disconnect: AtomicBool::new(opts.lock_on_disconnect),
        audio_enabled: Arc::new(AtomicBool::new(opts.audio_enabled)),
        audio_session_id: Arc::new(AtomicU64::new(0)),
        audio_net_jitter_us: Arc::new(AtomicU32::new(1_000)),
        audio_telemetry: Arc::new(ViewerAudioTelemetry::default()),
        allow_tearing: AtomicBool::new(opts.allow_tearing),
        auto_fitted: AtomicBool::new(false),
        cursor_shape: AtomicU8::new(0),
        win_w: AtomicU32::new((screen_w as u32 * 80 / 100).max(1280)),
        win_h: AtomicU32::new((screen_h as u32 * 80 / 100).max(720)),
        resize_needed: AtomicBool::new(false),
        is_fullscreen: AtomicBool::new(false),
        mouse_seq: AtomicU32::new(0),
        mouse_buttons: AtomicU8::new(0),
        session: Mutex::new(None),
        keys: Mutex::new(KeyWindow::new()),
        view: VideoViewRect::default(),
        telemetry: SharedTelemetry::default(),
        host_name: Mutex::new(opts.host_name.clone()),
        rescue_endpoint: Mutex::new(RescueEndpoint {
            ip: opts.host_ip,
            lan_ip: opts.lan_ip,
            video_port: opts.video_port,
            psk: opts.auth_psk.clone(),
        }),
        targets: Mutex::new(opts.targets.clone()),
        current_target_idx: Mutex::new(opts.initial_target_idx),
        previous_target_idx: Mutex::new(None),
        switch_banner: Mutex::new(None),
        switch_tx: Mutex::new(Some(switch_tx)),
        dec_reset_gen: AtomicU64::new(0),
        open_launcher_requested: AtomicBool::new(false),
        hwnd_raw: AtomicU64::new(0),
        bar_hwnd_raw: AtomicU64::new(0),
        fs_bar_hwnd_raw: AtomicU64::new(0),
        video_hwnd_raw: AtomicU64::new(0),
        hud_hwnd_raw: AtomicU64::new(0),
        bar_hover_id: AtomicU8::new(0),
        bar_tracking_hwnd: AtomicU64::new(0),
        fs_bar_revealed: AtomicBool::new(false),
        bar_popup_open: AtomicBool::new(false),
        remote_lshift_down: AtomicBool::new(false),
        remote_rshift_down: AtomicBool::new(false),
        hangul_saw_down: AtomicBool::new(false),
        hanja_saw_down: AtomicBool::new(false),
        ll_hook_active: AtomicBool::new(false),
        ll_hook_tid: AtomicU32::new(0),
        ll_last_rehook_ms: AtomicU64::new(0),
        ll_last_passthrough_ms: AtomicU64::new(0),
        ll_passthrough_idx: AtomicU32::new(0),
        ll_passthrough_ring: [const { AtomicU64::new(0) }; LL_PASSTHROUGH_RING_LEN],
        pending_timer_arm: AtomicU8::new(0),
        ll_altgr_fake_lctrl: AtomicBool::new(false),
        ll_phys_down: [const { AtomicU64::new(0) }; 4],
        ll_swallowed_down: [const { AtomicU64::new(0) }; 4],
        ll_local_down: [const { AtomicU64::new(0) }; 4],
        ll_remote_down: [const { AtomicU64::new(0) }; 4],
        fullscreen_saved_style: AtomicU32::new(0),
        fullscreen_saved_rect: Mutex::new(RECT::default()),
        alt_pan_dragging: AtomicBool::new(false),
        alt_pan_last: Mutex::new((0, 0)),
        settings_open: AtomicBool::new(false),
        suppressed_keyups: Mutex::new([false; 256]),
        file_ui: FileTransferController::new(
            opts.host_name.clone(),
            target_ip,
            opts.video_port.saturating_add(2),
            WM_APP_HUD,
            WM_APP_BAR_REFRESH,
        ),
        cfg_path: opts.cfg_path.clone(),
        fatal_error: Mutex::new(None),
        ai_snapshot_pending: AtomicBool::new(false),
        ai_snapshot_max_width: AtomicU32::new(960),
        ai_snapshot_req: Mutex::new(None),
    });
    *shared.telemetry.status_line.lock().unwrap() = format!(
        "{} ({target_ip})...",
        crate::i18n::tr("Connecting", "연결 중")
    );

    // Create native Win32 window (or skip visible window in headless loopback benchmark mode).
    let headless = opts.headless_bench_secs.is_some();
    let (hwnd, bar_hwnd, fs_bar_hwnd, video_hwnd, hud_hwnd) = if headless {
        (null_mut(), null_mut(), null_mut(), null_mut(), null_mut())
    } else {
        create_viewer_windows(&shared)?
    };
    shared.hwnd_raw.store(hwnd as u64, Ordering::Relaxed);
    shared.bar_hwnd_raw.store(bar_hwnd as u64, Ordering::Relaxed);
    shared
        .fs_bar_hwnd_raw
        .store(fs_bar_hwnd as u64, Ordering::Relaxed);
    shared.video_hwnd_raw.store(video_hwnd as u64, Ordering::Relaxed);
    shared.hud_hwnd_raw.store(hud_hwnd as u64, Ordering::Relaxed);
    shared.file_ui.set_main_hwnd(hwnd);
    if !headless && !hwnd.is_null() {
        unsafe { layout_viewer_children(hwnd, &shared) };
    }

    // Live Viewer AI Bridge (loopback-only, token-authenticated) so Computer Mirror AI can control
    // this active 60fps remote viewer session without stealing its UDP connection.
    let _ai_bridge = if !headless {
        let bridge = ViewerAiBridge::start(Arc::new(WinViewerAiHandler {
            shared: shared.clone(),
        }));
        if bridge.is_some() {
            crate::dive_runtime::attach_viewer_session(&opts.host_name);
        }
        bridge
    } else {
        None
    };

    // Channel from Video Receiver -> Hardware Decode & D3D11 Render thread.
    // Capacity 16 prevents cold-start HEVC D3D11VA init (~60-80ms) from dropping reference P-frames,
    // while `decode_and_render_loop` drains batches and presents only the newest frame (0ms added latency).
    let (frame_tx, frame_rx) = mpsc::sync_channel::<AssembledFrame>(16);

    // Spawn Event-Driven Local Clipboard Watcher (ZERO polling!), shared across KVM host switches.
    let clip_rx = Arc::new(Mutex::new(if headless {
        let (_tx, rx) = mpsc::sync_channel(1);
        rx
    } else {
        spawn_clipboard_watcher()
    }));

    // Dedicated WASAPI audio playback thread stays warm across host switches!
    let (audio_tx, audio_thread) = if headless {
        (None, None)
    } else {
        let (atx, arx) = mpsc::sync_channel::<Vec<u8>>(128);
        let a_running = shared.running.clone();
        let a_enabled = shared.audio_enabled.clone();
        let a_sid = shared.audio_session_id.clone();
        let a_jitter = shared.audio_net_jitter_us.clone();
        let a_telem = shared.audio_telemetry.clone();
        let handle = std::thread::spawn(move || {
            run_wasapi_player(a_running, a_enabled, a_sid, a_jitter, a_telem, arx);
        });
        (Some(atx), Some(handle))
    };

    // Start initial host connection with already-bound sockets (infallible).
    let initial_conn = spawn_host_connection_with_sockets(
        &shared,
        init_video_sock,
        init_ctrl_sock,
        init_local_video_port,
        ConnSpec {
            target_ip,
            video_port: opts.video_port,
            codec: opts.codec,
            fps: opts.fps,
            bitrate_mbps: opts.bitrate_mbps,
            fec_percent: opts.fec_percent,
            req_w,
            req_h,
            auth_psk: opts.auth_psk.clone(),
            push_clipboard_on_connect: false,
            headless_bench: headless,
        },
        clip_rx.clone(),
        frame_tx.clone(),
        audio_tx.clone(),
    );

    // Session Supervisor thread: executes zero-flicker in-place KVM host switches without blocking Win32 UI!
    let sup_shared = shared.clone();
    let sup_opts = opts.clone();
    let supervisor_thread = std::thread::spawn(move || {
        let mut active: Option<ActiveConnection> = Some(initial_conn);
        while sup_shared.running.load(Ordering::Acquire) {
            let first = match switch_rx.recv_timeout(Duration::from_millis(30)) {
                Ok(act) => act,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };

            // Resolve latest target across any rapid burst of KVM switch keystrokes.
            let mut resolved_idx: Option<usize> = None;
            let mut cur_sim = *sup_shared.current_target_idx.lock().unwrap();
            let mut prev_sim = *sup_shared.previous_target_idx.lock().unwrap();
            let target_count = sup_shared.targets.lock().unwrap().len();
            let mut pending = vec![first];
            while let Ok(more) = switch_rx.try_recv() {
                pending.push(more);
            }
            for act in pending {
                if let Some(next) = resolve_host_switch(act, target_count, cur_sim, prev_sim) {
                    prev_sim = cur_sim;
                    cur_sim = Some(next);
                    resolved_idx = Some(next);
                }
            }
            let Some(next_idx) = resolved_idx else {
                continue;
            };
            let current_before = *sup_shared.current_target_idx.lock().unwrap();
            if Some(next_idx) == current_before {
                continue;
            }
            let Some(target) = sup_shared.targets.lock().unwrap().get(next_idx).cloned() else {
                continue;
            };

            let old_name = sup_shared.current_host_name();
            // 1. Stop and join old network threads FIRST (~5-15ms) so `old_conn.ctrl_thread` can NEVER
            //    send a ghost `HelloRequest` / `HostPolicy(lock=true)` and `vid_thread` can NEVER push
            //    stale frames or telemetry after we reset!
            if let Some(old_conn) = active.take() {
                old_conn.stop_and_join();
            }
            // 2. Now cleanly disconnect the old host WITHOUT locking its screen!
            sup_shared.disconnect_current(true);
            if !sup_shared.running.load(Ordering::Acquire) {
                break;
            }

            // 3. Reset UI state, telemetry, zoom, and decoder generation atomically with zero concurrent writers.
            *sup_shared.previous_target_idx.lock().unwrap() = current_before;
            *sup_shared.current_target_idx.lock().unwrap() = Some(next_idx);
            *sup_shared.host_name.lock().unwrap() = target.name.clone();
            if !headless {
                crate::dive_runtime::update_viewer_host_name(&target.name);
            }
            sup_shared.view.zoom_pct.store(100, Ordering::Relaxed);
            sup_shared.view.pan_x_milli.store(0, Ordering::Relaxed);
            sup_shared.view.pan_y_milli.store(0, Ordering::Relaxed);
            sup_shared.telemetry.reset_for_switch(if crate::i18n::is_korean() {
                format!(
                    "🔄 {}({})로 전환 중... (Ctrl+Alt+` 직전 호스트 복귀)",
                    target.name, target.ip
                )
            } else {
                format!(
                    "🔄 Switching to {}({})... (Ctrl+Alt+` return to previous host)",
                    target.name, target.ip
                )
            });
            sup_shared.dec_reset_gen.fetch_add(1, Ordering::Release);
            sup_shared.set_switch_banner(
                if crate::i18n::is_korean() {
                    format!("🔄 {old_name} → {}   (Ctrl+Alt+` 복귀)", target.name)
                } else {
                    format!("🔄 {old_name} → {}   (Ctrl+Alt+` return)", target.name)
                },
                Duration::from_secs(3),
            );
            let hwnd = sup_shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    PostMessageW(hwnd, WM_APP_TITLE, 0, 0);
                    PostMessageW(hwnd, WM_APP_HUD, 0, 0);
                    PostMessageW(hwnd, WM_APP_BAR_REFRESH, 0, 0);
                }
            }

            // Drain stale local clipboard queue entries before the new host connects.
            if let Ok(rx) = clip_rx.lock() {
                while rx.try_recv().is_ok() {}
            }

            // 4. Connect to new host using cached LAN check and retarget File Transfer controller!
            let next_port = sup_opts.cli_port.unwrap_or(target.port);
            let next_ip =
                pick_best_host_ip_cached(target.ip, target.lan_ip, next_port, &mut lan_cache);
            sup_shared
                .file_ui
                .set_endpoint(target.name.clone(), next_ip, next_port.saturating_add(2));

            let (next_req_w, next_req_h) = if target.match_viewer_resolution {
                (screen_w, screen_h)
            } else {
                (0, 0)
            };
            let next_psk = sup_opts
                .cli_psk
                .clone()
                .unwrap_or_else(|| target.effective_psk(&sup_opts.global_psk).to_owned());
            *sup_shared.rescue_endpoint.lock().unwrap() = RescueEndpoint {
                ip: target.ip,
                lan_ip: target.lan_ip,
                video_port: next_port,
                psk: next_psk.clone(),
            };

            match spawn_host_connection(
                &sup_shared,
                ConnSpec {
                    target_ip: next_ip,
                    video_port: next_port,
                    codec: sup_opts.cli_codec.unwrap_or(target.codec),
                    fps: sup_opts.cli_fps.unwrap_or(target.fps),
                    bitrate_mbps: sup_opts.cli_bitrate.unwrap_or(target.bitrate_mbps),
                    fec_percent: sup_opts.fec_percent,
                    req_w: next_req_w,
                    req_h: next_req_h,
                    auth_psk: next_psk,
                    push_clipboard_on_connect: true,
                    headless_bench: false,
                },
                clip_rx.clone(),
                frame_tx.clone(),
                audio_tx.clone(),
            ) {
                Ok(conn) => active = Some(conn),
                Err(e) => {
                    *sup_shared.telemetry.status_line.lock().unwrap() = if crate::i18n::is_korean() {
                        format!("호스트 전환 오류: {e} (Ctrl+Alt+` 복귀)")
                    } else {
                        format!("Host switch error: {e} (Ctrl+Alt+` return)")
                    };
                    if !hwnd.is_null() {
                        unsafe {
                            PostMessageW(hwnd, WM_APP_HUD, 0, 0);
                        }
                    }
                }
            }
        }

        // Normal viewer close: stop worker threads FIRST, then send final graceful Disconnect
        // (honoring configured `lock_on_disconnect`).
        if let Some(conn) = active.take() {
            conn.stop_and_join();
        }
        sup_shared.disconnect_current(false);
        // Explicitly drop channel senders here so render_thread and audio_thread exit cleanly.
        drop(frame_tx);
        drop(audio_tx);
    });

    // Thread 3: Hardware D3D11VA Decode + Flip-Discard Zero-Copy Renderer (stays warm across switches!)
    let rnd_shared = shared.clone();
    let allow_tearing = opts.allow_tearing;
    let render_thread = std::thread::spawn(move || {
        if let Err(e) = decode_and_render_loop(rnd_shared.clone(), frame_rx, headless, allow_tearing) {
            eprintln!("[viewer render] error: {e}");
            *rnd_shared.telemetry.status_line.lock().unwrap() =
                format!("{}: {e}", crate::i18n::tr("Render error", "렌더 오류"));
            let hwnd = rnd_shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    PostMessageW(hwnd, WM_APP_HUD, 0, 0);
                }
            }
        }
    });

    if let Some(secs) = opts.headless_bench_secs {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(secs)
            && shared.running.load(Ordering::Relaxed)
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        shared.running.store(false, Ordering::Release);
    } else {
        // Thread 0 (Main): Win32 UI & Sub-millisecond Input Message Loop!
        // Run `WH_KEYBOARD_LL` on a dedicated high-priority message-only thread (`LlKeyboardHookThread`)
        // so UI modal menus, window drag/resize loops, file dialogs, or clipboard I/O on Thread 0
        // can NEVER trigger Windows' `LowLevelHooksTimeout` (~300ms) silent hook eviction!
        let _ll_hook = LlKeyboardHookThread::spawn(shared.clone());
        unsafe {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                let ft = shared.file_ui.window_hwnd();
                if !ft.is_null() && (msg.hwnd == ft || IsChild(ft, msg.hwnd) != 0) {
                    if msg.message == WM_KEYDOWN && msg.wParam as u16 == VK_ESCAPE {
                        PostMessageW(ft, WM_CLOSE, 0, 0);
                        continue;
                    }
                    if IsDialogMessageW(ft, &msg) != 0 {
                        continue;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                    continue;
                }
                if !shared.control_enabled.load(Ordering::Relaxed) {
                    TranslateMessage(&msg);
                }
                DispatchMessageW(&msg);
            }
        }
        drop(_ll_hook);
        shared.running.store(false, Ordering::Release);
    }

    // Drop switch channel sender so supervisor wakes immediately, then join all threads cleanly.
    shared.switch_tx.lock().unwrap().take();
    let _ = supervisor_thread.join();
    let _ = render_thread.join();
    if let Some(at) = audio_thread {
        let _ = at.join();
    }

    if let Some(fatal) = shared.fatal_error.lock().unwrap().take() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, fatal));
    }

    if headless {
        let rendered = shared.telemetry.frames_rendered.load(Ordering::Relaxed);
        let fps = shared.telemetry.rx_fps_x10.load(Ordering::Relaxed) as f64 / 10.0;
        let enc_ms = shared.telemetry.encode_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let dec_ms = shared.telemetry.decode_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let rtt_ms = shared.telemetry.srtt_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let fec = shared.telemetry.fec_recovered_total.load(Ordering::Relaxed);
        let enc = shared.telemetry.encoder_name.lock().unwrap().clone();
        let dec = shared.telemetry.decoder_name.lock().unwrap().clone();
        println!(
            "BENCH_SUMMARY frames={rendered} fps={fps:.1} enc_ms={enc_ms:.2} dec_ms={dec_ms:.2} rtt_ms={rtt_ms:.2} fec={fec} encoder=\"{enc}\" decoder=\"{dec}\""
        );
        if rendered < 5 {
            return Err(io::Error::other(format!(
                "Headless loopback decoded only {rendered} frames"
            )));
        }
    }

    let returning_to_launcher = shared.open_launcher_requested.load(Ordering::Acquire);
    if !headless {
        crate::dive_runtime::detach_viewer_session(returning_to_launcher);
    }
    if returning_to_launcher {
        Ok(ViewerExit::OpenLauncher)
    } else {
        Ok(ViewerExit::Closed)
    }
}

/// Resolves the requested video codec against locally available Windows decoder MFTs so a
/// viewer without HEVC or AV1 extensions never requests an undecodable stream.
fn resolve_requested_codec(choice: CodecChoice, has_hevc: bool, has_av1: bool) -> VideoCodec {
    match choice {
        CodecChoice::H264 => VideoCodec::H264,
        CodecChoice::Hevc => {
            if has_hevc {
                VideoCodec::Hevc
            } else if has_av1 {
                VideoCodec::Av1
            } else {
                VideoCodec::H264
            }
        }
        CodecChoice::Av1 => {
            if has_av1 {
                VideoCodec::Av1
            } else if has_hevc {
                VideoCodec::Hevc
            } else {
                VideoCodec::H264
            }
        }
        CodecChoice::Auto => {
            if has_hevc {
                VideoCodec::Hevc
            } else if has_av1 {
                VideoCodec::Av1
            } else {
                VideoCodec::H264
            }
        }
    }
}

/// Control loop: handshake, auto-reconnect, RTT ping, bitrate feedback, cursor updates,
/// key ACKs, and pipelined event-driven clipboard sync.
fn control_loop(
    sock: Arc<UdpSocket>,
    shared: Arc<ViewerShared>,
    conn_running: Arc<AtomicBool>,
    spec: ConnSpec,
    local_video_port: u16,
    clip_rx: Arc<Mutex<mpsc::Receiver<ClipboardPayload>>>,
) {
    let has_hevc = crate::win_decoder::has_decoder(VideoCodec::Hevc);
    let has_av1 = crate::win_decoder::has_decoder(VideoCodec::Av1);
    let req_codec = resolve_requested_codec(spec.codec, has_hevc, has_av1) as u8;
    let mut hello = HelloRequest {
        req_codec,
        req_width: spec.req_w,
        req_height: spec.req_h,
        req_fps: spec.fps,
        req_bitrate_kbps: u32::from(spec.bitrate_mbps) * 1000,
        client_video_port: local_video_port,
        fec_percent: spec.fec_percent,
    };

    let start_epoch = Instant::now();
    let mut last_hello = Instant::now() - Duration::from_secs(5);
    let mut last_ping = Instant::now() - Duration::from_secs(1);
    let mut last_feedback = Instant::now();
    let mut last_hud = Instant::now();
    let mut last_host_activity = Instant::now();
    let mut feedback_seq = 0u32;
    let mut srtt_us = 10_000.0f64;
    let mut jitter_us = 1_000.0f64;
    let mut last_cursor_seq = 0u32;
    let mut last_established_session_id: Option<u64> = None;
    let mut clipboard_bridged = !spec.push_clipboard_on_connect;

    // Pipelined clipboard state (outgoing & incoming).
    let mut clip_tx_id = 0u32;
    let mut incoming_clip = ClipboardReassembler::new();

    let mut buf = [0u8; 2048];
    while shared.running.load(Ordering::Relaxed) && conn_running.load(Ordering::Acquire) {
        let connected = shared.telemetry.connected.load(Ordering::Relaxed);
        if !connected && last_hello.elapsed() >= Duration::from_millis(250) {
            if let Ok(hello_bytes) = hello.encode_with_psk(&spec.auth_psk) {
                let _ = sock.send(&hello_bytes);
            }
            last_hello = Instant::now();
        }

        let current_nonce = shared.session.lock().unwrap().as_ref().map(|s| s.nonce);

        if let Some(nonce) = current_nonce {
            // 1. Retransmit any unacked keys (non-blocking).
            shared.keys.lock().unwrap().retransmit_if_due(&nonce, &sock);

            // 2. Periodic RTT ping (every 250ms).
            if last_ping.elapsed() >= Duration::from_millis(250) {
                let now_us = start_epoch.elapsed().as_micros() as u64;
                let pkt = encode_simple_ctrl(CtrlOp::Ping, &nonce, &now_us.to_be_bytes());
                let _ = sock.send(&pkt);
                last_ping = Instant::now();
            }

            // 3. Periodic bitrate/telemetry feedback (every 1s).
            if last_feedback.elapsed() >= Duration::from_secs(1) {
                feedback_seq = feedback_seq.wrapping_add(1);
                let fb = BitrateFeedback {
                    seq: feedback_seq,
                    srtt_us: shared.telemetry.srtt_us.load(Ordering::Relaxed),
                    loss_permille: shared.telemetry.loss_permille.load(Ordering::Relaxed) as u16,
                    fec_recovered: (shared.telemetry.fec_recovered_total.load(Ordering::Relaxed)
                        & 0xFFFF) as u16,
                    rx_fps_x10: shared.telemetry.rx_fps_x10.load(Ordering::Relaxed) as u16,
                    decode_us: shared.telemetry.decode_us.load(Ordering::Relaxed) as u16,
                };
                let _ = sock.send(&fb.encode(&nonce));
                last_feedback = Instant::now();
            }

            // 4. Event-driven local clipboard push (non-blocking pipelined chunks!).
            if shared.control_enabled.load(Ordering::Relaxed) {
                if let Ok(rx) = clip_rx.lock() {
                    if let Ok(payload) = rx.try_recv() {
                        drop(rx);
                        clip_tx_id = clip_tx_id.wrapping_add(1);
                        send_clipboard_pipelined(
                            &sock,
                            &nonce,
                            clip_tx_id,
                            &payload,
                            &shared.running,
                            &conn_running,
                        );
                    }
                }
            }

            // 5. Auto-reconnect if host went silent for >4s!
            if last_host_activity.elapsed() > Duration::from_secs(4) {
                shared.telemetry.connected.store(false, Ordering::Relaxed);
                shared.telemetry.reconnecting.store(true, Ordering::Relaxed);
                *shared.telemetry.status_line.lock().unwrap() = crate::i18n::tr(
                    "Signal lost — reconnecting automatically...",
                    "신호 끊김 — 자동 재연결 중...",
                )
                .into();
                *shared.session.lock().unwrap() = None;
                shared.audio_session_id.store(0, Ordering::Release);
                // Clear stale unacked buffer ONLY; keep `KeyWindow.seq` intact so a 4..6s hiccup
                // reconnecting to the same still-alive Host session never drops subsequent keys!
                shared.keys.lock().unwrap().clear();
                shared.remote_lshift_down.store(false, Ordering::Relaxed);
                shared.remote_rshift_down.store(false, Ordering::Relaxed);
                shared.hangul_saw_down.store(false, Ordering::Relaxed);
                shared.hanja_saw_down.store(false, Ordering::Relaxed);
                vk_bit_clear_all(&shared.ll_remote_down);
                shared.file_ui.clear_session();
                let hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
                if !hwnd.is_null() {
                    unsafe {
                        PostMessageW(hwnd, WM_APP_HUD, 0, 0);
                    }
                }
            }
        }

        if last_hud.elapsed() >= Duration::from_millis(250) {
            let hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    PostMessageW(hwnd, WM_APP_HUD, 0, 0);
                }
            }
            last_hud = Instant::now();
        }

        let n = match sock.recv(&mut buf) {
            Ok(n) => n,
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
            Err(_) => continue,
        };

        let Some((op, body)) = parse_ctrl_header(&buf[..n]) else {
            continue;
        };

        match op {
            CtrlOp::AuthRejected => {
                if current_nonce.is_none() {
                    let reason = decode_auth_rejected(&buf[..n]).unwrap_or_else(|| {
                        crate::i18n::tr(
                            "Host password (PSK) authentication failed.",
                            "호스트 비밀번호(PSK) 인증에 실패했습니다.",
                        )
                        .into()
                    });
                    if spec.headless_bench || !shared.has_multiple_targets() {
                        *shared.fatal_error.lock().unwrap() = Some(reason.clone());
                        *shared.telemetry.status_line.lock().unwrap() = format!(
                            "{}: {reason}",
                            crate::i18n::tr("Authentication failed", "인증 실패")
                        );
                        shared.running.store(false, Ordering::Release);
                        let hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
                        if !hwnd.is_null() {
                            unsafe {
                                PostMessageW(hwnd, WM_CLOSE, 0, 0);
                            }
                        }
                    } else {
                        *shared.switch_banner.lock().unwrap() = None;
                        *shared.telemetry.status_line.lock().unwrap() = if crate::i18n::is_korean() {
                            format!("인증 실패: {reason}  (Ctrl+Alt+` 로 직전 호스트 복귀)")
                        } else {
                            format!("Authentication failed: {reason}  (Ctrl+Alt+` return to previous host)")
                        };
                        let hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
                        if !hwnd.is_null() {
                            unsafe {
                                PostMessageW(hwnd, WM_APP_HUD, 0, 0);
                            }
                        }
                    }
                    break;
                }
            }
            CtrlOp::HelloAck => {
                if let Some(ack) = HelloAck::decode(&buf[..n]) {
                    let codec_ok = match ack.codec {
                        VideoCodec::H264 => true,
                        VideoCodec::Hevc => has_hevc,
                        VideoCodec::Av1 => has_av1,
                    };
                    if !codec_ok && hello.req_codec != VideoCodec::H264 as u8 {
                        eprintln!(
                            "[viewer] Host selected {:?} which has no local decoder MFT — renegotiating H.264",
                            ack.codec
                        );
                        // Clear lock_on_disconnect before ending the incompatible session so host does not lock screen.
                        let no_lock_policy = encode_simple_ctrl(CtrlOp::HostPolicy, &ack.nonce, &[0u8]);
                        let _ = sock.send(&no_lock_policy);
                        let disc = encode_simple_ctrl(CtrlOp::Disconnect, &ack.nonce, &[]);
                        let _ = sock.send(&disc);
                        hello.req_codec = VideoCodec::H264 as u8;
                        *shared.session.lock().unwrap() = None;
                        shared.audio_session_id.store(0, Ordering::Release);
                        shared.telemetry.connected.store(false, Ordering::Relaxed);
                        last_hello = Instant::now() - Duration::from_millis(180);
                        continue;
                    }
                    let was_disconnected = shared
                        .session
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|s| s.session_id)
                        != Some(ack.session_id);
                    let is_brand_new_host_session =
                        Some(ack.session_id) != last_established_session_id;
                    if was_disconnected {
                        // Reset or clear KeyWindow BEFORE publishing `shared.session` so the UI
                        // or hook thread cannot push a new key before sequence state is ready!
                        if is_brand_new_host_session {
                            last_established_session_id = Some(ack.session_id);
                            shared.keys.lock().unwrap().reset();
                            shared.mouse_seq.store(0, Ordering::Relaxed);
                            last_cursor_seq = 0;
                        } else {
                            // Reconnected after a 4..6s stall to the SAME still-alive Host session
                            // (`last_key_seq` & `last_mouse_seq` unchanged on Host): preserve `seq`!
                            shared.keys.lock().unwrap().clear();
                        }
                        shared.remote_lshift_down.store(false, Ordering::Relaxed);
                        shared.remote_rshift_down.store(false, Ordering::Relaxed);
                        shared.hangul_saw_down.store(false, Ordering::Relaxed);
                        shared.hanja_saw_down.store(false, Ordering::Relaxed);
                        vk_bit_clear_all(&shared.ll_remote_down);
                        // Publish audio_session_id BEFORE `shared.session` so early CMA2 packets never race.
                        shared
                            .audio_session_id
                            .store(ack.session_id, Ordering::Release);
                        *shared.session.lock().unwrap() = Some(SessionState {
                            nonce: ack.nonce,
                            session_id: ack.session_id,
                            ctrl_sock: sock.clone(),
                        });
                        shared.file_ui.set_session(ack.session_id, ack.nonce);
                    }
                    shared.telemetry.codec.store(ack.codec as u8, Ordering::Relaxed);
                    shared
                        .telemetry
                        .stream_w
                        .store(u32::from(ack.width), Ordering::Relaxed);
                    shared
                        .telemetry
                        .stream_h
                        .store(u32::from(ack.height), Ordering::Relaxed);
                    shared
                        .telemetry
                        .monitor_count
                        .store(ack.monitor_count, Ordering::Relaxed);
                    shared
                        .telemetry
                        .monitor_idx
                        .store(ack.monitor_idx, Ordering::Relaxed);
                    *shared.telemetry.encoder_name.lock().unwrap() = ack.encoder_name;
                    shared.telemetry.connected.store(true, Ordering::Relaxed);
                    shared.telemetry.reconnecting.store(false, Ordering::Relaxed);
                    last_host_activity = Instant::now();
                    shared.send_host_policy();
                    let hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
                    if !hwnd.is_null() {
                        unsafe {
                            PostMessageW(hwnd, WM_APP_TITLE, 0, 0);
                            PostMessageW(hwnd, WM_APP_HUD, 0, 0);
                            PostMessageW(hwnd, WM_APP_BAR_REFRESH, 0, 0);
                            if !shared.auto_fitted.swap(true, Ordering::AcqRel) {
                                PostMessageW(hwnd, WM_APP_AUTO_FIT, 0, 0);
                            }
                        }
                    }
                    // Cross-host clipboard bridge: after KVM host switch, push local OS clipboard once
                    // so text/images copied on the previous host paste immediately on the new host!
                    if is_brand_new_host_session
                        && !clipboard_bridged
                        && shared.control_enabled.load(Ordering::Relaxed)
                    {
                        clipboard_bridged = true;
                        if let Some(payload) = read_clipboard() {
                            clip_tx_id = clip_tx_id.wrapping_add(1);
                            send_clipboard_pipelined(
                                &sock,
                                &ack.nonce,
                                clip_tx_id,
                                &payload,
                                &shared.running,
                                &conn_running,
                            );
                        }
                    }
                }
            }
            CtrlOp::Pong => {
                if let Some(nonce) = current_nonce {
                    if body.len() >= 24 && body[0..16] == nonce {
                        let sent_us = u64::from_be_bytes(body[16..24].try_into().unwrap());
                        let now_us = start_epoch.elapsed().as_micros() as u64;
                        let sample = now_us.saturating_sub(sent_us) as f64;
                        let diff = (sample - srtt_us).abs();
                        jitter_us = jitter_us * 0.75 + diff * 0.25;
                        srtt_us = srtt_us * 0.8 + sample * 0.2;
                        shared
                            .telemetry
                            .srtt_us
                            .store(srtt_us.round() as u32, Ordering::Relaxed);
                        shared
                            .telemetry
                            .jitter_us
                            .store(jitter_us.round() as u32, Ordering::Relaxed);
                        shared
                            .audio_net_jitter_us
                            .store(jitter_us.round() as u32, Ordering::Relaxed);
                        last_host_activity = Instant::now();
                    }
                }
            }
            CtrlOp::InputAck => {
                if let Some(nonce) = current_nonce {
                    if body.len() >= 21 && body[0..16] == nonce {
                        let ack_seq = u32::from_be_bytes(body[16..20].try_into().unwrap());
                        let uipi = body[20] != 0;
                        shared
                            .keys
                            .lock()
                            .unwrap()
                            .ack_and_resync(ack_seq, &nonce, &sock);
                        shared.telemetry.uipi_blocked.store(uipi, Ordering::Relaxed);
                        last_host_activity = Instant::now();
                    }
                }
            }
            CtrlOp::CursorShape => {
                if let Some(nonce) = current_nonce {
                    if body.len() >= 21 && body[0..16] == nonce {
                        let seq = u32::from_be_bytes(body[16..20].try_into().unwrap());
                        let shape = body[20];
                        if seq.wrapping_sub(last_cursor_seq) < i32::MAX as u32 {
                            last_cursor_seq = seq;
                            shared.cursor_shape.store(shape, Ordering::Relaxed);
                            let hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
                            if !hwnd.is_null() {
                                unsafe {
                                    PostMessageW(hwnd, WM_APP_CURSOR, 0, 0);
                                }
                            }
                        }
                        last_host_activity = Instant::now();
                    }
                }
            }
            CtrlOp::ClipboardMeta => {
                if let Some(nonce) = current_nonce {
                    if incoming_clip.on_meta(body, &nonce) {
                        last_host_activity = Instant::now();
                    }
                }
            }
            CtrlOp::ClipboardChunk => {
                if let Some(nonce) = current_nonce {
                    let (valid_nonce, completed) = incoming_clip.on_chunk(body, &nonce);
                    if valid_nonce {
                        if let Some((format, full)) = completed {
                            if shared.control_enabled.load(Ordering::Relaxed) {
                                write_clipboard(format, &full);
                            }
                        }
                        last_host_activity = Instant::now();
                    }
                }
            }
            CtrlOp::Disconnect => {
                if let Some(nonce) = current_nonce {
                    if body.len() >= 16 && body[0..16] == nonce {
                        let replaced = body.get(16).copied() == Some(1);
                        let msg = if replaced {
                            crate::i18n::tr(
                                "Session taken over by another device (select the host again to reconnect)",
                                "다른 기기에서 연결되어 세션이 전환되었습니다 (재연결하려면 호스트를 다시 선택하세요)",
                            )
                            .to_owned()
                        } else {
                            crate::i18n::tr(
                                "Connection closed by host",
                                "호스트에서 연결이 종료되었습니다",
                            )
                            .to_owned()
                        };
                        shared.telemetry.connected.store(false, Ordering::Relaxed);
                        shared.telemetry.reconnecting.store(false, Ordering::Relaxed);
                        *shared.session.lock().unwrap() = None;
                        *shared.telemetry.status_line.lock().unwrap() = msg;
                        conn_running.store(false, Ordering::Release);
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

fn send_clipboard_pipelined(
    sock: &UdpSocket,
    nonce: &[u8; 16],
    transfer_id: u32,
    payload: &ClipboardPayload,
    running: &AtomicBool,
    conn_running: &AtomicBool,
) {
    let meta = ClipboardMeta {
        transfer_id,
        format: payload.format,
        total_len: payload.data.len() as u32,
        hash64: payload.hash64,
    };
    let meta_pkt = meta.encode(nonce);
    let _ = sock.send(&meta_pkt);
    let _ = sock.send(&meta_pkt);
    for (idx, chunk) in payload.data.chunks(CLIPBOARD_CHUNK_SIZE).enumerate() {
        if !running.load(Ordering::Acquire) || !conn_running.load(Ordering::Acquire) {
            break;
        }
        let mut extra = Vec::with_capacity(8 + chunk.len());
        extra.extend_from_slice(&transfer_id.to_be_bytes());
        extra.extend_from_slice(&(idx as u32).to_be_bytes());
        extra.extend_from_slice(chunk);
        let pkt = encode_simple_ctrl(CtrlOp::ClipboardChunk, nonce, &extra);
        let _ = sock.send(&pkt);
        // Gentle pacing every 16 chunks so clipboard burst never crowds mouse/keyboard packets.
        if idx % 16 == 15 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Dedicated Video & Audio Socket receiver + Reed-Solomon FEC reassembler.
fn video_recv_loop(
    sock: UdpSocket,
    ctrl_sock: Arc<UdpSocket>,
    shared: Arc<ViewerShared>,
    conn_running: Arc<AtomicBool>,
    frame_tx: mpsc::SyncSender<AssembledFrame>,
    audio_tx: Option<mpsc::SyncSender<Vec<u8>>>,
) {
    let mut reassembler = FrameReassembler::new(0);
    let mut active_session = 0u64;
    let mut buf = [0u8; 2048];
    let mut bytes_window = 0u64;
    let mut frames_window = 0u32;
    let mut drops_window = 0u64;
    let mut win_start = Instant::now();
    let mut last_pli = Instant::now() - Duration::from_secs(1);
    let mut last_stale_check = Instant::now();
    let mut last_punch = Instant::now();

    while shared.running.load(Ordering::Relaxed) && conn_running.load(Ordering::Acquire) {
        let cur_session = shared
            .session
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| (s.session_id, s.nonce));
        if let Some((sid, nonce)) = cur_session {
            if sid != active_session {
                active_session = sid;
                reassembler.reset(sid);
                let bind_pkt = encode_video_bind(sid, &nonce);
                let _ = sock.send(&bind_pkt);
                let _ = sock.send(&bind_pkt);
                last_punch = Instant::now();
            } else if last_punch.elapsed() >= Duration::from_secs(3) {
                let bind_pkt = encode_video_bind(sid, &nonce);
                let _ = sock.send(&bind_pkt);
                last_punch = Instant::now();
            }
        } else {
            active_session = 0;
            if last_punch.elapsed() >= Duration::from_secs(2) {
                let _ = sock.send(b"CMV2PUNCH");
                last_punch = Instant::now();
            }
        }

        let srtt_ms = (shared.telemetry.srtt_us.load(Ordering::Relaxed) / 1000).max(8);
        let max_wait = Duration::from_millis((srtt_ms * 3 / 2).clamp(16, 70) as u64);

        match sock.recv(&mut buf) {
            Ok(n) if active_session != 0 => {
                // Fast-path demux: CMA2 audio packets go straight to WASAPI playback thread (0 video HoL!),
                // without skipping periodic stale-frame expiration or HUD telemetry updates below!
                if n >= AUDIO_HEADER_LEN && buf[0..4] == AUDIO_MAGIC {
                    if shared.audio_enabled.load(Ordering::Relaxed) {
                        if let Some(ref tx) = audio_tx {
                            let _ = tx.try_send(buf[..n].to_vec());
                        }
                    }
                    if last_stale_check.elapsed() >= max_wait {
                        reassembler.expire_stale(max_wait);
                        last_stale_check = Instant::now();
                    }
                } else {
                    bytes_window += n as u64;
                    let prev_dropped = reassembler.stats.frames_dropped;
                    let ready = reassembler.push(&buf[..n], max_wait);
                    drops_window += reassembler.stats.frames_dropped - prev_dropped;
                    last_stale_check = Instant::now();

                    for frame in ready {
                        frames_window += 1;
                        shared
                            .telemetry
                            .encode_us
                            .store(u32::from(frame.encode_us), Ordering::Relaxed);
                        shared
                            .telemetry
                            .fec_recovered_total
                            .store(reassembler.stats.fec_recovered, Ordering::Relaxed);
                        shared
                            .telemetry
                            .stream_w
                            .store(u32::from(frame.width), Ordering::Relaxed);
                        shared
                            .telemetry
                            .stream_h
                            .store(u32::from(frame.height), Ordering::Relaxed);
                        // Non-blocking send: if decode thread is temporarily stalled and drops a
                        // reference frame, immediately flag PLI/IDR so HEVC DPB never stalls!
                        match frame_tx.try_send(frame) {
                            Ok(()) => {}
                            Err(mpsc::TrySendError::Full(_)) => {
                                reassembler.stats.need_idr = true;
                                reassembler.stats.frames_dropped += 1;
                                drops_window += 1;
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => {
                                return;
                            }
                        }
                    }
                }

                // Instant PLI/IDR request if a frame was unrecoverably lost or expired!
                if reassembler.stats.need_idr && last_pli.elapsed() >= Duration::from_millis(120) {
                    if let Some((_, nonce)) = cur_session {
                        let pkt = encode_simple_ctrl(CtrlOp::PliIdr, &nonce, &0u32.to_be_bytes());
                        let _ = ctrl_sock.send(&pkt);
                        last_pli = Instant::now();
                    }
                }
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                if active_session != 0 {
                    reassembler.expire_stale(max_wait);
                    last_stale_check = Instant::now();
                    if reassembler.stats.need_idr
                        && last_pli.elapsed() >= Duration::from_millis(120)
                    {
                        if let Some((_, nonce)) = cur_session {
                            let pkt =
                                encode_simple_ctrl(CtrlOp::PliIdr, &nonce, &0u32.to_be_bytes());
                            let _ = ctrl_sock.send(&pkt);
                            last_pli = Instant::now();
                        }
                    }
                }
            }
            Err(_) => {}
        }

        if win_start.elapsed() >= Duration::from_secs(1) {
            let secs = win_start.elapsed().as_secs_f64().max(0.1);
            let kbps = ((bytes_window as f64 * 8.0) / (secs * 1000.0)) as u32;
            let fps_x10 = ((frames_window as f64 / secs) * 10.0) as u32;
            let total_f = u64::from(frames_window) + drops_window;
            let loss_pm = if total_f > 0 {
                ((drops_window * 1000) / total_f).min(1000) as u32
            } else {
                0
            };
            shared.telemetry.bitrate_kbps.store(kbps, Ordering::Relaxed);
            shared.telemetry.rx_fps_x10.store(fps_x10, Ordering::Relaxed);
            shared
                .telemetry
                .loss_permille
                .store(loss_pm, Ordering::Relaxed);
            bytes_window = 0;
            frames_window = 0;
            drops_window = 0;
            win_start = Instant::now();
        }
    }
}

/// Hardware D3D11VA Zero-Copy Decode + Flip-Discard (`ALLOW_TEARING`) Render thread.
fn decode_and_render_loop(
    shared: Arc<ViewerShared>,
    frame_rx: mpsc::Receiver<AssembledFrame>,
    headless: bool,
    allow_tearing_pref: bool,
) -> io::Result<()> {
    let _mf = MfGuard::init()?;
    let d3d = D3dContext::new()?;

    // Optional SwapChain (created when running with a visible Win32 window).
    let (mut swapchain, tearing_supported, mut sc_w, mut sc_h): (
        Option<IDXGISwapChain1>,
        bool,
        u32,
        u32,
    ) = if headless {
        (None, false, 0, 0)
    } else {
        let w = shared.win_w.load(Ordering::Relaxed).max(64);
        let h = shared.win_h.load(Ordering::Relaxed).max(64);
        let video_hwnd = shared.video_hwnd_raw.load(Ordering::Relaxed) as *mut std::ffi::c_void;
        let target_hwnd = if !video_hwnd.is_null() {
            video_hwnd
        } else {
            shared.hwnd_raw.load(Ordering::Relaxed) as *mut std::ffi::c_void
        };
        let (sc, tear) = create_swapchain(&d3d, WinHWND(target_hwnd), w, h, allow_tearing_pref)?;
        (Some(sc), tear, w, h)
    };

    let mut decoder: Option<HwDecoder> = None;
    let mut vp: Option<GpuVideoProcessor> = None;
    let mut cur_reset_gen = shared.dec_reset_gen.load(Ordering::Acquire);

    while shared.running.load(Ordering::Relaxed) {
        let gen = shared.dec_reset_gen.load(Ordering::Acquire);
        if gen != cur_reset_gen {
            cur_reset_gen = gen;
            while frame_rx.try_recv().is_ok() {}
            decoder = None;
            vp = None;
            if let Some(ref sc) = swapchain {
                unsafe {
                    let cleared = {
                        if let Ok(backbuffer) = sc.GetBuffer::<ID3D11Texture2D>(0) {
                            let mut rtv = None;
                            if d3d
                                .device
                                .CreateRenderTargetView(&backbuffer, None, Some(&mut rtv))
                                .is_ok()
                            {
                                if let Some(ref view) = rtv {
                                    d3d.context
                                        .ClearRenderTargetView(view, &[0.06, 0.08, 0.11, 1.0]);
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if cleared {
                        let present_flags = if tearing_supported {
                            DXGI_PRESENT_ALLOW_TEARING
                        } else {
                            DXGI_PRESENT(0)
                        };
                        let _ = sc.Present(0, present_flags);
                    }
                }
            }
        }

        let first = match frame_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(f) => f,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Handle window resize even while static!
                if !headless && shared.resize_needed.swap(false, Ordering::AcqRel) {
                    if let Some(ref sc) = swapchain {
                        let nw = shared.win_w.load(Ordering::Relaxed).max(64);
                        let nh = shared.win_h.load(Ordering::Relaxed).max(64);
                        if nw != sc_w || nh != sc_h {
                            let flags = if tearing_supported {
                                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                            } else {
                                0
                            };
                            vp = None;
                            unsafe {
                                d3d.context.Flush();
                                let _ = sc.ResizeBuffers(2, nw, nh, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(flags as i32));
                            }
                            sc_w = nw;
                            sc_h = nh;
                        }
                    }
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        // Drain burst so we decode all reference frames cleanly and present ONLY the newest!
        let mut batch = vec![first];
        while let Ok(more) = frame_rx.try_recv() {
            batch.push(more);
        }

        let mut latest_decoded = None;
        for frame in batch {
            let need_new_dec = match decoder {
                None => true,
                Some(ref d) => {
                    d.codec != frame.codec
                        || d.input_width != u32::from(frame.width)
                        || d.input_height != u32::from(frame.height)
                }
            };
            if need_new_dec {
                let dec = HwDecoder::new(
                    &d3d,
                    frame.codec,
                    u32::from(frame.width),
                    u32::from(frame.height),
                    60,
                )?;
                *shared.telemetry.decoder_name.lock().unwrap() = format!(
                    "{} ({})",
                    dec.name,
                    if dec.is_hardware { "D3D11VA" } else { "SW" }
                );
                decoder = Some(dec);
                vp = None;
            }

            if let Some(ref mut dec) = decoder {
                match dec.decode(&frame.data) {
                    Ok(mut decoded_list) => {
                        if let Some(last) = decoded_list.pop() {
                            shared
                                .telemetry
                                .decode_us
                                .store(u32::from(last.decode_us), Ordering::Relaxed);
                            latest_decoded = Some(last);
                        }
                    }
                    Err(e) => {
                        eprintln!("[decoder] decode error: {e} — requesting IDR");
                        dec.flush();
                        if let Some((nonce, sock)) = shared.active_session_sock() {
                            let pkt =
                                encode_simple_ctrl(CtrlOp::PliIdr, &nonce, &0u32.to_be_bytes());
                            let _ = sock.send(&pkt);
                        }
                    }
                }
            }
        }

        let Some(decoded) = latest_decoded else {
            continue;
        };
        // Discard stale decoded frames if a KVM host switch happened mid-decode.
        if shared.dec_reset_gen.load(Ordering::Acquire) != cur_reset_gen {
            continue;
        }
        shared
            .telemetry
            .frames_rendered
            .fetch_add(1, Ordering::Relaxed);

        if headless {
            continue;
        }

        let t_rnd = Instant::now();
        if shared.resize_needed.swap(false, Ordering::AcqRel) {
            if let Some(ref sc) = swapchain {
                let nw = shared.win_w.load(Ordering::Relaxed).max(64);
                let nh = shared.win_h.load(Ordering::Relaxed).max(64);
                if nw != sc_w || nh != sc_h {
                    let flags = if tearing_supported {
                        DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                    } else {
                        0
                    };
                    vp = None;
                    unsafe {
                        d3d.context.Flush();
                        let _ = sc.ResizeBuffers(
                            2,
                            nw,
                            nh,
                            DXGI_FORMAT_B8G8R8A8_UNORM,
                            DXGI_SWAP_CHAIN_FLAG(flags as i32),
                        );
                    }
                    sc_w = nw;
                    sc_h = nh;
                }
            }
        }

        let Some(ref sc) = swapchain else {
            continue;
        };

        let need_vp = match vp {
            None => true,
            Some(ref p) => {
                p.in_w != decoded.surface_width
                    || p.in_h != decoded.surface_height
                    || p.out_w != sc_w
                    || p.out_h != sc_h
            }
        };
        if need_vp {
            vp = Some(GpuVideoProcessor::new(
                d3d.clone(),
                decoded.surface_width,
                decoded.surface_height,
                sc_w,
                sc_h,
                60,
            )?);
        }

        let dst_rect = compute_aspect_rect(decoded.visible_width, decoded.visible_height, sc_w, sc_h);
        shared.view.left.store(dst_rect.left, Ordering::Relaxed);
        shared.view.top.store(dst_rect.top, Ordering::Relaxed);
        shared.view.right.store(dst_rect.right, Ordering::Relaxed);
        shared.view.bottom.store(dst_rect.bottom, Ordering::Relaxed);

        let src_rect = compute_zoom_src_rect(
            decoded.visible_width,
            decoded.visible_height,
            shared.view.zoom_pct.load(Ordering::Relaxed),
            shared.view.pan_x_milli.load(Ordering::Relaxed),
            shared.view.pan_y_milli.load(Ordering::Relaxed),
        );

        unsafe {
            let backbuffer: ID3D11Texture2D = sc
                .GetBuffer(0)
                .map_err(|e| win_err("SwapChain::GetBuffer", e))?;
            if let Some(ref p) = vp {
                p.blit(
                    &decoded.texture,
                    decoded.subresource_index,
                    &backbuffer,
                    Some(src_rect),
                    Some(dst_rect),
                )?;
            }
            if shared.ai_snapshot_pending.swap(false, Ordering::AcqRel) {
                if let Some(tx) = shared.ai_snapshot_req.lock().unwrap().take() {
                    let snap = capture_d3d11_backbuffer_jpeg(
                        &d3d,
                        &backbuffer,
                        sc_w,
                        sc_h,
                        dst_rect,
                        shared.ai_snapshot_max_width.load(Ordering::Relaxed),
                    );
                    let _ = tx.send(snap);
                }
            }
            let present_flags = if tearing_supported {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };
            let _ = sc.Present(0, present_flags);
        }

        shared.telemetry.render_us.store(
            t_rnd.elapsed().as_micros().min(u32::MAX as u128) as u32,
            Ordering::Relaxed,
        );
    }
    let _ = swapchain.take();
    Ok(())
}

fn create_swapchain(
    d3d: &D3dContext,
    hwnd: WinHWND,
    width: u32,
    height: u32,
    allow_tearing_pref: bool,
) -> io::Result<(IDXGISwapChain1, bool)> {
    unsafe {
        let dxgi_dev: IDXGIDevice = d3d
            .device
            .cast()
            .map_err(|e| win_err("IDXGIDevice(sc)", e))?;
        let adapter: IDXGIAdapter = dxgi_dev
            .GetAdapter()
            .map_err(|e| win_err("GetAdapter(sc)", e))?;
        let factory: IDXGIFactory2 = adapter
            .GetParent()
            .map_err(|e| win_err("GetParent(IDXGIFactory2)", e))?;

        let mut tearing = false;
        if allow_tearing_pref {
            if let Ok(factory5) = factory.cast::<IDXGIFactory5>() {
                let mut supported = 0u32;
                if factory5
                    .CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        (&mut supported as *mut u32).cast(),
                        std::mem::size_of::<u32>() as u32,
                    )
                    .is_ok()
                {
                    tearing = supported != 0;
                }
            }
        }

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: if tearing {
                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
            } else {
                0
            },
        };

        let (sc, final_tearing) = match factory.CreateSwapChainForHwnd(&d3d.device, hwnd, &desc, None, None) {
            Ok(sc) => (sc, tearing),
            Err(_) if tearing => {
                let mut fallback = desc;
                fallback.Flags = 0;
                let sc = factory
                    .CreateSwapChainForHwnd(&d3d.device, hwnd, &fallback, None, None)
                    .map_err(|e| win_err("CreateSwapChainForHwnd", e))?;
                (sc, false)
            }
            Err(e) => return Err(win_err("CreateSwapChainForHwnd", e)),
        };
        let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        Ok((sc, final_tearing))
    }
}

fn compute_aspect_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> WinRECT {
    let sw = src_w.max(1) as f64;
    let sh = src_h.max(1) as f64;
    let dw = dst_w.max(1) as f64;
    let dh = dst_h.max(1) as f64;
    let scale = (dw / sw).min(dh / sh);
    let rw = (sw * scale).round() as i32;
    let rh = (sh * scale).round() as i32;
    let left = ((dst_w as i32) - rw) / 2;
    let top = ((dst_h as i32) - rh) / 2;
    WinRECT {
        left,
        top,
        right: left + rw,
        bottom: top + rh,
    }
}

fn compute_zoom_src_rect(
    src_w: u32,
    src_h: u32,
    zoom_pct: u32,
    pan_x_milli: i32,
    pan_y_milli: i32,
) -> WinRECT {
    let zoom = (zoom_pct.max(100) as f64) / 100.0;
    let vis = 1.0 / zoom;
    let pan_x = pan_x_milli as f64 / 1000.0;
    let pan_y = pan_y_milli as f64 / 1000.0;
    let max_off = (1.0 - vis) * 0.5;
    let cx = (0.5 + pan_x.clamp(-max_off, max_off)).clamp(vis * 0.5, 1.0 - vis * 0.5);
    let cy = (0.5 + pan_y.clamp(-max_off, max_off)).clamp(vis * 0.5, 1.0 - vis * 0.5);
    let left = ((cx - vis * 0.5) * src_w as f64).round() as i32;
    let top = ((cy - vis * 0.5) * src_h as f64).round() as i32;
    let right = ((cx + vis * 0.5) * src_w as f64).round() as i32;
    let bottom = ((cy + vis * 0.5) * src_h as f64).round() as i32;
    WinRECT {
        left: left.clamp(0, src_w as i32 - 2),
        top: top.clamp(0, src_h as i32 - 2),
        right: right.clamp(left + 2, src_w as i32),
        bottom: bottom.clamp(top + 2, src_h as i32),
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Pure window-fitting geometry calculator that accounts for:
/// - monitor usable work area (`rcWork`, excluding taskbar),
/// - Windows non-client titlebar/border overhead (`nc_w`, `nc_h`),
/// - our non-occluding top control bar height (`bar_h`),
/// - exact remote video aspect ratio (`src_w : src_h`) so ZERO black letterbox bars remain!
#[allow(clippy::too_many_arguments)]
fn compute_fitted_window_rect(
    work_left: i32,
    work_top: i32,
    work_w: i32,
    work_h: i32,
    nc_w: i32,
    nc_h: i32,
    bar_h: i32,
    src_w: u32,
    src_h: u32,
    cur_vid_w: i32,
    cur_vid_h: i32,
    preset: WindowSizePreset,
) -> RECT {
    let sw = src_w.max(320) as f64;
    let sh = src_h.max(240) as f64;
    let max_vid_w = (work_w - nc_w).max(320) as f64;
    let max_vid_h = (work_h - nc_h - bar_h).max(240) as f64;

    let (target_w, target_h) = match preset {
        WindowSizePreset::SmartFit => {
            // If native 1:1 remote resolution fits comfortably inside ~92% of the work area,
            // snap to exact 1:1 pixels (zero scaling blur!); otherwise fit cleanly to ~90% of work area.
            if sw <= max_vid_w * 0.92 && sh <= max_vid_h * 0.92 {
                (sw, sh)
            } else {
                let lim_w = (max_vid_w * 0.90).max(320.0);
                let lim_h = (max_vid_h * 0.90).max(240.0);
                let scale = (lim_w / sw).min(lim_h / sh);
                ((sw * scale).round(), (sh * scale).round())
            }
        }
        WindowSizePreset::MaxFit => {
            // Leave a tiny 8px breathing edge so DWM drop-shadow doesn't clip into taskbar.
            let lim_w = (max_vid_w - 8.0).max(320.0);
            let lim_h = (max_vid_h - 8.0).max(240.0);
            let scale = (lim_w / sw).min(lim_h / sh);
            ((sw * scale).round(), (sh * scale).round())
        }
        WindowSizePreset::OneToOne => {
            let scale = (max_vid_w / sw).min(max_vid_h / sh).min(1.0);
            ((sw * scale).round(), (sh * scale).round())
        }
        WindowSizePreset::Compact => {
            let lim_w = (max_vid_w * 0.65).max(480.0);
            let lim_h = (max_vid_h * 0.65).max(300.0);
            let scale = (lim_w / sw).min(lim_h / sh);
            ((sw * scale).round(), (sh * scale).round())
        }
        WindowSizePreset::TrimCurrent => {
            // Fit inside the current video viewport bounds so ONLY black letterbox/pillarbox bars vanish!
            let lim_w = (cur_vid_w.max(320) as f64).min(max_vid_w);
            let lim_h = (cur_vid_h.max(240) as f64).min(max_vid_h);
            let scale = (lim_w / sw).min(lim_h / sh);
            ((sw * scale).round(), (sh * scale).round())
        }
    };

    let vid_w = (target_w as i32).clamp(320, max_vid_w as i32);
    let vid_h = (target_h as i32).clamp(240, max_vid_h as i32);
    let outer_w = (vid_w + nc_w).min(work_w);
    let outer_h = (vid_h + bar_h + nc_h).min(work_h);

    let left = work_left + ((work_w - outer_w) / 2).max(0);
    let top = work_top + ((work_h - outer_h) / 2).max(0);
    RECT {
        left,
        top,
        right: left + outer_w,
        bottom: top + outer_h,
    }
}

unsafe fn window_dpi(hwnd: HWND) -> i32 {
    let dpi = GetDpiForWindow(hwnd);
    if dpi >= 96 { dpi as i32 } else { 96 }
}

unsafe fn toolbar_height_px(hwnd: HWND) -> i32 {
    let dpi = window_dpi(hwnd);
    ((BAR_BASE_HEIGHT_PX * dpi) + 48) / 96
}

unsafe fn active_bar_height(hwnd: HWND, shared: &ViewerShared) -> i32 {
    if shared.is_fullscreen.load(Ordering::Relaxed)
        || !shared.toolbar_visible.load(Ordering::Relaxed)
    {
        return 0;
    }
    toolbar_height_px(hwnd)
}

unsafe fn refresh_bar(shared: &ViewerShared) {
    let bar = shared.bar_hwnd_raw.load(Ordering::Relaxed) as HWND;
    if !bar.is_null() {
        InvalidateRect(bar, null(), 0);
    }
    let fs_bar = shared.fs_bar_hwnd_raw.load(Ordering::Relaxed) as HWND;
    if !fs_bar.is_null() && shared.fs_bar_revealed.load(Ordering::Relaxed) {
        InvalidateRect(fs_bar, null(), 0);
    }
}

/// Aligns `fs_bar_hwnd` to `main_hwnd`'s current screen bounds and DPI height when revealed.
unsafe fn reposition_fullscreen_bar(main_hwnd: HWND, shared: &ViewerShared) {
    let fs_bar = shared.fs_bar_hwnd_raw.load(Ordering::Relaxed) as HWND;
    if fs_bar.is_null()
        || !shared.is_fullscreen.load(Ordering::Relaxed)
        || !shared.fs_bar_revealed.load(Ordering::Relaxed)
    {
        return;
    }
    let mut wr = RECT::default();
    GetWindowRect(main_hwnd, &mut wr);
    let w = (wr.right - wr.left).max(1);
    let bar_h = toolbar_height_px(main_hwnd);
    SetWindowPos(
        fs_bar,
        HWND_TOPMOST,
        wr.left,
        wr.top,
        w,
        bar_h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    InvalidateRect(fs_bar, null(), 0);
}

/// Shows or hides the floating top control bar while in fullscreen mode without resizing the
/// D3D11 SwapChain (uses an owned `WS_POPUP` window so Flip-Discard DWM z-order stays rock solid).
unsafe fn set_fullscreen_bar_revealed(main_hwnd: HWND, shared: &ViewerShared, show: bool) {
    let fs_bar = shared.fs_bar_hwnd_raw.load(Ordering::Relaxed) as HWND;
    if fs_bar.is_null() {
        shared.fs_bar_revealed.store(false, Ordering::Release);
        return;
    }
    let want = show && shared.is_fullscreen.load(Ordering::Relaxed);
    if shared.fs_bar_revealed.swap(want, Ordering::AcqRel) == want {
        if want {
            reposition_fullscreen_bar(main_hwnd, shared);
        }
        return;
    }
    if want {
        reposition_fullscreen_bar(main_hwnd, shared);
    } else {
        shared.bar_hover_id.store(0, Ordering::Relaxed);
        let _ = shared.bar_tracking_hwnd.compare_exchange(
            fs_bar as u64,
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        ShowWindow(fs_bar, SW_HIDE);
    }
    reposition_hud(main_hwnd, shared);
    crate::dive_runtime::bring_embedded_hud_to_top();
}

unsafe fn layout_viewer_children(hwnd: HWND, shared: &ViewerShared) {
    let mut cr = RECT::default();
    GetClientRect(hwnd, &mut cr);
    let cw = (cr.right - cr.left).max(1);
    let ch = (cr.bottom - cr.top).max(1);
    let bar_h = active_bar_height(hwnd, shared).min(ch.saturating_sub(1));

    let bar = shared.bar_hwnd_raw.load(Ordering::Relaxed) as HWND;
    if !bar.is_null() {
        if bar_h > 0 {
            SetWindowPos(
                bar,
                null_mut(),
                0,
                0,
                cw,
                bar_h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            InvalidateRect(bar, null(), 0);
        } else {
            shared.bar_hover_id.store(0, Ordering::Relaxed);
            let _ = shared.bar_tracking_hwnd.compare_exchange(
                bar as u64,
                0,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            ShowWindow(bar, SW_HIDE);
        }
    }

    let vid_h = (ch - bar_h).max(1);
    let video = shared.video_hwnd_raw.load(Ordering::Relaxed) as HWND;
    if !video.is_null() {
        SetWindowPos(
            video,
            null_mut(),
            0,
            bar_h,
            cw,
            vid_h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }

    if cw >= 64 && vid_h >= 64 {
        shared.win_w.store(cw as u32, Ordering::Relaxed);
        shared.win_h.store(vid_h as u32, Ordering::Relaxed);
        shared.resize_needed.store(true, Ordering::Release);
    }
    reposition_fullscreen_bar(hwnd, shared);
    reposition_hud(hwnd, shared);
}

unsafe fn toggle_toolbar(hwnd: HWND, shared: &ViewerShared) {
    let was_vis = shared.toolbar_visible.load(Ordering::Relaxed);
    let old_bar_h = active_bar_height(hwnd, shared);
    shared.toolbar_visible.store(!was_vis, Ordering::Relaxed);
    let new_bar_h = active_bar_height(hwnd, shared);

    // Adjust outer window height by delta bar_h (keeping video canvas pixel size rock-steady!)
    if !shared.is_fullscreen.load(Ordering::Relaxed)
        && IsZoomed(hwnd) == 0
        && IsIconic(hwnd) == 0
        && old_bar_h != new_bar_h
    {
        let mut wr = RECT::default();
        GetWindowRect(hwnd, &mut wr);
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(mon, &mut mi);
        let wk = mi.rcWork;
        let max_h = (wk.bottom - wk.top).max(320);
        let new_h = ((wr.bottom - wr.top) + (new_bar_h - old_bar_h)).clamp(300, max_h);
        let mut new_top = wr.top;
        if new_top + new_h > wk.bottom {
            new_top = (wk.bottom - new_h).max(wk.top);
        }
        SetWindowPos(
            hwnd,
            null_mut(),
            wr.left,
            new_top,
            wr.right - wr.left,
            new_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    layout_viewer_children(hwnd, shared);
}

unsafe fn apply_window_size_preset(hwnd: HWND, shared: &ViewerShared, preset: WindowSizePreset) {
    if shared.is_fullscreen.load(Ordering::Relaxed) {
        toggle_fullscreen(hwnd, shared);
    }
    if IsZoomed(hwnd) != 0 || IsIconic(hwnd) != 0 {
        ShowWindow(hwnd, SW_RESTORE);
    }

    let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    GetMonitorInfoW(mon, &mut mi);
    let wk = mi.rcWork;
    let work_w = (wk.right - wk.left).max(640);
    let work_h = (wk.bottom - wk.top).max(480);

    // Measure live exact non-client overhead (DPI-accurate titlebar + DWM borders).
    let (nc_w, nc_h) = {
        let mut wr = RECT::default();
        let mut cr = RECT::default();
        if IsIconic(hwnd) == 0 && GetWindowRect(hwnd, &mut wr) != 0 && GetClientRect(hwnd, &mut cr) != 0
        {
            let nw = ((wr.right - wr.left) - (cr.right - cr.left)).max(0);
            let nh = ((wr.bottom - wr.top) - (cr.bottom - cr.top)).max(0);
            (nw, nh)
        } else {
            let mut r = RECT {
                left: 0,
                top: 0,
                right: 1000,
                bottom: 1000,
            };
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            AdjustWindowRectEx(&mut r, style, 0, ex);
            ((r.right - r.left - 1000).max(0), (r.bottom - r.top - 1000).max(0))
        }
    };

    let bar_h = active_bar_height(hwnd, shared);
    let mut sw = shared.telemetry.stream_w.load(Ordering::Relaxed);
    let mut sh = shared.telemetry.stream_h.load(Ordering::Relaxed);
    if sw < 320 || sh < 240 {
        sw = 1920;
        sh = 1080;
    }

    let cur_vid_w = shared.win_w.load(Ordering::Relaxed) as i32;
    let cur_vid_h = shared.win_h.load(Ordering::Relaxed) as i32;

    let mut target = compute_fitted_window_rect(
        wk.left,
        wk.top,
        work_w,
        work_h,
        nc_w,
        nc_h,
        bar_h,
        sw,
        sh,
        cur_vid_w,
        cur_vid_h,
        preset,
    );

    // For TrimCurrent, preserve current window top-left (clamped to work area) rather than jumping to center!
    if preset == WindowSizePreset::TrimCurrent {
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr) != 0 {
            let tw = target.right - target.left;
            let th = target.bottom - target.top;
            let left = wr.left.clamp(wk.left, (wk.right - tw).max(wk.left));
            let top = wr.top.clamp(wk.top, (wk.bottom - th).max(wk.top));
            target = RECT {
                left,
                top,
                right: left + tw,
                bottom: top + th,
            };
        }
    }

    // Reset zoom/pan when explicitly fitting window so user sees the crisp full frame.
    if preset != WindowSizePreset::TrimCurrent {
        shared.view.zoom_pct.store(100, Ordering::Relaxed);
        shared.view.pan_x_milli.store(0, Ordering::Relaxed);
        shared.view.pan_y_milli.store(0, Ordering::Relaxed);
    }

    SetWindowPos(
        hwnd,
        null_mut(),
        target.left,
        target.top,
        target.right - target.left,
        target.bottom - target.top,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
    layout_viewer_children(hwnd, shared);
}

fn toggle_fullscreen(hwnd: HWND, shared: &ViewerShared) {
    unsafe {
        let was_fs = shared.is_fullscreen.load(Ordering::Relaxed);
        if !was_fs {
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            shared.fullscreen_saved_style.store(style, Ordering::Relaxed);
            let mut r = RECT::default();
            GetWindowRect(hwnd, &mut r);
            *shared.fullscreen_saved_rect.lock().unwrap() = r;

            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            GetMonitorInfoW(mon, &mut mi);
            let mr = mi.rcMonitor;
            set_fullscreen_bar_revealed(hwnd, shared, false);
            shared.bar_hover_id.store(0, Ordering::Relaxed);
            shared.bar_tracking_hwnd.store(0, Ordering::Release);
            shared.is_fullscreen.store(true, Ordering::Relaxed);
            SetWindowLongW(
                hwnd,
                GWL_STYLE,
                (style & !(WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX)) as i32,
            );
            SetWindowPos(
                hwnd,
                HWND_TOP,
                mr.left,
                mr.top,
                mr.right - mr.left,
                mr.bottom - mr.top,
                SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        } else {
            set_fullscreen_bar_revealed(hwnd, shared, false);
            shared.is_fullscreen.store(false, Ordering::Relaxed);
            let style = shared.fullscreen_saved_style.load(Ordering::Relaxed);
            let r = *shared.fullscreen_saved_rect.lock().unwrap();
            SetWindowLongW(hwnd, GWL_STYLE, style as i32);
            SetWindowPos(
                hwnd,
                null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        }
        layout_viewer_children(hwnd, shared);
    }
    crate::dive_runtime::bring_embedded_hud_to_top();
}

unsafe fn reposition_hud(hwnd: HWND, shared: &ViewerShared) {
    let hud = shared.hud_hwnd_raw.load(Ordering::Relaxed) as HWND;
    if hud.is_null() {
        return;
    }
    let hud_on = shared.hud_visible.load(Ordering::Relaxed);
    let has_banner = shared.active_banner().is_some();
    let disconnected = !shared.telemetry.connected.load(Ordering::Relaxed);
    if !hud_on && !has_banner && !disconnected {
        ShowWindow(hud, SW_HIDE);
        return;
    }
    let anchor = {
        let v = shared.video_hwnd_raw.load(Ordering::Relaxed) as HWND;
        if !v.is_null() { v } else { hwnd }
    };
    let top_pad = if shared.is_fullscreen.load(Ordering::Relaxed)
        && shared.fs_bar_revealed.load(Ordering::Relaxed)
    {
        toolbar_height_px(hwnd) + 10
    } else {
        10
    };
    let mut pt = POINT { x: 10, y: top_pad };
    ClientToScreen(anchor, &mut pt);
    let mut cr = RECT::default();
    GetClientRect(anchor, &mut cr);
    let hud_w = (cr.right - cr.left - 20).clamp(480, 1240);
    let hud_h = if hud_on && has_banner {
        68
    } else if disconnected && has_banner {
        50
    } else if has_banner {
        30
    } else {
        46
    };
    // Keep `hud_hwnd` in its owned Z-order right above `main_hwnd`/`video_hwnd` (`SWP_NOZORDER`)
    // rather than `HWND_TOPMOST`, so it never floats over unrelated local foreground apps or
    // intercepts cross-thread `WindowFromPoint` when `main_hwnd` is in the background!
    SetWindowPos(
        hud,
        null_mut(),
        pt.x,
        pt.y,
        hud_w,
        hud_h,
        SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    InvalidateRect(hud, null(), 1);
}

#[derive(Clone)]
struct BarButton {
    id: u8,
    rect: RECT,
    primary: bool,
    active: bool,
    dot_color: Option<u32>,
    label: String,
}

fn short_host_label(name: &str) -> String {
    let mut chars = name.chars();
    let head: String = chars.by_ref().take(12).collect();
    if chars.next().is_some() {
        format!("{head}… ▾")
    } else {
        format!("{head} ▾")
    }
}

fn compute_bar_buttons(w: i32, h: i32, dpi: i32, shared: &ViewerShared) -> Vec<BarButton> {
    let s = |px: i32| ((px * dpi) + 48) / 96;
    let pad_x = s(10);
    let gap = s(6);
    let btn_top = s(4).max(2);
    let btn_bot = (h - s(4).max(2)).max(btn_top + 16);

    let mut out = Vec::with_capacity(11);

    // Left group: KVM Host Switcher pill + Window sizing controls (always non-occluding!)
    let mut lx = pad_x;
    let host_name = shared.current_host_name();
    let host_label = short_host_label(&host_name);
    let host_connected = shared.telemetry.connected.load(Ordering::Relaxed);
    let host_chars = host_label.chars().count().min(16) as i32;
    let host_bw = s((host_chars * 8 + 38).clamp(100, 152));
    if lx + host_bw <= w - pad_x {
        out.push(BarButton {
            id: BTN_HOST_SWITCH,
            rect: RECT {
                left: lx,
                top: btn_top,
                right: lx + host_bw,
                bottom: btn_bot,
            },
            primary: false,
            active: shared.has_multiple_targets(),
            dot_color: Some(if host_connected { 0x006A_D33F } else { 0x0022_A5F5 }),
            label: host_label,
        });
        lx += host_bw + gap;
    }

    let left_specs: [(u8, i32, bool, &'static str); 3] = [
        (BTN_SMART_FIT, s(96), true, crate::i18n::tr("⊞ Smart Fit", "⊞ 적정 맞춤")),
        (BTN_SIZE_MENU, s(82), false, crate::i18n::tr("Size ▾", "창 크기 ▾")),
        (BTN_TRIM_BARS, s(76), false, crate::i18n::tr("Trim Bars", "여백 제거")),
    ];
    for (id, bw, primary, label) in left_specs {
        if lx + bw > w - pad_x {
            break;
        }
        out.push(BarButton {
            id,
            rect: RECT {
                left: lx,
                top: btn_top,
                right: lx + bw,
                bottom: btn_bot,
            },
            primary,
            active: false,
            dot_color: None,
            label: label.to_owned(),
        });
        lx += bw + gap;
    }

    // Right group: Quick mode & view toggles (aligned right-to-left, gracefully skipped if window is very narrow)
    let ctrl_on = shared.control_enabled.load(Ordering::Relaxed);
    let hud_on = shared.hud_visible.load(Ordering::Relaxed);
    let audio_on = shared.audio_enabled.load(Ordering::Relaxed);
    let files_busy = shared.file_ui.is_busy();
    let mon_count = shared.telemetry.monitor_count.load(Ordering::Relaxed);
    let is_fs = shared.is_fullscreen.load(Ordering::Relaxed);
    let mut right_specs: Vec<(u8, i32, bool, Option<u32>, &'static str)> = vec![
        (
            BTN_FULLSCREEN,
            s(78),
            is_fs,
            None,
            if is_fs {
                crate::i18n::tr("Windowed", "창 모드")
            } else {
                crate::i18n::tr("Fullscreen", "전체화면")
            },
        ),
        (BTN_SETTINGS, s(74), false, None, crate::i18n::tr("⚙ Settings", "⚙ 설정")),
        (
            BTN_FILES,
            s(72),
            files_busy,
            if files_busy { Some(0x00F6_B24A) } else { None },
            if files_busy {
                crate::i18n::tr("Busy", "전송중")
            } else {
                crate::i18n::tr("📁 Files", "📁 파일")
            },
        ),
        (BTN_HUD, s(54), hud_on, None, "HUD"),
        (BTN_AI, s(62), false, Some(0x00F5_C438), "✨ AI"),
        (
            BTN_AUDIO,
            s(82),
            audio_on,
            Some(if audio_on { 0x006A_D33F } else { 0x0078_808A }),
            if audio_on {
                crate::i18n::tr("Audio On", "소리 켜짐")
            } else {
                crate::i18n::tr("Muted", "음소거")
            },
        ),
    ];
    if mon_count > 1 {
        right_specs.insert(2, (BTN_MONITOR, s(68), false, None, crate::i18n::tr("Monitor", "모니터")));
    }
    right_specs.push((
        BTN_CONTROL,
        s(88),
        false,
        Some(if ctrl_on { 0x006A_D33F } else { 0x0022_A5F5 }), // RGB(63,211,106) emerald / RGB(245,165,34) amber
        if ctrl_on {
            crate::i18n::tr("Control", "조작 중")
        } else {
            crate::i18n::tr("View-Only", "보기 전용")
        },
    ));

    let mut rx = w - pad_x;
    let left_limit = lx + s(8);
    for (id, bw, active, dot_color, label) in right_specs {
        if rx - bw < left_limit {
            break;
        }
        out.push(BarButton {
            id,
            rect: RECT {
                left: rx - bw,
                top: btn_top,
                right: rx,
                bottom: btn_bot,
            },
            primary: false,
            active,
            dot_color,
            label: label.to_owned(),
        });
        rx -= bw + gap;
    }

    out
}

unsafe fn append_rescue_submenu(menu: HMENU, host_name: &str) {
    let sub = CreatePopupMenu();
    if sub.is_null() {
        return;
    }
    let sub_items: &[(u32, Option<&str>)] = &[
        (
            CMD_RESCUE_STATUS,
            Some(crate::i18n::tr(
                "🔍 Host Status Diagnostics (Rescue Ping)",
                "🔍 호스트 상태 진단 (Rescue Ping)",
            )),
        ),
        (0, None),
        (
            CMD_RESCUE_RESTART,
            Some(crate::i18n::tr(
                "🔄 Restart Host (Quick Recovery · Keep Apps)",
                "🔄 호스트 재시작 (빠른 복구 · 작업 유지)",
            )),
        ),
        (0, None),
        (
            CMD_RESCUE_REBOOT,
            Some(crate::i18n::tr(
                "⏻ Remote OS Reboot (Graceful)",
                "⏻ 원격 OS 재부팅 (안전)",
            )),
        ),
        (
            CMD_RESCUE_FORCE_REBOOT,
            Some(crate::i18n::tr(
                "⚡ Remote OS Force Reboot (When Frozen)",
                "⚡ 원격 OS 강제 재부팅 (먹통/프리징 시)",
            )),
        ),
    ];
    for &(id, label) in sub_items {
        if let Some(text) = label {
            let w = wide(text);
            AppendMenuW(sub, MF_STRING, id as usize, w.as_ptr());
        } else {
            AppendMenuW(sub, MF_SEPARATOR, 0, null());
        }
    }
    let w_title = wide(&format!(
        "{} ({host_name})",
        crate::i18n::tr("⚡ Remote Rescue / Reboot", "⚡ 원격 복구 / 재부팅")
    ));
    if AppendMenuW(menu, MF_POPUP, sub as usize, w_title.as_ptr()) == 0 {
        DestroyMenu(sub);
    }
}

unsafe fn rescue_op_from_cmd(cmd: u32) -> Option<RescueOp> {
    match cmd {
        CMD_RESCUE_STATUS => Some(RescueOp::StatusPing),
        CMD_RESCUE_RESTART => Some(RescueOp::RestartHost),
        CMD_RESCUE_REBOOT => Some(RescueOp::RebootGraceful),
        CMD_RESCUE_FORCE_REBOOT => Some(RescueOp::RebootForce),
        _ => None,
    }
}

unsafe fn execute_viewer_rescue(main_hwnd: HWND, shared: &ViewerShared, op: RescueOp) {
    shared.release_all_remote();
    let host_name = shared.current_host_name();
    let ep = shared.rescue_endpoint.lock().unwrap().clone();

    if op.is_mutating() {
        let (title, prompt, icon) = match op {
            RescueOp::RestartHost => (
                crate::i18n::tr("Confirm Host Restart", "호스트 재시작 확인"),
                if crate::i18n::is_korean() {
                    format!(
                        "'{}' ({})의 ComputerMirrorHost를 원격 재시작할까요?\n\n열려 있는 OS 프로그램은 유지되며 2~5초 뒤 자동으로 다시 연결됩니다.",
                        host_name, ep.ip
                    )
                } else {
                    format!(
                        "Remotely restart ComputerMirrorHost on '{}' ({})?\n\nOpen apps will stay running and the viewer will reconnect automatically in 2–5 seconds.",
                        host_name, ep.ip
                    )
                },
                MB_ICONQUESTION,
            ),
            RescueOp::RebootGraceful => (
                crate::i18n::tr("Confirm Remote OS Reboot", "원격 OS 재부팅 확인"),
                if crate::i18n::is_korean() {
                    format!(
                        "'{}' ({}) PC를 원격으로 재부팅할까요?\n\n저장하지 않은 작업은 손실될 수 있으며, 부팅이 완료되면 자동으로 다시 연결됩니다.",
                        host_name, ep.ip
                    )
                } else {
                    format!(
                        "Remotely reboot '{}' ({})?\n\nUnsaved work may be lost. The viewer will reconnect automatically once booting finishes.",
                        host_name, ep.ip
                    )
                },
                MB_ICONWARNING,
            ),
            RescueOp::RebootForce => (
                crate::i18n::tr("Remote Force Reboot Warning", "원격 OS 강제 재부팅 경고"),
                if crate::i18n::is_korean() {
                    format!(
                        "'{}' ({}) PC를 지금 즉시 강제 재부팅할까요?\n\n[주의] 응답 없는 앱/CUDA 작업을 기다리지 않고 즉시 재부팅합니다.\n저장되지 않은 모든 작업이 손실됩니다. 계속하시겠습니까?",
                        host_name, ep.ip
                    )
                } else {
                    format!(
                        "Force-reboot '{}' ({}) immediately?\n\n[Warning] Reboots immediately without waiting for unresponsive apps or GPU jobs.\nAll unsaved work will be lost. Continue?",
                        host_name, ep.ip
                    )
                },
                MB_ICONWARNING,
            ),
            RescueOp::StatusPing => unreachable!(),
        };
        let ans = MessageBoxW(
            main_hwnd,
            wide(&prompt).as_ptr(),
            wide(title).as_ptr(),
            MB_YESNO | icon | MB_DEFBUTTON2,
        );
        if ans != IDYES {
            return;
        }
    }

    // Prefer dedicated `rescue_psk` from config if set; otherwise use current session/target PSK.
    let loaded_cfg = AppConfig::load(shared.cfg_path.as_deref());
    let effective_psk = if !loaded_cfg.rescue_psk.is_empty() {
        loaded_cfg.rescue_psk
    } else if !ep.psk.is_empty() {
        ep.psk.clone()
    } else {
        loaded_cfg.auth_psk
    };

    match send_rescue_with_fallback(
        ep.ip,
        ep.lan_ip,
        ep.video_port,
        op,
        &effective_psk,
        Duration::from_millis(2200),
    ) {
        Ok((resp, rtt_ms, used_ip)) => {
            if op == RescueOp::StatusPing {
                let body = format_status_report(&host_name, used_ip, rtt_ms, &resp);
                let icon = if resp.status == RescueStatus::Ok {
                    MB_ICONINFORMATION
                } else {
                    MB_ICONWARNING
                };
                MessageBoxW(
                    main_hwnd,
                    wide(&body).as_ptr(),
                    wide(crate::i18n::tr(
                        "Host Status Diagnostics (Out-of-Band Rescue)",
                        "호스트 상태 진단 (Out-of-Band Rescue)",
                    ))
                    .as_ptr(),
                    MB_OK | icon,
                );
            } else if resp.status == RescueStatus::Ok {
                let banner = match op {
                    RescueOp::RestartHost => if crate::i18n::is_korean() {
                        format!("🔄 {host_name} 호스트 재시작 명령 전달됨 — 자동 재연결 대기 중...")
                    } else {
                        format!("🔄 Host restart sent to {host_name} — waiting to reconnect...")
                    },
                    RescueOp::RebootGraceful => if crate::i18n::is_korean() {
                        format!("⏻ {host_name} 원격 재부팅 명령 전달됨 — 부팅 후 자동 재연결 대기 중...")
                    } else {
                        format!("⏻ Remote reboot sent to {host_name} — waiting to reconnect after boot...")
                    },
                    RescueOp::RebootForce => if crate::i18n::is_korean() {
                        format!("⚡ {host_name} 강제 재부팅 명령 전달됨 — 부팅 후 자동 재연결 대기 중...")
                    } else {
                        format!("⚡ Force reboot sent to {host_name} — waiting to reconnect after boot...")
                    },
                    RescueOp::StatusPing => String::new(),
                };
                shared.set_switch_banner(banner, Duration::from_secs(12));
                PostMessageW(main_hwnd, WM_APP_HUD, 0, 0);
            } else {
                let body = if crate::i18n::is_korean() {
                    format!(
                        "'{}' ({})에서 {} 요청이 거부되었습니다.\n\n상태: {:?} ({})\n사유: {}",
                        host_name,
                        used_ip,
                        op.label(),
                        resp.status,
                        resp.status.label(),
                        resp.message
                    )
                } else {
                    format!(
                        "{} request was rejected by '{}' ({}).\n\nStatus: {:?} ({})\nReason: {}",
                        op.label(),
                        host_name,
                        used_ip,
                        resp.status,
                        resp.status.label(),
                        resp.message
                    )
                };
                MessageBoxW(
                    main_hwnd,
                    wide(&body).as_ptr(),
                    wide(crate::i18n::tr("Remote Rescue Rejected", "원격 복구 거부됨")).as_ptr(),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
        Err(e) => {
            let body = if crate::i18n::is_korean() {
                format!("'{}' ({}) {} 실패:\n\n{e}", host_name, ep.ip, op.label())
            } else {
                format!("{} failed for '{}' ({}):\n\n{e}", op.label(), host_name, ep.ip)
            };
            MessageBoxW(
                main_hwnd,
                wide(&body).as_ptr(),
                wide(crate::i18n::tr("Remote Rescue Failed", "원격 복구 실패")).as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

unsafe fn show_host_switch_popup_menu(
    bar_hwnd: HWND,
    main_hwnd: HWND,
    shared: &ViewerShared,
    btn_rect: RECT,
) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }

    let targets = shared.targets.lock().unwrap().clone();
    let cur_idx = *shared.current_target_idx.lock().unwrap();
    let prev_idx = *shared.previous_target_idx.lock().unwrap();

    if targets.is_empty() {
        let cur_name = shared.current_host_name();
        let w = wide(&format!(
            "● {cur_name} ({})",
            crate::i18n::tr("Current", "현재 연결")
        ));
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, w.as_ptr());
    } else {
        for (i, t) in targets.iter().enumerate().take((CMD_SWITCH_HOST_MAX - CMD_SWITCH_HOST_BASE) as usize) {
            let hotkey_hint = if i < 9 {
                format!("\tCtrl+Alt+{}", i + 1)
            } else {
                String::new()
            };
            let label = format!("{}. {} ({}){}", i + 1, t.name, t.os, hotkey_hint);
            let mut flags = MF_STRING;
            if Some(i) == cur_idx {
                flags |= MF_CHECKED;
            }
            let w = wide(&label);
            AppendMenuW(menu, flags, (CMD_SWITCH_HOST_BASE + i as u32) as usize, w.as_ptr());
        }
        if targets.len() >= 2 {
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            let toggle_target_name = resolve_host_switch(
                HostSwitchAction::TogglePrevious,
                targets.len(),
                cur_idx,
                prev_idx,
            )
            .and_then(|i| targets.get(i))
            .map(|t| t.name.as_str())
            .unwrap_or(crate::i18n::tr("Previous Host", "직전 호스트"));
            let w = wide(&if crate::i18n::is_korean() {
                format!("⇄ {toggle_target_name} 바로 전환\tCtrl+Alt+`")
            } else {
                format!("⇄ Switch to {toggle_target_name}\tCtrl+Alt+`")
            });
            AppendMenuW(menu, MF_STRING, CMD_SWITCH_HOST_TOGGLE as usize, w.as_ptr());
        }
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    let cur_name_for_rescue = shared.current_host_name();
    append_rescue_submenu(menu, &cur_name_for_rescue);
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    let w_launch = wide(crate::i18n::tr(
        "Open Host List / Launcher...",
        "호스트 목록 / 런처 열기...",
    ));
    AppendMenuW(menu, MF_STRING, CMD_OPEN_LAUNCHER as usize, w_launch.as_ptr());

    let mut pt = POINT {
        x: btn_rect.left,
        y: btn_rect.bottom + 2,
    };
    ClientToScreen(bar_hwnd, &mut pt);

    SetForegroundWindow(main_hwnd);
    struct PopupGuard<'a>(&'a AtomicBool);
    impl Drop for PopupGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    shared.bar_popup_open.store(true, Ordering::Release);
    let _popup_guard = PopupGuard(&shared.bar_popup_open);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        main_hwnd,
        null(),
    ) as u32;
    PostMessageW(main_hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    drop(_popup_guard);

    if (CMD_SWITCH_HOST_BASE..CMD_SWITCH_HOST_MAX).contains(&cmd) {
        let idx = (cmd - CMD_SWITCH_HOST_BASE) as usize;
        shared.release_all_remote();
        shared.request_host_switch(HostSwitchAction::Index(idx));
        set_fullscreen_bar_revealed(main_hwnd, shared, false);
    } else if cmd == CMD_SWITCH_HOST_TOGGLE {
        shared.release_all_remote();
        shared.request_host_switch(HostSwitchAction::TogglePrevious);
        set_fullscreen_bar_revealed(main_hwnd, shared, false);
    } else if cmd == CMD_OPEN_LAUNCHER {
        set_fullscreen_bar_revealed(main_hwnd, shared, false);
        shared.open_launcher_requested.store(true, Ordering::Release);
        DestroyWindow(main_hwnd);
        return;
    } else if let Some(op) = rescue_op_from_cmd(cmd) {
        set_fullscreen_bar_revealed(main_hwnd, shared, false);
        execute_viewer_rescue(main_hwnd, shared, op);
    } else if shared.is_fullscreen.load(Ordering::Relaxed) {
        set_fullscreen_bar_revealed(main_hwnd, shared, false);
    }

    if IsWindow(main_hwnd) != 0 {
        SetFocus(main_hwnd);
    }
}

unsafe fn show_size_popup_menu(bar_hwnd: HWND, main_hwnd: HWND, shared: &ViewerShared, btn_rect: RECT) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let items: &[(u32, Option<&str>)] = &[
        (CMD_FIT_SMART, Some(crate::i18n::tr("Smart Fit (Recommended)\tF9", "적정 맞춤 (권장)\tF9"))),
        (CMD_FIT_MAX, Some(crate::i18n::tr("Maximize to Work Area\tCtrl+Shift+9", "작업영역 최대 맞춤\tCtrl+Shift+9"))),
        (CMD_FIT_ONE_TO_ONE, Some(crate::i18n::tr("1:1 Native Pixels", "1:1 원본 픽셀"))),
        (CMD_FIT_COMPACT, Some(crate::i18n::tr("Compact View (65%)", "작게 보기 (65%)"))),
        (0, None),
        (CMD_FIT_TRIM, Some(crate::i18n::tr("Fit Aspect Ratio (Trim Black Bars)", "현재 크기 비율 맞춤 (검은 여백 제거)"))),
        (0, None),
        (CMD_TOGGLE_BAR, Some(crate::i18n::tr("Hide Top Toolbar\tF10 / Ctrl+Shift+B", "상단 바 숨기기\tF10 / Ctrl+Shift+B"))),
        (CMD_OPEN_FILES, Some(crate::i18n::tr("File Transfer (Send/Receive)...\tCtrl+Shift+T", "파일 전송 (보내기/받기)...\tCtrl+Shift+T"))),
        (CMD_OPEN_SETTINGS, Some(crate::i18n::tr("Preferences...\tCtrl+,", "환경설정...\tCtrl+,"))),
    ];
    for &(id, label) in items {
        if let Some(text) = label {
            let w = wide(text);
            AppendMenuW(menu, MF_STRING, id as usize, w.as_ptr());
        } else {
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
        }
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    let cur_name_for_rescue = shared.current_host_name();
    append_rescue_submenu(menu, &cur_name_for_rescue);

    let mut pt = POINT {
        x: btn_rect.left,
        y: btn_rect.bottom + 2,
    };
    ClientToScreen(bar_hwnd, &mut pt);

    SetForegroundWindow(main_hwnd);
    struct SizePopupGuard<'a>(&'a AtomicBool);
    impl Drop for SizePopupGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    shared.bar_popup_open.store(true, Ordering::Release);
    let _popup_guard = SizePopupGuard(&shared.bar_popup_open);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        main_hwnd,
        null(),
    ) as u32;
    PostMessageW(main_hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    drop(_popup_guard);

    if shared.is_fullscreen.load(Ordering::Relaxed) {
        set_fullscreen_bar_revealed(main_hwnd, shared, false);
    }

    let mut keep_child_focus = false;
    match cmd {
        CMD_FIT_SMART => apply_window_size_preset(main_hwnd, shared, WindowSizePreset::SmartFit),
        CMD_FIT_MAX => apply_window_size_preset(main_hwnd, shared, WindowSizePreset::MaxFit),
        CMD_FIT_ONE_TO_ONE => apply_window_size_preset(main_hwnd, shared, WindowSizePreset::OneToOne),
        CMD_FIT_COMPACT => apply_window_size_preset(main_hwnd, shared, WindowSizePreset::Compact),
        CMD_FIT_TRIM => apply_window_size_preset(main_hwnd, shared, WindowSizePreset::TrimCurrent),
        CMD_TOGGLE_BAR => toggle_toolbar(main_hwnd, shared),
        CMD_OPEN_FILES => {
            shared.release_all_remote();
            shared.file_ui.open_or_focus_window(main_hwnd);
            keep_child_focus = true;
        }
        CMD_OPEN_SETTINGS => show_settings_modal(main_hwnd, shared),
        c if rescue_op_from_cmd(c).is_some() => {
            if let Some(op) = rescue_op_from_cmd(c) {
                execute_viewer_rescue(main_hwnd, shared, op);
            }
        }
        _ => {}
    }
    if !keep_child_focus && IsWindow(main_hwnd) != 0 {
        SetFocus(main_hwnd);
    }
}

struct SettingsModalState {
    owner: HWND,
    done: bool,
    saved: bool,
    privacy: bool,
    lock: bool,
    audio: bool,
    toolbar: bool,
    hud: bool,
    tearing: bool,
}

unsafe extern "system" fn settings_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = &*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return 0;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsModalState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let st = &mut *ptr;

    match msg {
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as i32;
            if id == DLG_BTN_SAVE {
                st.privacy = SendMessageW(GetDlgItem(hwnd, DLG_CHK_PRIVACY), BM_GETCHECK, 0, 0) != 0;
                st.lock = SendMessageW(GetDlgItem(hwnd, DLG_CHK_LOCK), BM_GETCHECK, 0, 0) != 0;
                st.audio = SendMessageW(GetDlgItem(hwnd, DLG_CHK_AUDIO), BM_GETCHECK, 0, 0) != 0;
                st.toolbar = SendMessageW(GetDlgItem(hwnd, DLG_CHK_TOOLBAR), BM_GETCHECK, 0, 0) != 0;
                st.hud = SendMessageW(GetDlgItem(hwnd, DLG_CHK_HUD), BM_GETCHECK, 0, 0) != 0;
                st.tearing = SendMessageW(GetDlgItem(hwnd, DLG_CHK_TEARING), BM_GETCHECK, 0, 0) != 0;
                st.saved = true;
                st.done = true;
                // Re-enable owner BEFORE destroying modal so Windows keeps our viewer in foreground!
                if IsWindow(st.owner) != 0 {
                    EnableWindow(st.owner, 1);
                }
                DestroyWindow(hwnd);
                return 0;
            }
            if id == DLG_BTN_CANCEL || id == IDCANCEL {
                st.done = true;
                if IsWindow(st.owner) != 0 {
                    EnableWindow(st.owner, 1);
                }
                DestroyWindow(hwnd);
                return 0;
            }
            0
        }
        WM_CLOSE => {
            st.done = true;
            if IsWindow(st.owner) != 0 {
                EnableWindow(st.owner, 1);
            }
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            st.done = true;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn show_settings_modal(owner: HWND, shared: &ViewerShared) {
    if shared.settings_open.swap(true, Ordering::AcqRel) {
        return;
    }
    struct ResetGuard<'a>(&'a AtomicBool);
    impl Drop for ResetGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let _guard = ResetGuard(&shared.settings_open);

    shared.release_all_remote();

    let instance = GetModuleHandleW(null());
    let cls = wide("ComputerMirrorV2SettingsModal");
    let wc = WNDCLASSW {
        hInstance: instance,
        hIcon: LoadIconW(instance, 1usize as _),
        lpszClassName: cls.as_ptr(),
        lpfnWndProc: Some(settings_wndproc),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_WINDOW + 1) as _,
        ..Default::default()
    };
    RegisterClassW(&wc);

    let dpi = window_dpi(owner);
    let s = |px: i32| ((px * dpi) + 48) / 96;

    let mut state = SettingsModalState {
        owner,
        done: false,
        saved: false,
        privacy: shared.privacy_curtain.load(Ordering::Relaxed),
        lock: shared.lock_on_disconnect.load(Ordering::Relaxed),
        audio: shared.audio_enabled.load(Ordering::Relaxed),
        toolbar: shared.toolbar_visible.load(Ordering::Relaxed),
        hud: shared.hud_visible.load(Ordering::Relaxed),
        tearing: shared.allow_tearing.load(Ordering::Relaxed),
    };

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: s(430),
        bottom: s(320),
    };
    AdjustWindowRectEx(&mut rc, style, 0, WS_EX_DLGMODALFRAME);
    let ww = rc.right - rc.left;
    let wh = rc.bottom - rc.top;

    let mut owr = RECT::default();
    GetWindowRect(owner, &mut owr);
    let mut x = owr.left + ((owr.right - owr.left) - ww) / 2;
    let mut y = owr.top + ((owr.bottom - owr.top) - wh) / 2;
    let mon = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
    if !mon.is_null() {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(mon, &mut mi) != 0 {
            let max_x = (mi.rcWork.right - ww).max(mi.rcWork.left);
            let max_y = (mi.rcWork.bottom - wh).max(mi.rcWork.top);
            x = x.clamp(mi.rcWork.left, max_x);
            y = y.clamp(mi.rcWork.top, max_y);
        }
    }

    let ft_hwnd = shared.file_ui.window_hwnd();
    if !ft_hwnd.is_null() && IsWindow(ft_hwnd) != 0 {
        EnableWindow(ft_hwnd, 0);
    }
    EnableWindow(owner, 0);
    let dlg = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        cls.as_ptr(),
        wide(crate::i18n::tr(
            "Computer Mirror v2 · Preferences",
            "Computer Mirror v2 · 환경설정",
        ))
        .as_ptr(),
        style,
        x,
        y,
        ww,
        wh,
        owner,
        null_mut(),
        instance,
        (&mut state as *mut SettingsModalState).cast(),
    );
    if dlg.is_null() {
        if !ft_hwnd.is_null() && IsWindow(ft_hwnd) != 0 {
            EnableWindow(ft_hwnd, 1);
        }
        if IsWindow(owner) != 0 {
            EnableWindow(owner, 1);
        }
        return;
    }

    let font = CreateFontW(
        -s(13),
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        wide("Malgun Gothic").as_ptr(),
    );
    let bold_font = CreateFontW(
        -s(13),
        0,
        0,
        0,
        700,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        wide("Malgun Gothic").as_ptr(),
    );

    let add_label = |text: &str, y_px: i32, bold: bool| {
        let h = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE,
            s(20),
            s(y_px),
            s(390),
            s(20),
            dlg,
            null_mut(),
            instance,
            null(),
        );
        SendMessageW(h, WM_SETFONT, (if bold { bold_font } else { font }) as usize, 1);
    };

    let add_check = |id: i32, text: &str, y_px: i32, checked: bool| {
        let h = CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            s(24),
            s(y_px),
            s(384),
            s(24),
            dlg,
            id as usize as _,
            instance,
            null(),
        );
        SendMessageW(h, WM_SETFONT, font as usize, 1);
        SendMessageW(h, BM_SETCHECK, if checked { 1 } else { 0 }, 0);
    };

    add_label(
        crate::i18n::tr(
            "Host Security & Audio (Applied Immediately)",
            "호스트 보안 및 오디오 (실시간 즉시 적용)",
        ),
        16,
        true,
    );
    add_check(
        DLG_CHK_PRIVACY,
        crate::i18n::tr(
            "Black out host screen during remote session (Dismiss: Ctrl+Alt+Shift+P)",
            "원격 중 호스트 화면 검게 가리기 (긴급 해제: Ctrl+Alt+Shift+P)",
        ),
        40,
        state.privacy,
    );
    add_check(
        DLG_CHK_LOCK,
        crate::i18n::tr(
            "Auto-lock host PC on disconnect (Win+L / macOS Lock)",
            "원격 종료 시 호스트 PC 자동 잠금 (Win+L / macOS 잠금)",
        ),
        68,
        state.lock,
    );
    add_check(
        DLG_CHK_AUDIO,
        crate::i18n::tr(
            "Remote audio streaming (48 kHz stereo · Shortcut: Ctrl+Shift+A)",
            "원격 오디오 스트리밍 (48kHz 스테레오 · 단축키: Ctrl+Shift+A)",
        ),
        96,
        state.audio,
    );

    add_label(
        crate::i18n::tr("Viewer Display & Performance", "뷰어 표시 및 성능"),
        136,
        true,
    );
    add_check(
        DLG_CHK_TOOLBAR,
        crate::i18n::tr(
            "Show top toolbar (Shortcut: F10 or Ctrl+Shift+B)",
            "상단 메뉴 바 표시 (단축키: F10 또는 Ctrl+Shift+B)",
        ),
        160,
        state.toolbar,
    );
    add_check(
        DLG_CHK_HUD,
        crate::i18n::tr(
            "Show live performance/latency HUD (Shortcut: Ctrl+Shift+O)",
            "실시간 성능·지연 HUD 표시 (단축키: Ctrl+Shift+O)",
        ),
        188,
        state.hud,
    );
    add_check(
        DLG_CHK_TEARING,
        crate::i18n::tr(
            "Allow immediate presentation (Allow Tearing · applies on reconnect)",
            "즉시 프레젠테이션 허용 (Allow Tearing · 재연결 시 적용)",
        ),
        216,
        state.tearing,
    );

    let save_btn = CreateWindowExW(
        0,
        wide("BUTTON").as_ptr(),
        wide(crate::i18n::tr("Apply & Save", "적용 및 저장")).as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
        s(214),
        s(264),
        s(106),
        s(32),
        dlg,
        DLG_BTN_SAVE as usize as _,
        instance,
        null(),
    );
    SendMessageW(save_btn, WM_SETFONT, bold_font as usize, 1);

    let cancel_btn = CreateWindowExW(
        0,
        wide("BUTTON").as_ptr(),
        wide(crate::i18n::tr("Cancel", "취소")).as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
        s(328),
        s(264),
        s(82),
        s(32),
        dlg,
        DLG_BTN_CANCEL as usize as _,
        instance,
        null(),
    );
    SendMessageW(cancel_btn, WM_SETFONT, font as usize, 1);

    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
    SetFocus(save_btn);

    let mut msg = MSG::default();
    let mut quit_code: Option<i32> = None;
    while !state.done {
        let gm = GetMessageW(&mut msg, null_mut(), 0, 0);
        if gm == 0 {
            quit_code = Some(msg.wParam as i32);
            break;
        }
        if gm < 0 {
            break;
        }
        if msg.message == WM_KEYDOWN && msg.wParam as u16 == VK_ESCAPE {
            SendMessageW(dlg, WM_CLOSE, 0, 0);
            continue;
        }
        if msg.message == WM_KEYDOWN && msg.wParam as u16 == VK_RETURN {
            let cmd = if GetFocus() == cancel_btn {
                DLG_BTN_CANCEL
            } else {
                DLG_BTN_SAVE
            };
            SendMessageW(dlg, WM_COMMAND, cmd as usize, 0);
            continue;
        }
        if IsDialogMessageW(dlg, &msg) == 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Ensure owner & modeless file window are enabled BEFORE destroying modal,
    // and destroy modal BEFORE freeing fonts / stack state!
    if !ft_hwnd.is_null() && IsWindow(ft_hwnd) != 0 {
        EnableWindow(ft_hwnd, 1);
    }
    if IsWindow(owner) != 0 {
        EnableWindow(owner, 1);
    }
    if IsWindow(dlg) != 0 {
        DestroyWindow(dlg);
    }
    DeleteObject(font as _);
    DeleteObject(bold_font as _);

    if let Some(code) = quit_code {
        PostQuitMessage(code);
        return;
    }
    if IsWindow(owner) != 0 {
        SetForegroundWindow(owner);
        SetFocus(owner);
    }

    if state.saved && IsWindow(owner) != 0 {
        shared.privacy_curtain.store(state.privacy, Ordering::Relaxed);
        shared.lock_on_disconnect.store(state.lock, Ordering::Relaxed);
        shared.audio_enabled.store(state.audio, Ordering::Release);
        shared.allow_tearing.store(state.tearing, Ordering::Relaxed);
        shared.send_host_policy();

        if shared.toolbar_visible.load(Ordering::Relaxed) != state.toolbar {
            toggle_toolbar(owner, shared);
        }
        shared.hud_visible.store(state.hud, Ordering::Relaxed);
        reposition_hud(owner, shared);
        refresh_bar(shared);

        // Persist ONLY file-backed preferences (never serialize COMPUTER_MIRROR_* env secrets to disk).
        let mut cfg = AppConfig::load_file_only(shared.cfg_path.as_deref());
        cfg.privacy_curtain = state.privacy;
        cfg.lock_on_disconnect = state.lock;
        cfg.audio_enabled = state.audio;
        cfg.show_toolbar = state.toolbar;
        cfg.show_hud = state.hud;
        cfg.allow_tearing = state.tearing;
        let _ = cfg.save(shared.cfg_path.as_deref());
    }
}

fn create_viewer_windows(
    shared: &Arc<ViewerShared>,
) -> io::Result<(HWND, HWND, HWND, HWND, HWND)> {
    unsafe {
        let instance = GetModuleHandleW(null());
        let main_class = wide("ComputerMirrorV2Viewer");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            hInstance: instance,
            hIcon: LoadIconW(instance, 1usize as _),
            lpszClassName: main_class.as_ptr(),
            lpfnWndProc: Some(viewer_wndproc),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: GetStockObject(BLACK_BRUSH) as _,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let bar_class = wide("ComputerMirrorV2TopBar");
        let bwc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            hInstance: instance,
            lpszClassName: bar_class.as_ptr(),
            lpfnWndProc: Some(bar_wndproc),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..Default::default()
        };
        RegisterClassW(&bwc);

        let video_class = wide("ComputerMirrorV2VideoPane");
        let vwc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            hInstance: instance,
            lpszClassName: video_class.as_ptr(),
            lpfnWndProc: Some(video_wndproc),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: GetStockObject(BLACK_BRUSH) as _,
            ..Default::default()
        };
        RegisterClassW(&vwc);

        let w = shared.win_w.load(Ordering::Relaxed) as i32;
        let h = shared.win_h.load(Ordering::Relaxed) as i32;
        let sx = GetSystemMetrics(SM_CXSCREEN);
        let sy = GetSystemMetrics(SM_CYSCREEN);
        let x = ((sx - w) / 2).max(0);
        let y = ((sy - h) / 2).max(0);
        let title = wide(&if crate::i18n::is_korean() {
            format!(
                "Computer Mirror v2 · {}   |   조작 중   ·   {}F9 적정맞춤 · F10 상단바 · F11 전체화면",
                shared.current_host_name(),
                if shared.has_multiple_targets() {
                    "Ctrl+Alt+` 호스트전환 · "
                } else {
                    ""
                }
            )
        } else {
            format!(
                "Computer Mirror v2 · {}   |   Control   ·   {}F9 Smart Fit · F10 Toolbar · F11 Fullscreen",
                shared.current_host_name(),
                if shared.has_multiple_targets() {
                    "Ctrl+Alt+` Switch Host · "
                } else {
                    ""
                }
            )
        });
        let hwnd = CreateWindowExW(
            0,
            main_class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | WS_VISIBLE,
            x,
            y,
            w,
            h,
            null_mut(),
            null_mut(),
            instance,
            Arc::as_ptr(shared) as *const _,
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }

        let mut cr = RECT::default();
        GetClientRect(hwnd, &mut cr);
        let cw = (cr.right - cr.left).max(1);
        let ch = (cr.bottom - cr.top).max(1);
        let bar_h = active_bar_height(hwnd, shared).min(ch.saturating_sub(1));

        // Non-occluding sleek top bar child window (sits ABOVE the video viewport, never over it).
        let bar_hwnd = CreateWindowExW(
            0,
            bar_class.as_ptr(),
            wide("TopBar").as_ptr(),
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            cw,
            bar_h,
            hwnd,
            null_mut(),
            instance,
            Arc::as_ptr(shared) as *const _,
        );

        // Dedicated video viewport child window owning the D3D11 Flip-Discard SwapChain.
        let video_hwnd = CreateWindowExW(
            0,
            video_class.as_ptr(),
            wide("VideoPane").as_ptr(),
            WS_CHILD | WS_VISIBLE,
            0,
            bar_h,
            cw,
            (ch - bar_h).max(1),
            hwnd,
            null_mut(),
            instance,
            Arc::as_ptr(shared) as *const _,
        );
        if video_hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }

        // Translucent click-through HUD overlay window (0 impact on D3D11 SwapChain presentation!).
        let hud_class = wide("ComputerMirrorV2Hud");
        let hwc = WNDCLASSW {
            hInstance: instance,
            lpszClassName: hud_class.as_ptr(),
            lpfnWndProc: Some(hud_wndproc),
            ..Default::default()
        };
        RegisterClassW(&hwc);
        let hud_hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            hud_class.as_ptr(),
            wide("HUD").as_ptr(),
            WS_POPUP,
            x + 10,
            y + bar_h + 10,
            920,
            46,
            hwnd,
            null_mut(),
            instance,
            Arc::as_ptr(shared) as *const _,
        );
        if !hud_hwnd.is_null() {
            SetLayeredWindowAttributes(hud_hwnd, 0, 215, LWA_ALPHA);
            if shared.hud_visible.load(Ordering::Relaxed) {
                ShowWindow(hud_hwnd, SW_SHOWNOACTIVATE);
            }
        }

        // Owned floating top bar shown when the cursor touches the top-left corner in fullscreen.
        let fs_bar_hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            bar_class.as_ptr(),
            wide("FullscreenTopBar").as_ptr(),
            WS_POPUP,
            x,
            y,
            cw,
            toolbar_height_px(hwnd),
            hwnd,
            null_mut(),
            instance,
            Arc::as_ptr(shared) as *const _,
        );

        // Detach local Windows IME from viewer HWNDs so Korean IME/TSF on the local PC never
        // intercepts Shift, Hangul, or shortcuts meant for the remote host.
        let _ = ImmAssociateContext(hwnd, null_mut());
        let _ = ImmAssociateContext(video_hwnd, null_mut());
        // Receive lock/unlock notifications (`WM_WTSSESSION_CHANGE`) even while unfocused so
        // `WH_KEYBOARD_LL` refreshes immediately after Windows session unlock / Modern Standby!
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);

        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        // Enable direct Explorer Drag & Drop onto the viewer window and video viewport!
        enable_drag_drop(hwnd);
        enable_drag_drop(bar_hwnd);
        if !fs_bar_hwnd.is_null() {
            enable_drag_drop(fs_bar_hwnd);
        }
        enable_drag_drop(video_hwnd);
        Ok((hwnd, bar_hwnd, fs_bar_hwnd, video_hwnd, hud_hwnd))
    }
}

unsafe extern "system" fn bar_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = &*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return 0;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ViewerShared;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let shared = &*ptr;

    match msg {
        WM_ERASEBKGND => 1,
        // Never steal keyboard focus from the main viewer window when clicking toolbar buttons!
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        WM_SETCURSOR => {
            let hover = shared.bar_hover_id.load(Ordering::Relaxed);
            let id = if hover != 0 { IDC_HAND } else { IDC_ARROW };
            let hcur = LoadCursorW(null_mut(), id);
            if !hcur.is_null() {
                SetCursor(hcur);
            }
            1
        }
        WM_MOUSEMOVE => {
            let cx = (lp & 0xFFFF) as i16 as i32;
            let cy = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let mut cr = RECT::default();
            GetClientRect(hwnd, &mut cr);
            let main_hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
            let dpi = if !main_hwnd.is_null() { window_dpi(main_hwnd) } else { 96 };
            let btns = compute_bar_buttons(cr.right - cr.left, cr.bottom - cr.top, dpi, shared);
            let hit = btns
                .iter()
                .find(|b| cx >= b.rect.left && cx < b.rect.right && cy >= b.rect.top && cy < b.rect.bottom)
                .map(|b| b.id)
                .unwrap_or(0);
            if shared.bar_hover_id.swap(hit, Ordering::Relaxed) != hit {
                InvalidateRect(hwnd, null(), 0);
            }
            if shared.bar_tracking_hwnd.swap(hwnd as u64, Ordering::AcqRel) != hwnd as u64 {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
            }
            0
        }
        WM_MOUSELEAVE => {
            let was_active = shared
                .bar_tracking_hwnd
                .compare_exchange(hwnd as u64, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok();
            if was_active && shared.bar_hover_id.swap(0, Ordering::Relaxed) != 0 {
                InvalidateRect(hwnd, null(), 0);
            }
            let fs_bar = shared.fs_bar_hwnd_raw.load(Ordering::Relaxed) as HWND;
            if hwnd == fs_bar
                && shared.is_fullscreen.load(Ordering::Relaxed)
                && !shared.bar_popup_open.load(Ordering::Relaxed)
            {
                let main_hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
                if !main_hwnd.is_null() {
                    let mut pt = POINT::default();
                    let mut br = RECT::default();
                    if GetCursorPos(&mut pt) != 0 && GetWindowRect(hwnd, &mut br) != 0 {
                        let dpi = window_dpi(main_hwnd);
                        let margin = ((12 * dpi) + 48) / 96;
                        if pt.y > br.bottom + margin
                            || pt.x < br.left
                            || pt.x > br.right
                            || pt.y < br.top
                        {
                            set_fullscreen_bar_revealed(main_hwnd, shared, false);
                        }
                    }
                }
            }
            0
        }
        WM_DROPFILES => {
            let paths = extract_dropped_paths(wp as HDROP);
            if !paths.is_empty() {
                shared.file_ui.enqueue_upload(paths, true);
            }
            0
        }
        WM_LBUTTONUP => {
            let cx = (lp & 0xFFFF) as i16 as i32;
            let cy = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let mut cr = RECT::default();
            GetClientRect(hwnd, &mut cr);
            let main_hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
            if main_hwnd.is_null() {
                return 0;
            }
            let dpi = window_dpi(main_hwnd);
            let btns = compute_bar_buttons(cr.right - cr.left, cr.bottom - cr.top, dpi, shared);
            if let Some(btn) = btns
                .iter()
                .find(|b| cx >= b.rect.left && cx < b.rect.right && cy >= b.rect.top && cy < b.rect.bottom)
            {
                match btn.id {
                    BTN_HOST_SWITCH => {
                        show_host_switch_popup_menu(hwnd, main_hwnd, shared, btn.rect);
                        return 0;
                    }
                    BTN_SMART_FIT => {
                        apply_window_size_preset(main_hwnd, shared, WindowSizePreset::SmartFit);
                    }
                    BTN_SIZE_MENU => {
                        show_size_popup_menu(hwnd, main_hwnd, shared, btn.rect);
                        return 0;
                    }
                    BTN_TRIM_BARS => {
                        apply_window_size_preset(main_hwnd, shared, WindowSizePreset::TrimCurrent);
                    }
                    BTN_HUD => {
                        let next = !shared.hud_visible.load(Ordering::Relaxed);
                        shared.hud_visible.store(next, Ordering::Relaxed);
                        reposition_hud(main_hwnd, shared);
                        InvalidateRect(hwnd, null(), 0);
                    }
                    BTN_AI => {
                        set_fullscreen_bar_revealed(main_hwnd, shared, false);
                        shared.release_all_remote();
                        crate::dive_runtime::activate_embedded_dive(None, None, true);
                        return 0;
                    }
                    BTN_AUDIO => {
                        let next = !shared.audio_enabled.load(Ordering::Relaxed);
                        shared.audio_enabled.store(next, Ordering::Release);
                        shared.send_host_policy();
                        reposition_hud(main_hwnd, shared);
                        InvalidateRect(hwnd, null(), 0);
                    }
                    BTN_MONITOR => {
                        shared.cycle_monitor();
                    }
                    BTN_FULLSCREEN => {
                        toggle_fullscreen(main_hwnd, shared);
                    }
                    BTN_SETTINGS => {
                        set_fullscreen_bar_revealed(main_hwnd, shared, false);
                        show_settings_modal(main_hwnd, shared);
                    }
                    BTN_FILES => {
                        set_fullscreen_bar_revealed(main_hwnd, shared, false);
                        shared.release_all_remote();
                        shared.file_ui.open_or_focus_window(main_hwnd);
                        return 0;
                    }
                    BTN_CONTROL => {
                        let next = !shared.control_enabled.load(Ordering::Relaxed);
                        if !next {
                            shared.release_all_remote();
                        }
                        shared.control_enabled.store(next, Ordering::Relaxed);
                        PostMessageW(main_hwnd, WM_APP_TITLE, 0, 0);
                        PostMessageW(main_hwnd, WM_APP_HUD, 0, 0);
                        InvalidateRect(hwnd, null(), 0);
                    }
                    _ => {}
                }
                if IsWindow(main_hwnd) != 0 {
                    SetFocus(main_hwnd);
                }
            }
            0
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut cr = RECT::default();
            GetClientRect(hwnd, &mut cr);
            let w = (cr.right - cr.left).max(1);
            let h = (cr.bottom - cr.top).max(1);
            let main_hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
            let dpi = if !main_hwnd.is_null() { window_dpi(main_hwnd) } else { 96 };
            let s = |px: i32| ((px * dpi) + 48) / 96;

            // Off-screen double buffer for 0-flicker rendering.
            let mem_dc = CreateCompatibleDC(dc);
            let bmp = CreateCompatibleBitmap(dc, w, h);
            let old_bmp = SelectObject(mem_dc, bmp as _);

            // Background: sleek dark slate RGB(22, 27, 34) -> COLORREF 0x00221B16
            let bg_brush = CreateSolidBrush(0x0022_1B16);
            FillRect(mem_dc, &cr, bg_brush);
            DeleteObject(bg_brush as _);

            // Subtle 1px bottom hairline RGB(45, 53, 64)
            let line_pen = CreatePen(PS_SOLID as i32, 1, 0x0040_352D);
            let old_pen = SelectObject(mem_dc, line_pen as _);
            MoveToEx(mem_dc, 0, h - 1, null_mut());
            LineTo(mem_dc, w, h - 1);
            SelectObject(mem_dc, old_pen);
            DeleteObject(line_pen as _);

            let font = CreateFontW(
                -s(12),
                0,
                0,
                0,
                500,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                wide("Segoe UI").as_ptr(),
            );
            let old_font = SelectObject(mem_dc, font as _);
            SetBkMode(mem_dc, TRANSPARENT as i32);

            let hover = shared.bar_hover_id.load(Ordering::Relaxed);
            let btns = compute_bar_buttons(w, h, dpi, shared);
            let radius = s(6);

            for b in btns {
                let is_hover = hover == b.id;
                let (fill_col, border_col, text_col) = if b.primary {
                    if is_hover {
                        (0x008A_5728, 0x00B8_7A3D, 0x00FF_FFFF) // Rich steel-blue hover
                    } else {
                        (0x006E_441E, 0x0099_642F, 0x00F5_F8FC) // Primary accent pill
                    }
                } else if b.active {
                    if is_hover {
                        (0x0052_3C29, 0x007E_5E42, 0x00FF_FFFF)
                    } else {
                        (0x0042_3020, 0x006A_4E35, 0x00EA_F2FF)
                    }
                } else if is_hover {
                    (0x003D_3128, 0x0058_493C, 0x00FF_FFFF)
                } else {
                    (0x002E_251E, 0x0043_372E, 0x00DC_E3EB)
                };

                let br = CreateSolidBrush(fill_col);
                let pn = CreatePen(PS_SOLID as i32, 1, border_col);
                let ob = SelectObject(mem_dc, br as _);
                let op = SelectObject(mem_dc, pn as _);
                RoundRect(
                    mem_dc,
                    b.rect.left,
                    b.rect.top,
                    b.rect.right,
                    b.rect.bottom,
                    radius,
                    radius,
                );
                SelectObject(mem_dc, ob);
                SelectObject(mem_dc, op);
                DeleteObject(br as _);
                DeleteObject(pn as _);

                let mut tr = b.rect;
                if let Some(dot_col) = b.dot_color {
                    let dot_r = s(4).max(3);
                    let cy = (b.rect.top + b.rect.bottom) / 2;
                    let cx = b.rect.left + s(12);
                    let dbr = CreateSolidBrush(dot_col);
                    let dpn = CreatePen(PS_SOLID as i32, 1, dot_col);
                    let odb = SelectObject(mem_dc, dbr as _);
                    let odp = SelectObject(mem_dc, dpn as _);
                    Ellipse(mem_dc, cx - dot_r, cy - dot_r, cx + dot_r, cy + dot_r);
                    SelectObject(mem_dc, odb);
                    SelectObject(mem_dc, odp);
                    DeleteObject(dbr as _);
                    DeleteObject(dpn as _);
                    tr.left += s(14);
                }

                SetTextColor(mem_dc, text_col);
                let wlabel = wide(&b.label);
                DrawTextW(
                    mem_dc,
                    wlabel.as_ptr(),
                    -1,
                    &mut tr,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                );
            }

            SelectObject(mem_dc, old_font);
            DeleteObject(font as _);

            BitBlt(dc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
            SelectObject(mem_dc, old_bmp);
            DeleteObject(bmp as _);
            DeleteDC(mem_dc);

            EndPaint(hwnd, &mut ps);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn video_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = &*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return 0;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ViewerShared;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let shared = &*ptr;

    match msg {
        WM_ERASEBKGND => 1,
        WM_DROPFILES => {
            let paths = extract_dropped_paths(wp as HDROP);
            if !paths.is_empty() {
                shared.file_ui.enqueue_upload(paths, true);
            }
            0
        }
        WM_APP_CURSOR | WM_SETCURSOR => {
            if msg == WM_SETCURSOR && (lp & 0xFFFF) as u32 != HTCLIENT {
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            let shape = if shared.control_enabled.load(Ordering::Relaxed) {
                (shared.cursor_shape.load(Ordering::Relaxed) as usize).min(CURSOR_IDS.len() - 1)
            } else {
                0
            };
            let hcur = LoadCursorW(null_mut(), CURSOR_IDS[shape]);
            if !hcur.is_null() {
                SetCursor(hcur);
            }
            1
        }
        WM_MOUSEMOVE => {
            let cx = (lp & 0xFFFF) as i16 as i32;
            let cy = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let buttons = shared.mouse_buttons.load(Ordering::Relaxed);
            if shared.is_fullscreen.load(Ordering::Relaxed) {
                let main_hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
                if !main_hwnd.is_null() {
                    let dpi = window_dpi(main_hwnd);
                    let s = |px: i32| ((px * dpi) + 48) / 96;
                    if buttons == 0
                        && cx >= 0
                        && cy >= 0
                        && cx <= s(72)
                        && cy <= s(12)
                        && GetForegroundWindow() == main_hwnd
                    {
                        set_fullscreen_bar_revealed(main_hwnd, shared, true);
                    } else if shared.fs_bar_revealed.load(Ordering::Relaxed)
                        && !shared.bar_popup_open.load(Ordering::Relaxed)
                    {
                        let bar_h = toolbar_height_px(main_hwnd);
                        if cy > bar_h + s(12) {
                            set_fullscreen_bar_revealed(main_hwnd, shared, false);
                        }
                    }
                }
            }
            if shared.alt_pan_dragging.load(Ordering::Relaxed) {
                let mut last = shared.alt_pan_last.lock().unwrap();
                let dx = cx - last.0;
                let dy = cy - last.1;
                *last = (cx, cy);
                let vw = (shared.view.right.load(Ordering::Relaxed)
                    - shared.view.left.load(Ordering::Relaxed))
                .max(1);
                let vh = (shared.view.bottom.load(Ordering::Relaxed)
                    - shared.view.top.load(Ordering::Relaxed))
                .max(1);
                let px = shared.view.pan_x_milli.load(Ordering::Relaxed) - (dx * 1000 / vw);
                let py = shared.view.pan_y_milli.load(Ordering::Relaxed) - (dy * 1000 / vh);
                shared.view.pan_x_milli.store(px.clamp(-500, 500), Ordering::Relaxed);
                shared.view.pan_y_milli.store(py.clamp(-500, 500), Ordering::Relaxed);
                return 0;
            }
            if let Some((nx, ny)) = shared.map_client_to_norm(cx, cy, buttons != 0) {
                shared.send_mouse_packet(MousePacket {
                    seq: 0,
                    x_norm: nx,
                    y_norm: ny,
                    dx: 0,
                    dy: 0,
                    buttons,
                    wheel_v: 0,
                    wheel_h: 0,
                    flags: MOUSE_FLAG_ABS,
                });
            }
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let main_hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
            let cx = (lp & 0xFFFF) as i16 as i32;
            let cy = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let (bit, is_down) = match msg {
                WM_LBUTTONDOWN => (1u8, true),
                WM_LBUTTONUP => (1u8, false),
                WM_RBUTTONDOWN => (2u8, true),
                WM_RBUTTONUP => (2u8, false),
                WM_MBUTTONDOWN => (4u8, true),
                WM_MBUTTONUP => (4u8, false),
                WM_XBUTTONDOWN => (if ((wp >> 16) & 0xFFFF) == 1 { 8 } else { 16 }, true),
                _ => (if ((wp >> 16) & 0xFFFF) == 1 { 8 } else { 16 }, false),
            };
            if is_down && !main_hwnd.is_null() {
                if IsWindow(main_hwnd) != 0 {
                    SetFocus(main_hwnd);
                }
                if shared.is_fullscreen.load(Ordering::Relaxed)
                    && !shared.bar_popup_open.load(Ordering::Relaxed)
                {
                    set_fullscreen_bar_revealed(main_hwnd, shared, false);
                }
                sync_held_modifiers_to_remote(shared, None);
            }
            // Alt + Left-Drag pans smoothly when zoomed in!
            let alt_down = is_mod_pair_down(shared, VK_LMENU, VK_RMENU);
            if bit == 1 && is_down && alt_down && shared.view.zoom_pct.load(Ordering::Relaxed) > 100
            {
                shared.alt_pan_dragging.store(true, Ordering::Relaxed);
                *shared.alt_pan_last.lock().unwrap() = (cx, cy);
                SetCapture(hwnd);
                return 0;
            }
            if bit == 1 && !is_down && shared.alt_pan_dragging.swap(false, Ordering::Relaxed) {
                ReleaseCapture();
                return 0;
            }
            let prev = shared.mouse_buttons.load(Ordering::Relaxed);
            let Some((nx, ny)) = shared.map_client_to_norm(cx, cy, !is_down || prev != 0) else {
                return 0;
            };
            if is_down {
                SetCapture(hwnd);
            }
            let next = if is_down { prev | bit } else { prev & !bit };
            if next == 0 {
                ReleaseCapture();
            }
            shared.mouse_buttons.store(next, Ordering::Relaxed);
            shared.send_mouse_packet(MousePacket {
                seq: 0,
                x_norm: nx,
                y_norm: ny,
                dx: 0,
                dy: 0,
                buttons: next,
                wheel_v: 0,
                wheel_h: 0,
                flags: MOUSE_FLAG_ABS | MOUSE_FLAG_EDGE,
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn hud_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = &*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return 0;
    }
    if msg == WM_PAINT {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ViewerShared;
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let bg = CreateSolidBrush(0x001E_1915); // Deep dark slate RGB(21,25,30)
        FillRect(dc, &ps.rcPaint, bg);
        DeleteObject(bg as _);
        if !ptr.is_null() {
            let shared = &*ptr;
            let text = shared.hud_text();
            let font = CreateFontW(
                -13,
                0,
                0,
                0,
                500,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                wide("Consolas").as_ptr(),
            );
            let old = SelectObject(dc, font as _);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, 0x00F2_F5F8);
            let mut r = ps.rcPaint;
            r.left += 10;
            r.top += 6;
            r.right -= 8;
            let wtext = wide(&text);
            DrawTextW(dc, wtext.as_ptr(), -1, &mut r, DT_LEFT | DT_NOPREFIX);
            SelectObject(dc, old);
            DeleteObject(font as _);
        }
        EndPaint(hwnd, &mut ps);
        return 0;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

unsafe extern "system" fn viewer_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = &*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return 0;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ViewerShared;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let shared = &*ptr;

    match msg {
        WM_SIZE => {
            layout_viewer_children(hwnd, shared);
            0
        }
        WM_DPICHANGED => {
            let suggested = lp as *const RECT;
            if !suggested.is_null() {
                let r = &*suggested;
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            layout_viewer_children(hwnd, shared);
            0
        }
        WM_MOVE => {
            reposition_fullscreen_bar(hwnd, shared);
            reposition_hud(hwnd, shared);
            0
        }
        WM_APP_HUD => {
            reposition_hud(hwnd, shared);
            refresh_bar(shared);
            0
        }
        WM_APP_BAR_REFRESH => {
            refresh_bar(shared);
            0
        }
        WM_APP_AUTO_FIT => {
            if !shared.is_fullscreen.load(Ordering::Relaxed) && IsZoomed(hwnd) == 0 {
                apply_window_size_preset(hwnd, shared, WindowSizePreset::SmartFit);
            }
            0
        }
        WM_APP_TITLE => {
            let mode = if shared.control_enabled.load(Ordering::Relaxed) {
                crate::i18n::tr("Control · Clipboard Sync", "조작 중 · 클립보드 공유")
            } else {
                crate::i18n::tr("View-Only", "보기 전용")
            };
            let title = wide(&if crate::i18n::is_korean() {
                format!(
                    "Computer Mirror v2 · {}   |   {}   ·   {}F9 적정맞춤 · F10 상단바 · F11 전체화면",
                    shared.current_host_name(),
                    mode,
                    if shared.has_multiple_targets() {
                        "Ctrl+Alt+` 호스트전환 · "
                    } else {
                        ""
                    }
                )
            } else {
                format!(
                    "Computer Mirror v2 · {}   |   {}   ·   {}F9 Smart Fit · F10 Toolbar · F11 Fullscreen",
                    shared.current_host_name(),
                    mode,
                    if shared.has_multiple_targets() {
                        "Ctrl+Alt+` Switch Host · "
                    } else {
                        ""
                    }
                )
            });
            SetWindowTextW(hwnd, title.as_ptr());
            refresh_bar(shared);
            0
        }
        WM_APP_CURSOR => {
            let v = shared.video_hwnd_raw.load(Ordering::Relaxed) as HWND;
            if !v.is_null() {
                PostMessageW(v, WM_APP_CURSOR, 0, 0);
            }
            1
        }
        WM_APP_LOCAL_ACTION => {
            if let Some(action) = LocalViewerAction::from_wparam(wp) {
                let is_repeat = lp != 0;
                execute_local_viewer_action(hwnd, shared, action, is_repeat);
            }
            0
        }
        WM_APP_ARM_TIMERS => {
            let mask = shared.pending_timer_arm.swap(0, Ordering::AcqRel);
            if (mask & ARM_TIMER_SHIFT_SYNC) != 0 {
                SetTimer(hwnd, TIMER_SHIFT_SYNC, 40, None);
            }
            if (mask & ARM_TIMER_HOOK_WATCHDOG) != 0 {
                SetTimer(hwnd, TIMER_HOOK_WATCHDOG, 80, None);
            }
            0
        }
        WM_POWERBROADCAST => {
            let evt = wp as u32;
            if evt == PBT_APMSUSPEND
                || evt == PBT_APMRESUMESUSPEND
                || evt == PBT_APMRESUMEAUTOMATIC
            {
                shared.reset_ll_hook_key_state(true);
                if evt == PBT_APMRESUMESUSPEND || evt == PBT_APMRESUMEAUTOMATIC {
                    shared.request_ll_rehook(true);
                }
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_WTSSESSION_CHANGE => {
            let state_code = wp as u32;
            if state_code == WTS_SESSION_LOCK {
                shared.reset_ll_hook_key_state(true);
            } else if state_code == WTS_SESSION_UNLOCK {
                shared.reset_ll_hook_key_state(true);
                // Clear rate-limit cooldown so an unlock arriving <200ms after `PBT_APMRESUME*`
                // (which may have fired while `Winlogon` desktop was still active) always rehooks!
                shared.ll_last_rehook_ms.store(0, Ordering::Release);
                shared.request_ll_rehook(true);
            }
            0
        }
        WM_DISPLAYCHANGE => {
            shared.request_ll_rehook(false);
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_DROPFILES => {
            let paths = extract_dropped_paths(wp as HDROP);
            if !paths.is_empty() {
                shared.file_ui.enqueue_upload(paths, true);
            }
            0
        }
        WM_KILLFOCUS => {
            if !shared.bar_popup_open.load(Ordering::Relaxed) {
                set_fullscreen_bar_revealed(hwnd, shared, false);
            }
            KillTimer(hwnd, TIMER_SHIFT_SYNC);
            shared.release_all_remote();
            0
        }
        WM_TIMER => {
            if wp == TIMER_SHIFT_SYNC {
                sync_shift_modifiers(shared, true);
                if !shared.remote_lshift_down.load(Ordering::Relaxed)
                    && !shared.remote_rshift_down.load(Ordering::Relaxed)
                {
                    KillTimer(hwnd, TIMER_SHIFT_SYNC);
                }
            } else if wp == TIMER_HOOK_WATCHDOG {
                let mut pt = POINT::default();
                let desktop_accessible = GetCursorPos(&mut pt) != 0;
                if !desktop_accessible
                    || !shared.running.load(Ordering::Relaxed)
                    || is_foreground_uipi_blocked()
                {
                    // Secure desktop transition (Win+L / UAC) or elevated foreground window
                    // (High/System-IL UIPI blocks Medium-IL WH_KEYBOARD_LL KeyUps): reset all
                    // tracked hook masks and release remote keys immediately!
                    vk_bit_clear_all(&shared.ll_phys_down);
                    vk_bit_clear_all(&shared.ll_swallowed_down);
                    vk_bit_clear_all(&shared.ll_local_down);
                    shared.ll_altgr_fake_lctrl.store(false, Ordering::Relaxed);
                    shared.release_all_remote();
                    KillTimer(hwnd, TIMER_HOOK_WATCHDOG);
                } else {
                    reconcile_unswallowed_modifiers(shared, None);
                    if !vk_bit_any(&shared.ll_swallowed_down) && !vk_bit_any(&shared.ll_remote_down)
                    {
                        KillTimer(hwnd, TIMER_HOOK_WATCHDOG);
                    }
                }
            }
            0
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            if is_cursor_over_remote_screen(shared) {
                sync_held_modifiers_to_remote(shared, None);
            }
            let delta = ((wp >> 16) & 0xFFFF) as i16;
            let mut pt = POINT {
                x: (lp & 0xFFFF) as i16 as i32,
                y: ((lp >> 16) & 0xFFFF) as i16 as i32,
            };
            let target = {
                let v = shared.video_hwnd_raw.load(Ordering::Relaxed) as HWND;
                if !v.is_null() { v } else { hwnd }
            };
            ScreenToClient(target, &mut pt);
            let buttons = shared.mouse_buttons.load(Ordering::Relaxed);
            if let Some((nx, ny)) = shared.map_client_to_norm(pt.x, pt.y, true) {
                let (wv, wh) = if msg == WM_MOUSEWHEEL {
                    (delta, 0)
                } else {
                    (0, delta)
                };
                shared.send_mouse_packet(MousePacket {
                    seq: 0,
                    x_norm: nx,
                    y_norm: ny,
                    dx: 0,
                    dy: 0,
                    buttons,
                    wheel_v: wv,
                    wheel_h: wh,
                    flags: MOUSE_FLAG_ABS | MOUSE_FLAG_EDGE,
                });
            }
            0
        }
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            if (GetMessageExtraInfo() as usize) == CM_SYNTHETIC_EXTRA_INFO {
                return 0;
            }
            let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_repeat = is_down && (((lp >> 30) & 1) != 0);
            let mut raw_vk = (wp & 0xFFFF) as u16;
            let raw_scan = ((lp >> 16) & 0xFF) as u16;
            let raw_ext = ((lp >> 24) & 1) != 0;
            if raw_vk == VK_PROCESSKEY {
                let real_vk = ImmGetVirtualKey(hwnd) as u16;
                if real_vk != 0 && real_vk != VK_PROCESSKEY {
                    raw_vk = real_vk;
                }
            }
            let raw_hook_active = shared.ll_hook_active.load(Ordering::Acquire);
            let msg_time = GetMessageTime() as u32;
            let pass_scan_lo = if raw_vk == VK_PACKET {
                0u8
            } else {
                (raw_scan & 0xFF) as u8
            };
            let hook_active = if raw_hook_active {
                let alive = consume_ll_passthrough_proof(
                    true,
                    msg_time,
                    pass_scan_lo,
                    is_down,
                    &shared.ll_passthrough_ring,
                    shared.ll_passthrough_idx.load(Ordering::Acquire),
                    shared.now_epoch_ms(),
                    shared.ll_last_passthrough_ms.load(Ordering::Acquire),
                );
                if !alive {
                    // Windows silently evicted `WH_KEYBOARD_LL` (e.g., `LowLevelHooksTimeout`,
                    // Modern Standby sleep/wake, or third-party hook block): clear stale hook
                    // bitmaps, trigger rate-limited background re-hooking, and fall straight
                    // through so EVEN THIS VERY FIRST KEYSTROKE is forwarded with zero loss!
                    shared.handle_ll_hook_eviction();
                }
                alive
            } else {
                shared.request_ll_rehook(false);
                false
            };
            if hook_active && is_down {
                reconcile_unswallowed_modifiers(shared, None);
            }
            let lctrl_down = is_vk_down_ui(shared, VK_LCONTROL);
            let e038_is_hangul = raw_ext
                && raw_scan == 0x38
                && system_maps_e038_to_hangul(lctrl_down, hook_active);
            let (vk, scancode, extended) =
                normalize_win32_key(raw_vk, raw_scan, raw_ext, e038_is_hangul);
            let ctrl = is_mod_pair_down(shared, VK_LCONTROL, VK_RCONTROL);
            let shift = is_mod_pair_down(shared, VK_LSHIFT, VK_RSHIFT);
            let alt = is_mod_pair_down(shared, VK_LMENU, VK_RMENU);
            let is_altgr = hook_active
                && shared.ll_altgr_fake_lctrl.load(Ordering::Relaxed)
                && is_vk_down_ui(shared, VK_RMENU)
                && !is_vk_down_ui(shared, VK_LMENU)
                && !is_vk_down_ui(shared, VK_RCONTROL);

            // Suppress orphan KeyUp for ANY key consumed locally via `viewer_wndproc`.
            if !is_down && (vk as usize) < 256 {
                let mut sup = shared.suppressed_keyups.lock().unwrap();
                if sup[vk as usize] {
                    sup[vk as usize] = false;
                    return 0;
                }
            }

            let over_remote = is_cursor_over_remote_screen(shared);
            if is_down {
                if let Some(action) = match_local_viewer_hotkey(
                    vk,
                    scancode,
                    extended,
                    ctrl,
                    alt,
                    shift,
                    is_altgr,
                    shared.has_multiple_targets(),
                    over_remote,
                ) {
                    if (vk as usize) < 256 {
                        shared.suppressed_keyups.lock().unwrap()[vk as usize] = true;
                    }
                    execute_local_viewer_action(hwnd, shared, action, is_repeat);
                    return 0;
                }
            }

            // When `WH_KEYBOARD_LL` is proven alive on this event, `ll_keyboard_proc` is the single
            // owner of remote key forwarding (preventing synthetic loopback feedback, duplicate
            // cross-border KeyUps, and orphan KeyUps, while keeping non-remote keys strictly local!).
            if hook_active {
                return 0;
            }
            if !shared.control_enabled.load(Ordering::Relaxed)
                || shared.settings_open.load(Ordering::Relaxed)
                || shared.bar_popup_open.load(Ordering::Relaxed)
            {
                return 0;
            }
            if is_down && (vk as usize) < 256 {
                shared.suppressed_keyups.lock().unwrap()[vk as usize] = false;
            }
            // Record that this fallback key press/release already traversed local Windows so if
            // `WM_APP_REHOOK` reinstalls `WH_KEYBOARD_LL` mid-hold and an auto-repeat sets
            // `ll_swallowed_down`, the subsequent `KeyUp` still passes through `CallNextHookEx`
            // to release local Windows (`GetAsyncKeyState`) cleanly!
            vk_bit_set(&shared.ll_phys_down, vk, is_down);
            vk_bit_set(&shared.ll_local_down, vk, is_down);

            forward_normalized_remote_key(shared, vk, scancode, extended, is_down, is_repeat);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            shared.running.store(false, Ordering::Release);
            let _ = WTSUnRegisterSessionNotification(hwnd);
            KillTimer(hwnd, TIMER_SHIFT_SYNC);
            KillTimer(hwnd, TIMER_HOOK_WATCHDOG);
            shared.file_ui.close_window();
            let fs_bar = shared.fs_bar_hwnd_raw.swap(0, Ordering::AcqRel) as HWND;
            if !fs_bar.is_null() && IsWindow(fs_bar) != 0 {
                DestroyWindow(fs_bar);
            }
            let hud = shared.hud_hwnd_raw.swap(0, Ordering::AcqRel) as HWND;
            if !hud.is_null() && IsWindow(hud) != 0 {
                DestroyWindow(hud);
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

const MODIFIER_KEYS: [(u16, u16, bool); 8] = [
    (VK_LSHIFT, 0x2A, false),
    (VK_RSHIFT, 0x36, false),
    (VK_LCONTROL, 0x1D, false),
    (VK_RCONTROL, 0x1D, true),
    (VK_LMENU, 0x38, false),
    (VK_RMENU, 0x38, true),
    (VK_LWIN, 0x5B, true),
    (VK_RWIN, 0x5C, true),
];

fn vk_bit_get(map: &[AtomicU64; 4], vk: u16) -> bool {
    let idx = (vk as usize) & 0xFF;
    (map[idx >> 6].load(Ordering::Relaxed) & (1u64 << (idx & 63))) != 0
}

fn vk_bit_set(map: &[AtomicU64; 4], vk: u16, val: bool) -> bool {
    let idx = (vk as usize) & 0xFF;
    let mask = 1u64 << (idx & 63);
    let prev = if val {
        map[idx >> 6].fetch_or(mask, Ordering::Relaxed)
    } else {
        map[idx >> 6].fetch_and(!mask, Ordering::Relaxed)
    };
    (prev & mask) != 0
}

fn vk_bit_clear_all(map: &[AtomicU64; 4]) {
    for word in map {
        word.store(0, Ordering::Relaxed);
    }
}

fn vk_bit_any(map: &[AtomicU64; 4]) -> bool {
    map.iter().any(|w| w.load(Ordering::Relaxed) != 0)
}

fn pack_ll_passthrough_token(kb_time: u32, raw_scan_lo: u8, is_down: bool) -> u64 {
    (1u64 << 63)
        | (u64::from(is_down) << 40)
        | (u64::from(raw_scan_lo) << 32)
        | u64::from(kb_time)
}

/// Atomically verifies and consumes the oldest matching `CallNextHookEx` pass-through token
/// recorded by `ll_keyboard_proc`. Handles multi-key FIFO bursts (up to 64 queued events) and
/// slow Thread 0 queue drains (up to 10s) without false evictions, while detecting genuine silent
/// kernel `WH_KEYBOARD_LL` eviction in 0ms (even within the exact same 15.6ms `GetTickCount` tick).
#[allow(clippy::too_many_arguments)]
fn consume_ll_passthrough_proof(
    hook_active: bool,
    msg_time: u32,
    raw_scan_lo: u8,
    is_down: bool,
    ring: &[AtomicU64; LL_PASSTHROUGH_RING_LEN],
    write_idx: u32,
    now_epoch_ms: u64,
    last_passthrough_ms: u64,
) -> bool {
    if !hook_active || last_passthrough_ms == 0 {
        return false;
    }
    if now_epoch_ms.saturating_sub(last_passthrough_ms) > 10_000 {
        return false;
    }
    let head = write_idx as usize;
    for offset in 0..LL_PASSTHROUGH_RING_LEN {
        let slot = &ring[(head.wrapping_add(offset)) & (LL_PASSTHROUGH_RING_LEN - 1)];
        let entry = slot.load(Ordering::Acquire);
        if (entry & (1u64 << 63)) == 0 {
            continue;
        }
        let slot_time = (entry & 0xFFFF_FFFF) as u32;
        let slot_scan = ((entry >> 32) & 0xFF) as u8;
        let slot_down = ((entry >> 40) & 1) != 0;
        let scan_ok = slot_scan == raw_scan_lo || raw_scan_lo == 0 || slot_scan == 0;
        let time_ok =
            msg_time.wrapping_sub(slot_time) <= 50 || slot_time.wrapping_sub(msg_time) <= 16;
        if slot_down == is_down && scan_ok && time_ok {
            let _ = slot.compare_exchange(entry, 0, Ordering::AcqRel, Ordering::Relaxed);
            return true;
        }
    }
    false
}

fn is_vk_down_ui(shared: &ViewerShared, vk: u16) -> bool {
    if shared.ll_hook_active.load(Ordering::Relaxed) {
        if vk_bit_get(&shared.ll_swallowed_down, vk) {
            return vk_bit_get(&shared.ll_phys_down, vk);
        }
        // Use live `GetAsyncKeyState` (never thread-queue `GetKeyState`, which freezes while
        // `main_hwnd` is unfocused and would otherwise report stale modifiers on hover!).
        vk_bit_get(&shared.ll_phys_down, vk) || (unsafe { GetAsyncKeyState(vk as i32) } < 0)
    } else {
        unsafe { GetKeyState(vk as i32) < 0 || GetAsyncKeyState(vk as i32) < 0 }
    }
}

unsafe fn reconcile_unswallowed_modifiers(shared: &ViewerShared, skip_vk: Option<u16>) {
    for &(mod_vk, mod_scan, mod_ext) in &MODIFIER_KEYS {
        if skip_vk == Some(mod_vk) {
            continue;
        }
        if vk_bit_get(&shared.ll_phys_down, mod_vk)
            && !vk_bit_get(&shared.ll_swallowed_down, mod_vk)
            && GetAsyncKeyState(mod_vk as i32) >= 0
        {
            vk_bit_set(&shared.ll_phys_down, mod_vk, false);
            vk_bit_set(&shared.ll_local_down, mod_vk, false);
            if mod_vk == VK_LCONTROL {
                shared.ll_altgr_fake_lctrl.store(false, Ordering::Relaxed);
            }
            if vk_bit_set(&shared.ll_remote_down, mod_vk, false) {
                if mod_vk == VK_LSHIFT {
                    shared.remote_lshift_down.store(false, Ordering::Relaxed);
                } else if mod_vk == VK_RSHIFT {
                    shared.remote_rshift_down.store(false, Ordering::Relaxed);
                }
                shared.send_key(KeyEvent {
                    flags: if mod_ext { KEY_FLAG_EXTENDED } else { 0 },
                    scancode: mod_scan,
                    vk: mod_vk,
                });
            }
        }
    }
}

unsafe fn handle_integrity_rid(process: HANDLE) -> Option<u32> {
    let mut token: HANDLE = null_mut();
    if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
        return None;
    }
    let mut buf = [0u64; 16];
    let mut ret_len = 0u32;
    let ok = GetTokenInformation(
        token,
        TokenIntegrityLevel,
        buf.as_mut_ptr().cast(),
        std::mem::size_of_val(&buf) as u32,
        &mut ret_len,
    );
    CloseHandle(token);
    if ok == 0 {
        return None;
    }
    let tml = &*(buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>());
    let sid = tml.Label.Sid;
    if sid.is_null() {
        return None;
    }
    let count_ptr = GetSidSubAuthorityCount(sid);
    if count_ptr.is_null() || *count_ptr == 0 {
        return None;
    }
    let sub_ptr = GetSidSubAuthority(sid, u32::from(*count_ptr - 1));
    if sub_ptr.is_null() {
        None
    } else {
        Some(*sub_ptr)
    }
}

/// Returns `true` when the active foreground window belongs to a higher-integrity (Administrator /
/// System) process whose UIPI boundary suppresses Medium-IL `WH_KEYBOARD_LL` `KeyUp` callbacks.
unsafe fn is_foreground_uipi_blocked() -> bool {
    let fg = GetForegroundWindow();
    if fg.is_null() {
        return false;
    }
    let mut fg_pid = 0u32;
    GetWindowThreadProcessId(fg, &mut fg_pid);
    if fg_pid == 0 || fg_pid == GetCurrentProcessId() {
        return false;
    }
    let self_rid = handle_integrity_rid(GetCurrentProcess()).unwrap_or(0x2000);
    let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, fg_pid);
    if proc.is_null() {
        return true;
    }
    let fg_rid = handle_integrity_rid(proc);
    CloseHandle(proc);
    match fg_rid {
        Some(r) => r > self_rid,
        None => true,
    }
}

fn is_mod_pair_down(shared: &ViewerShared, left_vk: u16, right_vk: u16) -> bool {
    is_vk_down_ui(shared, left_vk) || is_vk_down_ui(shared, right_vk)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalViewerAction {
    CloseViewer,
    ToggleControl,
    SmartFit,
    ToggleToolbar { release_mods: bool },
    OpenSettings,
    MaxFit,
    ToggleFullscreen { release_mods: bool },
    ToggleHud,
    ToggleAudio,
    OpenFileTransfer,
    CycleMonitor,
    SwitchHost(HostSwitchAction),
    ZoomIn,
    ZoomOut,
    ZoomReset,
    OpenAiAssistant,
}

impl LocalViewerAction {
    fn to_wparam(self) -> WPARAM {
        match self {
            Self::CloseViewer => 1,
            Self::ToggleControl => 2,
            Self::SmartFit => 3,
            Self::ToggleToolbar { release_mods: false } => 4,
            Self::ToggleToolbar { release_mods: true } => 5,
            Self::OpenSettings => 6,
            Self::MaxFit => 7,
            Self::ToggleFullscreen { release_mods: false } => 8,
            Self::ToggleFullscreen { release_mods: true } => 9,
            Self::ToggleHud => 10,
            Self::ToggleAudio => 11,
            Self::OpenFileTransfer => 12,
            Self::CycleMonitor => 13,
            Self::SwitchHost(HostSwitchAction::TogglePrevious) => 14,
            Self::SwitchHost(HostSwitchAction::Prev) => 15,
            Self::SwitchHost(HostSwitchAction::Next) => 16,
            Self::ZoomIn => 17,
            Self::ZoomOut => 18,
            Self::ZoomReset => 19,
            Self::OpenAiAssistant => 20,
            Self::SwitchHost(HostSwitchAction::Index(i)) => 100 + (i & 0xFF),
        }
    }

    fn from_wparam(wp: WPARAM) -> Option<Self> {
        match wp {
            1 => Some(Self::CloseViewer),
            2 => Some(Self::ToggleControl),
            3 => Some(Self::SmartFit),
            4 => Some(Self::ToggleToolbar { release_mods: false }),
            5 => Some(Self::ToggleToolbar { release_mods: true }),
            6 => Some(Self::OpenSettings),
            7 => Some(Self::MaxFit),
            8 => Some(Self::ToggleFullscreen { release_mods: false }),
            9 => Some(Self::ToggleFullscreen { release_mods: true }),
            10 => Some(Self::ToggleHud),
            11 => Some(Self::ToggleAudio),
            12 => Some(Self::OpenFileTransfer),
            13 => Some(Self::CycleMonitor),
            14 => Some(Self::SwitchHost(HostSwitchAction::TogglePrevious)),
            15 => Some(Self::SwitchHost(HostSwitchAction::Prev)),
            16 => Some(Self::SwitchHost(HostSwitchAction::Next)),
            17 => Some(Self::ZoomIn),
            18 => Some(Self::ZoomOut),
            19 => Some(Self::ZoomReset),
            20 => Some(Self::OpenAiAssistant),
            100..=199 => Some(Self::SwitchHost(HostSwitchAction::Index(wp - 100))),
            _ => None,
        }
    }
}

/// Pure matcher for Computer Mirror's local viewer & Software-KVM hotkeys.
/// When `pointer_over_remote` is `true`, `Alt+F4` is NOT consumed locally so it closes apps on the
/// remote Host instead of killing the local viewer window!
/// When `is_altgr` is `true` (European `AltGr` = synthetic `LCtrl 0x021D` + `RAlt`), `Ctrl+Alt`
/// viewer hotkeys are skipped so `AltGr + 1..9 / [ / ] / F` types printable symbols on the Host!
fn match_local_viewer_hotkey(
    vk: u16,
    scancode: u16,
    extended: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
    is_altgr: bool,
    has_multiple_targets: bool,
    pointer_over_remote: bool,
) -> Option<LocalViewerAction> {
    if !pointer_over_remote && alt && !ctrl && vk == VK_F4 {
        return Some(LocalViewerAction::CloseViewer);
    }
    if !ctrl && !alt && !shift && vk == VK_F8 {
        return Some(LocalViewerAction::ToggleControl);
    }
    if !ctrl && !alt && !shift && vk == VK_F9 {
        return Some(LocalViewerAction::SmartFit);
    }
    if (!ctrl && !alt && !shift && vk == VK_F10)
        || (ctrl && shift && !alt && vk == b'B' as u16)
    {
        return Some(LocalViewerAction::ToggleToolbar {
            release_mods: ctrl || shift,
        });
    }
    if ctrl && !alt && !shift && vk == VK_OEM_COMMA {
        return Some(LocalViewerAction::OpenSettings);
    }
    if ctrl && shift && !alt && vk == b'9' as u16 {
        return Some(LocalViewerAction::MaxFit);
    }
    if (!ctrl && !alt && !shift && vk == VK_F11)
        || (!is_altgr && ctrl && alt && !shift && vk == b'F' as u16)
    {
        return Some(LocalViewerAction::ToggleFullscreen {
            release_mods: ctrl || alt,
        });
    }
    if ctrl && shift && !alt && vk == b'O' as u16 {
        return Some(LocalViewerAction::ToggleHud);
    }
    if ctrl && shift && !alt && vk == b'A' as u16 {
        return Some(LocalViewerAction::ToggleAudio);
    }
    if ctrl && shift && !alt && vk == b'T' as u16 {
        return Some(LocalViewerAction::OpenFileTransfer);
    }
    if ctrl && shift && !alt && vk == b'I' as u16 {
        return Some(LocalViewerAction::OpenAiAssistant);
    }
    if ctrl && shift && !alt && vk == b'M' as u16 {
        return Some(LocalViewerAction::CycleMonitor);
    }
    if !is_altgr && ctrl && alt && !shift && has_multiple_targets {
        if vk == VK_OEM_3 || (!extended && scancode == 0x29) {
            return Some(LocalViewerAction::SwitchHost(HostSwitchAction::TogglePrevious));
        }
        if (b'1' as u16..=b'9' as u16).contains(&vk) {
            return Some(LocalViewerAction::SwitchHost(HostSwitchAction::Index(
                (vk - b'1' as u16) as usize,
            )));
        }
        if vk == VK_OEM_4 {
            return Some(LocalViewerAction::SwitchHost(HostSwitchAction::Prev));
        }
        if vk == VK_OEM_6 {
            return Some(LocalViewerAction::SwitchHost(HostSwitchAction::Next));
        }
    }
    if alt && !ctrl && !shift {
        match vk {
            0xBB => return Some(LocalViewerAction::ZoomIn),
            0xBD => return Some(LocalViewerAction::ZoomOut),
            x if x == b'0' as u16 => return Some(LocalViewerAction::ZoomReset),
            _ => {}
        }
    }
    None
}

unsafe fn execute_local_viewer_action(
    hwnd: HWND,
    shared: &ViewerShared,
    action: LocalViewerAction,
    is_repeat: bool,
) {
    match action {
        LocalViewerAction::CloseViewer => {
            if !is_repeat {
                DestroyWindow(hwnd);
            }
        }
        LocalViewerAction::ToggleControl => {
            if !is_repeat {
                let next = !shared.control_enabled.load(Ordering::Relaxed);
                if !next {
                    shared.release_all_remote();
                }
                shared.control_enabled.store(next, Ordering::Relaxed);
                PostMessageW(hwnd, WM_APP_TITLE, 0, 0);
                PostMessageW(hwnd, WM_APP_HUD, 0, 0);
            }
        }
        LocalViewerAction::SmartFit => {
            if !is_repeat {
                apply_window_size_preset(hwnd, shared, WindowSizePreset::SmartFit);
            }
        }
        LocalViewerAction::ToggleToolbar { release_mods } => {
            if !is_repeat {
                if release_mods {
                    shared.release_all_remote();
                }
                toggle_toolbar(hwnd, shared);
            }
        }
        LocalViewerAction::OpenSettings => {
            if !is_repeat {
                shared.release_all_remote();
                show_settings_modal(hwnd, shared);
            }
        }
        LocalViewerAction::MaxFit => {
            if !is_repeat {
                shared.release_all_remote();
                apply_window_size_preset(hwnd, shared, WindowSizePreset::MaxFit);
            }
        }
        LocalViewerAction::ToggleFullscreen { release_mods } => {
            if !is_repeat {
                if release_mods {
                    shared.release_all_remote();
                }
                toggle_fullscreen(hwnd, shared);
            }
        }
        LocalViewerAction::ToggleHud => {
            if !is_repeat {
                shared.release_all_remote();
                let next = !shared.hud_visible.load(Ordering::Relaxed);
                shared.hud_visible.store(next, Ordering::Relaxed);
                reposition_hud(hwnd, shared);
                refresh_bar(shared);
            }
        }
        LocalViewerAction::ToggleAudio => {
            if !is_repeat {
                shared.release_all_remote();
                let next = !shared.audio_enabled.load(Ordering::Relaxed);
                shared.audio_enabled.store(next, Ordering::Release);
                shared.send_host_policy();
                reposition_hud(hwnd, shared);
                refresh_bar(shared);
            }
        }
        LocalViewerAction::OpenFileTransfer => {
            if !is_repeat {
                shared.release_all_remote();
                shared.file_ui.open_or_focus_window(hwnd);
            }
        }
        LocalViewerAction::OpenAiAssistant => {
            if !is_repeat {
                shared.release_all_remote();
                crate::dive_runtime::activate_embedded_dive(None, None, true);
            }
        }
        LocalViewerAction::CycleMonitor => {
            if !is_repeat {
                shared.release_all_remote();
                shared.cycle_monitor();
            }
        }
        LocalViewerAction::SwitchHost(switch_action) => {
            if !is_repeat {
                shared.release_all_remote();
                shared.request_host_switch(switch_action);
            }
        }
        LocalViewerAction::ZoomIn | LocalViewerAction::ZoomOut | LocalViewerAction::ZoomReset => {
            if !is_repeat {
                shared.release_all_remote();
            }
            let cur = shared.view.zoom_pct.load(Ordering::Relaxed);
            let next = match action {
                LocalViewerAction::ZoomIn => (cur + 25).min(400),
                LocalViewerAction::ZoomOut => cur.saturating_sub(25).max(100),
                _ => 100,
            };
            shared.view.zoom_pct.store(next, Ordering::Relaxed);
            if next == 100 {
                shared.view.pan_x_milli.store(0, Ordering::Relaxed);
                shared.view.pan_y_milli.store(0, Ordering::Relaxed);
            }
        }
    }
}

/// Walks top-level Z-order downward from a click-through overlay (`hud_hwnd` or third-party
/// `WS_EX_LAYERED | WS_EX_TRANSPARENT` window, which cross-thread `WindowFromPoint` returns
/// without sending `WM_NCHITTEST`) and returns `true` ONLY when `main_hwnd` is the very first
/// visible, uncloaked, non-click-through window beneath `overlay_hwnd` at screen point `pt`.
unsafe fn is_main_hwnd_directly_under_overlay(
    overlay_hwnd: HWND,
    main_hwnd: HWND,
    pt: POINT,
) -> bool {
    let mut cur = GetWindow(overlay_hwnd, GW_HWNDNEXT);
    for _ in 0..256 {
        if cur.is_null() {
            return false;
        }
        if IsWindowVisible(cur) != 0 && IsIconic(cur) == 0 {
            let mut cloaked = 0u32;
            let is_cloaked = DwmGetWindowAttribute(
                cur,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            ) == 0
                && cloaked != 0;
            if !is_cloaked {
                let ex = GetWindowLongW(cur, GWL_EXSTYLE) as u32;
                let click_through =
                    (ex & (WS_EX_LAYERED | WS_EX_TRANSPARENT)) == (WS_EX_LAYERED | WS_EX_TRANSPARENT);
                if !click_through {
                    let mut r = RECT::default();
                    if GetWindowRect(cur, &mut r) != 0
                        && pt.x >= r.left
                        && pt.x < r.right
                        && pt.y >= r.top
                        && pt.y < r.bottom
                    {
                        return cur == main_hwnd;
                    }
                }
            }
        }
        cur = GetWindow(cur, GW_HWNDNEXT);
    }
    false
}

/// Returns `true` when no local viewer modal/popup is open and the mouse cursor is directly over
/// the visible, unoccluded remote video viewport (`video_hwnd` or click-through `hud_hwnd`).
unsafe fn is_cursor_over_unoccluded_video(shared: &ViewerShared) -> bool {
    if !shared.running.load(Ordering::Relaxed)
        || shared.settings_open.load(Ordering::Relaxed)
        || shared.bar_popup_open.load(Ordering::Relaxed)
    {
        return false;
    }
    let main_hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
    let video_hwnd = shared.video_hwnd_raw.load(Ordering::Relaxed) as HWND;
    if main_hwnd.is_null() || video_hwnd.is_null() {
        return false;
    }
    if IsWindowVisible(video_hwnd) == 0 || IsIconic(main_hwnd) != 0 || IsWindowEnabled(main_hwnd) == 0
    {
        return false;
    }
    // Never hijack keyboard input when our own File Transfer window has a modal file picker open
    // (`IsWindowEnabled(ft_hwnd) == 0`) or when another visible local dialog in our own process
    // (`ft_hwnd`, `IFileOpenDialog`, `SettingsModal`) holds active foreground focus!
    let ft_hwnd = shared.file_ui.window_hwnd();
    if !ft_hwnd.is_null() && IsWindow(ft_hwnd) != 0 && IsWindowEnabled(ft_hwnd) == 0 {
        return false;
    }
    let bar_hwnd = shared.bar_hwnd_raw.load(Ordering::Relaxed) as HWND;
    let fs_bar_hwnd = shared.fs_bar_hwnd_raw.load(Ordering::Relaxed) as HWND;
    let hud_hwnd = shared.hud_hwnd_raw.load(Ordering::Relaxed) as HWND;
    let fg = GetForegroundWindow();
    if !fg.is_null()
        && fg != main_hwnd
        && fg != video_hwnd
        && fg != bar_hwnd
        && fg != fs_bar_hwnd
        && fg != hud_hwnd
        && IsChild(main_hwnd, fg) == 0
    {
        let mut fg_pid = 0u32;
        GetWindowThreadProcessId(fg, &mut fg_pid);
        if fg_pid == GetCurrentProcessId() && IsWindowVisible(fg) != 0 {
            return false;
        }
    }
    let mut pt = POINT::default();
    if GetCursorPos(&mut pt) == 0 {
        return false;
    }
    let mut vr = RECT::default();
    if GetWindowRect(video_hwnd, &mut vr) == 0 {
        return false;
    }
    if pt.x < vr.left || pt.x >= vr.right || pt.y < vr.top || pt.y >= vr.bottom {
        return false;
    }
    let hit = WindowFromPoint(pt);
    if hit.is_null() {
        return false;
    }
    if (!bar_hwnd.is_null() && hit == bar_hwnd) || (!fs_bar_hwnd.is_null() && hit == fs_bar_hwnd) {
        return false;
    }
    if hit == video_hwnd || IsChild(video_hwnd, hit) != 0 || hit == main_hwnd {
        return true;
    }
    let hit_ex = GetWindowLongW(hit, GWL_EXSTYLE) as u32;
    let is_click_through_overlay = (!hud_hwnd.is_null() && hit == hud_hwnd)
        || (hit_ex & (WS_EX_LAYERED | WS_EX_TRANSPARENT)) == (WS_EX_LAYERED | WS_EX_TRANSPARENT);
    if is_click_through_overlay {
        return is_main_hwnd_directly_under_overlay(hit, main_hwnd, pt);
    }
    false
}

unsafe fn is_cursor_over_remote_screen(shared: &ViewerShared) -> bool {
    shared.control_enabled.load(Ordering::Relaxed) && is_cursor_over_unoccluded_video(shared)
}

/// Syncs any physically held modifiers (`Shift` / `Ctrl` / `Alt` / `Win`) to the active remote
/// session before a remote key or mouse button press (so holding `Ctrl` outside the window and
/// moving onto the remote screen to press `V` or click works seamlessly!).
unsafe fn sync_held_modifiers_to_remote(
    shared: &ViewerShared,
    skip_vk: Option<u16>,
) {
    if !shared.control_enabled.load(Ordering::Relaxed) {
        return;
    }
    reconcile_unswallowed_modifiers(shared, skip_vk);
    let mut any_down = false;
    for &(mod_vk, mod_scan, mod_ext) in &MODIFIER_KEYS {
        if skip_vk == Some(mod_vk) {
            continue;
        }
        let phys = is_vk_down_ui(shared, mod_vk);
        let rem = vk_bit_get(&shared.ll_remote_down, mod_vk);
        if phys != rem {
            vk_bit_set(&shared.ll_remote_down, mod_vk, phys);
            if mod_vk == VK_LSHIFT {
                shared.remote_lshift_down.store(phys, Ordering::Relaxed);
                if phys {
                    shared.arm_timers(ARM_TIMER_SHIFT_SYNC);
                }
            } else if mod_vk == VK_RSHIFT {
                shared.remote_rshift_down.store(phys, Ordering::Relaxed);
                if phys {
                    shared.arm_timers(ARM_TIMER_SHIFT_SYNC);
                }
            }
            let mut flags = 0u8;
            if phys {
                flags |= KEY_FLAG_DOWN;
                any_down = true;
            }
            if mod_ext {
                flags |= KEY_FLAG_EXTENDED;
            }
            shared.send_key(KeyEvent {
                flags,
                scancode: mod_scan,
                vk: mod_vk,
            });
        } else if rem {
            any_down = true;
        }
    }
    if any_down {
        shared.arm_timers(ARM_TIMER_HOOK_WATCHDOG);
    }
}

unsafe fn forward_normalized_remote_key(
    shared: &ViewerShared,
    vk: u16,
    scancode: u16,
    extended: bool,
    is_down: bool,
    is_repeat: bool,
) {
    if !shared.control_enabled.load(Ordering::Relaxed) {
        return;
    }
    let is_lshift = vk == VK_LSHIFT;
    let is_rshift = vk == VK_RSHIFT;
    let is_pure_mod = matches!(
        vk,
        VK_LSHIFT
            | VK_RSHIFT
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
    );
    if is_repeat && (is_pure_mod || vk == VK_HANGUL || vk == VK_HANJA) {
        return;
    }

    if is_down {
        sync_held_modifiers_to_remote(shared, Some(vk));
    }

    if is_lshift {
        shared.remote_lshift_down.store(is_down, Ordering::Relaxed);
        if is_down {
            shared.arm_timers(ARM_TIMER_SHIFT_SYNC);
        }
    } else if is_rshift {
        shared.remote_rshift_down.store(is_down, Ordering::Relaxed);
        if is_down {
            shared.arm_timers(ARM_TIMER_SHIFT_SYNC);
        }
    } else {
        sync_shift_modifiers(shared, false);
    }

    vk_bit_set(&shared.ll_remote_down, vk, is_down);

    if vk == VK_HANGUL && should_synthesize_hangul_down(&shared.hangul_saw_down, is_down) {
        shared.send_key(KeyEvent {
            flags: KEY_FLAG_DOWN,
            scancode: 0,
            vk: VK_HANGUL,
        });
    } else if vk == VK_HANJA && should_synthesize_hangul_down(&shared.hanja_saw_down, is_down) {
        shared.send_key(KeyEvent {
            flags: KEY_FLAG_DOWN,
            scancode: 0,
            vk: VK_HANJA,
        });
    }

    let mut flags = 0u8;
    if is_down {
        flags |= KEY_FLAG_DOWN;
    }
    if extended {
        flags |= KEY_FLAG_EXTENDED;
    }
    shared.send_key(KeyEvent {
        flags,
        scancode,
        vk,
    });
}

std::thread_local! {
    static LL_HOOK_SHARED_PTR: std::cell::Cell<*const ViewerShared> =
        const { std::cell::Cell::new(null()) };
}

struct LlKeyboardHookThread {
    tid: u32,
    shared: Arc<ViewerShared>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LlKeyboardHookThread {
    fn spawn(shared: Arc<ViewerShared>) -> Self {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<u32>(1);
        let th_shared = shared.clone();
        let builder = std::thread::Builder::new().name("cm-ll-kbd-hook".into());
        let handle = builder
            .spawn(move || unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                // Force creation of this thread's Win32 message queue BEFORE publishing `tid` so
                // `PostThreadMessageW(WM_APP_REHOOK / WM_QUIT)` can never fail with `ERROR_INVALID_THREAD_ID`.
                let mut init_msg = MSG::default();
                let _ = PeekMessageW(&mut init_msg, null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
                let tid = GetCurrentThreadId();

                LL_HOOK_SHARED_PTR.with(|c| c.set(Arc::as_ptr(&th_shared)));
                let mut hhook = SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(ll_keyboard_proc),
                    GetModuleHandleW(null()),
                    0,
                );
                th_shared
                    .ll_hook_active
                    .store(!hhook.is_null(), Ordering::Release);
                th_shared.ll_hook_tid.store(tid, Ordering::Release);
                let _ = ready_tx.send(tid);

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    if msg.message == WM_APP_REHOOK {
                        let mut force = msg.wParam != 0;
                        let mut extra = MSG::default();
                        while PeekMessageW(
                            &mut extra,
                            null_mut(),
                            WM_APP_REHOOK,
                            WM_APP_REHOOK,
                            PM_REMOVE,
                        ) != 0
                        {
                            force |= extra.wParam != 0;
                        }
                        if !force && vk_bit_any(&th_shared.ll_swallowed_down) {
                            continue;
                        }
                        // Install the replacement hook BEFORE unhooking the previous `hhook`: if
                        // `PBT_APMRESUME*` fires while the active input desktop is still `Winlogon`
                        // (`SetWindowsHookExW` returns `NULL`), we preserve a still-valid `Default`
                        // desktop hook instead of destroying it!
                        let new_hook = SetWindowsHookExW(
                            WH_KEYBOARD_LL,
                            Some(ll_keyboard_proc),
                            GetModuleHandleW(null()),
                            0,
                        );
                        if !new_hook.is_null() {
                            if !hhook.is_null() {
                                let _ = UnhookWindowsHookEx(hhook);
                            }
                            hhook = new_hook;
                            th_shared.ll_hook_active.store(true, Ordering::Release);
                        } else if !th_shared.ll_hook_active.load(Ordering::Acquire) {
                            if !hhook.is_null() {
                                let _ = UnhookWindowsHookEx(hhook);
                                hhook = null_mut();
                            }
                        }
                    }
                }

                th_shared.ll_hook_tid.store(0, Ordering::Release);
                th_shared.ll_hook_active.store(false, Ordering::Release);
                th_shared.clear_ll_passthrough_ring();
                LL_HOOK_SHARED_PTR.with(|c| c.set(null()));
                if !hhook.is_null() {
                    let _ = UnhookWindowsHookEx(hhook);
                }
                th_shared.reset_ll_hook_key_state(false);
                vk_bit_clear_all(&th_shared.ll_remote_down);
            })
            .ok();

        let tid = if handle.is_some() {
            ready_rx.recv().unwrap_or(0)
        } else {
            0
        };
        Self {
            tid,
            shared,
            handle,
        }
    }
}

impl Drop for LlKeyboardHookThread {
    fn drop(&mut self) {
        self.shared.ll_hook_tid.store(0, Ordering::Release);
        if self.tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.tid, WM_QUIT, 0, 0);
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Resolves whether physical `0xE038` is `VK_HANGUL` or `VK_RMENU` consistently across KeyDown
/// and KeyUp (preventing `AltGr` release `LCtrl Up -> 0xE038 Up` from misrouting `VK_RMENU Up` as
/// `VK_HANGUL` when Korean `kbd101a` is also installed!).
fn resolve_e038_is_hangul<F: FnOnce() -> bool>(
    raw_ext: bool,
    raw_scan: u16,
    is_down: bool,
    rmenu_phys_down: bool,
    hangul_phys_down: bool,
    query_layouts: F,
) -> bool {
    if !raw_ext || raw_scan != 0x38 {
        return false;
    }
    if !is_down {
        if rmenu_phys_down && !hangul_phys_down {
            return false;
        }
        if hangul_phys_down {
            return true;
        }
    }
    query_layouts()
}

unsafe fn passthrough_ll_key(
    shared: &ViewerShared,
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
    kb_time: u32,
    raw_scan_lo: u8,
    is_down: bool,
) -> LRESULT {
    shared.record_ll_passthrough(kb_time, raw_scan_lo, is_down);
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

unsafe extern "system" fn ll_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code < 0 || code != HC_ACTION as i32 || lparam == 0 {
        return CallNextHookEx(null_mut(), code, wparam, lparam);
    }
    let ptr = LL_HOOK_SHARED_PTR.with(|c| c.get());
    if ptr.is_null() {
        return CallNextHookEx(null_mut(), code, wparam, lparam);
    }
    let shared = &*ptr;

    let msg = wparam as u32;
    let is_down = match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return CallNextHookEx(null_mut(), code, wparam, lparam),
    };

    let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
    // Ignore synthetic events injected by our own local Windows Host (`SendInput`) in loopback mode.
    if kb.dwExtraInfo == CM_SYNTHETIC_EXTRA_INFO {
        return CallNextHookEx(null_mut(), code, wparam, lparam);
    }

    let main_hwnd = shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
    let raw_vk = (kb.vkCode & 0xFFFF) as u16;

    // Pass 16-bit UTF-16 `VK_PACKET` (`KEYEVENTF_UNICODE` from Touch Keyboard / Emoji Panel /
    // Voice Typing / Unicode remappers) straight through without truncating `kb.scanCode` to 8 bits!
    if raw_vk == VK_PACKET {
        if is_cursor_over_remote_screen(shared) {
            if is_down {
                sync_held_modifiers_to_remote(shared, None);
            }
            let mut flags = KEY_FLAG_UNICODE;
            if is_down {
                flags |= KEY_FLAG_DOWN;
            }
            shared.send_key(KeyEvent {
                flags,
                scancode: (kb.scanCode & 0xFFFF) as u16,
                vk: 0,
            });
            return 1;
        }
        return passthrough_ll_key(shared, code, wparam, lparam, kb.time, 0, is_down);
    }

    let raw_scan = (kb.scanCode & 0xFF) as u16;
    let scan_hi = ((kb.scanCode >> 8) & 0xFF) as u16;
    let raw_ext = (kb.flags & LLKHF_EXTENDED) != 0 || scan_hi == 0xE0;

    if is_down {
        reconcile_unswallowed_modifiers(shared, None);
    }
    let lctrl_down = vk_bit_get(&shared.ll_phys_down, VK_LCONTROL);
    let e038_is_hangul = resolve_e038_is_hangul(
        raw_ext,
        raw_scan,
        is_down,
        vk_bit_get(&shared.ll_phys_down, VK_RMENU),
        vk_bit_get(&shared.ll_phys_down, VK_HANGUL),
        || system_maps_e038_to_hangul(lctrl_down, true),
    );
    let (vk, scancode, extended) =
        normalize_win32_key(raw_vk, raw_scan, raw_ext, e038_is_hangul);

    if vk == VK_LCONTROL {
        if is_down {
            if scan_hi == 0x02 {
                shared.ll_altgr_fake_lctrl.store(true, Ordering::Relaxed);
            }
        } else {
            shared.ll_altgr_fake_lctrl.store(false, Ordering::Relaxed);
        }
    }

    let was_phys_down = vk_bit_set(&shared.ll_phys_down, vk, is_down);
    let mut is_repeat = is_down && was_phys_down;

    if !is_down {
        let was_local = vk_bit_set(&shared.ll_local_down, vk, false);
        let was_swallowed = vk_bit_set(&shared.ll_swallowed_down, vk, false);
        let was_remote = vk_bit_set(&shared.ll_remote_down, vk, false);

        let raw_scan_lo = raw_scan as u8;
        if was_swallowed && !was_local {
            if was_remote {
                forward_normalized_remote_key(shared, vk, scancode, extended, false, false);
            }
            return 1;
        }

        // Korean 103/106-key PS/2 make-only 0xF2/0xF1 keyboards emit KeyUp(VK_HANGUL/VK_HANJA) with NO KeyDown:
        if (vk == VK_HANGUL || vk == VK_HANJA) && !was_local && is_cursor_over_remote_screen(shared)
        {
            forward_normalized_remote_key(shared, vk, scancode, extended, false, false);
            return 1;
        }

        // If a modifier was pressed outside `video_hwnd` and synced across entry (or initiated in
        // `viewer_wndproc` fallback mode before `WM_APP_REHOOK`), release it on the remote Host AND
        // still pass KeyUp through `CallNextHookEx` so local Windows releases it!
        if was_remote {
            forward_normalized_remote_key(shared, vk, scancode, extended, false, false);
        }
        return passthrough_ll_key(shared, code, wparam, lparam, kb.time, raw_scan_lo, false);
    }

    // KeyDown path:
    let raw_scan_lo = raw_scan as u8;
    let over_video = is_cursor_over_unoccluded_video(shared);
    // Lock per-hold ownership across cursor boundary crossings & F8 toggles so local Windows never
    // sees a mid-hold repeat KeyDown without KeyUp (or an initial local KeyDown with a swallowed KeyUp):
    if vk_bit_get(&shared.ll_swallowed_down, vk) {
        if !over_video || !shared.control_enabled.load(Ordering::Relaxed) {
            return 1;
        }
    } else if vk_bit_get(&shared.ll_local_down, vk) && !vk_bit_get(&shared.ll_remote_down, vk) {
        if GetAsyncKeyState(vk as i32) < 0 {
            return passthrough_ll_key(shared, code, wparam, lparam, kb.time, raw_scan_lo, true);
        }
        // Prior KeyUp was missed while an elevated (UIPI) window had focus; treat as fresh press.
        vk_bit_set(&shared.ll_local_down, vk, false);
        is_repeat = false;
    }

    if !over_video {
        vk_bit_set(&shared.ll_local_down, vk, true);
        return passthrough_ll_key(shared, code, wparam, lparam, kb.time, raw_scan_lo, true);
    }

    let ctrl = vk_bit_get(&shared.ll_phys_down, VK_LCONTROL)
        || vk_bit_get(&shared.ll_phys_down, VK_RCONTROL);
    let shift = vk_bit_get(&shared.ll_phys_down, VK_LSHIFT)
        || vk_bit_get(&shared.ll_phys_down, VK_RSHIFT);
    let alt =
        vk_bit_get(&shared.ll_phys_down, VK_LMENU) || vk_bit_get(&shared.ll_phys_down, VK_RMENU);
    let is_altgr = shared.ll_altgr_fake_lctrl.load(Ordering::Relaxed)
        && vk_bit_get(&shared.ll_phys_down, VK_RMENU)
        && !vk_bit_get(&shared.ll_phys_down, VK_LMENU)
        && !vk_bit_get(&shared.ll_phys_down, VK_RCONTROL);

    // Allow `F8` to resume remote control while hovering over `video_hwnd` even when paused!
    if !shared.control_enabled.load(Ordering::Relaxed) {
        if !ctrl && !alt && !shift && vk == VK_F8 {
            vk_bit_set(&shared.ll_swallowed_down, vk, true);
            if !main_hwnd.is_null() {
                let _ = PostMessageW(
                    main_hwnd,
                    WM_APP_LOCAL_ACTION,
                    LocalViewerAction::ToggleControl.to_wparam(),
                    is_repeat as LPARAM,
                );
            }
            return 1;
        }
        vk_bit_set(&shared.ll_local_down, vk, true);
        return passthrough_ll_key(shared, code, wparam, lparam, kb.time, raw_scan_lo, true);
    }

    // Pointer is over the unoccluded remote screen and remote control is enabled!
    vk_bit_set(&shared.ll_swallowed_down, vk, true);
    shared.arm_timers(ARM_TIMER_HOOK_WATCHDOG);

    if let Some(action) = match_local_viewer_hotkey(
        vk,
        scancode,
        extended,
        ctrl,
        alt,
        shift,
        is_altgr,
        shared.has_multiple_targets(),
        true,
    ) {
        if !main_hwnd.is_null() {
            let _ = PostMessageW(
                main_hwnd,
                WM_APP_LOCAL_ACTION,
                action.to_wparam(),
                is_repeat as LPARAM,
            );
        }
        return 1;
    }

    forward_normalized_remote_key(shared, vk, scancode, extended, true, is_repeat);
    1
}

/// Tracks whether `WM_KEYDOWN(VK_HANGUL)` was seen prior to `WM_KEYUP(VK_HANGUL)`.
/// Returns `true` ONLY on a keyup-only event so the caller synthesizes the missing keydown.
fn should_synthesize_hangul_down(saw_down: &AtomicBool, is_down: bool) -> bool {
    if is_down {
        saw_down.store(true, Ordering::Relaxed);
        false
    } else {
        !saw_down.swap(false, Ordering::Relaxed)
    }
}

/// Returns true when the current or any installed Windows keyboard layout maps the Right-Alt
/// physical position (`0xE038`) to `VK_HANGUL` (Korean 101-key Type 1 laptops).
///
/// Always false on US/European/103-key-only systems so `Right Alt` / `AltGr` is preserved.
/// Also preserves European `AltGr` (`LCtrl` + `0xE038`) when a trilingual user is actively
/// typing in a non-Korean layout.
unsafe fn system_maps_e038_to_hangul(lctrl_down: bool, hook_active: bool) -> bool {
    const MAPVK_VSC_TO_VK_EX: u32 = 3;
    let fg = GetForegroundWindow();
    let fg_tid = if !fg.is_null() {
        GetWindowThreadProcessId(fg, null_mut())
    } else {
        0
    };
    let fg_hkl = GetKeyboardLayout(fg_tid);
    if !fg_hkl.is_null() && MapVirtualKeyExW(0xE038, MAPVK_VSC_TO_VK_EX, fg_hkl) as u16 == VK_HANGUL
    {
        return true;
    }
    if MapVirtualKeyW(0xE038, MAPVK_VSC_TO_VK_EX) as u16 == VK_HANGUL {
        return true;
    }
    let os_lctrl = if hook_active {
        GetAsyncKeyState(VK_LCONTROL as i32) < 0
    } else {
        GetKeyState(VK_LCONTROL as i32) < 0 || GetAsyncKeyState(VK_LCONTROL as i32) < 0
    };
    if lctrl_down || os_lctrl {
        return false;
    }
    let count = GetKeyboardLayoutList(0, null_mut());
    if count > 0 {
        let mut layouts = vec![null_mut(); count as usize];
        let got = GetKeyboardLayoutList(count, layouts.as_mut_ptr());
        for &hkl in layouts.iter().take(got.max(0) as usize) {
            if MapVirtualKeyExW(0xE038, MAPVK_VSC_TO_VK_EX, hkl) as u16 == VK_HANGUL {
                return true;
            }
        }
    }
    false
}

/// Normalizes Win32 `WM_KEYDOWN`/`WM_KEYUP` virtual-key codes, hardware scancodes, and extended
/// flags so Left/Right Shift, Left/Right Ctrl/Alt, Left/Right Win, and Korean Hangul/Hanja always
/// reach remote Windows/macOS/Linux hosts unambiguously.
fn normalize_win32_key(
    vk: u16,
    scancode: u16,
    extended: bool,
    e038_is_hangul: bool,
) -> (u16, u16, bool) {
    // Korean Hangul / Hanja keys:
    // - Explicit VK_HANGUL (0x15)
    // - Dedicated 103/106-key Hangul scancodes 0x72 / 0xF2 (extended or not)
    // - Korean 101-key Type 1 Right-Alt physical key (E0 38) when any installed layout maps
    //   0xE038 -> VK_HANGUL OR Windows TSF/IME wrapped E0 38 in VK_PROCESSKEY (0xE5).
    //   This guarantees Hangul NEVER leaks VK_RMENU / macOS Right Option (which would trigger
    //   macOS Double-Tap Option shortcuts such as Claude Desktop Quick Entry).
    if vk == VK_HANGUL
        || scancode == 0x72
        || scancode == 0xF2
        || (extended && scancode == 0x38 && (e038_is_hangul || vk == VK_PROCESSKEY))
    {
        return (VK_HANGUL, 0, false);
    }
    if vk == VK_HANJA || scancode == 0x71 || scancode == 0xF1 {
        return (VK_HANJA, 0, false);
    }
    // Shift keys MUST never carry the extended bit (Windows MapVirtualKeyW(0xE036) == 0).
    if vk == VK_RSHIFT || scancode == 0x36 {
        return (VK_RSHIFT, 0x36, false);
    }
    if vk == VK_LSHIFT || vk == VK_SHIFT || scancode == 0x2A {
        return (VK_LSHIFT, 0x2A, false);
    }
    if vk == VK_CONTROL || vk == VK_LCONTROL || vk == VK_RCONTROL {
        return if extended || vk == VK_RCONTROL {
            (VK_RCONTROL, 0x1D, true)
        } else {
            (VK_LCONTROL, 0x1D, false)
        };
    }
    if vk == VK_MENU || vk == VK_LMENU || vk == VK_RMENU {
        return if extended || vk == VK_RMENU {
            (VK_RMENU, 0x38, true)
        } else {
            (VK_LMENU, 0x38, false)
        };
    }
    if vk == VK_LWIN || (extended && scancode == 0x5B) {
        return (VK_LWIN, 0x5B, true);
    }
    if vk == VK_RWIN || (extended && scancode == 0x5C) {
        return (VK_RWIN, 0x5C, true);
    }
    (vk, scancode, extended)
}

/// Synchronizes remote Shift modifier state against either:
/// - `ll_swallowed_down` physical hook tracking when `WH_KEYBOARD_LL` swallowed Shift (since
///   swallowing a key in `WH_KEYBOARD_LL` prevents Windows from updating `GetKeyState` /
///   `GetAsyncKeyState`!)
/// - `use_async_state = false`: `GetKeyState` (thread message-queue-synchronized)
/// - `use_async_state = true`: `GetAsyncKeyState` (live hardware state inside `WM_TIMER`).
unsafe fn sync_shift_modifiers(shared: &ViewerShared, use_async_state: bool) {
    if !shared.control_enabled.load(Ordering::Relaxed) {
        return;
    }
    let hook_active = shared.ll_hook_active.load(Ordering::Relaxed);
    let shift_phys = |vk: u16| -> bool {
        if hook_active && vk_bit_get(&shared.ll_swallowed_down, vk) {
            vk_bit_get(&shared.ll_phys_down, vk)
        } else if hook_active || use_async_state {
            (hook_active && vk_bit_get(&shared.ll_phys_down, vk))
                || GetAsyncKeyState(vk as i32) < 0
        } else {
            GetKeyState(vk as i32) < 0
        }
    };
    let (phys_l, phys_r) = (shift_phys(VK_LSHIFT), shift_phys(VK_RSHIFT));

    let rem_l = shared.remote_lshift_down.load(Ordering::Relaxed);
    if phys_l != rem_l {
        shared.remote_lshift_down.store(phys_l, Ordering::Relaxed);
        vk_bit_set(&shared.ll_remote_down, VK_LSHIFT, phys_l);
        shared.send_key(KeyEvent {
            flags: if phys_l { KEY_FLAG_DOWN } else { 0 },
            scancode: 0x2A,
            vk: VK_LSHIFT,
        });
        if phys_l {
            shared.arm_timers(ARM_TIMER_SHIFT_SYNC);
        }
    }

    let rem_r = shared.remote_rshift_down.load(Ordering::Relaxed);
    if phys_r != rem_r {
        shared.remote_rshift_down.store(phys_r, Ordering::Relaxed);
        vk_bit_set(&shared.ll_remote_down, VK_RSHIFT, phys_r);
        shared.send_key(KeyEvent {
            flags: if phys_r { KEY_FLAG_DOWN } else { 0 },
            scancode: 0x36,
            vk: VK_RSHIFT,
        });
        if phys_r {
            shared.arm_timers(ARM_TIMER_SHIFT_SYNC);
        }
    }
}

/// Reads back the cropped active video area from the D3D11 backbuffer into a resized JPEG.
/// Only invoked on-demand when Computer Mirror AI requests a snapshot (0 overhead during normal 60fps).
fn capture_d3d11_backbuffer_jpeg(
    d3d: &D3dContext,
    backbuffer: &ID3D11Texture2D,
    sc_w: u32,
    sc_h: u32,
    dst_rect: WinRECT,
    max_width: u32,
) -> Result<Vec<u8>, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: sc_w,
        Height: sc_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe {
        d3d.device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|e| format!("CreateTexture2D(staging) failed: {e}"))?;
        let staging = staging.ok_or_else(|| "staging texture null".to_owned())?;
        d3d.context.CopyResource(&staging, backbuffer);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        d3d.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("D3D11 Map(staging) failed: {e}"))?;

        let x0 = dst_rect.left.clamp(0, sc_w as i32) as usize;
        let y0 = dst_rect.top.clamp(0, sc_h as i32) as usize;
        let x1 = dst_rect.right.clamp(x0 as i32, sc_w as i32) as usize;
        let y1 = dst_rect.bottom.clamp(y0 as i32, sc_h as i32) as usize;
        let (cx, cy, cw, ch) = if x1 > x0 + 8 && y1 > y0 + 8 {
            (x0, y0, x1 - x0, y1 - y0)
        } else {
            (0, 0, sc_w as usize, sc_h as usize)
        };

        let row_pitch = mapped.RowPitch as usize;
        let dst_stride = cw * 4;
        let mut tight = vec![0u8; dst_stride * ch];
        let base_ptr = mapped.pData as *const u8;
        if !base_ptr.is_null() && row_pitch >= (cx + cw) * 4 {
            for row in 0..ch {
                let src = std::slice::from_raw_parts(
                    base_ptr.add((cy + row) * row_pitch + cx * 4),
                    dst_stride,
                );
                tight[row * dst_stride..(row + 1) * dst_stride].copy_from_slice(src);
            }
        }
        d3d.context.Unmap(&staging, 0);
        encode_bgra_to_jpeg(
            &tight,
            cw as u32,
            ch as u32,
            dst_stride as u32,
            max_width.clamp(640, 1920),
            76,
        )
    }
}

struct WinViewerAiHandler {
    shared: Arc<ViewerShared>,
}

impl WinViewerAiHandler {
    fn is_mac_host(&self) -> bool {
        let host_name = self.shared.current_host_name();
        let idx = *self.shared.current_target_idx.lock().unwrap();
        let targets = self.shared.targets.lock().unwrap();
        let os = idx
            .and_then(|i| targets.get(i))
            .map(|t| t.os.to_ascii_lowercase())
            .unwrap_or_else(|| host_name.to_ascii_lowercase());
        os.contains("mac") || os.contains("darwin")
    }

    fn send_remote_key_spec(&self, spec: &str) {
        if let Some(evs) = key_name_to_events(spec) {
            for ev in evs {
                self.shared.send_key(ev);
                std::thread::sleep(Duration::from_millis(12));
            }
        }
    }

    fn send_remote_text(&self, text: &str) {
        for ev in unicode_text_to_events(text) {
            self.shared.send_key(ev);
            std::thread::sleep(Duration::from_millis(6));
        }
    }

    fn execute_remote_app_plan(&self, plan: &crate::mobile_ai::RemoteAppLaunchPlan) -> String {
        match plan {
            crate::mobile_ai::RemoteAppLaunchPlan::WinRun(cmd) => {
                self.send_remote_key_spec("win+r");
                std::thread::sleep(Duration::from_millis(280));
                self.send_remote_text(cmd);
                std::thread::sleep(Duration::from_millis(80));
                self.send_remote_key_spec("enter");
                format!(
                    "{}: {cmd}",
                    crate::i18n::tr("Remote launch (Win+R)", "원격 앱 실행 (Win+R)")
                )
            }
            crate::mobile_ai::RemoteAppLaunchPlan::WinStartSearch(query) => {
                self.send_remote_key_spec("win");
                std::thread::sleep(Duration::from_millis(340));
                self.send_remote_text(query);
                std::thread::sleep(Duration::from_millis(450));
                self.send_remote_key_spec("enter");
                format!(
                    "{}: {query}",
                    crate::i18n::tr("Remote launch (Start Menu)", "원격 앱 실행 (시작 메뉴)")
                )
            }
            crate::mobile_ai::RemoteAppLaunchPlan::MacSpotlight(app) => {
                self.send_remote_key_spec("ctrl+space");
                std::thread::sleep(Duration::from_millis(280));
                self.send_remote_text(app);
                std::thread::sleep(Duration::from_millis(320));
                self.send_remote_key_spec("enter");
                format!(
                    "{}: {app}",
                    crate::i18n::tr("Remote launch (Spotlight)", "원격 앱 실행 (Spotlight)")
                )
            }
        }
    }
}

impl ViewerBridgeHandler for WinViewerAiHandler {
    fn info_json(&self) -> String {
        let host_name = self.shared.current_host_name();
        let host_os = {
            let idx = *self.shared.current_target_idx.lock().unwrap();
            let targets = self.shared.targets.lock().unwrap();
            idx.and_then(|i| targets.get(i))
                .map(|t| t.os.clone())
                .unwrap_or_else(|| {
                    if host_name.to_ascii_lowercase().contains("mac") {
                        "macOS".into()
                    } else if host_name.to_ascii_lowercase().contains("zgx")
                        || host_name.to_ascii_lowercase().contains("ubuntu")
                    {
                        "Ubuntu Linux".into()
                    } else {
                        "Windows".into()
                    }
                })
        };
        let connected = self.shared.active_session_sock().is_some();
        let control = self.shared.control_enabled.load(Ordering::Relaxed);
        format!(
            "{{\"ok\":true,\"host_name\":\"{}\",\"host_os\":\"{}\",\"connected\":{connected},\"control_enabled\":{control}}}",
            json_escape(&host_name),
            json_escape(&host_os),
        )
    }

    fn capture_snapshot_jpeg_sized(&self, max_width: u32) -> Result<Vec<u8>, String> {
        self.shared
            .ai_snapshot_max_width
            .store(max_width.clamp(640, 1920), Ordering::Release);
        self.capture_snapshot_jpeg()
    }

    fn capture_snapshot_jpeg(&self) -> Result<Vec<u8>, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        *self.shared.ai_snapshot_req.lock().unwrap() = Some(tx);
        self.shared.ai_snapshot_pending.store(true, Ordering::Release);
        // Request immediate keyframe so even a static remote screen yields a frame within ~15ms.
        if let Some((nonce, sock)) = self.shared.active_session_sock() {
            let pkt = encode_simple_ctrl(CtrlOp::PliIdr, &nonce, &0u32.to_be_bytes());
            let _ = sock.send(&pkt);
        }
        match rx.recv_timeout(Duration::from_millis(2500)) {
            Ok(res) => res,
            Err(_) => {
                self.shared.ai_snapshot_pending.store(false, Ordering::Release);
                let _ = self.shared.ai_snapshot_req.lock().unwrap().take();
                Err(crate::i18n::tr(
                    "Timed out waiting for viewer frame snapshot (check remote connection)",
                    "뷰어 프레임 스냅샷 대기 시간 초과 (원격 연결 확인)",
                )
                .into())
            }
        }
    }

    fn execute_action(&self, act: &ParsedAiAction) -> Result<String, String> {
        if !self.shared.control_enabled.load(Ordering::Relaxed) {
            return Err(crate::i18n::tr(
                "Computer Mirror viewer is in View-Only mode. Press F8 to switch to Control mode.",
                "Computer Mirror 뷰어가 '보기 전용' 모드입니다. F8을 눌러 '조작 중'으로 전환해 주세요.",
            )
            .into());
        }
        let x_u16 = norm_f64_to_u16(act.x);
        let y_u16 = norm_f64_to_u16(act.y);
        let send_m = |buttons: u8, wheel_v: i16, edge: bool| {
            self.shared.send_mouse_packet(MousePacket {
                seq: 0,
                flags: if edge { MOUSE_FLAG_EDGE } else { 0 },
                buttons,
                x_norm: x_u16,
                y_norm: y_u16,
                dx: 0,
                dy: 0,
                wheel_v,
                wheel_h: 0,
            });
        };

        match act.action.as_str() {
            "move" => {
                send_m(0, 0, false);
                Ok(format!("{} ({:.2}, {:.2})", crate::i18n::tr("Move", "이동"), act.x, act.y))
            }
            "click" => {
                send_m(0, 0, false);
                std::thread::sleep(Duration::from_millis(20));
                send_m(1, 0, true);
                std::thread::sleep(Duration::from_millis(25));
                send_m(0, 0, true);
                Ok(format!("{} ({:.2}, {:.2})", crate::i18n::tr("Click", "클릭"), act.x, act.y))
            }
            "double_click" => {
                send_m(0, 0, false);
                for _ in 0..2 {
                    std::thread::sleep(Duration::from_millis(25));
                    send_m(1, 0, true);
                    std::thread::sleep(Duration::from_millis(20));
                    send_m(0, 0, true);
                }
                Ok(format!("{} ({:.2}, {:.2})", crate::i18n::tr("Double-click", "더블클릭"), act.x, act.y))
            }
            "right_click" => {
                send_m(0, 0, false);
                std::thread::sleep(Duration::from_millis(20));
                send_m(2, 0, true);
                std::thread::sleep(Duration::from_millis(25));
                send_m(0, 0, true);
                Ok(format!("{} ({:.2}, {:.2})", crate::i18n::tr("Right-click", "우클릭"), act.x, act.y))
            }
            "scroll" => {
                let d = if act.delta == 0 { -240 } else { act.delta };
                send_m(0, d, true);
                Ok(format!("{} ({d})", crate::i18n::tr("Scroll", "스크롤")))
            }
            "type" => {
                for ev in unicode_text_to_events(&act.text) {
                    self.shared.send_key(ev);
                    std::thread::sleep(Duration::from_millis(6));
                }
                Ok(format!("{}: {}", crate::i18n::tr("Type", "입력"), act.text.replace('\n', "↵")))
            }
            "key" | "hotkey" | "press" => {
                if let Some(evs) = key_name_to_events(&act.key) {
                    for ev in evs {
                        self.shared.send_key(ev);
                        std::thread::sleep(Duration::from_millis(12));
                    }
                }
                Ok(format!("{}: {}", crate::i18n::tr("Hotkey", "단축키"), act.key))
            }
            "key_sequence" => {
                for k in &act.keys {
                    if let Some(evs) = key_name_to_events(k) {
                        for ev in evs {
                            self.shared.send_key(ev);
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                    std::thread::sleep(Duration::from_millis(55));
                }
                Ok(format!("{}: {}", crate::i18n::tr("Key sequence", "연속 키"), act.keys.join(" → ")))
            }
            "drag" => {
                let x2_u16 = norm_f64_to_u16(act.x2);
                let y2_u16 = norm_f64_to_u16(act.y2);
                let dur_ms = if act.duration_ms == 0 {
                    350
                } else {
                    act.duration_ms.clamp(40, 5000)
                };
                let steps = (dur_ms / 15).clamp(4, 60);
                let step_sleep = (dur_ms / steps).max(8) as u64;
                let send_abs = |nx: u16, ny: u16, buttons: u8, edge: bool| {
                    self.shared.send_mouse_packet(MousePacket {
                        seq: 0,
                        flags: if edge { MOUSE_FLAG_EDGE } else { 0 },
                        buttons,
                        x_norm: nx,
                        y_norm: ny,
                        dx: 0,
                        dy: 0,
                        wheel_v: 0,
                        wheel_h: 0,
                    });
                };
                send_abs(x_u16, y_u16, 0, false);
                std::thread::sleep(Duration::from_millis(16));
                send_abs(x_u16, y_u16, 1, true);
                for i in 1..=steps {
                    let t = i as f64 / steps as f64;
                    let cx = norm_f64_to_u16(act.x + (act.x2 - act.x) * t);
                    let cy = norm_f64_to_u16(act.y + (act.y2 - act.y) * t);
                    send_abs(cx, cy, 1, false);
                    std::thread::sleep(Duration::from_millis(step_sleep));
                }
                send_abs(x2_u16, y2_u16, 0, true);
                Ok(format!(
                    "{} ({:.2}, {:.2}) → ({:.2}, {:.2})",
                    crate::i18n::tr("Drag", "드래그"),
                    act.x, act.y, act.x2, act.y2
                ))
            }
            "key_hold" => {
                let hold_ms = act.duration_ms.clamp(20, 5000) as u64;
                if let Some(evs) = key_name_to_events(&act.key) {
                    let downs: Vec<_> = evs.iter().copied().filter(|e| e.is_down()).collect();
                    let ups: Vec<_> = evs.iter().copied().filter(|e| !e.is_down()).collect();
                    for ev in downs {
                        self.shared.send_key(ev);
                    }
                    std::thread::sleep(Duration::from_millis(hold_ms));
                    for ev in ups {
                        self.shared.send_key(ev);
                    }
                }
                Ok(format!("{}: {} ({hold_ms}ms)", crate::i18n::tr("Key hold", "키 홀드"), act.key))
            }
            "mouse_hold" => {
                let btn_mask = if act.button.eq_ignore_ascii_case("right") {
                    2
                } else {
                    1
                };
                let hold_ms = act.duration_ms.clamp(20, 5000) as u64;
                send_m(btn_mask, 0, true);
                std::thread::sleep(Duration::from_millis(hold_ms));
                send_m(0, 0, true);
                Ok(format!(
                    "{} ({:.2}, {:.2}, {hold_ms}ms)",
                    crate::i18n::tr("Mouse hold", "마우스 홀드"),
                    act.x, act.y
                ))
            }
            "wait" => {
                std::thread::sleep(Duration::from_millis(500));
                Ok(crate::i18n::tr("Wait", "대기").into())
            }
            "open_app" => {
                let is_mac = self.is_mac_host();
                let Some(plan) = crate::mobile_ai::plan_remote_app_launch(&act.app, is_mac) else {
                    return Ok(crate::i18n::tr(
                        "[FAIL] Empty or blocked app name for remote open_app.",
                        "[실패] 원격 open_app에 유효하지 않은 앱 이름입니다.",
                    )
                    .into());
                };
                Ok(self.execute_remote_app_plan(&plan))
            }
            "open_url" => {
                let u = act.url.trim();
                if !(u.starts_with("http://") || u.starts_with("https://")) {
                    return Ok(crate::i18n::tr(
                        "[FAIL] open_url requires http:// or https://.",
                        "[실패] open_url은 http:// 또는 https:// 주소만 허용됩니다.",
                    )
                    .into());
                }
                if self.is_mac_host() {
                    self.send_remote_key_spec("ctrl+l");
                    std::thread::sleep(Duration::from_millis(120));
                    self.send_remote_text(u);
                    std::thread::sleep(Duration::from_millis(60));
                    self.send_remote_key_spec("enter");
                } else {
                    self.send_remote_key_spec("win+r");
                    std::thread::sleep(Duration::from_millis(280));
                    self.send_remote_text(u);
                    std::thread::sleep(Duration::from_millis(80));
                    self.send_remote_key_spec("enter");
                }
                Ok(format!("{}: {u}", crate::i18n::tr("Remote URL", "원격 URL 열기")))
            }
            "focus_window" => {
                if let Some(plan) =
                    crate::mobile_ai::plan_remote_focus_known_app(&act.title, self.is_mac_host())
                {
                    Ok(self.execute_remote_app_plan(&plan))
                } else {
                    Ok(crate::i18n::tr(
                        "[FAIL] focus_window by title is unavailable in remote viewer mode. Click its taskbar icon or use open_app / alt+tab.",
                        "[실패] 원격 뷰어 모드에서는 창 제목 직접 전환이 불가합니다. 작업표시줄 아이콘을 click하거나 open_app / alt+tab을 사용하세요.",
                    )
                    .into())
                }
            }
            "click_element" | "inspect_ui" | "search_files" | "open_path" | "clipboard_read"
            | "clipboard_write" => Ok(format!(
                "{} ({})",
                crate::i18n::tr(
                    "[FAIL] Local-only tool unavailable in remote viewer mode — use click(x,y), open_app, open_url, type, or key instead",
                    "[실패] 원격 뷰어 모드에서는 지원되지 않는 로컬 전용 도구입니다 — 화면 좌표 click(x,y), open_app, open_url, type, key를 사용하세요",
                ),
                act.action
            )),
            _ => Ok(act.message.clone()),
        }
    }

    fn release_all(&self) {
        self.shared.release_all_remote();
    }

    fn set_overlay_banner(&self, text: &str) {
        if text.trim().is_empty() {
            *self.shared.switch_banner.lock().unwrap() = None;
        } else {
            self.shared
                .set_switch_banner(text.to_owned(), Duration::from_secs(4));
        }
        let hwnd = self.shared.hwnd_raw.load(Ordering::Relaxed) as HWND;
        if !hwnd.is_null() {
            unsafe {
                PostMessageW(hwnd, WM_APP_HUD, 0, 0);
            }
        }
    }
}

#[allow(dead_code)]
fn _keep_imports(_: HashMap<u32, u32>, _: AppConfig, _: SocketAddr) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_shift_i_triggers_open_ai_assistant() {
        assert_eq!(
            match_local_viewer_hotkey(b'I' as u16, 0x17, false, true, false, true, false, true, true),
            Some(LocalViewerAction::OpenAiAssistant)
        );
        assert_eq!(
            LocalViewerAction::from_wparam(LocalViewerAction::OpenAiAssistant.to_wparam()),
            Some(LocalViewerAction::OpenAiAssistant)
        );
    }

    #[test]
    fn smart_fit_accounts_for_toolbar_and_work_area_without_letterbox() {
        // 1920x1200 screen with 48px taskbar -> work area 1920x1152; nc=(16,39), bar=34.
        let r = compute_fitted_window_rect(
            0, 0, 1920, 1152, 16, 39, 34, 1920, 1080, 1280, 720, WindowSizePreset::SmartFit,
        );
        let outer_w = r.right - r.left;
        let outer_h = r.bottom - r.top;
        let vid_w = outer_w - 16;
        let vid_h = outer_h - 39 - 34;

        assert!(r.left >= 0 && r.top >= 0 && r.right <= 1920 && r.bottom <= 1152);
        let aspect = vid_w as f64 / vid_h as f64;
        assert!((aspect - (16.0 / 9.0)).abs() < 0.01, "aspect={aspect}");
        assert!(vid_h <= ((1152 - 39 - 34) as f64 * 0.91) as i32);
    }

    #[test]
    fn smart_fit_uses_pixel_perfect_1to1_on_larger_monitor() {
        // 2560x1600 monitor (work 2560x1528), 150% DPI bar=51, nc=(24,58); remote 1920x1080.
        let r = compute_fitted_window_rect(
            0, 0, 2560, 1528, 24, 58, 51, 1920, 1080, 1280, 720, WindowSizePreset::SmartFit,
        );
        assert_eq!((r.right - r.left) - 24, 1920);
        assert_eq!((r.bottom - r.top) - 58 - 51, 1080);
    }

    #[test]
    fn max_fit_and_trim_current_stay_inside_work_area() {
        let max_r = compute_fitted_window_rect(
            100, 40, 1920, 1152, 16, 39, 34, 1920, 1080, 1280, 720, WindowSizePreset::MaxFit,
        );
        assert!(max_r.left >= 100 && max_r.top >= 40);
        assert!(max_r.right <= 100 + 1920 && max_r.bottom <= 40 + 1152);

        // User dragged window to a tall square 1200x1000 -> TrimCurrent removes top/bottom black bars.
        let trim_r = compute_fitted_window_rect(
            0, 0, 1920, 1152, 16, 39, 34, 1920, 1080, 1200, 1000, WindowSizePreset::TrimCurrent,
        );
        let vid_w = (trim_r.right - trim_r.left) - 16;
        let vid_h = (trim_r.bottom - trim_r.top) - 39 - 34;
        assert_eq!(vid_w, 1200);
        assert_eq!(vid_h, 675); // exact 16:9 for width 1200!
    }

    #[test]
    fn resolve_requested_codec_respects_local_decoder_support() {
        // ZBook-like Windows 11 PC: AV1 + H.264 exposed, no Win32 HEVC decoder MFT.
        assert_eq!(resolve_requested_codec(CodecChoice::Hevc, false, true), VideoCodec::Av1);
        assert_eq!(resolve_requested_codec(CodecChoice::Auto, false, true), VideoCodec::Av1);
        assert_eq!(resolve_requested_codec(CodecChoice::H264, false, true), VideoCodec::H264);

        // H.264-only Windows PC: never requests HEVC or AV1.
        assert_eq!(resolve_requested_codec(CodecChoice::Hevc, false, false), VideoCodec::H264);
        assert_eq!(resolve_requested_codec(CodecChoice::Av1, false, false), VideoCodec::H264);
        assert_eq!(resolve_requested_codec(CodecChoice::Auto, false, false), VideoCodec::H264);

        // Full-capability Windows PC (Surface RTX): honors HEVC & AV1.
        assert_eq!(resolve_requested_codec(CodecChoice::Hevc, true, true), VideoCodec::Hevc);
        assert_eq!(resolve_requested_codec(CodecChoice::Av1, true, true), VideoCodec::Av1);
    }

    #[test]
    fn short_host_label_truncates_unicode_names_cleanly() {
        assert_eq!(short_host_label("맥미니"), "맥미니 ▾");
        assert_eq!(short_host_label("서피스 랩탑 울트라"), "서피스 랩탑 울트라 ▾");
        assert_eq!(
            short_host_label("VeryLongWorkstationName2026"),
            "VeryLongWork… ▾"
        );
    }

    #[test]
    fn normalize_win32_key_handles_shifts_and_korean_hangul() {
        assert_eq!(normalize_win32_key(VK_SHIFT, 0x2A, false, false), (VK_LSHIFT, 0x2A, false));
        assert_eq!(normalize_win32_key(VK_SHIFT, 0x36, true, false), (VK_RSHIFT, 0x36, false));
        assert_eq!(normalize_win32_key(VK_SHIFT, 0x36, false, false), (VK_RSHIFT, 0x36, false));
        assert_eq!(normalize_win32_key(VK_HANGUL, 0x38, true, true), (VK_HANGUL, 0, false));
        assert_eq!(normalize_win32_key(0xFF, 0x72, false, false), (VK_HANGUL, 0, false));
        assert_eq!(normalize_win32_key(0xFF, 0xF2, true, false), (VK_HANGUL, 0, false));
        assert_eq!(normalize_win32_key(0xFF, 0x71, true, false), (VK_HANJA, 0, false));
        // Korean 101-key Type 1 E0 38 must NEVER leak VK_RMENU (macOS Right Option) even if
        // active thread HKL is en-US or Windows TSF emits VK_MENU / VK_PROCESSKEY!
        assert_eq!(normalize_win32_key(VK_MENU, 0x38, true, true), (VK_HANGUL, 0, false));
        assert_eq!(normalize_win32_key(VK_RMENU, 0x38, true, true), (VK_HANGUL, 0, false));
        assert_eq!(normalize_win32_key(VK_PROCESSKEY, 0x38, true, false), (VK_HANGUL, 0, false));
        // Left Alt on Korean Type 1 MUST remain Left Alt!
        assert_eq!(normalize_win32_key(VK_MENU, 0x38, false, true), (VK_LMENU, 0x38, false));
        // Right Alt / AltGr on US/European layouts MUST remain Right Alt!
        assert_eq!(normalize_win32_key(VK_MENU, 0x38, true, false), (VK_RMENU, 0x38, true));
        assert_eq!(normalize_win32_key(VK_HANJA, 0x1D, true, true), (VK_HANJA, 0, false));
        assert_eq!(normalize_win32_key(VK_CONTROL, 0x1D, true, true), (VK_RCONTROL, 0x1D, true));
        assert_eq!(normalize_win32_key(VK_CONTROL, 0x1D, false, false), (VK_LCONTROL, 0x1D, false));
        assert_eq!(normalize_win32_key(VK_LWIN, 0x5B, false, false), (VK_LWIN, 0x5B, true));
        assert_eq!(normalize_win32_key(VK_RWIN, 0x5C, false, false), (VK_RWIN, 0x5C, true));

        // Verify hangul_saw_down helper handles normal down->up, keyup-only 0xF2, and reset.
        let saw_down = AtomicBool::new(false);
        assert!(!should_synthesize_hangul_down(&saw_down, true));
        assert!(!should_synthesize_hangul_down(&saw_down, false));
        assert!(should_synthesize_hangul_down(&saw_down, false));
        assert!(should_synthesize_hangul_down(&saw_down, false));
        assert!(!should_synthesize_hangul_down(&saw_down, true));
        saw_down.store(false, Ordering::Relaxed);
        assert!(should_synthesize_hangul_down(&saw_down, false));
    }

    #[test]
    fn vk_bitmap_and_local_hotkey_routing_respect_pointer_over_remote() {
        let map = [const { AtomicU64::new(0) }; 4];
        assert!(!vk_bit_any(&map));
        for &vk in &[0x00u16, VK_HANGUL, VK_LMENU, VK_LWIN, VK_LSHIFT, VK_RMENU, 0xFF] {
            assert!(!vk_bit_set(&map, vk, true));
            assert!(vk_bit_get(&map, vk));
            assert!(vk_bit_set(&map, vk, true));
        }
        assert!(vk_bit_any(&map));
        assert!(vk_bit_set(&map, VK_LWIN, false));
        assert!(!vk_bit_get(&map, VK_LWIN));
        assert!(vk_bit_get(&map, VK_LSHIFT));
        vk_bit_clear_all(&map);
        assert!(!vk_bit_any(&map));

        // Alt+F4 goes to the remote Host when pointer is over the remote screen, and closes the
        // local viewer only when pointer is outside the remote video viewport!
        assert_eq!(
            match_local_viewer_hotkey(VK_F4, 0x3E, false, false, true, false, false, true, true),
            None
        );
        assert_eq!(
            match_local_viewer_hotkey(VK_F4, 0x3E, false, false, true, false, false, true, false),
            Some(LocalViewerAction::CloseViewer)
        );

        // System shortcuts (Win, Win+E, Alt+Tab, Ctrl+Esc, Ctrl+C) pass straight to remote Host.
        assert_eq!(
            match_local_viewer_hotkey(VK_LWIN, 0x5B, true, false, false, false, false, true, true),
            None
        );
        assert_eq!(
            match_local_viewer_hotkey(b'E' as u16, 0x12, false, false, false, false, false, true, true),
            None
        );
        assert_eq!(
            match_local_viewer_hotkey(VK_TAB, 0x0F, false, false, true, false, false, true, true),
            None
        );
        assert_eq!(
            match_local_viewer_hotkey(VK_ESCAPE, 0x01, false, true, false, false, false, true, true),
            None
        );

        // European AltGr (synthetic LCtrl + RAlt) MUST NOT trigger Ctrl+Alt viewer/KVM hotkeys!
        assert_eq!(
            match_local_viewer_hotkey(b'7' as u16, 0x08, false, true, true, false, true, true, true),
            None
        );
        assert_eq!(
            match_local_viewer_hotkey(VK_OEM_4, 0x1A, false, true, true, false, true, true, true),
            None
        );
        assert_eq!(
            match_local_viewer_hotkey(b'F' as u16, 0x21, false, true, true, false, true, true, true),
            None
        );
        // Real Ctrl+Alt+1..9 still triggers KVM host switch!
        assert_eq!(
            match_local_viewer_hotkey(b'7' as u16, 0x08, false, true, true, false, false, true, true),
            Some(LocalViewerAction::SwitchHost(HostSwitchAction::Index(6)))
        );

        // AltGr release order (`LCtrl Up` first, then `0xE038 Up` while `rmenu_phys_down == true`)
        // must resolve `0xE038 Up` as `VK_RMENU` (`false`), never `VK_HANGUL`, even if Korean is installed!
        assert!(!resolve_e038_is_hangul(true, 0x38, false, true, false, || true));
        assert!(resolve_e038_is_hangul(true, 0x38, false, false, true, || false));
        assert!(resolve_e038_is_hangul(true, 0x38, true, false, false, || true));

        // Process integrity RID query works cleanly on live Windows tokens.
        assert!(unsafe { handle_integrity_rid(GetCurrentProcess()) }.is_some());

        // Dedicated Computer Mirror & Software-KVM hotkeys still match and round-trip cleanly.
        let actions = [
            LocalViewerAction::CloseViewer,
            LocalViewerAction::ToggleControl,
            LocalViewerAction::SmartFit,
            LocalViewerAction::ToggleToolbar { release_mods: false },
            LocalViewerAction::ToggleToolbar { release_mods: true },
            LocalViewerAction::OpenSettings,
            LocalViewerAction::MaxFit,
            LocalViewerAction::ToggleFullscreen { release_mods: false },
            LocalViewerAction::ToggleFullscreen { release_mods: true },
            LocalViewerAction::ToggleHud,
            LocalViewerAction::ToggleAudio,
            LocalViewerAction::OpenFileTransfer,
            LocalViewerAction::CycleMonitor,
            LocalViewerAction::SwitchHost(HostSwitchAction::TogglePrevious),
            LocalViewerAction::SwitchHost(HostSwitchAction::Prev),
            LocalViewerAction::SwitchHost(HostSwitchAction::Next),
            LocalViewerAction::SwitchHost(HostSwitchAction::Index(0)),
            LocalViewerAction::SwitchHost(HostSwitchAction::Index(8)),
            LocalViewerAction::ZoomIn,
            LocalViewerAction::ZoomOut,
            LocalViewerAction::ZoomReset,
        ];
        for act in actions {
            assert_eq!(LocalViewerAction::from_wparam(act.to_wparam()), Some(act));
        }
        assert_eq!(
            match_local_viewer_hotkey(VK_OEM_3, 0x29, false, true, true, false, false, true, true),
            Some(LocalViewerAction::SwitchHost(HostSwitchAction::TogglePrevious))
        );
        assert_eq!(
            match_local_viewer_hotkey(VK_F8, 0x42, false, false, false, false, false, true, true),
            Some(LocalViewerAction::ToggleControl)
        );
    }

    #[test]
    fn key_window_reset_zeroes_sequence_and_clears_pending() {
        let mut kw = KeyWindow::new();
        kw.seq = 42;
        kw.pending.push_back((
            42,
            KeyEvent {
                flags: KEY_FLAG_DOWN,
                scancode: 0x2A,
                vk: VK_LSHIFT,
            },
        ));
        kw.reset();
        assert_eq!(kw.seq, 0);
        assert!(kw.pending.is_empty());
    }

    #[test]
    fn ll_hook_passthrough_ring_handles_multi_key_fifo_slow_drain_and_eviction() {
        let ring: [AtomicU64; LL_PASSTHROUGH_RING_LEN] =
            [const { AtomicU64::new(0) }; LL_PASSTHROUGH_RING_LEN];
        let idx = AtomicU32::new(0);
        let push_token = |t: u32, scan: u8, down: bool| {
            let slot = (idx.fetch_add(1, Ordering::AcqRel) as usize) & (LL_PASSTHROUGH_RING_LEN - 1);
            ring[slot].store(pack_ll_passthrough_token(t, scan, down), Ordering::Release);
        };

        // Never hooked / blocked before first pass-through:
        assert!(!consume_ll_passthrough_proof(
            false,
            1000,
            0x1E,
            true,
            &ring,
            idx.load(Ordering::Acquire),
            500,
            500
        ));
        assert!(!consume_ll_passthrough_proof(
            true,
            1000,
            0x1E,
            true,
            &ring,
            idx.load(Ordering::Acquire),
            500,
            0
        ));

        // 1. Multi-key FIFO burst (`Shift` Down @ t=1000, `A` Down @ t=1005, `A` Up @ t=1045)
        // queued BEFORE Thread 0 drains event #1 (`msg_time = 1000 < latest 1045`), AND drained
        // after a 650ms Thread 0 modal/paint stall (`now_epoch = 1650`, `last_pass = 1000`):
        push_token(1000, 0x2A, true);
        push_token(1005, 0x1E, true);
        push_token(1045, 0x1E, false);
        let w1 = idx.load(Ordering::Acquire);

        assert!(consume_ll_passthrough_proof(
            true, 1000, 0x2A, true, &ring, w1, 1650, 1000
        ));
        assert!(consume_ll_passthrough_proof(
            true, 1005, 0x1E, true, &ring, w1, 1651, 1000
        ));
        assert!(consume_ll_passthrough_proof(
            true, 1045, 0x1E, false, &ring, w1, 1652, 1000
        ));

        // Once consumed, a subsequent keypress after silent hook eviction (even 10ms later or
        // with the exact same scancode/tick!) is NOT falsely treated as alive:
        assert!(!consume_ll_passthrough_proof(
            true, 1010, 0x1E, true, &ring, w1, 1655, 1000
        ));

        // 2. Valid `msg_time == 0` at 32-bit `GetMessageTime()` 49.7-day wraparound:
        push_token(0xFFFF_FFF8, 0x1C, true);
        push_token(0, 0x1C, false);
        let w2 = idx.load(Ordering::Acquire);
        assert!(consume_ll_passthrough_proof(
            true,
            0x0000_0004,
            0x1C,
            true,
            &ring,
            w2,
            2015,
            2000
        ));
        assert!(consume_ll_passthrough_proof(
            true, 0, 0x1C, false, &ring, w2, 2020, 2000
        ));

        // 3. Stale token older than 10s epoch guard is rejected (prevents 49.7-day tick aliasing):
        push_token(5000, 0x39, true);
        let w3 = idx.load(Ordering::Acquire);
        assert!(!consume_ll_passthrough_proof(
            true, 5000, 0x39, true, &ring, w3, 15_001, 5000
        ));
    }
}
