//! Computer Mirror v2.0 Native Zero-Copy macOS Viewer (Apple Silicon & Intel).
//!
//! Connects seamlessly from macOS to Windows (x64 & ARM64), macOS, and Ubuntu Linux hosts:
//! - Hardware `VideoToolbox` HEVC / H.264 decode -> Zero-Copy `IOSurface` `CALayer` display
//! - Native 48 kHz stereo `AudioToolbox` `AudioQueue` playback (zero virtual drivers)
//! - Full keyboard/mouse input with host-aware Cmd/Ctrl mapping & `NSPasteboard` clipboard sync
//! - Finder Drag & Drop + `NSOpenPanel` upload + interactive remote download over `CMF2` TCP `48762`
//! - Native AppKit host launcher (`Connect` / `+ Add Host`) with live RTT probing.

use crate::audio::{AudioJitterBuffer, AUDIO_FRAME_I16_COUNT};
use crate::config::{AppConfig, CodecChoice, HostTarget};
use crate::desktop_ai::{launch_or_focus_desktop_ai, ViewerAiBridge, ViewerBridgeHandler};
use crate::file_transfer::{default_local_download_dir, format_bytes, TransferProgress};
use crate::mobile_ai::{execute_action_via_viewer, ParsedAiAction};
use crate::mobile_ws::json_escape;
use crate::protocol::{fnv1a_64, ClipboardFormat, KeyEvent, VideoCodec};
use crate::viewer_core::{
    probe_host_rtt, resolve_host_switch, CoreViewerOptions, HostSwitchAction, ViewerCoreSession,
    ViewerCoreState, ViewerExit, ViewerWindowState,
};
use std::ffi::{c_char, c_void, CStr, CString};
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const CM_MAC_ACT_TOGGLE_CONTROL: u32 = 1;
const CM_MAC_ACT_TOGGLE_AUDIO: u32 = 2;
const CM_MAC_ACT_TOGGLE_HUD: u32 = 3;
const CM_MAC_ACT_SWITCH_MONITOR: u32 = 4;
const CM_MAC_ACT_UPLOAD_FILES: u32 = 5;
const CM_MAC_ACT_DOWNLOAD_FILES: u32 = 6;
const CM_MAC_ACT_TOGGLE_FULLSCR: u32 = 7;
const CM_MAC_ACT_TOGGLE_AI: u32 = 8;
const CM_MAC_ACT_SWITCH_HOST_TOGGLE: u32 = 100;
const CM_MAC_ACT_SWITCH_HOST_PREV: u32 = 101;
const CM_MAC_ACT_SWITCH_HOST_NEXT: u32 = 102;
const CM_MAC_ACT_SWITCH_HOST_PICK: u32 = 103;
const CM_MAC_ACT_SWITCH_HOST_BASE: u32 = 200;

#[repr(C)]
#[derive(Clone, Copy)]
struct CmMacViewerCallbacks {
    ctx: *mut c_void,
    on_mouse: extern "C" fn(*mut c_void, u16, u16, u8, i16, i16),
    on_key: extern "C" fn(*mut c_void, u8, u16, u16),
    on_release_all: extern "C" fn(*mut c_void),
    on_action: extern "C" fn(*mut c_void, u32),
    on_drop_files: extern "C" fn(*mut c_void, *const *const c_char, usize),
    on_closed: extern "C" fn(*mut c_void),
    is_macos_host: extern "C" fn(*mut c_void) -> u8,
}

extern "C" {
    // From src/mac_viewer_native.m
    fn cm_mac_decoder_create(codec: u8) -> *mut c_void;
    fn cm_mac_decoder_destroy(dec: *mut c_void);
    fn cm_mac_decoder_name(dec: *mut c_void, out_buf: *mut c_char, out_len: usize);
    fn cm_mac_decoder_decode_annexb(
        dec: *mut c_void,
        data: *const u8,
        len: usize,
        out_decode_us: *mut u32,
        out_w: *mut u32,
        out_h: *mut u32,
    ) -> *mut c_void;
    fn cm_mac_pixel_buffer_release(pb: *mut c_void);
    fn cm_mac_pixel_buffer_to_jpeg(
        pb: *mut c_void,
        max_w: u32,
        quality: f32,
        out_ptr: *mut *mut u8,
        out_len: *mut usize,
    ) -> u8;

    fn cm_mac_audio_player_create() -> *mut c_void;
    fn cm_mac_audio_player_push(p: *mut c_void, samples: *const i16, count: usize);
    fn cm_mac_audio_player_destroy(p: *mut c_void);

    fn cm_mac_viewer_create(
        title: *const c_char,
        cbs: CmMacViewerCallbacks,
        has_multi_hosts: u8,
        use_rect: u8,
        rx: i32,
        ry: i32,
        rw: i32,
        rh: i32,
        start_fullscreen: u8,
    ) -> *mut c_void;
    fn cm_mac_viewer_get_frame(
        w: *mut c_void,
        out_x: *mut i32,
        out_y: *mut i32,
        out_w: *mut i32,
        out_h: *mut i32,
        out_fullscreen: *mut u8,
    );
    fn cm_mac_viewer_present(w: *mut c_void, pb_retained: *mut c_void);
    fn cm_mac_viewer_set_hud(w: *mut c_void, text: *const c_char, visible: u8);
    fn cm_mac_viewer_toggle_fullscreen(w: *mut c_void);
    fn cm_mac_viewer_close(w: *mut c_void);
    fn cm_mac_viewer_run_loop();
    fn cm_mac_viewer_destroy(w: *mut c_void);

    fn cm_mac_pick_upload_files(out_count: *mut usize) -> *mut c_char;
    fn cm_mac_show_alert(title: *const c_char, message: *const c_char, is_error: u8);
    fn cm_mac_pick_host_dialog(
        labels: *const *const c_char,
        count: usize,
        out_name: *mut c_char,
        out_name_cap: usize,
        out_os: *mut c_char,
        out_os_cap: usize,
        out_ip: *mut c_char,
        out_ip_cap: usize,
        out_psk: *mut c_char,
        out_psk_cap: usize,
    ) -> i32;
    fn cm_mac_pick_list_item(
        title: *const c_char,
        subtitle: *const c_char,
        items: *const *const c_char,
        count: usize,
    ) -> i32;

    // Shared clipboard & memory helpers already exported by src/mac_native.m
    fn cm_mac_clipboard_change_count() -> i64;
    fn cm_mac_clipboard_read(
        out_fmt: *mut u8,
        out_ptr: *mut *mut u8,
        out_len: *mut usize,
    ) -> u8;
    fn cm_mac_clipboard_write(fmt: u8, data: *const u8, len: usize) -> u8;
    fn cm_mac_free(ptr: *mut c_void);
}

struct SendPtr(*mut c_void);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

fn to_cstring_safe(s: &str) -> CString {
    if !s.as_bytes().contains(&0) {
        if let Ok(c) = CString::new(s) {
            return c;
        }
    }
    let clean: String = s.chars().filter(|&ch| ch != '\0').collect();
    CString::new(clean).unwrap_or_else(|_| CString::new("").unwrap())
}

struct MacUiCtx {
    state: Arc<ViewerCoreState>,
    win: Mutex<Option<SendPtr>>,
    hud_visible: AtomicBool,
    file_status: Mutex<Option<(String, Instant)>>,
    targets: Vec<HostTarget>,
    current_target_idx: Option<usize>,
    previous_target_idx: Option<usize>,
    switch_target: Mutex<Option<usize>>,
    ai_snapshot_pending: AtomicBool,
    ai_snapshot_req: Mutex<Option<mpsc::SyncSender<Result<Vec<u8>, String>>>>,
}

struct MacViewerAiHandler {
    ctx: Arc<MacUiCtx>,
    host_name: String,
}

impl ViewerBridgeHandler for MacViewerAiHandler {
    fn info_json(&self) -> String {
        let host_os = self
            .ctx
            .current_target_idx
            .and_then(|i| self.ctx.targets.get(i))
            .map(|t| t.os.clone())
            .unwrap_or_else(|| {
                if self.ctx.state.is_macos_host() {
                    "macOS".into()
                } else {
                    "Windows".into()
                }
            });
        let connected = self.ctx.state.telemetry.connected.load(Ordering::Relaxed);
        let control = self.ctx.state.control_enabled.load(Ordering::Relaxed);
        format!(
            "{{\"ok\":true,\"host_name\":\"{}\",\"host_os\":\"{}\",\"connected\":{connected},\"control_enabled\":{control}}}",
            json_escape(&self.host_name),
            json_escape(&host_os),
        )
    }

    fn capture_snapshot_jpeg(&self) -> Result<Vec<u8>, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        *self.ctx.ai_snapshot_req.lock().unwrap() = Some(tx);
        self.ctx.ai_snapshot_pending.store(true, Ordering::Release);
        self.ctx.state.request_idr();
        match rx.recv_timeout(Duration::from_millis(2500)) {
            Ok(res) => res,
            Err(_) => {
                self.ctx.ai_snapshot_pending.store(false, Ordering::Release);
                let _ = self.ctx.ai_snapshot_req.lock().unwrap().take();
                Err(crate::i18n::tr(
                    "Timed out waiting for macOS viewer snapshot",
                    "macOS 뷰어 스냅샷 대기 시간 초과",
                )
                .into())
            }
        }
    }

    fn execute_action(&self, act: &ParsedAiAction) -> Result<String, String> {
        if !self.ctx.state.control_enabled.load(Ordering::Relaxed) {
            return Err(crate::i18n::tr(
                "Viewer is in View-Only mode. Press F8 to switch to Control mode.",
                "뷰어가 '보기 전용' 모드입니다. F8을 눌러 조작 모드로 전환해 주세요.",
            )
            .into());
        }
        execute_action_via_viewer(&self.ctx.state, act);
        Ok(act.action.clone())
    }

    fn release_all(&self) {
        self.ctx.state.release_all();
    }

    fn set_overlay_banner(&self, text: &str) {
        if text.trim().is_empty() {
            *self.ctx.file_status.lock().unwrap() = None;
        } else {
            self.ctx.set_file_banner(text.to_owned());
        }
    }
}

impl MacUiCtx {
    fn set_file_banner(&self, msg: String) {
        *self.file_status.lock().unwrap() = Some((msg, Instant::now() + Duration::from_secs(6)));
    }

    fn start_upload(self: &Arc<Self>, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let ctx = self.clone();
        std::thread::spawn(move || {
            let mut client = match ctx.state.connect_file_client() {
                Ok(c) => c,
                Err(e) => {
                    ctx.set_file_banner(format!("Upload error: {e}"));
                    return;
                }
            };
            let dest_dir = client.host_dirs.default_recv_dir.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            ctx.set_file_banner(format!("Uploading {} item(s)...", paths.len()));
            let ctx_prog = ctx.clone();
            let res = client.upload_paths(&paths, &dest_dir, &cancel, &mut |p: TransferProgress| {
                let pct = if p.total_bytes > 0 {
                    (p.done_bytes * 100) / p.total_bytes
                } else {
                    100
                };
                ctx_prog.set_file_banner(format!(
                    "Upload {pct}% ({}/{}) {}",
                    p.file_index, p.total_files, p.current_name
                ));
            });
            match res {
                Ok(summary) => {
                    ctx.set_file_banner(format!(
                        "Uploaded {} file(s) ({}) -> {dest_dir}",
                        summary.files_transferred,
                        format_bytes(summary.total_bytes)
                    ));
                }
                Err(e) => {
                    ctx.set_file_banner(format!("Upload failed: {e}"));
                }
            }
        });
    }

    fn start_download_picker(self: &Arc<Self>) {
        let ctx = self.clone();
        std::thread::spawn(move || {
            let mut client = match ctx.state.connect_file_client() {
                Ok(c) => c,
                Err(e) => {
                    show_alert("Computer Mirror · File Transfer", &format!("{e}"), true);
                    return;
                }
            };
            let mut cur_dir = client.host_dirs.default_recv_dir.clone();
            loop {
                if !ctx.state.running.load(Ordering::Acquire) {
                    return;
                }
                let listing = match client.list_dir(&cur_dir) {
                    Ok(v) => v,
                    Err(e) => {
                        if ctx.state.running.load(Ordering::Acquire) {
                            show_alert(
                                "Computer Mirror · File Transfer",
                                &format!("Failed to list {cur_dir}:\n{e}"),
                                true,
                            );
                        }
                        return;
                    }
                };
                cur_dir = listing.resolved_path.clone();
                let mut display: Vec<String> = Vec::with_capacity(listing.entries.len() + 1);
                display.push("[..] Parent folder".into());
                for e in &listing.entries {
                    if e.is_dir {
                        display.push(format!("[DIR] {}", e.name));
                    } else {
                        display.push(format!("{} ({})", e.name, format_bytes(e.size)));
                    }
                }
                let c_items: Vec<CString> = display.iter().map(|s| to_cstring_safe(s)).collect();
                let ptrs: Vec<*const c_char> = c_items.iter().map(|s| s.as_ptr()).collect();
                let c_title = to_cstring_safe("Download from Remote Host");
                let c_sub = to_cstring_safe(&format!("Remote folder: {cur_dir}"));
                if !ctx.state.running.load(Ordering::Acquire) {
                    return;
                }
                let idx = unsafe {
                    cm_mac_pick_list_item(c_title.as_ptr(), c_sub.as_ptr(), ptrs.as_ptr(), ptrs.len())
                };
                if idx < 0 || !ctx.state.running.load(Ordering::Acquire) {
                    return;
                }
                if idx == 0 {
                    if !listing.parent_path.is_empty() {
                        cur_dir = listing.parent_path;
                    }
                    continue;
                }
                let Some(entry) = listing.entries.get((idx - 1) as usize) else {
                    return;
                };
                if entry.is_dir {
                    cur_dir = entry.full_path.clone();
                    continue;
                }
                let local_dir = default_local_download_dir();
                let cancel = Arc::new(AtomicBool::new(false));
                let ctx_prog = ctx.clone();
                let res = client.download_paths(
                    &[entry.full_path.clone()],
                    &local_dir,
                    &cancel,
                    &mut |p: TransferProgress| {
                        let pct = if p.total_bytes > 0 {
                            (p.done_bytes * 100) / p.total_bytes
                        } else {
                            100
                        };
                        ctx_prog.set_file_banner(format!("Download {pct}% {}", p.current_name));
                    },
                );
                match res {
                    Ok(summary) => {
                        ctx.set_file_banner(format!(
                            "Downloaded {} file(s) ({}) -> {}",
                            summary.files_transferred,
                            format_bytes(summary.total_bytes),
                            local_dir.display()
                        ));
                    }
                    Err(e) => {
                        ctx.set_file_banner(format!("Download failed: {e}"));
                    }
                }
                return;
            }
        });
    }
}

extern "C" fn cb_mouse(
    raw: *mut c_void,
    x_norm: u16,
    y_norm: u16,
    buttons: u8,
    wv: i16,
    wh: i16,
) {
    if raw.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<MacUiCtx>) };
    ctx.state.send_mouse(x_norm, y_norm, buttons, wv, wh);
}

extern "C" fn cb_key(raw: *mut c_void, flags: u8, scancode: u16, vk: u16) {
    if raw.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<MacUiCtx>) };
    ctx.state.send_key(KeyEvent { flags, scancode, vk });
}

extern "C" fn cb_release_all(raw: *mut c_void) {
    if raw.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<MacUiCtx>) };
    ctx.state.release_all();
}

extern "C" fn cb_action(raw: *mut c_void, action_id: u32) {
    if raw.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<MacUiCtx>) };
    match action_id {
        CM_MAC_ACT_TOGGLE_CONTROL => {
            let next = !ctx.state.control_enabled.load(Ordering::Relaxed);
            if !next {
                ctx.state.release_all();
            }
            ctx.state.control_enabled.store(next, Ordering::Relaxed);
        }
        CM_MAC_ACT_TOGGLE_AUDIO => {
            let next = !ctx.state.audio_enabled.load(Ordering::Relaxed);
            ctx.state.audio_enabled.store(next, Ordering::Relaxed);
            ctx.state.send_host_policy();
        }
        CM_MAC_ACT_TOGGLE_HUD => {
            let next = !ctx.hud_visible.load(Ordering::Relaxed);
            ctx.hud_visible.store(next, Ordering::Relaxed);
        }
        CM_MAC_ACT_SWITCH_MONITOR => {
            ctx.state.switch_monitor();
        }
        CM_MAC_ACT_TOGGLE_FULLSCR => {
            if let Some(ref w) = *ctx.win.lock().unwrap() {
                unsafe { cm_mac_viewer_toggle_fullscreen(w.0) };
            }
        }
        CM_MAC_ACT_UPLOAD_FILES => {
            let mut count = 0usize;
            let raw_buf = unsafe { cm_mac_pick_upload_files(&mut count) };
            if !raw_buf.is_null() && count > 0 {
                let mut paths = Vec::with_capacity(count);
                let mut cursor = raw_buf as *const c_char;
                for _ in 0..count {
                    let s = unsafe { CStr::from_ptr(cursor) };
                    let len = s.to_bytes().len();
                    paths.push(PathBuf::from(s.to_string_lossy().into_owned()));
                    cursor = unsafe { cursor.add(len + 1) };
                }
                unsafe { cm_mac_free(raw_buf.cast()) };
                ctx.start_upload(paths);
            }
        }
        CM_MAC_ACT_DOWNLOAD_FILES => {
            ctx.start_download_picker();
        }
        CM_MAC_ACT_TOGGLE_AI => {
            ctx.state.release_all();
            launch_or_focus_desktop_ai(true);
        }
        CM_MAC_ACT_SWITCH_HOST_TOGGLE
        | CM_MAC_ACT_SWITCH_HOST_PREV
        | CM_MAC_ACT_SWITCH_HOST_NEXT
        | CM_MAC_ACT_SWITCH_HOST_BASE..=208 => {
            let action = match action_id {
                CM_MAC_ACT_SWITCH_HOST_TOGGLE => HostSwitchAction::TogglePrevious,
                CM_MAC_ACT_SWITCH_HOST_PREV => HostSwitchAction::Prev,
                CM_MAC_ACT_SWITCH_HOST_NEXT => HostSwitchAction::Next,
                id => HostSwitchAction::Index((id - CM_MAC_ACT_SWITCH_HOST_BASE) as usize),
            };
            if let Some(next_idx) = resolve_host_switch(
                action,
                ctx.targets.len(),
                ctx.current_target_idx,
                ctx.previous_target_idx,
            ) {
                ctx.state.release_all();
                *ctx.switch_target.lock().unwrap() = Some(next_idx);
                if let Some(ref w) = *ctx.win.lock().unwrap() {
                    unsafe { cm_mac_viewer_close(w.0) };
                }
            }
        }
        CM_MAC_ACT_SWITCH_HOST_PICK => {
            if ctx.targets.len() >= 2 {
                ctx.state.release_all();
                let labels: Vec<String> = ctx
                    .targets
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let cur = if Some(i) == ctx.current_target_idx {
                            " [Current]"
                        } else {
                            ""
                        };
                        let hk = if i < 9 {
                            format!(" (Ctrl+Opt+{})", i + 1)
                        } else {
                            String::new()
                        };
                        format!("{}. {} ({}) — {}{}{}", i + 1, t.name, t.os, t.ip, hk, cur)
                    })
                    .collect();
                let c_items: Vec<CString> = labels.iter().map(|s| to_cstring_safe(s)).collect();
                let ptrs: Vec<*const c_char> = c_items.iter().map(|s| s.as_ptr()).collect();
                let c_title = to_cstring_safe("Switch Remote Host (KVM)");
                let c_sub = to_cstring_safe("Tip: Press Ctrl+Option+` to toggle with previous host, or Ctrl+Option+1..9.");
                let picked = unsafe {
                    cm_mac_pick_list_item(c_title.as_ptr(), c_sub.as_ptr(), ptrs.as_ptr(), ptrs.len())
                };
                if picked >= 0 {
                    let next_idx = picked as usize;
                    if next_idx < ctx.targets.len() && Some(next_idx) != ctx.current_target_idx {
                        *ctx.switch_target.lock().unwrap() = Some(next_idx);
                        if let Some(ref w) = *ctx.win.lock().unwrap() {
                            unsafe { cm_mac_viewer_close(w.0) };
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

extern "C" fn cb_drop_files(raw: *mut c_void, paths: *const *const c_char, count: usize) {
    if raw.is_null() || paths.is_null() || count == 0 {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<MacUiCtx>) };
    let slice = unsafe { std::slice::from_raw_parts(paths, count) };
    let collected: Vec<PathBuf> = slice
        .iter()
        .filter(|&&p| !p.is_null())
        .map(|&p| PathBuf::from(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()))
        .collect();
    ctx.start_upload(collected);
}

extern "C" fn cb_closed(raw: *mut c_void) {
    if raw.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<MacUiCtx>) };
    ctx.state.stop();
}

extern "C" fn cb_is_macos_host(raw: *mut c_void) -> u8 {
    if raw.is_null() {
        return 0;
    }
    let ctx = unsafe { &*(raw as *const Arc<MacUiCtx>) };
    ctx.state.is_macos_host() as u8
}

pub fn show_alert(title: &str, msg: &str, is_error: bool) {
    let ct = to_cstring_safe(title);
    let cm = to_cstring_safe(msg);
    unsafe { cm_mac_show_alert(ct.as_ptr(), cm.as_ptr(), is_error as u8) };
}

/// Interactive native macOS Host Launcher with RTT probes and `+ Add Host`.
pub fn choose_host_mac(cfg: &mut AppConfig, cfg_path: Option<&Path>) -> Option<usize> {
    loop {
        let remote_indices = cfg.remote_target_indices();
        let mut labels: Vec<String> = Vec::with_capacity(remote_indices.len());
        for &real_idx in &remote_indices {
            let t = &cfg.targets[real_idx];
            let rtt = t
                .lan_ip
                .and_then(|lan| probe_host_rtt(lan, t.port, Duration::from_millis(100)))
                .or_else(|| probe_host_rtt(t.ip, t.port, Duration::from_millis(220)));
            let badge = match rtt {
                Some(ms) => format!("● {ms} ms"),
                None => "offline/idle".into(),
            };
            labels.push(format!("{} ({}) — {} [{}]", t.name, t.os, t.ip, badge));
        }
        let c_labels: Vec<CString> = labels
            .iter()
            .map(|s| CString::new(s.as_str()).unwrap_or_else(|_| CString::new("Host").unwrap()))
            .collect();
        let ptrs: Vec<*const c_char> = c_labels.iter().map(|s| s.as_ptr()).collect();

        let mut name_buf = [0 as c_char; 128];
        let mut os_buf = [0 as c_char; 64];
        let mut ip_buf = [0 as c_char; 64];
        let mut psk_buf = [0 as c_char; 128];

        let res = unsafe {
            cm_mac_pick_host_dialog(
                if ptrs.is_empty() {
                    std::ptr::null()
                } else {
                    ptrs.as_ptr()
                },
                ptrs.len(),
                name_buf.as_mut_ptr(),
                name_buf.len(),
                os_buf.as_mut_ptr(),
                os_buf.len(),
                ip_buf.as_mut_ptr(),
                ip_buf.len(),
                psk_buf.as_mut_ptr(),
                psk_buf.len(),
            )
        };
        if res >= 0 {
            if let Some(&real_idx) = remote_indices.get(res as usize) {
                return Some(real_idx);
            }
        }
        if res == -2 {
            let name = unsafe { CStr::from_ptr(name_buf.as_ptr()) }
                .to_string_lossy()
                .trim()
                .to_owned();
            let os = unsafe { CStr::from_ptr(os_buf.as_ptr()) }
                .to_string_lossy()
                .trim()
                .to_owned();
            let ip_s = unsafe { CStr::from_ptr(ip_buf.as_ptr()) }
                .to_string_lossy()
                .trim()
                .to_owned();
            let psk = unsafe { CStr::from_ptr(psk_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            let Ok(ip) = ip_s.parse::<Ipv4Addr>() else {
                show_alert(
                    "Invalid IP Address",
                    "Please enter a valid IPv4 address (e.g. 100.64.0.10 or 192.168.1.50).",
                    true,
                );
                continue;
            };
            let final_name = if name.is_empty() {
                ip.to_string()
            } else {
                name
            };
            let id = format!("host-{}", cfg.targets.len() + 1);
            cfg.targets.push(HostTarget {
                id,
                name: final_name,
                os: if os.is_empty() { "Windows".into() } else { os },
                ip,
                lan_ip: None,
                port: cfg.video_port,
                codec: CodecChoice::Auto,
                fps: cfg.fps,
                bitrate_mbps: cfg.bitrate_mbps,
                match_viewer_resolution: true,
                auth_psk: psk,
            });
            let mut disk = AppConfig::load_file_only(cfg_path);
            disk.targets = cfg.targets.clone();
            let _ = disk.save(cfg_path);
            return Some(cfg.targets.len() - 1);
        }
        return None;
    }
}

pub fn run_mac_viewer(opts: CoreViewerOptions) -> io::Result<ViewerExit> {
    let headless = opts.headless_bench_secs.is_some();
    let mut session = ViewerCoreSession::start(opts.clone())?;
    let (frame_rx, audio_rx) = session.take_receivers();
    let state = session.state.clone();
    if let Some(ws) = opts.window_state {
        state.control_enabled.store(ws.control_enabled, Ordering::Relaxed);
        state.audio_enabled.store(ws.audio_enabled, Ordering::Relaxed);
    }

    let initial_hud = opts.window_state.map(|ws| ws.hud_visible).unwrap_or(true);
    let has_multi_hosts = !headless && opts.targets.len() >= 2;
    let ui_ctx = Arc::new(MacUiCtx {
        state: state.clone(),
        win: Mutex::new(None),
        hud_visible: AtomicBool::new(initial_hud),
        file_status: Mutex::new(None),
        targets: opts.targets.clone(),
        current_target_idx: opts.current_target_idx,
        previous_target_idx: opts.previous_target_idx,
        switch_target: Mutex::new(None),
        ai_snapshot_pending: AtomicBool::new(false),
        ai_snapshot_req: Mutex::new(None),
    });

    let _ai_bridge = if !headless {
        ViewerAiBridge::start(Arc::new(MacViewerAiHandler {
            ctx: ui_ctx.clone(),
            host_name: opts.host_name.clone(),
        }))
    } else {
        None
    };

    // Pin a boxed Arc clone for Objective-C callbacks (freed after window is destroyed).
    let raw_ctx: *mut Arc<MacUiCtx> = Box::into_raw(Box::new(ui_ctx.clone()));

    let win_ptr = if headless {
        None
    } else {
        let kvm_hint = if has_multi_hosts {
            "Ctrl+Opt+` Switch Host · "
        } else {
            ""
        };
        let title = CString::new(format!(
            "Computer Mirror v2 · {}  |  {kvm_hint}F8 Control · Ctrl+Shift+O HUD · Ctrl+Shift+T Upload · F11 Fullscreen",
            opts.host_name
        ))
        .unwrap_or_else(|_| CString::new("Computer Mirror v2").unwrap());
        let cbs = CmMacViewerCallbacks {
            ctx: raw_ctx.cast(),
            on_mouse: cb_mouse,
            on_key: cb_key,
            on_release_all: cb_release_all,
            on_action: cb_action,
            on_drop_files: cb_drop_files,
            on_closed: cb_closed,
            is_macos_host: cb_is_macos_host,
        };
        let (use_rect, rx, ry, rw, rh, start_fs) = match opts.window_state {
            Some(ws) => (1u8, ws.x, ws.y, ws.width, ws.height, ws.fullscreen as u8),
            None => (0u8, 0, 0, 0, 0, 0u8),
        };
        let w = unsafe {
            cm_mac_viewer_create(
                title.as_ptr(),
                cbs,
                has_multi_hosts as u8,
                use_rect,
                rx,
                ry,
                rw,
                rh,
                start_fs,
            )
        };
        if w.is_null() {
            unsafe { drop(Box::from_raw(raw_ctx)) };
            return Err(io::Error::other("Failed to create macOS viewer window"));
        }
        *ui_ctx.win.lock().unwrap() = Some(SendPtr(w));
        Some(SendPtr(w))
    };

    // Audio playback thread (AudioQueue 48 kHz stereo + 5ms jitter/FEC playout cadence)
    let audio_state = state.clone();
    let audio_thread = if headless {
        None
    } else {
        Some(std::thread::spawn(move || {
            let player = unsafe { cm_mac_audio_player_create() };
            if player.is_null() {
                return;
            }
            let mut jb = AudioJitterBuffer::new(0);
            let mut cur_sess_id = 0u64;
            let mut pcm = vec![0i16; AUDIO_FRAME_I16_COUNT];
            let mut next_tick = Instant::now();

            while audio_state.running.load(Ordering::Acquire) {
                let sess_id = audio_state
                    .active_session()
                    .map(|s| s.session_id)
                    .unwrap_or(0);
                if sess_id != cur_sess_id {
                    cur_sess_id = sess_id;
                    jb.reset(sess_id);
                }

                // Wait until next 5ms playout tick while ingesting incoming CMA2 packets immediately.
                loop {
                    let now = Instant::now();
                    if now >= next_tick {
                        break;
                    }
                    let wait = (next_tick - now).min(Duration::from_millis(5));
                    match audio_rx.recv_timeout(wait) {
                        Ok(raw) => {
                            if audio_state.audio_enabled.load(Ordering::Relaxed) {
                                jb.push_packet(&raw);
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            unsafe { cm_mac_audio_player_destroy(player) };
                            return;
                        }
                    }
                }
                while let Ok(raw) = audio_rx.try_recv() {
                    if audio_state.audio_enabled.load(Ordering::Relaxed) {
                        jb.push_packet(&raw);
                    }
                }

                jb.update_network_jitter_us(
                    audio_state.telemetry.jitter_us.load(Ordering::Relaxed),
                );
                if audio_state.audio_enabled.load(Ordering::Relaxed) {
                    jb.pull_frames(&mut pcm);
                    if !jb.is_priming() {
                        unsafe { cm_mac_audio_player_push(player, pcm.as_ptr(), pcm.len()) };
                    }
                }
                audio_state
                    .telemetry
                    .audio_buf_ms
                    .store(jb.buffered_ms(), Ordering::Relaxed);
                audio_state
                    .telemetry
                    .audio_fec_recovered
                    .store(jb.stats.fec_recovered, Ordering::Relaxed);

                next_tick += Duration::from_millis(5);
                let now = Instant::now();
                if next_tick + Duration::from_millis(20) < now {
                    next_tick = now;
                }
            }
            unsafe { cm_mac_audio_player_destroy(player) };
        }))
    };

    // Hardware VideoToolbox decode + zero-copy IOSurface presentation + HUD/clipboard thread
    let dec_ctx = ui_ctx.clone();
    let dec_thread = std::thread::spawn(move || {
        let mut decoder: *mut c_void = std::ptr::null_mut();
        let mut dec_codec: Option<VideoCodec> = None;
        let mut last_hud = Instant::now();
        let mut last_idr_req = Instant::now() - Duration::from_secs(1);
        let mut last_clip_cc = unsafe { cm_mac_clipboard_change_count() };
        let mut last_clip_written_hash = 0u64;
        let mut last_clip_poll = Instant::now();
        let mut clip_bridged = !opts.push_clipboard_on_connect;

        while dec_ctx.state.running.load(Ordering::Acquire) {
            if let Some(first) = frame_rx.recv_timeout(Duration::from_millis(25)).ok() {
                // Drain burst so we decode references cleanly and present only the newest frame!
                let mut batch = vec![first];
                while let Ok(more) = frame_rx.try_recv() {
                    batch.push(more);
                }

                let mut latest_pb: *mut c_void = std::ptr::null_mut();
                for frame in batch {
                    if dec_codec != Some(frame.codec) {
                        if !decoder.is_null() {
                            unsafe { cm_mac_decoder_destroy(decoder) };
                        }
                        decoder = unsafe { cm_mac_decoder_create(frame.codec as u8) };
                        dec_codec = Some(frame.codec);
                        if !decoder.is_null() {
                            let mut nbuf = [0 as c_char; 64];
                            unsafe { cm_mac_decoder_name(decoder, nbuf.as_mut_ptr(), nbuf.len()) };
                            let name = unsafe { CStr::from_ptr(nbuf.as_ptr()) }
                                .to_string_lossy()
                                .into_owned();
                            *dec_ctx.state.telemetry.decoder_name.lock().unwrap() = name;
                        }
                    }
                    if decoder.is_null() {
                        continue;
                    }
                    let mut dec_us = 0u32;
                    let mut ow = 0u32;
                    let mut oh = 0u32;
                    let pb = unsafe {
                        cm_mac_decoder_decode_annexb(
                            decoder,
                            frame.data.as_ptr(),
                            frame.data.len(),
                            &mut dec_us,
                            &mut ow,
                            &mut oh,
                        )
                    };
                    if !pb.is_null() {
                        if !latest_pb.is_null() {
                            unsafe { cm_mac_pixel_buffer_release(latest_pb) };
                        }
                        latest_pb = pb;
                        dec_ctx
                            .state
                            .telemetry
                            .decode_us
                            .store(dec_us, Ordering::Relaxed);
                        dec_ctx
                            .state
                            .telemetry
                            .frames_rendered
                            .fetch_add(1, Ordering::Relaxed);
                    } else if last_idr_req.elapsed() >= Duration::from_millis(250) {
                        last_idr_req = Instant::now();
                        dec_ctx.state.request_idr();
                    }
                }

                if !latest_pb.is_null() {
                    if dec_ctx.ai_snapshot_pending.swap(false, Ordering::AcqRel) {
                        if let Some(tx) = dec_ctx.ai_snapshot_req.lock().unwrap().take() {
                            let mut jptr: *mut u8 = std::ptr::null_mut();
                            let mut jlen: usize = 0;
                            let ok = unsafe {
                                cm_mac_pixel_buffer_to_jpeg(
                                    latest_pb, 1280, 0.74, &mut jptr, &mut jlen,
                                )
                            };
                            if ok != 0 && !jptr.is_null() && jlen > 0 {
                                let jpg = unsafe { std::slice::from_raw_parts(jptr, jlen).to_vec() };
                                unsafe { cm_mac_free(jptr.cast()) };
                                let _ = tx.send(Ok(jpg));
                            } else {
                                let _ = tx.send(Err(crate::i18n::tr(
                                    "CoreImage JPEG encoding failed",
                                    "CoreImage JPEG 인코딩 실패",
                                )
                                .into()));
                            }
                        }
                    }
                    if let Some(ref w) = *dec_ctx.win.lock().unwrap() {
                        unsafe { cm_mac_viewer_present(w.0, latest_pb) };
                    } else {
                        unsafe { cm_mac_pixel_buffer_release(latest_pb) };
                    }
                }
            }

            // Clipboard sync (incoming & outgoing via NSPasteboard)
            if !headless {
                // Cross-host clipboard bridge after KVM host switch: push local clipboard once on connect!
                if !clip_bridged
                    && dec_ctx.state.telemetry.connected.load(Ordering::Relaxed)
                    && dec_ctx.state.control_enabled.load(Ordering::Relaxed)
                {
                    clip_bridged = true;
                    let mut fmt_raw = 0u8;
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut len = 0usize;
                    let ok = unsafe { cm_mac_clipboard_read(&mut fmt_raw, &mut ptr, &mut len) };
                    if ok != 0 && !ptr.is_null() && len > 0 {
                        let data = unsafe { std::slice::from_raw_parts(ptr, len).to_vec() };
                        unsafe { cm_mac_free(ptr.cast()) };
                        if let Some(fmt) = ClipboardFormat::from_u8(fmt_raw) {
                            dec_ctx.state.send_clipboard(fmt, &data);
                        }
                    }
                }
                if let Some((fmt, data)) = dec_ctx.state.take_incoming_clipboard() {
                    last_clip_written_hash = fnv1a_64(&data);
                    let ok = unsafe { cm_mac_clipboard_write(fmt as u8, data.as_ptr(), data.len()) };
                    if ok != 0 {
                        last_clip_cc = unsafe { cm_mac_clipboard_change_count() };
                    }
                }
                if last_clip_poll.elapsed() >= Duration::from_millis(120) {
                    last_clip_poll = Instant::now();
                    let cc = unsafe { cm_mac_clipboard_change_count() };
                    if cc != last_clip_cc {
                        last_clip_cc = cc;
                        let mut fmt_raw = 0u8;
                        let mut ptr: *mut u8 = std::ptr::null_mut();
                        let mut len = 0usize;
                        let ok = unsafe { cm_mac_clipboard_read(&mut fmt_raw, &mut ptr, &mut len) };
                        if ok != 0 && !ptr.is_null() && len > 0 {
                            let data = unsafe { std::slice::from_raw_parts(ptr, len).to_vec() };
                            unsafe { cm_mac_free(ptr.cast()) };
                            if let Some(fmt) = ClipboardFormat::from_u8(fmt_raw) {
                                let h = fnv1a_64(&data);
                                if h != last_clip_written_hash {
                                    dec_ctx.state.send_clipboard(fmt, &data);
                                }
                            }
                        }
                    }
                }
            }

            // Update HUD overlay every 250 ms
            if !headless && last_hud.elapsed() >= Duration::from_millis(250) {
                last_hud = Instant::now();
                let banner = {
                    let mut g = dec_ctx.file_status.lock().unwrap();
                    if let Some((ref msg, exp)) = *g {
                        if Instant::now() < exp {
                            Some(msg.clone())
                        } else {
                            *g = None;
                            None
                        }
                    } else {
                        None
                    }
                };
                let text = banner.unwrap_or_else(|| dec_ctx.state.telemetry.hud_summary());
                let vis = dec_ctx.hud_visible.load(Ordering::Relaxed)
                    || dec_ctx.file_status.lock().unwrap().is_some()
                    || !dec_ctx.state.telemetry.connected.load(Ordering::Relaxed);
                if let Some(ref w) = *dec_ctx.win.lock().unwrap() {
                    if let Ok(c) = CString::new(text) {
                        unsafe { cm_mac_viewer_set_hud(w.0, c.as_ptr(), vis as u8) };
                    }
                }
            }
        }

        // If fatal error closed the session (e.g. PSK auth rejected), close the AppKit window cleanly!
        if let Some(ref w) = *dec_ctx.win.lock().unwrap() {
            unsafe { cm_mac_viewer_close(w.0) };
        }
        if !decoder.is_null() {
            unsafe { cm_mac_decoder_destroy(decoder) };
        }
    });

    if let Some(secs) = opts.headless_bench_secs {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(secs) && state.running.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(50));
        }
        state.stop();
    } else {
        unsafe { cm_mac_viewer_run_loop() };
        state.stop();
    }

    let _ = dec_thread.join();
    if let Some(at) = audio_thread {
        let _ = at.join();
    }
    let saved_window_state = win_ptr.as_ref().map(|w| {
        let (mut x, mut y, mut ww, mut wh, mut fs) = (120i32, 120i32, 1280i32, 780i32, 0u8);
        unsafe { cm_mac_viewer_get_frame(w.0, &mut x, &mut y, &mut ww, &mut wh, &mut fs) };
        ViewerWindowState {
            x,
            y,
            width: ww,
            height: wh,
            fullscreen: fs != 0,
            hud_visible: ui_ctx.hud_visible.load(Ordering::Relaxed),
            audio_enabled: state.audio_enabled.load(Ordering::Relaxed),
            control_enabled: state.control_enabled.load(Ordering::Relaxed),
        }
    });
    let switch_next = *ui_ctx.switch_target.lock().unwrap();
    *ui_ctx.win.lock().unwrap() = None;
    if let Some(w) = win_ptr {
        unsafe { cm_mac_viewer_destroy(w.0) };
    }
    unsafe { drop(Box::from_raw(raw_ctx)) };

    if let Some(target_idx) = switch_next {
        let _ = session.shutdown_for_switch();
        return Ok(ViewerExit::SwitchHost {
            target_idx,
            window_state: saved_window_state,
            bridged_clipboard_text: None,
        });
    }

    let fatal = session.shutdown();
    if let Some(err) = fatal {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, err));
    }

    if headless {
        let rendered = state.telemetry.frames_rendered.load(Ordering::Relaxed);
        let fps = state.telemetry.rx_fps_x10.load(Ordering::Relaxed) as f64 / 10.0;
        let enc_ms = state.telemetry.encode_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let dec_ms = state.telemetry.decode_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let rtt_ms = state.telemetry.srtt_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let fec = state.telemetry.fec_recovered_total.load(Ordering::Relaxed);
        let enc = state.telemetry.encoder_name.lock().unwrap().clone();
        let dec = state.telemetry.decoder_name.lock().unwrap().clone();
        println!(
            "BENCH_SUMMARY frames={rendered} fps={fps:.1} enc_ms={enc_ms:.2} dec_ms={dec_ms:.2} rtt_ms={rtt_ms:.2} fec={fec} encoder=\"{enc}\" decoder=\"{dec}\""
        );
        if rendered < 5 {
            return Err(io::Error::other(format!(
                "macOS headless loopback decoded only {rendered} frames"
            )));
        }
    }

    Ok(ViewerExit::Closed)
}
