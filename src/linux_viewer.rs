//! Computer Mirror v2.0 Native Ubuntu/Linux Viewer (x86_64 & ARM64).
//!
//! Connects seamlessly from Ubuntu (Wayland or X11) to Windows (x64 & ARM64), macOS, and Ubuntu hosts:
//! - Video: In-process `libavcodec` HW (VA-API) / low-latency multi-threaded decoder -> SDL2 GPU texture
//! - Audio: Native 48 kHz stereo PulseAudio / PipeWire-Pulse playback
//! - Input: Native SDL2 mouse & scancode keyboard + clipboard sync
//! - File Transfer: Native SDL2 Drag & Drop + `Ctrl+Shift+T` upload picker over `CMF2` TCP `48762`
//! - Launcher: Native `zenity` GUI host picker (Ubuntu Desktop) with interactive CLI fallback.

use crate::audio::{AudioJitterBuffer, AUDIO_FRAME_I16_COUNT};
use crate::config::{AppConfig, CodecChoice, HostTarget};
use crate::file_transfer::{format_bytes, TransferProgress};
use crate::protocol::{ClipboardFormat, KeyEvent, VideoCodec};
use crate::rescue::{
    format_status_report, probe_rescue_status, send_rescue_with_fallback, RescueOp, RescueStatus,
};
use crate::viewer_core::{
    probe_host_rtt, resolve_host_switch, CoreViewerOptions, HostSwitchAction, ViewerCoreSession,
    ViewerCoreState, ViewerExit, ViewerWindowState,
};
use std::ffi::{c_char, c_void, CStr, CString};
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CM_LIN_ACT_TOGGLE_CONTROL: u32 = 1;
const CM_LIN_ACT_TOGGLE_AUDIO: u32 = 2;
const CM_LIN_ACT_TOGGLE_HUD: u32 = 3;
const CM_LIN_ACT_SWITCH_MONITOR: u32 = 4;
const CM_LIN_ACT_UPLOAD_FILES: u32 = 5;
const CM_LIN_ACT_SWITCH_HOST_TOGGLE: u32 = 100;
const CM_LIN_ACT_SWITCH_HOST_PREV: u32 = 101;
const CM_LIN_ACT_SWITCH_HOST_NEXT: u32 = 102;
const CM_LIN_ACT_SWITCH_HOST_BASE: u32 = 200;

#[repr(C)]
#[derive(Clone, Copy)]
struct CmLinuxViewerCallbacks {
    ctx: *mut c_void,
    on_mouse: extern "C" fn(*mut c_void, u16, u16, u8, i16, i16),
    on_key: extern "C" fn(*mut c_void, u8, u16, u16),
    on_release_all: extern "C" fn(*mut c_void),
    on_action: extern "C" fn(*mut c_void, u32),
    on_drop_file: extern "C" fn(*mut c_void, *const c_char),
    on_clipboard_text: extern "C" fn(*mut c_void, *const c_char),
}

extern "C" {
    fn cm_linux_probe_hw();
    fn cm_linux_decoder_create(wire_codec: u8) -> *mut c_void;
    fn cm_linux_decoder_name(dec: *mut c_void, out_buf: *mut c_char, cap: usize);
    fn cm_linux_decoder_decode(
        dec: *mut c_void,
        data: *const u8,
        len: usize,
        out_w: *mut u32,
        out_h: *mut u32,
        out_decode_us: *mut u32,
    ) -> *const u8;
    fn cm_linux_decoder_destroy(dec: *mut c_void);

    fn cm_linux_audio_player_open() -> *mut c_void;
    fn cm_linux_audio_player_write(pa: *mut c_void, samples: *const i16, count: usize) -> i32;
    fn cm_linux_audio_player_close(pa: *mut c_void);

    fn cm_linux_viewer_open(
        title: *const c_char,
        cbs: CmLinuxViewerCallbacks,
        has_multi_hosts: u8,
        use_rect: u8,
        rx: i32,
        ry: i32,
        rw: i32,
        rh: i32,
        start_fullscreen: u8,
    ) -> *mut c_void;
    fn cm_linux_viewer_get_rect(
        w: *mut c_void,
        out_x: *mut i32,
        out_y: *mut i32,
        out_w: *mut i32,
        out_h: *mut i32,
        out_fullscreen: *mut u8,
    );
    fn cm_linux_viewer_get_clipboard() -> *mut c_char;
    fn cm_linux_viewer_free_clipboard(ptr: *mut c_char);
    fn cm_linux_viewer_set_title(w: *mut c_void, title: *const c_char);
    fn cm_linux_viewer_set_clipboard(utf8: *const c_char);
    fn cm_linux_viewer_present(w: *mut c_void, bgra: *const u8, fw: u32, fh: u32);
    fn cm_linux_viewer_poll_events(w: *mut c_void) -> u8;
    fn cm_linux_viewer_close(w: *mut c_void);
}

pub fn probe_hw() {
    unsafe { cm_linux_probe_hw() };
}

struct LinuxUiCtx {
    state: Arc<ViewerCoreState>,
    hud_visible: AtomicBool,
    file_status: Mutex<Option<(String, Instant)>>,
    last_written_clip: Mutex<String>,
    targets: Vec<HostTarget>,
    current_target_idx: Option<usize>,
    previous_target_idx: Option<usize>,
    switch_target: Mutex<Option<usize>>,
}

impl LinuxUiCtx {
    fn set_banner(&self, msg: String) {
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
                    ctx.set_banner(format!("Upload error: {e}"));
                    return;
                }
            };
            let dest_dir = client.host_dirs.default_recv_dir.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            ctx.set_banner(format!("Uploading {} item(s)...", paths.len()));
            let prog_ctx = ctx.clone();
            let res = client.upload_paths(&paths, &dest_dir, &cancel, &mut |p: TransferProgress| {
                let pct = if p.total_bytes > 0 {
                    (p.done_bytes * 100) / p.total_bytes
                } else {
                    100
                };
                prog_ctx.set_banner(format!(
                    "Upload {pct}% ({}/{}) {}",
                    p.file_index, p.total_files, p.current_name
                ));
            });
            match res {
                Ok(summary) => ctx.set_banner(format!(
                    "Uploaded {} file(s) ({}) -> {dest_dir}",
                    summary.files_transferred,
                    format_bytes(summary.total_bytes)
                )),
                Err(e) => ctx.set_banner(format!("Upload failed: {e}")),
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
    let ctx = unsafe { &*(raw as *const Arc<LinuxUiCtx>) };
    ctx.state.send_mouse(x_norm, y_norm, buttons, wv, wh);
}

extern "C" fn cb_key(raw: *mut c_void, flags: u8, scancode: u16, vk: u16) {
    if raw.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<LinuxUiCtx>) };
    ctx.state.send_key(KeyEvent { flags, scancode, vk });
}

extern "C" fn cb_release_all(raw: *mut c_void) {
    if raw.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<LinuxUiCtx>) };
    ctx.state.release_all();
}

extern "C" fn cb_action(raw: *mut c_void, action_id: u32) {
    if raw.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<LinuxUiCtx>) };
    match action_id {
        CM_LIN_ACT_TOGGLE_CONTROL => {
            let next = !ctx.state.control_enabled.load(Ordering::Relaxed);
            if !next {
                ctx.state.release_all();
            }
            ctx.state.control_enabled.store(next, Ordering::Relaxed);
        }
        CM_LIN_ACT_TOGGLE_AUDIO => {
            let next = !ctx.state.audio_enabled.load(Ordering::Relaxed);
            ctx.state.audio_enabled.store(next, Ordering::Relaxed);
            ctx.state.send_host_policy();
        }
        CM_LIN_ACT_TOGGLE_HUD => {
            let next = !ctx.hud_visible.load(Ordering::Relaxed);
            ctx.hud_visible.store(next, Ordering::Relaxed);
        }
        CM_LIN_ACT_SWITCH_MONITOR => {
            ctx.state.switch_monitor();
        }
        CM_LIN_ACT_UPLOAD_FILES => {
            let upload_ctx = ctx.clone();
            std::thread::spawn(move || {
                if let Ok(out) = Command::new("zenity")
                    .args([
                        "--file-selection",
                        "--multiple",
                        "--separator=\n",
                        "--title=Computer Mirror — Select files to upload",
                    ])
                    .output()
                {
                    if out.status.success() {
                        let paths: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
                            .lines()
                            .filter(|l| !l.is_empty())
                            .map(PathBuf::from)
                            .collect();
                        upload_ctx.start_upload(paths);
                    }
                }
            });
        }
        CM_LIN_ACT_SWITCH_HOST_TOGGLE
        | CM_LIN_ACT_SWITCH_HOST_PREV
        | CM_LIN_ACT_SWITCH_HOST_NEXT
        | CM_LIN_ACT_SWITCH_HOST_BASE..=208 => {
            let action = match action_id {
                CM_LIN_ACT_SWITCH_HOST_TOGGLE => HostSwitchAction::TogglePrevious,
                CM_LIN_ACT_SWITCH_HOST_PREV => HostSwitchAction::Prev,
                CM_LIN_ACT_SWITCH_HOST_NEXT => HostSwitchAction::Next,
                id => HostSwitchAction::Index((id - CM_LIN_ACT_SWITCH_HOST_BASE) as usize),
            };
            if let Some(next_idx) = resolve_host_switch(
                action,
                ctx.targets.len(),
                ctx.current_target_idx,
                ctx.previous_target_idx,
            ) {
                ctx.state.release_all();
                *ctx.switch_target.lock().unwrap() = Some(next_idx);
                ctx.state.stop();
            }
        }
        _ => {}
    }
}

extern "C" fn cb_drop_file(raw: *mut c_void, path: *const c_char) {
    if raw.is_null() || path.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<LinuxUiCtx>) };
    let p = PathBuf::from(unsafe { CStr::from_ptr(path) }.to_string_lossy().into_owned());
    ctx.start_upload(vec![p]);
}

extern "C" fn cb_clipboard_text(raw: *mut c_void, utf8: *const c_char) {
    if raw.is_null() || utf8.is_null() {
        return;
    }
    let ctx = unsafe { &*(raw as *const Arc<LinuxUiCtx>) };
    let text = unsafe { CStr::from_ptr(utf8) }.to_string_lossy().into_owned();
    if text.is_empty() {
        return;
    }
    if *ctx.last_written_clip.lock().unwrap() == text {
        return;
    }
    ctx.state
        .send_clipboard(ClipboardFormat::Utf8Text, text.as_bytes());
}

fn has_gui_zenity() -> bool {
    let has_display =
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    has_display
        && Command::new("zenity")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

pub fn show_error_linux(msg: &str) {
    if has_gui_zenity() {
        let _ = Command::new("zenity")
            .args([
                "--error",
                "--title=Computer Mirror v2.0",
                &format!("--text={msg}"),
            ])
            .status();
    }
}

/// Interactive Ubuntu Host Launcher (uses native GTK `zenity` on desktop, CLI fallback in terminal).
pub fn choose_host_linux(cfg: &mut AppConfig, cfg_path: Option<&Path>) -> Option<usize> {
    if has_gui_zenity() {
        if let Some(choice) = choose_host_zenity(cfg, cfg_path) {
            return Some(choice);
        }
        return None;
    }
    choose_host_cli(cfg, cfg_path)
}

fn choose_host_zenity(cfg: &mut AppConfig, cfg_path: Option<&Path>) -> Option<usize> {
    loop {
        let remote_indices = cfg.remote_target_indices();
        if !remote_indices.is_empty() {
            let mut cmd = Command::new("zenity");
            cmd.args([
                "--list",
                "--title=Computer Mirror v2.0",
                "--text=Select a remote host to connect (or choose '+ Add Host'):",
                "--column=ID",
                "--column=Name",
                "--column=OS",
                "--column=IP",
                "--column=Status",
                "--width=620",
                "--height=380",
                "--",
            ]);
            for (row, &real_idx) in remote_indices.iter().enumerate() {
                let t = &cfg.targets[real_idx];
                let rtt = t
                    .lan_ip
                    .and_then(|lan| probe_host_rtt(lan, t.port, Duration::from_millis(100)))
                    .or_else(|| probe_host_rtt(t.ip, t.port, Duration::from_millis(200)));
                let status = if let Some(ms) = rtt {
                    format!("Online ({ms} ms)")
                } else if let Some((_, rms, _)) = probe_rescue_status(
                    t.ip,
                    t.lan_ip,
                    t.port,
                    t.effective_psk(cfg.effective_rescue_psk()),
                    Duration::from_millis(300),
                ) {
                    format!("Rescue Online ({rms} ms)")
                } else {
                    "Idle/Offline".into()
                };
                cmd.args([
                    row.to_string(),
                    t.name.clone(),
                    t.os.clone(),
                    t.ip.to_string(),
                    status,
                ]);
            }
            cmd.args(["RESCUE", "Remote Rescue / Reboot Host...", "-", "-", "-"]);
            cmd.args(["ADD", "+ Add New Host", "-", "-", "-"]);
            let Ok(out) = cmd.output() else {
                return None;
            };
            if !out.status.success() {
                return None;
            }
            let sel = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if sel == "RESCUE" {
                run_zenity_rescue_flow(cfg, &remote_indices);
                continue;
            }
            if sel != "ADD" {
                if let Ok(row) = sel.parse::<usize>() {
                    if let Some(&real_idx) = remote_indices.get(row) {
                        return Some(real_idx);
                    }
                }
                return None;
            }
        }

        // Add Host form via zenity --forms
        let Ok(out) = Command::new("zenity")
            .args([
                "--forms",
                "--title=Add Remote Host · Computer Mirror v2.0",
                "--text=Enter remote host details:",
                "--add-entry=Name (e.g. My PC)",
                "--add-entry=OS (Windows / macOS / Ubuntu Linux)",
                "--add-entry=Host IP (e.g. 100.64.0.10)",
                "--add-password=PSK Password (optional)",
                "--separator=\x1f",
            ])
            .output()
        else {
            return None;
        };
        if !out.status.success() {
            if remote_indices.is_empty() {
                return None;
            }
            continue;
        }
        let line = String::from_utf8_lossy(&out.stdout);
        let parts: Vec<&str> = line.trim_end_matches(&['\r', '\n'][..]).splitn(4, '\x1f').collect();
        let name = parts.first().copied().unwrap_or("").trim();
        let os = parts.get(1).copied().unwrap_or("Windows").trim();
        let ip_s = parts.get(2).copied().unwrap_or("").trim();
        let psk = parts.get(3).copied().unwrap_or("");
        let Ok(ip) = ip_s.parse::<Ipv4Addr>() else {
            let _ = Command::new("zenity")
                .args(["--error", "--text=Invalid IPv4 address."])
                .status();
            continue;
        };
        let mut disk = AppConfig::load_file_only(cfg_path);
        let target = HostTarget {
            id: format!("host-{}", cfg.targets.len() + 1),
            name: if name.is_empty() {
                ip.to_string()
            } else {
                name.to_owned()
            },
            os: if os.is_empty() {
                "Windows".into()
            } else {
                os.to_owned()
            },
            ip,
            lan_ip: None,
            port: cfg.video_port,
            codec: CodecChoice::Auto,
            fps: cfg.fps,
            bitrate_mbps: cfg.bitrate_mbps,
            match_viewer_resolution: true,
            auth_psk: psk.to_owned(),
        };
        cfg.targets.push(target.clone());
        disk.targets = cfg.targets.clone();
        let _ = disk.save(cfg_path);
        return Some(cfg.targets.len() - 1);
    }
}

fn run_zenity_rescue_flow(cfg: &AppConfig, remote_indices: &[usize]) {
    let mut pick = Command::new("zenity");
    pick.args([
        "--list",
        "--title=Remote Rescue · Computer Mirror v2.0",
        "--text=Select target host for Out-of-Band Rescue / Reboot:",
        "--column=ID",
        "--column=Name",
        "--column=IP",
        "--width=520",
        "--height=320",
        "--",
    ]);
    for (row, &real_idx) in remote_indices.iter().enumerate() {
        let t = &cfg.targets[real_idx];
        pick.args([row.to_string(), t.name.clone(), t.ip.to_string()]);
    }
    let Ok(out) = pick.output() else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let Ok(row) = String::from_utf8_lossy(&out.stdout).trim().parse::<usize>() else {
        return;
    };
    let Some(&real_idx) = remote_indices.get(row) else {
        return;
    };
    let t = &cfg.targets[real_idx];

    let Ok(act_out) = Command::new("zenity")
        .args([
            "--list",
            "--title=Remote Rescue Action",
            &format!("--text=Target: {} ({})", t.name, t.ip),
            "--column=Action",
            "--column=Description",
            "--width=540",
            "--height=280",
            "--",
            "status",
            "Check Host & Rescue Daemon Status (Ping)",
            "restart",
            "Restart Host Worker (keeps OS apps open)",
            "reboot",
            "Remote OS Reboot (Graceful)",
            "force-reboot",
            "Emergency Forced OS Reboot (unresponsive host)",
        ])
        .output()
    else {
        return;
    };
    if !act_out.status.success() {
        return;
    }
    let Some(op) = RescueOp::parse_cli(&String::from_utf8_lossy(&act_out.stdout)) else {
        return;
    };

    if op.is_mutating() {
        let confirmed = Command::new("zenity")
            .args([
                "--question",
                "--title=Confirm Remote Rescue",
                &format!(
                    "--text=Execute '{}' on {} ({})?",
                    op.label_ko(),
                    t.name,
                    t.ip
                ),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !confirmed {
            return;
        }
    }

    let psk = t.effective_psk(cfg.effective_rescue_psk());
    match send_rescue_with_fallback(
        t.ip,
        t.lan_ip,
        t.port,
        op,
        psk,
        Duration::from_millis(2200),
    ) {
        Ok((resp, rtt_ms, used_ip)) => {
            let text = if op == RescueOp::StatusPing {
                format_status_report(&t.name, used_ip, rtt_ms, &resp)
            } else {
                format!(
                    "{} -> {} ({used_ip}, {rtt_ms} ms)\nStatus: {:?} ({})\n{}",
                    op.label_ko(),
                    t.name,
                    resp.status,
                    resp.status.label_ko(),
                    resp.message
                )
            };
            let flag = if resp.status == RescueStatus::Ok {
                "--info"
            } else {
                "--warning"
            };
            let _ = Command::new("zenity")
                .args([flag, "--title=Remote Rescue Result", &format!("--text={text}")])
                .status();
        }
        Err(e) => {
            show_error_linux(&format!("{} ({}) {} failed:\n{e}", t.name, t.ip, op.label_ko()));
        }
    }
}

fn choose_host_cli(cfg: &mut AppConfig, cfg_path: Option<&Path>) -> Option<usize> {
    let remote_indices = cfg.remote_target_indices();
    println!("=== Computer Mirror v2.0 (Ubuntu/Linux Viewer) ===");
    for (row, &real_idx) in remote_indices.iter().enumerate() {
        let t = &cfg.targets[real_idx];
        let rtt = probe_host_rtt(t.ip, t.port, Duration::from_millis(180));
        let st = rtt
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| "idle/offline".into());
        println!("  [{}] {} ({}) - {} [{}]", row + 1, t.name, t.os, t.ip, st);
    }
    println!("  [a] Add a new host");
    println!("  [q] Quit");
    print!("Select: ");
    let _ = io::stdout().flush();

    let mut line = String::new();
    if io::stdin().read_line(&mut line).ok()? == 0 {
        return None;
    }
    let choice = line.trim();
    if choice.eq_ignore_ascii_case("q") || choice.is_empty() {
        return None;
    }
    if choice.eq_ignore_ascii_case("a") {
        let read_prompt = |label: &str| -> String {
            print!("{label}: ");
            let _ = io::stdout().flush();
            let mut s = String::new();
            let _ = io::stdin().read_line(&mut s);
            s.trim().to_owned()
        };
        let name = read_prompt("Host Name");
        let os = read_prompt("OS (Windows / macOS / Ubuntu Linux)");
        let ip_s = read_prompt("Host IP (IPv4)");
        let Ok(ip) = ip_s.parse::<Ipv4Addr>() else {
            eprintln!("Invalid IPv4 address: {ip_s}");
            return None;
        };
        let psk = {
            print!("PSK Password (optional, Enter for none): ");
            let _ = io::stdout().flush();
            let mut s = String::new();
            let _ = io::stdin().read_line(&mut s);
            s.trim_end_matches(&['\r', '\n'][..]).to_owned()
        };
        let target = HostTarget {
            id: format!("host-{}", cfg.targets.len() + 1),
            name: if name.is_empty() {
                ip.to_string()
            } else {
                name
            },
            os: if os.is_empty() {
                "Windows".into()
            } else {
                os
            },
            ip,
            lan_ip: None,
            port: cfg.video_port,
            codec: CodecChoice::Auto,
            fps: cfg.fps,
            bitrate_mbps: cfg.bitrate_mbps,
            match_viewer_resolution: true,
            auth_psk: psk,
        };
        cfg.targets.push(target);
        let mut disk = AppConfig::load_file_only(cfg_path);
        disk.targets = cfg.targets.clone();
        let _ = disk.save(cfg_path);
        return Some(cfg.targets.len() - 1);
    }
    if let Ok(num) = choice.parse::<usize>() {
        if num >= 1 {
            if let Some(&real_idx) = remote_indices.get(num - 1) {
                return Some(real_idx);
            }
        }
    }
    None
}

pub fn run_linux_viewer(opts: CoreViewerOptions) -> io::Result<ViewerExit> {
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
    let ui_ctx = Arc::new(LinuxUiCtx {
        state: state.clone(),
        hud_visible: AtomicBool::new(initial_hud),
        file_status: Mutex::new(None),
        last_written_clip: Mutex::new(String::new()),
        targets: opts.targets.clone(),
        current_target_idx: opts.current_target_idx,
        previous_target_idx: opts.previous_target_idx,
        switch_target: Mutex::new(None),
    });
    let raw_ctx: *mut Arc<LinuxUiCtx> = Box::into_raw(Box::new(ui_ctx.clone()));

    let win = if headless {
        std::ptr::null_mut()
    } else {
        let kvm_hint = if has_multi_hosts {
            "Ctrl+Alt+` Switch Host · "
        } else {
            ""
        };
        let title = CString::new(format!(
            "Computer Mirror v2 · {} | {kvm_hint}F8 Control · Ctrl+Shift+T Upload · F11 Fullscreen",
            opts.host_name
        ))
        .unwrap_or_else(|_| CString::new("Computer Mirror v2").unwrap());
        let cbs = CmLinuxViewerCallbacks {
            ctx: raw_ctx.cast(),
            on_mouse: cb_mouse,
            on_key: cb_key,
            on_release_all: cb_release_all,
            on_action: cb_action,
            on_drop_file: cb_drop_file,
            on_clipboard_text: cb_clipboard_text,
        };
        let (use_rect, rx, ry, rw, rh, start_fs) = match opts.window_state {
            Some(ws) => (1u8, ws.x, ws.y, ws.width, ws.height, ws.fullscreen as u8),
            None => (0u8, 0, 0, 0, 0, 0u8),
        };
        let w = unsafe {
            cm_linux_viewer_open(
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
            return Err(io::Error::other(
                "Failed to open SDL2 window (ensure DISPLAY or WAYLAND_DISPLAY is set)",
            ));
        }
        w
    };

    // Audio playback thread (PulseAudio / PipeWire-Pulse 48 kHz stereo + 5ms jitter/FEC playout cadence)
    let audio_state = state.clone();
    let audio_thread = if headless {
        None
    } else {
        Some(std::thread::spawn(move || {
            let pa = unsafe { cm_linux_audio_player_open() };
            if pa.is_null() {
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
                            unsafe { cm_linux_audio_player_close(pa) };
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
                        let _ = unsafe {
                            cm_linux_audio_player_write(pa, pcm.as_ptr(), pcm.len())
                        };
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
            unsafe { cm_linux_audio_player_close(pa) };
        }))
    };

    // Main loop: poll SDL events (when GUI), decode incoming frames, present to GPU texture!
    let mut decoder: *mut c_void = std::ptr::null_mut();
    let mut dec_codec: Option<VideoCodec> = None;
    let bench_start = Instant::now();
    let mut last_title = Instant::now();
    let mut last_idr_req = Instant::now() - Duration::from_secs(1);
    let mut clip_bridged = !opts.push_clipboard_on_connect;
    let mut bridged_clip = opts.bridged_clipboard_text.clone();
    // Re-seed SDL2 clipboard from the bridged Host A text because `SDL_Quit()` on the previous
    // window revokes X11/Wayland selection ownership before the new window opens.
    if !headless {
        if let Some(ref text) = bridged_clip {
            if !text.is_empty() {
                *ui_ctx.last_written_clip.lock().unwrap() = text.clone();
                if let Ok(c) = CString::new(text.as_str()) {
                    unsafe { cm_linux_viewer_set_clipboard(c.as_ptr()) };
                }
            }
        }
    }

    while state.running.load(Ordering::Acquire) {
        if let Some(secs) = opts.headless_bench_secs {
            if bench_start.elapsed() >= Duration::from_secs(secs) {
                break;
            }
        } else {
            if unsafe { cm_linux_viewer_poll_events(win) } == 0
                || !state.running.load(Ordering::Acquire)
            {
                break;
            }
            // Cross-host clipboard bridge after KVM host switch: push local/bridged clipboard once on connect!
            if !clip_bridged
                && state.telemetry.connected.load(Ordering::Relaxed)
                && state.control_enabled.load(Ordering::Relaxed)
            {
                clip_bridged = true;
                let mut pushed = false;
                if let Some(text) = bridged_clip.take() {
                    if !text.is_empty() {
                        state.send_clipboard(ClipboardFormat::Utf8Text, text.as_bytes());
                        pushed = true;
                    }
                }
                if !pushed {
                    let ptr = unsafe { cm_linux_viewer_get_clipboard() };
                    if !ptr.is_null() {
                        let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes().to_vec();
                        unsafe { cm_linux_viewer_free_clipboard(ptr) };
                        if !bytes.is_empty() {
                            state.send_clipboard(ClipboardFormat::Utf8Text, &bytes);
                        }
                    }
                }
            }
            // Apply incoming clipboard text from remote host
            if let Some((ClipboardFormat::Utf8Text, bytes)) = state.take_incoming_clipboard() {
                if let Ok(text) = String::from_utf8(bytes) {
                    *ui_ctx.last_written_clip.lock().unwrap() = text.clone();
                    if let Ok(c) = CString::new(text) {
                        unsafe { cm_linux_viewer_set_clipboard(c.as_ptr()) };
                    }
                }
            }
            // Update window title with live telemetry HUD / file banner
            if last_title.elapsed() >= Duration::from_millis(300) {
                last_title = Instant::now();
                let banner = {
                    let mut g = ui_ctx.file_status.lock().unwrap();
                    if let Some((ref m, exp)) = *g {
                        if Instant::now() < exp {
                            Some(m.clone())
                        } else {
                            *g = None;
                            None
                        }
                    } else {
                        None
                    }
                };
                let title_str = if let Some(b) = banner {
                    format!("Computer Mirror v2 · {} | {b}", opts.host_name)
                } else if ui_ctx.hud_visible.load(Ordering::Relaxed)
                    || !state.telemetry.connected.load(Ordering::Relaxed)
                {
                    format!(
                        "Computer Mirror v2 · {} | {}",
                        opts.host_name,
                        state.telemetry.hud_summary()
                    )
                } else {
                    format!("Computer Mirror v2 · {}", opts.host_name)
                };
                if let Ok(c) = CString::new(title_str) {
                    unsafe { cm_linux_viewer_set_title(win, c.as_ptr()) };
                }
            }
        }

        let wait = if headless {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(4)
        };
        if let Ok(first) = frame_rx.recv_timeout(wait) {
            let mut batch = vec![first];
            while let Ok(more) = frame_rx.try_recv() {
                batch.push(more);
            }
            let mut latest_w = 0u32;
            let mut latest_h = 0u32;
            let mut latest_ptr: *const u8 = std::ptr::null();

            for frame in batch {
                if dec_codec != Some(frame.codec) {
                    // Clear latest_ptr BEFORE destroying decoder so it can never dangle!
                    latest_ptr = std::ptr::null();
                    if !decoder.is_null() {
                        unsafe { cm_linux_decoder_destroy(decoder) };
                    }
                    decoder = unsafe { cm_linux_decoder_create(frame.codec as u8) };
                    dec_codec = Some(frame.codec);
                    if !decoder.is_null() {
                        let mut nbuf = [0 as c_char; 64];
                        unsafe { cm_linux_decoder_name(decoder, nbuf.as_mut_ptr(), nbuf.len()) };
                        *state.telemetry.decoder_name.lock().unwrap() =
                            unsafe { CStr::from_ptr(nbuf.as_ptr()) }
                                .to_string_lossy()
                                .into_owned();
                    }
                }
                if decoder.is_null() {
                    continue;
                }
                let mut fw = 0u32;
                let mut fh = 0u32;
                let mut dec_us = 0u32;
                let ptr = unsafe {
                    cm_linux_decoder_decode(
                        decoder,
                        frame.data.as_ptr(),
                        frame.data.len(),
                        &mut fw,
                        &mut fh,
                        &mut dec_us,
                    )
                };
                if !ptr.is_null() && fw > 0 && fh > 0 {
                    latest_ptr = ptr;
                    latest_w = fw;
                    latest_h = fh;
                    state.telemetry.decode_us.store(dec_us, Ordering::Relaxed);
                    state.telemetry.frames_rendered.fetch_add(1, Ordering::Relaxed);
                } else {
                    latest_ptr = std::ptr::null();
                    if last_idr_req.elapsed() >= Duration::from_millis(250) {
                        last_idr_req = Instant::now();
                        state.request_idr();
                    }
                }
            }

            if !headless && !latest_ptr.is_null() {
                let t_rnd = Instant::now();
                unsafe { cm_linux_viewer_present(win, latest_ptr, latest_w, latest_h) };
                state
                    .telemetry
                    .render_us
                    .store(t_rnd.elapsed().as_micros() as u32, Ordering::Relaxed);
            }
        }
    }

    state.stop();
    if let Some(at) = audio_thread {
        let _ = at.join();
    }
    if !decoder.is_null() {
        unsafe { cm_linux_decoder_destroy(decoder) };
    }
    // Capture clipboard text BEFORE `cm_linux_viewer_close(win)` calls `SDL_Quit()` (which
    // revokes X11/Wayland clipboard selection ownership held by this SDL2 window!).
    let switch_next = *ui_ctx.switch_target.lock().unwrap();
    let bridged_clipboard_text = if switch_next.is_some() && !win.is_null() {
        let ptr = unsafe { cm_linux_viewer_get_clipboard() };
        let sdl_txt = if !ptr.is_null() {
            let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
            unsafe { cm_linux_viewer_free_clipboard(ptr) };
            if s.is_empty() { None } else { Some(s) }
        } else {
            None
        };
        sdl_txt.or_else(|| {
            let last = ui_ctx.last_written_clip.lock().unwrap().clone();
            if last.is_empty() { None } else { Some(last) }
        })
    } else {
        None
    };

    let saved_window_state = if !win.is_null() {
        let (mut x, mut y, mut ww, mut wh, mut fs) = (120i32, 120i32, 1280i32, 760i32, 0u8);
        unsafe { cm_linux_viewer_get_rect(win, &mut x, &mut y, &mut ww, &mut wh, &mut fs) };
        unsafe { cm_linux_viewer_close(win) };
        Some(ViewerWindowState {
            x,
            y,
            width: ww,
            height: wh,
            fullscreen: fs != 0,
            hud_visible: ui_ctx.hud_visible.load(Ordering::Relaxed),
            audio_enabled: state.audio_enabled.load(Ordering::Relaxed),
            control_enabled: state.control_enabled.load(Ordering::Relaxed),
        })
    } else {
        None
    };
    unsafe { drop(Box::from_raw(raw_ctx)) };

    if let Some(target_idx) = switch_next {
        let _ = session.shutdown_for_switch();
        return Ok(ViewerExit::SwitchHost {
            target_idx,
            window_state: saved_window_state,
            bridged_clipboard_text,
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
                "Ubuntu headless loopback decoded only {rendered} frames"
            )));
        }
    }

    Ok(ViewerExit::Closed)
}
