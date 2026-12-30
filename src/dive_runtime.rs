//! Computer Mirror Desktop AI (`mirror-ai` / `ComputerMirrorAI.exe`).
//!
//! Unified Skydive-style desktop AI automation app supporting 3 live modes:
//! 1. `local`: Controls your own PC desktop directly (native BitBlt + GDI+ JPEG, SendInput).
//! 2. `viewer`: Attaches to an already-running `mirror-viewer` via loopback Live Viewer Bridge
//!    (`127.0.0.1:48771`) so AI controls your 60fps remote viewer without stealing its UDP session.
//! 3. `remote:<id>`: Connects directly to any host in `computer-mirror.toml` (Surface / Mac Mini /
//!    ZGX / ZBook) and shows a zero-overlap live split preview + AI command rail.
//!
//! Vision LLM routing:
//! - Direct local loopback: calls configured OpenAI-compatible `smart` / `fast` / `accurate`
//!   servers (`CM_LLM_*_URL`) with automatic fallback.
//! - Remote client PCs: calls the configured HTTPS gateway (`/api/vision/step`) using
//!   zero-PIN private-VPN owner auto-auth (or optional 6-digit PIN fallback).

use crate::config::{AppConfig, CodecChoice};
use crate::desktop_ai::{
    asr_endpoint_configured, config_dir, desktop_dynamic_context_block,
    desktop_static_system_prompt_ex, load_llm_presets, transcribe_pcm16_via_zgx_asr,
    DesktopVisionClient, DesktopVisionConfig, ViewerBridgeClient, DESKTOP_AI_DEFAULT_PORT,
};
use crate::instant_cmd::{
    check_action_safety, try_resolve, InstantContext, InstantResolution,
};
use crate::mobile_ai::{
    classify_duplex_intent, execute_action_via_viewer_with_summary, extract_replace_task,
    is_korean_explain_request, is_korean_planning_task, is_lazy_explain_reply, parse_ai_action,
    ChatTurn, DuplexIntent, JpegTranscoder, ParsedAiAction, DUPLEX_ABORT_ERR,
};
use crate::mobile_ws::{
    is_cross_site_request, json_escape, parse_json, read_http_request, read_ws_frame, write_http_response,
    write_json_response, write_ws_pong, write_ws_text, ws_accept_key, HttpRequest, WsFrame,
};
use crate::overlay_win::{AnnotatedCapture, DiveOptionsSnapshot, NativeUiEvent, OverlayManager};
use crate::protocol::{fnv1a_64, VideoCodec};
use crate::viewer_core::{CoreViewerOptions, ViewerCoreSession, ViewerCoreState};
use crate::voiceprint::AdaptiveVoiceprintLock;
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const DESKTOP_AI_HTML: &str = include_str!("../assets/desktop_ai/index.html");
const MAX_LIVE_STEPS: usize = 12;
const DIVE_TRACE_MAX_BYTES: u64 = 256 * 1024;
const DIVE_TRACE_KEEP_BYTES: usize = 64 * 1024;

static DIVE_TRACE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Appends a single-line diagnostic entry to `%APPDATA%\ComputerMirror\dive-trace.log`
/// with simple size-based rotation. Never pass API keys, PINs, or session tokens.
fn append_dive_trace(tag: &str, msg: &str) {
    let lock = DIVE_TRACE_LOCK.get_or_init(|| Mutex::new(()));
    let Ok(_g) = lock.lock() else { return };
    let path = config_dir().join("dive-trace.log");
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > DIVE_TRACE_MAX_BYTES {
            if let Ok(bytes) = fs::read(&path) {
                let start = bytes.len().saturating_sub(DIVE_TRACE_KEEP_BYTES);
                let cut = bytes[start..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|p| start + p + 1)
                    .unwrap_or(start);
                let _ = fs::write(&path, &bytes[cut..]);
            }
        }
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let clean: String = msg
        .replace(['\r', '\n'], " ")
        .chars()
        .take(600)
        .collect();
    let line = format!("[{ts}] [{tag}] {clean}\n");
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

struct WsClient {
    id: u64,
    stream: Arc<Mutex<TcpStream>>,
    alive: Arc<AtomicBool>,
}

struct RemoteSession {
    host_id: String,
    host_os: String,
    _session: ViewerCoreSession,
    state: Arc<ViewerCoreState>,
    pump_stop: Arc<AtomicBool>,
}

struct QueuedTask {
    prompt: String,
    profile: String,
    dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DuplexRouteOutcome {
    Backchannel,
    Stop,
    Replace(String),
    LiveSteer,
    QueueNext(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BargeInWaitOutcome {
    Proceed,
    Stopped,
    Preempted,
}

#[cfg_attr(not(windows), allow(dead_code))]
struct AsrInFlightGuard {
    app: Arc<DesktopAppState>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl AsrInFlightGuard {
    fn enter(app: Arc<DesktopAppState>) -> Self {
        app.in_flight_asr.fetch_add(1, Ordering::AcqRel);
        app.transcribing.store(true, Ordering::Release);
        Self { app }
    }
}

impl Drop for AsrInFlightGuard {
    fn drop(&mut self) {
        let prev = self.app.in_flight_asr.fetch_sub(1, Ordering::AcqRel);
        if prev <= 1 {
            self.app.transcribing.store(false, Ordering::Release);
        }
    }
}

fn is_mutating_action(act: &ParsedAiAction) -> bool {
    !matches!(
        act.action.as_str(),
        "see_screen" | "inspect_ui" | "callout" | "annotate" | "done" | "finish"
    )
}

fn format_steering_directive_block(active_steering: &[String]) -> String {
    if active_steering.is_empty() {
        return String::new();
    }
    let header = if crate::i18n::is_korean() {
        "\n[최우선 실시간 사용자 수정 지시 — 이전 계획보다 우선 반영]"
    } else {
        "\n[Highest-Priority Live User Steering — Supersedes Earlier Plan]"
    };
    let mut out = String::from(header);
    for s in active_steering {
        out.push_str("\n- ");
        out.push_str(s);
    }
    out
}

struct DesktopAppState {
    #[cfg_attr(not(windows), allow(dead_code))] // only used to open the optional web dashboard
    port: u16,
    headless: bool,
    open_web: bool,
    session_token: String,
    app_cfg: AppConfig,
    vision: Arc<DesktopVisionClient>,
    voiceprint: Arc<AdaptiveVoiceprintLock>,
    overlay: OverlayManager,
    mode: Mutex<String>,         // "local" | "viewer" | "remote:<id>"
    profile: Mutex<String>,      // "smart" | "fast" | "accurate"
    language: Mutex<String>,     // "auto" | "en" | "ko"
    conversation: Mutex<Vec<ChatTurn>>,
    live_steering: Mutex<Vec<String>>,
    pending_replace: Mutex<Option<QueuedTask>>,
    turn_queue: Mutex<VecDeque<QueuedTask>>,
    pending_annotated: Mutex<Option<AnnotatedCapture>>,
    last_scroll_delta: Mutex<Option<i16>>,
    running: AtomicBool,
    active_run_id: AtomicU64,
    stop_flag: AtomicBool,
    step_abort_flag: AtomicBool,
    transcribing: AtomicBool,
    voice_barge_in_speech: AtomicBool,
    in_flight_asr: AtomicU32,
    cancel_epoch: AtomicU64,
    steer_epoch: AtomicU64,
    mic_armed: AtomicBool,
    tts_enabled: AtomicBool,
    tts_speaking: AtomicBool,
    hud_visible: AtomicBool,
    vad_silence_ms: Arc<AtomicU32>,
    launcher_hwnd: AtomicUsize,
    remote_host_label: Mutex<Option<String>>,
    viewer_auto_opened: AtomicBool,
    remote: Mutex<Option<RemoteSession>>,
    transcoder: Arc<JpegTranscoder>,
    clients: Mutex<Vec<WsClient>>,
    next_client_id: AtomicU64,
    had_ws_client: AtomicBool,
    last_ws_disconnect: Mutex<Option<Instant>>,
}

impl DesktopAppState {
    fn update_hud(&self, state: &str, label: &str, detail: &str, level: f32, visible: bool) {
        if self.headless {
            return;
        }
        let show = visible && self.hud_visible.load(Ordering::Acquire);
        self.overlay.update_hud(state, label, detail, level, show);
    }

    fn short_remote_host(&self) -> Option<String> {
        if self.mode.lock().unwrap().as_str() != "viewer" {
            return None;
        }
        let raw = self.remote_host_label.lock().unwrap().clone()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut s: String = trimmed.chars().take(12).collect();
        if trimmed.chars().count() > 12 {
            s.push('…');
        }
        Some(s)
    }

    fn idle_hud_texts(&self) -> (String, String) {
        if let Some(host) = self.short_remote_host() {
            if self.mic_armed.load(Ordering::Acquire) {
                (
                    format!("{} · {host}", crate::i18n::tr("Listening", "듣는 중")),
                    crate::i18n::tr(
                        "Click to stop · Right-click Settings",
                        "원격 클릭 중지 · 우클릭 설정",
                    )
                    .into(),
                )
            } else {
                (
                    format!("{} · {host}", crate::i18n::tr("Remote", "원격")),
                    crate::i18n::tr(
                        "Click to start AI · Right-click Settings",
                        "클릭해서 AI 시작 · 우클릭 설정",
                    )
                    .into(),
                )
            }
        } else if self.mic_armed.load(Ordering::Acquire) {
            (
                crate::i18n::tr("Listening", "듣는 중").into(),
                crate::i18n::tr("Click to stop · Right-click Settings", "클릭 시 중지 · 우클릭 설정").into(),
            )
        } else {
            (
                crate::i18n::tr("Mirror Dive · Idle", "Mirror Dive · 대기").into(),
                crate::i18n::tr("Click to start · Right-click Settings", "클릭해서 시작 · 우클릭 설정").into(),
            )
        }
    }

    fn sync_idle_hud(&self) {
        let (lbl, det) = self.idle_hud_texts();
        if self.mic_armed.load(Ordering::Acquire) {
            self.update_hud("listening", &lbl, &det, 0.08, true);
        } else {
            self.update_hud("idle", &lbl, &det, 0.0, true);
        }
    }

    fn options_snapshot(&self) -> DiveOptionsSnapshot {
        let cfg = self.vision.cfg.lock().unwrap().clone();
        let display_url = if !self.vision.local_llm_available() && !cfg.gateway_url.trim().is_empty() {
            cfg.gateway_url.clone()
        } else {
            cfg.local_smart_url
        };
        DiveOptionsSnapshot {
            llm_url: display_url,
            llm_model: cfg.local_smart_model,
            fast_budget: cfg.fast_reasoning_budget,
            complex_budget: cfg.complex_reasoning_budget,
            always_vision: cfg.always_vision,
            set_of_mark: cfg.set_of_mark,
            vision_max_width: cfg.vision_max_width,
            vad_silence_ms: self.vad_silence_ms.load(Ordering::Relaxed),
            owner_only: self.voiceprint.is_enabled(),
            tts_enabled: self.tts_enabled.load(Ordering::Acquire),
            has_launcher: self.launcher_hwnd.load(Ordering::Acquire) != 0,
            presets: load_llm_presets(),
        }
    }

    fn sync_ui_flags(&self) {
        self.overlay.set_ui_flags(
            self.mic_armed.load(Ordering::Acquire),
            self.hud_visible.load(Ordering::Acquire),
            self.tts_enabled.load(Ordering::Acquire),
        );
    }

    fn broadcast(&self, text: &str) {
        let mut dead = Vec::new();
        let clients = self.clients.lock().unwrap();
        for c in clients.iter() {
            if !c.alive.load(Ordering::Acquire) {
                dead.push(c.id);
                continue;
            }
            if let Ok(mut s) = c.stream.try_lock() {
                if write_ws_text(&mut s, text).is_err() {
                    c.alive.store(false, Ordering::Release);
                    dead.push(c.id);
                }
            }
        }
        drop(clients);
        if !dead.is_empty() {
            self.clients.lock().unwrap().retain(|c| !dead.contains(&c.id));
        }
    }

    fn report_error(&self, err: &str) {
        append_dive_trace("ERROR", err);
        self.broadcast(&format!(
            "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
            json_escape(err)
        ));
        if !self.headless {
            self.overlay
                .show_hud_marquee("error", crate::i18n::tr("Error", "오류"), err, false);
        }
    }

    fn disconnect_remote(&self) {
        if let Some(rem) = self.remote.lock().unwrap().take() {
            rem.pump_stop.store(true, Ordering::Release);
            rem.state.release_all();
            rem.state.stop();
        }
        self.transcoder.reset_stream();
    }

    fn connect_remote(&self, host_id: &str) -> Result<(), String> {
        {
            let guard = self.remote.lock().unwrap();
            if let Some(ref r) = *guard {
                if r.host_id == host_id && r.state.running.load(Ordering::Acquire) {
                    return Ok(());
                }
            }
        }
        self.disconnect_remote();

        let target = self
            .app_cfg
            .targets
            .iter()
            .find(|t| t.id == host_id)
            .cloned()
            .ok_or_else(|| {
                if crate::i18n::is_korean() {
                    format!("호스트 '{host_id}'를 computer-mirror.toml에서 찾지 못했습니다.")
                } else {
                    format!("Host '{host_id}' was not found in computer-mirror.toml.")
                }
            })?;

        let opts = CoreViewerOptions {
            host_name: target.name.clone(),
            host_ip: target.ip,
            lan_ip: target.lan_ip,
            video_port: target.port,
            codec: CodecChoice::H264,
            preferred_auto_codec: VideoCodec::H264,
            fps: target.fps.clamp(15, 30),
            bitrate_mbps: target.bitrate_mbps.clamp(2, 8),
            fec_percent: self.app_cfg.fec_percent,
            req_width: 1280,
            req_height: 720,
            privacy_curtain: false,
            lock_on_disconnect: false,
            audio_enabled: false,
            auth_psk: target.auth_psk.clone(),
            headless_bench_secs: None,
            targets: Vec::new(),
            current_target_idx: None,
            previous_target_idx: None,
            window_state: None,
            push_clipboard_on_connect: false,
            bridged_clipboard_text: None,
        };
        let mut session = ViewerCoreSession::start(opts).map_err(|e| {
            format!(
                "{}: {e}",
                crate::i18n::tr("Remote connection failed", "원격 연결 실패")
            )
        })?;
        let (frame_rx, _audio_rx) = session.take_receivers();
        let state = session.state.clone();
        let pump_stop = Arc::new(AtomicBool::new(false));
        let stop_bg = pump_stop.clone();
        let tr = self.transcoder.clone();
        let st_bg = state.clone();

        thread::Builder::new()
            .name("cm-desk-rx".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) && st_bg.running.load(Ordering::Acquire) {
                    match frame_rx.recv_timeout(Duration::from_millis(120)) {
                        Ok(frame) => {
                            if frame.codec == VideoCodec::H264 {
                                tr.push_h264_chunk(&frame.data, frame.is_keyframe);
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .ok();

        *self.remote.lock().unwrap() = Some(RemoteSession {
            host_id: host_id.to_owned(),
            host_os: target.os.clone(),
            _session: session,
            state,
            pump_stop,
        });
        Ok(())
    }

    fn capture_current_snapshot(&self) -> Result<(Vec<u8>, String, Option<String>), String> {
        #[cfg(windows)]
        {
            let mw = self.vision.cfg.lock().unwrap().vision_max_width;
            self.capture_current_snapshot_ex(mw, 78, &[])
        }
        #[cfg(not(windows))]
        {
            self.capture_current_snapshot_ex(960, 78)
        }
    }

    #[cfg(windows)]
    fn capture_current_snapshot_ex(
        &self,
        max_width: u32,
        quality: u8,
        som_elements: &[crate::desktop_ai::local_win::UiaElement],
    ) -> Result<(Vec<u8>, String, Option<String>), String> {
        let mode = self.mode.lock().unwrap().clone();
        if mode == "local" {
            let (jpg, _, _) = crate::desktop_ai::local_win::capture_local_screen_jpeg_with_som(
                max_width.clamp(640, 1920),
                quality.clamp(55, 92),
                som_elements,
            )?;
            return Ok((
                jpg,
                "Windows".into(),
                Some(
                    crate::i18n::tr(
                        "Do not click the 'Computer Mirror AI' control window on the edge of the screen.",
                        "화면 가장자리의 'Computer Mirror AI' 제어 창은 클릭하지 마세요.",
                    )
                    .into(),
                ),
            ));
        }
        self.capture_non_local_snapshot(&mode, max_width)
    }

    #[cfg(not(windows))]
    fn capture_current_snapshot_ex(
        &self,
        max_width: u32,
        _quality: u8,
    ) -> Result<(Vec<u8>, String, Option<String>), String> {
        let mode = self.mode.lock().unwrap().clone();
        if mode == "local" {
            #[cfg(target_os = "macos")]
            {
                let tmp = std::env::temp_dir().join("cm-ai-local-cap.jpg");
                let st = std::process::Command::new("screencapture")
                    .args(["-x", "-t", "jpg"])
                    .arg(&tmp)
                    .status()
                    .map_err(|e| format!("{}: {e}", crate::i18n::tr("screencapture failed", "screencapture 실패")))?;
                if !st.success() {
                    return Err(crate::i18n::tr(
                        "macOS Screen Recording permission is required.",
                        "macOS 화면 녹화 권한이 필요합니다.",
                    )
                    .into());
                }
                let mw_s = max_width.clamp(640, 1920).to_string();
                let _ = std::process::Command::new("sips")
                    .args(["-Z", &mw_s])
                    .arg(&tmp)
                    .output();
                let bytes = fs::read(&tmp)
                    .map_err(|e| format!("{}: {e}", crate::i18n::tr("Failed to read capture", "캡처 읽기 실패")))?;
                return Ok((bytes, "macOS".into(), None));
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = max_width;
                return Err(crate::i18n::tr(
                    "Local screen capture is not supported on this OS.",
                    "현재 OS에서는 로컬 캡처가 지원되지 않습니다.",
                )
                .into());
            }
        }
        self.capture_non_local_snapshot(&mode, max_width)
    }

    fn capture_non_local_snapshot(&self, mode: &str, max_width: u32) -> Result<(Vec<u8>, String, Option<String>), String> {
        if mode == "viewer" {
            let bridge = ViewerBridgeClient::discover().ok_or_else(|| {
                crate::i18n::tr(
                    "No running Computer Mirror viewer was found.",
                    "실행 중인 Computer Mirror 뷰어를 찾지 못했습니다.",
                )
                .to_owned()
            })?;
            let jpg = bridge.snapshot_jpeg_sized(max_width)?;
            return Ok((jpg, bridge.host_os, None));
        }
        if let Some(host_id) = mode.strip_prefix("remote:") {
            self.connect_remote(host_id)?;
            let (st, os) = {
                let g = self.remote.lock().unwrap();
                let r = g.as_ref().ok_or_else(|| {
                    crate::i18n::tr("No remote session is open.", "원격 세션이 열려 있지 않습니다.")
                        .to_owned()
                })?;
                (r.state.clone(), r.host_os.clone())
            };
            st.request_idr();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some((_seq, bytes)) = self.transcoder.latest_jpeg() {
                    if !bytes.is_empty() {
                        return Ok((bytes, os, None));
                    }
                }
                if Instant::now() >= deadline {
                    return Err(crate::i18n::tr(
                        "Timed out waiting for remote screen frame (check host connection and ffmpeg).",
                        "원격 화면 프레임 수신 대기 시간 초과 (호스트 연결 및 ffmpeg 확인).",
                    )
                    .into());
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        Err(format!("{}: {mode}", crate::i18n::tr("Unknown mode", "알 수 없는 모드")))
    }

    fn execute_action_on_target(
        &self,
        act: &ParsedAiAction,
    ) -> Result<(String, Option<(f64, f64)>), String> {
        self.execute_action_on_target_ex(act, true)
    }

    fn execute_action_on_target_ex(
        &self,
        act: &ParsedAiAction,
        prefer_existing_app: bool,
    ) -> Result<(String, Option<(f64, f64)>), String> {
        let mode = self.mode.lock().unwrap().clone();
        if mode == "local" {
            #[cfg(windows)]
            {
                return Ok(crate::desktop_ai::local_win::execute_local_action_with_opts(
                    act,
                    prefer_existing_app,
                ));
            }
            #[cfg(not(windows))]
            {
                let _ = prefer_existing_app;
                return Err(crate::i18n::tr(
                    "Local input runs in the Windows or macOS native app.",
                    "로컬 입력은 Windows 또는 macOS 네이티브 앱에서 실행됩니다.",
                )
                .into());
            }
        }
        if mode == "viewer" {
            let bridge = ViewerBridgeClient::discover().ok_or_else(|| {
                crate::i18n::tr("Connected viewer session was closed.", "연결된 뷰어 세션이 닫혔습니다.")
                    .to_owned()
            })?;
            let label = if !act.thought.is_empty() {
                format!("AI: {}", act.thought)
            } else {
                format!("AI: {}", act.action)
            };
            bridge.set_overlay(&label);
            let res = bridge.execute_action(act)?;
            return Ok((res, None));
        }
        if mode.starts_with("remote:") {
            let st = self
                .remote
                .lock()
                .unwrap()
                .as_ref()
                .map(|r| r.state.clone())
                .ok_or_else(|| {
                    crate::i18n::tr(
                        "Remote host is not connected.",
                        "원격 호스트가 연결되어 있지 않습니다.",
                    )
                    .to_owned()
                })?;
            let summary = execute_action_via_viewer_with_summary(&st, act);
            return Ok((summary, None));
        }
        Err(crate::i18n::tr("Invalid target mode", "대상 모드 오류").into())
    }

    fn release_all_inputs(&self) {
        #[cfg(windows)]
        {
            crate::desktop_ai::local_win::release_local_all();
        }
        if let Some(bridge) = ViewerBridgeClient::discover() {
            bridge.release_all();
        }
        if let Some(ref rem) = *self.remote.lock().unwrap() {
            rem.state.release_all();
        }
    }

    fn stop_immediately(&self) {
        self.active_run_id.fetch_add(1, Ordering::AcqRel);
        self.cancel_epoch.fetch_add(1, Ordering::AcqRel);
        self.steer_epoch.fetch_add(1, Ordering::AcqRel);
        self.stop_flag.store(true, Ordering::Release);
        self.step_abort_flag.store(true, Ordering::Release);
        self.running.store(false, Ordering::Release);
        self.transcribing.store(false, Ordering::Release);
        self.voice_barge_in_speech.store(false, Ordering::Release);
        self.tts_speaking.store(false, Ordering::Release);
        self.turn_queue.lock().unwrap().clear();
        self.live_steering.lock().unwrap().clear();
        *self.pending_replace.lock().unwrap() = None;
        self.overlay.clear_hud_marquee();
        self.overlay.clear();
        self.update_hud("idle", crate::i18n::tr("Stopped", "중단됨"), "", 0.0, true);
        #[cfg(windows)]
        {
            crate::desktop_ai::local_win::stop_local_tts();
        }
        self.release_all_inputs();
        if let Some(bridge) = ViewerBridgeClient::discover() {
            bridge.set_overlay("");
        }
        let stop_msg = crate::i18n::tr(
            "Emergency stop complete (all inputs released)",
            "즉시 정지 완료 (모든 입력 해제됨)",
        );
        self.broadcast(&format!(
            "{{\"type\":\"ai_stopped\",\"message\":\"{}\"}}",
            json_escape(stop_msg)
        ));
    }

    /// Unified 5-way Korean-first duplex router while an AI task is already running.
    /// Guarantees that `LiveSteer` and `ReplaceTask` preempt any in-flight LLM call or
    /// pending GUI actions via `steer_epoch` + `step_abort_flag` + `release_all_inputs()`,
    /// while `Backchannel` ("응", "오케이", "좋아") never disrupts execution.
    fn route_duplex_during_run(
        &self,
        prompt: String,
        profile: String,
        dry_run: bool,
        utt_id: &str,
    ) -> DuplexRouteOutcome {
        match classify_duplex_intent(&prompt) {
            DuplexIntent::Backchannel => {
                append_dive_trace("DUPLEX_BACKCHANNEL", &prompt);
                self.broadcast(&format!(
                    "{{\"type\":\"ai_backchannel\",\"text\":\"{}\"}}",
                    json_escape(&prompt)
                ));
                if self.running.load(Ordering::Acquire) {
                    self.update_hud(
                        "running",
                        crate::i18n::tr("AI Running", "AI 실행 중"),
                        crate::i18n::tr("Continuing…", "작업 계속 진행 중"),
                        0.0,
                        true,
                    );
                }
                DuplexRouteOutcome::Backchannel
            }
            DuplexIntent::Stop => {
                self.stop_immediately();
                self.broadcast(&format!(
                    "{{\"type\":\"ai_interrupted\",\"text\":\"{}\"}}",
                    json_escape(&prompt)
                ));
                DuplexRouteOutcome::Stop
            }
            DuplexIntent::ReplaceTask => {
                if !utt_id.is_empty() {
                    self.voiceprint.confirm_owner(utt_id);
                }
                let new_task = extract_replace_task(&prompt).unwrap_or_else(|| prompt.clone());
                self.live_steering.lock().unwrap().clear();
                self.turn_queue.lock().unwrap().clear();
                *self.pending_replace.lock().unwrap() = Some(QueuedTask {
                    prompt: new_task.clone(),
                    profile,
                    dry_run,
                });
                self.step_abort_flag.store(true, Ordering::Release);
                self.steer_epoch.fetch_add(1, Ordering::AcqRel);
                self.release_all_inputs();
                append_dive_trace("DUPLEX_REPLACE", &format!("raw=\"{prompt}\" -> task=\"{new_task}\""));
                let short_t: String = new_task.chars().take(24).collect();
                self.update_hud(
                    "steering",
                    crate::i18n::tr("Switching Task", "작업 전환"),
                    &short_t,
                    0.0,
                    true,
                );
                self.broadcast(&format!(
                    "{{\"type\":\"ai_replace\",\"text\":\"{}\"}}",
                    json_escape(&new_task)
                ));
                DuplexRouteOutcome::Replace(new_task)
            }
            DuplexIntent::QueueNext => {
                if !utt_id.is_empty() {
                    self.voiceprint.confirm_owner(utt_id);
                }
                let qlen = {
                    let mut q = self.turn_queue.lock().unwrap();
                    q.push_back(QueuedTask {
                        prompt: prompt.clone(),
                        profile,
                        dry_run,
                    });
                    q.len()
                };
                let short_q: String = prompt.chars().take(24).collect();
                self.update_hud(
                    "running",
                    &format!("{} #{qlen}", crate::i18n::tr("Queued", "다음 예약")),
                    &short_q,
                    0.0,
                    true,
                );
                self.broadcast(&format!(
                    "{{\"type\":\"ai_queued\",\"text\":\"{}\",\"queue_len\":{qlen}}}",
                    json_escape(&prompt)
                ));
                DuplexRouteOutcome::QueueNext(qlen)
            }
            DuplexIntent::LiveSteer => {
                if !utt_id.is_empty() {
                    self.voiceprint.confirm_owner(utt_id);
                }
                {
                    let mut s = self.live_steering.lock().unwrap();
                    s.push(prompt.clone());
                    while s.len() > 6 {
                        s.remove(0);
                    }
                }
                self.step_abort_flag.store(true, Ordering::Release);
                self.steer_epoch.fetch_add(1, Ordering::AcqRel);
                self.release_all_inputs();
                append_dive_trace("DUPLEX_STEER_PREEMPT", &prompt);
                let short_s: String = prompt.chars().take(24).collect();
                self.update_hud(
                    "steering",
                    crate::i18n::tr("Steering Applied", "방향 수정 반영"),
                    &short_s,
                    0.0,
                    true,
                );
                self.broadcast(&format!(
                    "{{\"type\":\"ai_steering\",\"text\":\"{}\"}}",
                    json_escape(&prompt)
                ));
                DuplexRouteOutcome::LiveSteer
            }
        }
    }

    fn is_voice_barge_in_busy(&self) -> bool {
        self.voice_barge_in_speech.load(Ordering::Acquire)
            || self.in_flight_asr.load(Ordering::Acquire) > 0
            || self.transcribing.load(Ordering::Acquire)
    }

    /// Proactive speech-onset hold (LLaDA-Live -> Dive Section 6.6):
    /// Right before firing a mutating GUI action, if the user is mid-sentence or ASR is
    /// currently classifying their voice interrupt, pause briefly (bounded by `max_wait_ms`)
    /// so we never click/send a stale action while the user is saying "잠깐 보내지 마!".
    fn wait_for_voice_barge_in_verdict(
        &self,
        step_steer_epoch: u64,
        max_wait_ms: u64,
    ) -> BargeInWaitOutcome {
        if self.stop_flag.load(Ordering::Acquire) {
            return BargeInWaitOutcome::Stopped;
        }
        if self.steer_epoch.load(Ordering::Acquire) != step_steer_epoch {
            return BargeInWaitOutcome::Preempted;
        }
        if !self.is_voice_barge_in_busy() {
            return BargeInWaitOutcome::Proceed;
        }
        append_dive_trace("BARGE_IN_HOLD", "pausing mutating action until voice verdict");
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        loop {
            if self.stop_flag.load(Ordering::Acquire) {
                return BargeInWaitOutcome::Stopped;
            }
            if self.steer_epoch.load(Ordering::Acquire) != step_steer_epoch {
                return BargeInWaitOutcome::Preempted;
            }
            if !self.is_voice_barge_in_busy() {
                // Close any microsecond handoff window between VAD speech-end and ASR worker entry.
                thread::sleep(Duration::from_millis(35));
                if self.stop_flag.load(Ordering::Acquire) {
                    return BargeInWaitOutcome::Stopped;
                }
                if self.steer_epoch.load(Ordering::Acquire) != step_steer_epoch {
                    return BargeInWaitOutcome::Preempted;
                }
                if !self.is_voice_barge_in_busy() {
                    return BargeInWaitOutcome::Proceed;
                }
            }
            if Instant::now() >= deadline {
                return BargeInWaitOutcome::Proceed;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn sleep_interruptible(&self, step_steer_epoch: u64, total_ms: u64) -> BargeInWaitOutcome {
        let deadline = Instant::now() + Duration::from_millis(total_ms);
        loop {
            if self.stop_flag.load(Ordering::Acquire) {
                return BargeInWaitOutcome::Stopped;
            }
            if self.steer_epoch.load(Ordering::Acquire) != step_steer_epoch {
                return BargeInWaitOutcome::Preempted;
            }
            let now = Instant::now();
            if now >= deadline {
                return BargeInWaitOutcome::Proceed;
            }
            let rem = deadline.saturating_duration_since(now);
            thread::sleep(rem.min(Duration::from_millis(25)));
        }
    }

    fn transcribe_pcm16_smart(&self, pcm16: &[u8], lang: &str) -> Result<(String, u64, String), String> {
        let ep = self.vision.cfg.lock().unwrap().asr_endpoint.clone();
        let trimmed = ep.trim();
        if trimmed.starts_with("https://") {
            match self.vision.transcribe_via_gateway(Some(trimmed), pcm16, lang) {
                Ok((text, ms)) => return Ok((text, ms, trimmed.to_owned())),
                Err(remote_err) => {
                    // Graceful offline fallback: if Surface HTTPS ASR is unreachable, fall back to local TinyASR (:17495).
                    let local_fallback = "http://127.0.0.1:17495/v1/audio/transcriptions";
                    append_dive_trace(
                        "ASR_FALLBACK",
                        &format!("remote HTTPS ASR failed ({remote_err}); falling back to local TinyASR"),
                    );
                    if let Ok((text, ms)) = transcribe_pcm16_via_zgx_asr(local_fallback, pcm16, lang) {
                        return Ok((text, ms, local_fallback.to_owned()));
                    }
                    return Err(remote_err);
                }
            }
        }
        let (text, ms) = transcribe_pcm16_via_zgx_asr(trimmed, pcm16, lang)?;
        Ok((text, ms, trimmed.to_owned()))
    }

    fn prepare_fresh_task_run(&self) -> u64 {
        let run_id = self.active_run_id.fetch_add(1, Ordering::AcqRel) + 1;
        self.live_steering.lock().unwrap().clear();
        *self.pending_replace.lock().unwrap() = None;
        self.stop_flag.store(false, Ordering::Release);
        self.step_abort_flag.store(false, Ordering::Release);
        self.steer_epoch.fetch_add(1, Ordering::AcqRel);
        run_id
    }

    fn state_json(&self) -> String {
        let mode = self.mode.lock().unwrap().clone();
        let profile = self.profile.lock().unwrap().clone();
        let running = self.running.load(Ordering::Acquire);
        let local_llm = self.vision.local_llm_available();
        let cfg = self.vision.cfg.lock().unwrap().clone();
        let has_pin = !cfg.gateway_pin.trim().is_empty();

        let bridge_json = match ViewerBridgeClient::discover() {
            Some(b) => format!(
                "{{\"available\":true,\"host_name\":\"{}\",\"host_os\":\"{}\",\"connected\":{}}}",
                json_escape(&b.host_name),
                json_escape(&b.host_os),
                b.connected
            ),
            None => "{\"available\":false}".into(),
        };

        let mut targets = String::from("[");
        for (i, t) in self.app_cfg.targets.iter().enumerate() {
            if i > 0 {
                targets.push(',');
            }
            targets.push_str(&format!(
                "{{\"id\":\"{}\",\"name\":\"{}\",\"os\":\"{}\"}}",
                json_escape(&t.id),
                json_escape(&t.name),
                json_escape(&t.os)
            ));
        }
        targets.push(']');

        let zgx_asr = asr_endpoint_configured(&cfg.asr_endpoint);
        let chat_turns = self.conversation.lock().unwrap().len();
        let vp_json = self.voiceprint.status_json();
        let has_annotated = self.pending_annotated.lock().unwrap().is_some();
        let lang_setting = self.language.lock().unwrap().clone();
        let active_lang = crate::i18n::current_lang().code();

        format!(
            "{{\"ok\":true,\"mode\":\"{}\",\"profile\":\"{}\",\"language\":\"{}\",\"active_lang\":\"{}\",\"running\":{running},\"local_llm\":{local_llm},\"has_pin\":{has_pin},\"zgx_asr\":{zgx_asr},\"chat_turns\":{chat_turns},\"has_annotated\":{has_annotated},\"voiceprint\":{vp_json},\"gateway_url\":\"{}\",\"asr_endpoint\":\"{}\",\"viewer_bridge\":{bridge_json},\"targets\":{targets}}}",
            json_escape(&mode),
            json_escape(&profile),
            json_escape(&lang_setting),
            json_escape(active_lang),
            json_escape(&cfg.gateway_url),
            json_escape(&cfg.asr_endpoint),
        )
    }

    fn save_settings_file(&self) {
        let cfg = self.vision.cfg.lock().unwrap().clone();
        let profile = self.profile.lock().unwrap().clone();
        let language = self.language.lock().unwrap().clone();
        let tts_en = self.tts_enabled.load(Ordering::Acquire);
        let owner_en = self.voiceprint.is_enabled();
        let vad_ms = self.vad_silence_ms.load(Ordering::Relaxed);
        let path = config_dir().join("desktop-ai.json");
        if let Some(p) = path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let body = format!(
            "{{\"gateway_url\":\"{}\",\"gateway_pin\":\"{}\",\"profile\":\"{}\",\"language\":\"{}\",\"asr_endpoint\":\"{}\",\"llm_url\":\"{}\",\"llm_model\":\"{}\",\"fast_budget\":{},\"complex_budget\":{},\"always_vision\":{},\"set_of_mark\":{},\"vision_max_width\":{},\"vad_silence_ms\":{},\"tts_enabled\":{},\"owner_only\":{}}}\n",
            json_escape(&cfg.gateway_url),
            json_escape(&cfg.gateway_pin),
            json_escape(&profile),
            json_escape(&language),
            json_escape(&cfg.asr_endpoint),
            json_escape(&cfg.local_smart_url),
            json_escape(&cfg.local_smart_model),
            cfg.fast_reasoning_budget,
            cfg.complex_reasoning_budget,
            cfg.always_vision,
            cfg.set_of_mark,
            cfg.vision_max_width,
            vad_ms,
            tts_en,
            owner_en,
        );
        let _ = fs::write(&path, body.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
    }
}

struct LoadedDiveExtras {
    profile: String,
    language: Option<String>,
    tts_enabled: bool,
    owner_only: Option<bool>,
}

fn load_saved_desktop_settings(cfg: &mut DesktopVisionConfig) -> LoadedDiveExtras {
    let mut profile = "smart".to_owned();
    let mut language = None;
    let mut tts_enabled = false;
    let mut owner_only = None;
    let mut candidates = vec![config_dir().join("desktop-ai.json")];
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("desktop-ai.json"));
        }
    }
    let raw_opt = candidates
        .into_iter()
        .find_map(|p| fs::read_to_string(p).ok());
    if let Some(raw) = raw_opt {
        if let Some(v) = parse_json(&raw) {
            if let Some(u) = v.get_str("gateway_url") {
                if !u.trim().is_empty() {
                    cfg.gateway_url = u.trim().to_owned();
                }
            }
            if let Some(p) = v.get_str("gateway_pin") {
                if !p.trim().is_empty() {
                    cfg.gateway_pin = p.trim().to_owned();
                }
            }
            if let Some(asr) = v.get_str("asr_endpoint") {
                if !asr.trim().is_empty() {
                    cfg.asr_endpoint = asr.trim().to_owned();
                }
            }
            if let Some(pr) = v.get_str("profile") {
                if pr == "smart" || pr == "accurate" || pr == "fast" {
                    profile = pr.to_owned();
                }
            }
            if let Some(lg) = v.get_str("language") {
                if !lg.trim().is_empty() {
                    language = Some(crate::i18n::normalize_setting(lg).to_owned());
                }
            }
            if let Some(lu) = v.get_str("llm_url").map(str::trim).filter(|s| s.starts_with("http://")) {
                cfg.local_smart_url = lu.to_owned();
                cfg.local_fast_url = lu.to_owned();
                cfg.local_accurate_url = lu.to_owned();
            }
            if let Some(lm) = v.get_str("llm_model").map(str::trim).filter(|s| !s.is_empty()) {
                cfg.local_smart_model = lm.to_owned();
                cfg.local_fast_model = lm.to_owned();
                cfg.local_accurate_model = lm.to_owned();
            }
            if let Some(fb) = v.get_f64("fast_budget") {
                cfg.fast_reasoning_budget = (fb.round() as u32).min(512);
            }
            if let Some(cb) = v.get_f64("complex_budget") {
                cfg.complex_reasoning_budget = (cb.round() as u32).clamp(16, 1024);
            }
            if let Some(av) = v.get_bool("always_vision") {
                cfg.always_vision = av;
            }
            if let Some(som) = v.get_bool("set_of_mark") {
                cfg.set_of_mark = som;
            }
            if let Some(mw) = v.get_f64("vision_max_width") {
                cfg.vision_max_width = (mw.round() as u32).clamp(640, 1920);
            }
            if let Some(vm) = v.get_f64("vad_silence_ms") {
                cfg.vad_silence_ms = (vm.round() as u32).clamp(220, 2000);
            }
            if let Some(te) = v.get_bool("tts_enabled") {
                tts_enabled = te;
            }
            owner_only = v.get_bool("owner_only");
        }
    }
    LoadedDiveExtras {
        profile,
        language,
        tts_enabled,
        owner_only,
    }
}

fn is_authorized(req: &HttpRequest, expected: &str) -> bool {
    if let Some(cookie) = req.header("cookie") {
        for part in cookie.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == "cm_desk_ai" && v.trim() == expected {
                    return true;
                }
            }
        }
    }
    if !req.query.is_empty() {
        for part in req.query.split('&') {
            if let Some((k, v)) = part.split_once('=') {
                if k == "token" && v == expected {
                    return true;
                }
            }
        }
    }
    false
}

fn handle_ws(mut stream: TcpStream, req: &HttpRequest, app: Arc<DesktopAppState>) -> io::Result<()> {
    let key = req.header("sec-websocket-key").unwrap_or("");
    let accept = ws_accept_key(key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(handshake.as_bytes())?;
    stream.flush()?;

    let mut read_stream = stream.try_clone()?;
    let _ = read_stream.set_read_timeout(Some(Duration::from_secs(60)));
    let write_arc = Arc::new(Mutex::new(stream));
    let alive = Arc::new(AtomicBool::new(true));
    let id = app.next_client_id.fetch_add(1, Ordering::Relaxed) + 1;
    app.had_ws_client.store(true, Ordering::Release);
    *app.last_ws_disconnect.lock().unwrap() = None;
    app.clients.lock().unwrap().push(WsClient {
        id,
        stream: write_arc.clone(),
        alive: alive.clone(),
    });

    while alive.load(Ordering::Acquire) {
        match read_ws_frame(&mut read_stream) {
            Ok(Some(WsFrame::Ping(p))) => {
                if let Ok(mut s) = write_arc.lock() {
                    let _ = write_ws_pong(&mut s, &p);
                }
            }
            Ok(Some(WsFrame::Close)) | Ok(None) => break,
            Ok(Some(_)) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }

    alive.store(false, Ordering::Release);
    let mut clients = app.clients.lock().unwrap();
    clients.retain(|c| c.id != id);
    if clients.is_empty() {
        *app.last_ws_disconnect.lock().unwrap() = Some(Instant::now());
    }
    Ok(())
}

fn handle_http(mut stream: TcpStream, app: Arc<DesktopAppState>) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Some(req) = read_http_request(&mut stream)? else {
        return Ok(());
    };

    if req.method == "GET" && req.path == "/health" {
        return write_json_response(&mut stream, "200 OK", "{\"ok\":true,\"app\":\"mirror-ai\"}");
    }

    // `/api/focus` has no token, so a page must not be able to reach it either.
    if is_cross_site_request(&req) {
        return write_json_response(
            &mut stream,
            "403 Forbidden",
            "{\"ok\":false,\"error\":\"cross_site_request\"}",
        );
    }

    if req.method == "POST" && req.path == "/api/focus" {
        if req.query.contains("attach=1") {
            if ViewerBridgeClient::discover().is_some() {
                app.disconnect_remote();
                *app.mode.lock().unwrap() = "viewer".into();
                app.update_hud(
                    "idle",
                    crate::i18n::tr("Viewer Linked", "뷰어 연동됨"),
                    crate::i18n::tr("Ctrl+Shift+Space to type", "Ctrl+Shift+Space 입력"),
                    0.0,
                    true,
                );
                app.broadcast("{\"type\":\"state_changed\"}");
            }
        }
        #[cfg(windows)]
        {
            if app.open_web {
                if app.clients.lock().unwrap().is_empty() {
                    let _ = spawn_edge_app_window(app.port, &app.session_token);
                } else {
                    focus_edge_app_window();
                }
            } else {
                let hint = if app.mode.lock().unwrap().as_str() == "viewer" {
                    crate::i18n::tr(
                        "Remote viewer linked · Type command and press Enter (Esc to close)",
                        "원격 뷰어 연동 중 · 명령 입력 후 Enter (Esc 닫기)",
                    )
                } else {
                    ""
                };
                app.overlay
                    .show_command_bar(app.mic_armed.load(Ordering::Acquire), hint);
            }
        }
        return write_json_response(&mut stream, "200 OK", "{\"ok\":true}");
    }

    if req.method == "GET" && req.path == "/" {
        if !is_authorized(&req, &app.session_token) {
            return write_json_response(
                &mut stream,
                "401 Unauthorized",
                "{\"ok\":false,\"error\":\"invalid_session_token\"}",
            );
        }
        let cookie = format!(
            "Set-Cookie: cm_desk_ai={}; Path=/; HttpOnly; SameSite=Strict\r\n",
            app.session_token
        );
        return write_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            &cookie,
            DESKTOP_AI_HTML.as_bytes(),
        );
    }

    if !is_authorized(&req, &app.session_token) {
        return write_json_response(
            &mut stream,
            "401 Unauthorized",
            "{\"ok\":false,\"error\":\"unauthorized\"}",
        );
    }

    if req.method == "GET" && req.path == "/ws" {
        return handle_ws(stream, &req, app);
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/state") => write_json_response(&mut stream, "200 OK", &app.state_json()),
        ("GET", "/api/snapshot.jpg") => match app.capture_current_snapshot() {
            Ok((jpg, _, _)) => write_http_response(&mut stream, "200 OK", "image/jpeg", "", &jpg),
            Err(e) => write_json_response(
                &mut stream,
                "503 Service Unavailable",
                &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
            ),
        },
        ("POST", "/api/mode") => {
            let body = String::from_utf8_lossy(&req.body);
            let mode = parse_json(&body)
                .and_then(|v| v.get_str("mode").map(str::to_owned))
                .unwrap_or_else(|| "local".into());
            if mode == "viewer" && ViewerBridgeClient::discover().is_none() {
                let err = crate::i18n::tr(
                    "No running Computer Mirror viewer was found.",
                    "실행 중인 Computer Mirror 뷰어가 없습니다.",
                );
                return write_json_response(
                    &mut stream,
                    "409 Conflict",
                    &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(err)),
                );
            }
            if let Some(host_id) = mode.strip_prefix("remote:") {
                if let Err(e) = app.connect_remote(host_id) {
                    return write_json_response(
                        &mut stream,
                        "503 Service Unavailable",
                        &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
                    );
                }
            } else {
                app.disconnect_remote();
            }
            *app.mode.lock().unwrap() = mode;
            write_json_response(&mut stream, "200 OK", &app.state_json())
        }
        ("POST", "/api/settings") => {
            let body = String::from_utf8_lossy(&req.body);
            if let Some(v) = parse_json(&body) {
                if let Some(p) = v.get_str("profile") {
                    if p == "smart" || p == "fast" || p == "accurate" {
                        *app.profile.lock().unwrap() = p.to_owned();
                    }
                }
                if let Some(lg) = v.get_str("language") {
                    let norm = crate::i18n::normalize_setting(lg).to_owned();
                    crate::i18n::set_lang_setting(&norm);
                    *app.language.lock().unwrap() = norm;
                    if !app.running.load(Ordering::Acquire) {
                        app.sync_idle_hud();
                    }
                }
                {
                    let mut cfg = app.vision.cfg.lock().unwrap();
                    if let Some(u) = v.get_str("gateway_url") {
                        if u.starts_with("https://") {
                            cfg.gateway_url = u.trim().to_owned();
                        }
                    }
                    if let Some(pin) = v.get_str("gateway_pin") {
                        if !pin.trim().is_empty() {
                            cfg.gateway_pin = pin.trim().to_owned();
                        }
                    }
                    if let Some(asr) = v.get_str("asr_endpoint") {
                        if !asr.trim().is_empty() {
                            cfg.asr_endpoint = asr.trim().to_owned();
                        }
                    }
                }
                app.save_settings_file();
            }
            write_json_response(&mut stream, "200 OK", &app.state_json())
        }
        ("POST", "/api/chat/reset") => {
            app.conversation.lock().unwrap().clear();
            app.broadcast("{\"type\":\"chat_reset\"}");
            write_json_response(&mut stream, "200 OK", "{\"ok\":true}")
        }
        ("POST", "/api/stt") => {
            let lang = req
                .query_param("lang")
                .unwrap_or_else(|| crate::i18n::current_lang().code().into());
            // 1. Adaptive 3-zone CAM++ voiceprint gate (runs locally in ~20-50ms CPU, bypasses <0.55s stops)
            let vp = app.voiceprint.evaluate_pcm16(&req.body);
            if !vp.pass {
                return write_json_response(
                    &mut stream,
                    "200 OK",
                    &format!(
                        "{{\"ok\":true,\"text\":\"\",\"blocked_by_voiceprint\":true,\"ms\":{},{}}}",
                        vp.ms,
                        vp.to_json_fields()
                    ),
                );
            }
            match app.transcribe_pcm16_smart(&req.body, &lang) {
                Ok((text, ms, used_ep)) => {
                    if should_drop_short_bypass_utterance(&vp.zone, &text) {
                        return write_json_response(
                            &mut stream,
                            "200 OK",
                            &format!(
                                "{{\"ok\":true,\"text\":\"\",\"blocked_by_voiceprint\":true,\"short_non_stop\":true,\"ms\":{ms},{}}}",
                                vp.to_json_fields()
                            ),
                        );
                    }
                    let engine_tag = if used_ep.contains(":17495") {
                        "tinyasr"
                    } else if used_ep.starts_with("https://") || used_ep.contains(":17496") {
                        "cohere-asr"
                    } else if used_ep.starts_with("http://") {
                        "local-stt"
                    } else {
                        "qwen3-asr"
                    };
                    write_json_response(
                        &mut stream,
                        "200 OK",
                        &format!(
                            "{{\"ok\":true,\"text\":\"{}\",\"ms\":{ms},\"engine\":\"{engine_tag}\",{}}}",
                            json_escape(&text),
                            vp.to_json_fields()
                        ),
                    )
                }
                Err(e) => write_json_response(
                    &mut stream,
                    "503 Service Unavailable",
                    &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
                ),
            }
        }
        ("GET", "/api/voiceprint/status") => {
            write_json_response(&mut stream, "200 OK", &app.voiceprint.status_json())
        }
        ("POST", "/api/voiceprint/toggle") => {
            let body = String::from_utf8_lossy(&req.body);
            if let Some(en) = parse_json(&body).and_then(|v| v.get_bool("enabled")) {
                app.voiceprint.set_enabled(en);
            }
            write_json_response(&mut stream, "200 OK", &app.voiceprint.status_json())
        }
        ("POST", "/api/voiceprint/reset") => {
            app.voiceprint.reset();
            write_json_response(&mut stream, "200 OK", &app.voiceprint.status_json())
        }
        ("POST", "/api/overlay/draw") => {
            app.overlay.start_draw_mode();
            write_json_response(&mut stream, "200 OK", "{\"ok\":true,\"started\":true}")
        }
        ("POST", "/api/overlay/callout") => {
            let body = String::from_utf8_lossy(&req.body);
            if let Some(v) = parse_json(&body) {
                let x = v.get_f64("x").unwrap_or(0.5);
                let y = v.get_f64("y").unwrap_or(0.5);
                let title = v.get_str("title").unwrap_or(crate::i18n::tr("Info", "안내"));
                let text = v.get_str("text").unwrap_or("");
                let dur = v.get_f64("duration_ms").unwrap_or(9000.0) as u32;
                app.overlay.show_callout(x, y, title, text, dur);
            }
            write_json_response(&mut stream, "200 OK", "{\"ok\":true}")
        }
        ("POST", "/api/overlay/clear") => {
            *app.pending_annotated.lock().unwrap() = None;
            app.overlay.clear();
            write_json_response(&mut stream, "200 OK", "{\"ok\":true}")
        }
        ("POST", "/api/hud") => {
            let body = String::from_utf8_lossy(&req.body);
            if let Some(v) = parse_json(&body) {
                let st = v.get_str("state").unwrap_or("idle");
                let label = v.get_str("label").unwrap_or("Mirror AI");
                let detail = v.get_str("detail").unwrap_or("");
                let level = v.get_f64("level").unwrap_or(0.0) as f32;
                let visible = v.get_bool("visible").unwrap_or(true);
                app.hud_visible.store(visible, Ordering::Release);
                app.sync_ui_flags();
                if !app.headless {
                    app.overlay.update_hud(st, label, detail, level, visible);
                }
            }
            write_json_response(&mut stream, "200 OK", "{\"ok\":true}")
        }
        ("POST", "/api/quit") => {
            app.stop_immediately();
            app.disconnect_remote();
            app.overlay.shutdown();
            let _ = write_json_response(&mut stream, "200 OK", "{\"ok\":true}");
            thread::spawn(|| {
                thread::sleep(Duration::from_millis(120));
                std::process::exit(0);
            });
            return Ok(());
        }
        ("POST", "/api/manual/click") => {
            let body = String::from_utf8_lossy(&req.body);
            if let Some(v) = parse_json(&body) {
                let x = v.get_f64("x").unwrap_or(0.5).clamp(0.0, 1.0);
                let y = v.get_f64("y").unwrap_or(0.5).clamp(0.0, 1.0);
                let act = ParsedAiAction::manual_click(x, y);
                let _ = app.execute_action_on_target(&act);
            }
            write_json_response(&mut stream, "200 OK", "{\"ok\":true}")
        }
        ("POST", "/api/ai/stop") => {
            app.stop_immediately();
            write_json_response(&mut stream, "200 OK", "{\"ok\":true}")
        }
        ("POST", "/api/tts") => {
            let body = String::from_utf8_lossy(&req.body);
            let text = parse_json(&body)
                .and_then(|v| v.get_str("text").map(str::to_owned))
                .unwrap_or_default();
            #[cfg(windows)]
            {
                let res = crate::desktop_ai::local_win::speak_local_tts_blocking(&text);
                return match res {
                    Ok(()) => write_json_response(&mut stream, "200 OK", "{\"ok\":true}"),
                    Err(e) => write_json_response(
                        &mut stream,
                        "500 Internal Server Error",
                        &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
                    ),
                };
            }
            #[cfg(target_os = "macos")]
            {
                let has_hangul = text.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
                let voice = if has_hangul || crate::i18n::is_korean() {
                    "Yuna"
                } else {
                    "Samantha"
                };
                let _ = std::process::Command::new("say")
                    .args(["-v", voice, &text])
                    .status();
                return write_json_response(&mut stream, "200 OK", "{\"ok\":true}");
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                let _ = text;
                write_json_response(&mut stream, "200 OK", "{\"ok\":true}")
            }
        }
        ("POST", "/api/tts/stop") => {
            #[cfg(windows)]
            crate::desktop_ai::local_win::stop_local_tts();
            write_json_response(&mut stream, "200 OK", "{\"ok\":true}")
        }
        ("POST", "/api/ai/run") => {
            let body = String::from_utf8_lossy(&req.body);
            let parsed = parse_json(&body);
            let prompt = parsed
                .as_ref()
                .and_then(|v| v.get_str("prompt").map(str::to_owned))
                .unwrap_or_default()
                .trim()
                .to_owned();
            if prompt.is_empty() {
                let err = crate::i18n::tr("Please enter a command.", "명령을 입력해 주세요.");
                return write_json_response(
                    &mut stream,
                    "400 Bad Request",
                    &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(err)),
                );
            }
            let profile = parsed
                .as_ref()
                .and_then(|v| v.get_str("profile").map(str::to_owned))
                .unwrap_or_else(|| app.profile.lock().unwrap().clone());
            let dry_run = parsed
                .as_ref()
                .and_then(|v| v.get_bool("dry_run"))
                .unwrap_or(false);
            let utt_id = parsed
                .as_ref()
                .and_then(|v| v.get_str("utt_id").map(str::to_owned))
                .unwrap_or_default();

            // Full-Duplex 5-way routing when a task is ALREADY running:
            // Backchannel -> ignore | Stop -> halt | ReplaceTask -> cancel & pivot |
            // LiveSteer -> preempt stale action & redirect | QueueNext -> chained turn_queue.
            if app.running.load(Ordering::Acquire) {
                match app.route_duplex_during_run(prompt, profile, dry_run, &utt_id) {
                    DuplexRouteOutcome::Backchannel => {
                        return write_json_response(
                            &mut stream,
                            "200 OK",
                            "{\"ok\":true,\"routed\":\"backchannel\"}",
                        );
                    }
                    DuplexRouteOutcome::Stop => {
                        return write_json_response(
                            &mut stream,
                            "200 OK",
                            "{\"ok\":true,\"routed\":\"stop\"}",
                        );
                    }
                    DuplexRouteOutcome::Replace(new_task) => {
                        return write_json_response(
                            &mut stream,
                            "200 OK",
                            &format!(
                                "{{\"ok\":true,\"routed\":\"replace\",\"task\":\"{}\"}}",
                                json_escape(&new_task)
                            ),
                        );
                    }
                    DuplexRouteOutcome::QueueNext(qlen) => {
                        return write_json_response(
                            &mut stream,
                            "200 OK",
                            &format!("{{\"ok\":true,\"routed\":\"queued\",\"queue_len\":{qlen}}}"),
                        );
                    }
                    DuplexRouteOutcome::LiveSteer => {
                        return write_json_response(
                            &mut stream,
                            "200 OK",
                            "{\"ok\":true,\"routed\":\"steering\"}",
                        );
                    }
                }
            }

            if app
                .running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                app.turn_queue.lock().unwrap().push_back(QueuedTask {
                    prompt,
                    profile,
                    dry_run,
                });
                return write_json_response(
                    &mut stream,
                    "200 OK",
                    "{\"ok\":true,\"routed\":\"queued\"}",
                );
            }
            if !utt_id.is_empty() {
                app.voiceprint.confirm_owner(&utt_id);
            }
            let run_id = app.prepare_fresh_task_run();

            let app_bg = app.clone();
            thread::spawn(move || {
                run_ai_loop_chain(app_bg, run_id, prompt, profile, dry_run);
            });
            write_json_response(&mut stream, "200 OK", "{\"ok\":true,\"started\":true}")
        }
        _ => write_json_response(
            &mut stream,
            "404 Not Found",
            "{\"ok\":false,\"error\":\"not_found\"}",
        ),
    }
}

fn task_prefers_initial_vision(task: &str, uia_elem_count: usize) -> bool {
    if uia_elem_count < 4 {
        return true;
    }
    let t = task.to_ascii_lowercase();
    const VISUAL_HINTS: &[&str] = &[
        "화면", "보여", "보이", "뭐가 있", "무엇이 있", "설명해", "테트리스", "게임",
        "플레이", "그림", "이미지", "사진", "영상", "캡처", "스크린샷", "색깔",
        "screen", "screenshot", "describe", "tetris", "game", "play",
    ];
    VISUAL_HINTS.iter().any(|k| t.contains(k))
}

fn wait_for_fresh_remote_frame(app: &DesktopAppState, prev_seq: u64, timeout_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if app.stop_flag.load(Ordering::Acquire) {
            return;
        }
        if let Some((seq, _)) = app.transcoder.latest_jpeg() {
            if seq > prev_seq {
                return;
            }
        }
        if Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

struct RunActiveGuard {
    app: Arc<DesktopAppState>,
    run_id: u64,
}

impl Drop for RunActiveGuard {
    fn drop(&mut self) {
        if self.app.active_run_id.load(Ordering::Acquire) == self.run_id {
            self.app.running.store(false, Ordering::Release);
        }
    }
}

fn run_ai_loop_chain(
    app: Arc<DesktopAppState>,
    run_id: u64,
    first_task: String,
    first_profile: String,
    first_dry: bool,
) {
    let _guard = RunActiveGuard {
        app: app.clone(),
        run_id,
    };
    let mut cur = Some(QueuedTask {
        prompt: first_task,
        profile: first_profile,
        dry_run: first_dry,
    });
    while let Some(t) = cur {
        if app.stop_flag.load(Ordering::Acquire)
            || app.active_run_id.load(Ordering::Acquire) != run_id
        {
            break;
        }
        run_ai_loop(app.clone(), run_id, t.prompt, t.profile, t.dry_run);
        if app.stop_flag.load(Ordering::Acquire)
            || app.active_run_id.load(Ordering::Acquire) != run_id
        {
            break;
        }
        // Priority 1: Mid-task ReplaceTask pivot ("아냐 그만하고 ~") runs immediately ahead of turn_queue.
        if let Some(repl) = app.pending_replace.lock().unwrap().take() {
            app.running.store(true, Ordering::Release);
            app.step_abort_flag.store(false, Ordering::Release);
            app.broadcast("{\"type\":\"state_changed\"}");
            cur = Some(repl);
            continue;
        }
        // Priority 2: Deferred QueueNext follow-up ("끝나면 ~").
        cur = app.turn_queue.lock().unwrap().pop_front();
        if cur.is_some() {
            app.running.store(true, Ordering::Release);
            app.step_abort_flag.store(false, Ordering::Release);
            app.broadcast("{\"type\":\"state_changed\"}");
        }
    }
}

fn task_wants_new_window(task: &str) -> bool {
    let low = task.to_ascii_lowercase();
    const KWS: &[&str] = &[
        "새 창",
        "새창",
        "새로 열",
        "새 메모장",
        "새 탭",
        "new window",
        "new tab",
    ];
    KWS.iter().any(|k| low.contains(k))
}

fn task_allows_bulk_close(task: &str) -> bool {
    let low = task.to_ascii_lowercase();
    const KWS: &[&str] = &["다 닫", "모두 닫", "전부 닫", "close all"];
    KWS.iter().any(|k| low.contains(k))
}

fn extract_named_app_in_task(text: &str) -> Option<&'static str> {
    let low = text.to_ascii_lowercase();
    const APPS: &[(&str, &str)] = &[
        ("메모장", "notepad"),
        ("notepad", "notepad"),
        ("크롬", "chrome"),
        ("chrome", "chrome"),
        ("카카오톡", "kakaotalk"),
        ("kakaotalk", "kakaotalk"),
        ("탐색기", "explorer"),
        ("explorer", "explorer"),
        ("계산기", "calc"),
        ("calc", "calc"),
        ("엣지", "edge"),
        ("edge", "edge"),
        ("엑셀", "excel"),
        ("excel", "excel"),
        ("워드", "word"),
        ("word", "word"),
        ("파워포인트", "powerpoint"),
        ("powerpoint", "powerpoint"),
    ];
    APPS.iter()
        .find(|&&(needle, _)| low.contains(needle))
        .map(|&(_, canonical)| canonical)
}

fn uia_label_for_element(act: &ParsedAiAction, uia_pairs: &[(u32, String)]) -> Option<String> {
    let eid = act.element_id?;
    uia_pairs
        .iter()
        .find(|(id, _)| *id == eid)
        .map(|(_, label)| label.trim().to_ascii_lowercase())
}

fn is_window_close_action(act: &ParsedAiAction, uia_pairs: &[(u32, String)]) -> bool {
    if matches!(act.action.as_str(), "key" | "hotkey" | "press") {
        let k = act.key.to_ascii_lowercase().replace(' ', "");
        return matches!(k.as_str(), "alt+f4" | "ctrl+q" | "ctrl+shift+w");
    }
    if act.action == "click_element" {
        if let Some(lbl) = uia_label_for_element(act, uia_pairs) {
            return matches!(lbl.as_str(), "닫기" | "close" | "창 닫기" | "종료" | "quit");
        }
    }
    false
}

fn is_tab_or_dismiss_close_action(act: &ParsedAiAction, uia_pairs: &[(u32, String)]) -> bool {
    if is_window_close_action(act, uia_pairs) {
        return true;
    }
    if matches!(act.action.as_str(), "key" | "hotkey" | "press")
        && act.key.to_ascii_lowercase().replace(' ', "") == "ctrl+w"
    {
        return true;
    }
    if act.action == "click_element" {
        if let Some(lbl) = uia_label_for_element(act, uia_pairs) {
            return lbl.contains("저장하지 않음")
                || lbl.contains("don't save")
                || lbl.contains("저장 안 함");
        }
    }
    false
}

fn is_two_cycle_oscillation(recent_sigs: &VecDeque<String>, cur_sig: &str) -> bool {
    if recent_sigs.len() < 3 {
        return false;
    }
    let n = recent_sigs.len();
    let prev1 = &recent_sigs[n - 1];
    let prev2 = &recent_sigs[n - 2];
    let prev3 = &recent_sigs[n - 3];
    cur_sig == prev2 && prev1 == prev3 && cur_sig != prev1
}

fn run_ai_loop(
    app: Arc<DesktopAppState>,
    run_id: u64,
    task: String,
    profile: String,
    dry_run: bool,
) {
    let max_steps = if dry_run { 1 } else { MAX_LIVE_STEPS };
    const MAX_PREEMPTS: usize = 16;
    let mut step_history = String::new();
    let mut memory_notes: Vec<String> = Vec::new();
    let mut active_steering: Vec<String> = Vec::new();
    let mut final_msg = String::new();
    let mut prev_img_hash: Option<u64> = None;
    let mut prev_action_sig = String::new();
    let mut recent_action_sigs: VecDeque<String> = VecDeque::with_capacity(6);
    let mut same_action_streak: usize = 0;
    let mut consecutive_stuck: usize = 0;
    let mut closed_count: usize = 0;
    let mut full_task_context = task.clone();
    let mut force_vision = false;
    let mut ledger_plan: Vec<String> = Vec::new();
    let mut ledger_completed: Vec<String> = Vec::new();
    let mut ledger_next_step = String::new();
    let mut last_frame_seq: u64 = app.transcoder.latest_jpeg().map(|(s, _)| s).unwrap_or(0);
    let mut last_screenshot: Option<Vec<u8>> = None;

    let conv_snapshot: Vec<ChatTurn> = app.conversation.lock().unwrap().clone();
    let short_task: String = task.chars().take(24).collect();
    app.update_hud("running", crate::i18n::tr("AI Running", "AI 실행 중"), &short_task, 0.0, true);
    let start_mode = app.mode.lock().unwrap().clone();
    append_dive_trace(
        "START",
        &format!("mode={start_mode} dry_run={dry_run} task=\"{task}\""),
    );

    let mut step: usize = 0;
    let mut preempts: usize = 0;
    while step < max_steps {
        if app.stop_flag.load(Ordering::Acquire)
            || app.active_run_id.load(Ordering::Acquire) != run_id
        {
            return;
        }
        if app.pending_replace.lock().unwrap().is_some() {
            append_dive_trace("REPLACE_PREEMPT", "exiting active task early for voice replacement");
            return;
        }

        // Full-Duplex live steering injection: drain mid-flight user corrections before this step,
        // clear stale plan/stuck state, and force a fresh live screenshot!
        let steer_notes: Vec<String> = app.live_steering.lock().unwrap().drain(..).collect();
        if !steer_notes.is_empty() {
            for sn in &steer_notes {
                append_dive_trace("STEER", sn);
                active_steering.push(sn.clone());
                while active_steering.len() > 6 {
                    active_steering.remove(0);
                }
                full_task_context.push(' ');
                full_task_context.push_str(sn);
                step_history.push_str(&if crate::i18n::is_korean() {
                    format!("- [실시간 사용자 방향 수정 — 최우선 반영]: {sn}\n")
                } else {
                    format!("- [Live User Steering — Highest Priority]: {sn}\n")
                });
            }
            ledger_plan.clear();
            ledger_next_step.clear();
            recent_action_sigs.clear();
            same_action_streak = 0;
            consecutive_stuck = 0;
            force_vision = true;
        }

        let step_steer_epoch = app.steer_epoch.load(Ordering::Acquire);
        if !app.stop_flag.load(Ordering::Acquire)
            && app.steer_epoch.load(Ordering::Acquire) == step_steer_epoch
        {
            app.step_abort_flag.store(false, Ordering::Release);
        }
        step += 1;

        let mode = app.mode.lock().unwrap().clone();
        let is_local_win = cfg!(windows) && mode == "local";

        // Consume pending Alt+D red-pen annotated screenshot on Step 1 if present!
        let annotated_step1 = if step == 1 {
            app.pending_annotated.lock().unwrap().take()
        } else {
            None
        };
        if annotated_step1.is_some() {
            force_vision = true;
        }

        // Fresh-frame sync on Step >= 2 for remote streaming targets so we never act on a stale frame.
        if step >= 2 && mode.starts_with("remote:") {
            wait_for_fresh_remote_frame(&app, last_frame_seq, 900);
        }

        let open_windows: Vec<String> = if is_local_win {
            #[cfg(windows)]
            {
                crate::desktop_ai::local_win::list_visible_windows()
            }
            #[cfg(not(windows))]
            {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        #[cfg(windows)]
        let (uia_summary, uia_count, uia_pairs, uia_elements, uia_win_title): (
            Option<String>,
            usize,
            Vec<(u32, String)>,
            Vec<crate::desktop_ai::local_win::UiaElement>,
            String,
        ) = if is_local_win {
            match crate::desktop_ai::local_win::inspect_active_window_uia(None) {
                Ok(snap) => {
                    let cnt = snap.elements.len();
                    let wtitle = snap.window_title.clone();
                    let pairs: Vec<(u32, String)> = snap
                        .elements
                        .iter()
                        .map(|e| (e.id, e.name.clone()))
                        .collect();
                    let summary = snap.format_for_prompt();
                    (Some(summary), cnt, pairs, snap.elements, wtitle)
                }
                Err(_) => (None, 0, Vec::new(), Vec::new(), String::new()),
            }
        } else {
            (None, 0, Vec::new(), Vec::new(), String::new())
        };
        #[cfg(not(windows))]
        let (uia_summary, uia_count, uia_pairs, uia_win_title): (Option<String>, usize, Vec<(u32, String)>, String) =
            (None, 0, Vec::new(), String::new());

        // Skyfall-inspired Zero-LLM Instant Layer on Step 1 (0 ms, skips screenshot + LLM!)
        if step == 1 {
            let target_os_hint: String = if is_local_win {
                "Windows".into()
            } else if mode == "viewer" {
                ViewerBridgeClient::discover()
                    .map(|b| b.host_os)
                    .unwrap_or_else(|| "Windows".into())
            } else if let Some(hid) = mode.strip_prefix("remote:") {
                app.app_cfg
                    .targets
                    .iter()
                    .find(|t| t.id == hid)
                    .map(|t| t.os.clone())
                    .unwrap_or_else(|| "Windows".into())
            } else {
                std::env::consts::OS.into()
            };
            let last_scroll = *app.last_scroll_delta.lock().unwrap();
            let inst_ctx = InstantContext {
                target_os: &target_os_hint,
                is_local_win,
                open_windows: &open_windows,
                uia_elements: &uia_pairs,
                last_scroll_delta: last_scroll,
            };
            match try_resolve(&task, &inst_ctx) {
                InstantResolution::StopRequested => {
                    app.stop_immediately();
                    app.running.store(false, Ordering::Release);
                    return;
                }
                InstantResolution::Blocked(reason) => {
                    app.report_error(&reason);
                    app.running.store(false, Ordering::Release);
                    return;
                }
                InstantResolution::Actions(acts) => {
                    let mut last_inst_msg = String::new();
                    let mut instant_preempted = false;
                    for (idx, act) in acts.iter().enumerate() {
                        if app.stop_flag.load(Ordering::Acquire) {
                            app.running.store(false, Ordering::Release);
                            return;
                        }
                        if app.steer_epoch.load(Ordering::Acquire) != step_steer_epoch {
                            instant_preempted = true;
                            break;
                        }
                        if !dry_run && is_mutating_action(act) {
                            match app.wait_for_voice_barge_in_verdict(step_steer_epoch, 4500) {
                                BargeInWaitOutcome::Stopped => {
                                    app.running.store(false, Ordering::Release);
                                    return;
                                }
                                BargeInWaitOutcome::Preempted => {
                                    instant_preempted = true;
                                    break;
                                }
                                BargeInWaitOutcome::Proceed => {}
                            }
                        }
                        if act.action == "scroll" && act.delta != 0 {
                            *app.last_scroll_delta.lock().unwrap() = Some(act.delta);
                        }
                        let mut resolved_xy: Option<(f64, f64)> = None;
                        let summary = if dry_run {
                            format!(
                                "{} {} {}",
                                crate::i18n::tr("[Preview · Instant]", "[미리보기 · 즉시규칙]"),
                                act.action,
                                act.thought
                            )
                        } else {
                            if let Err(reason) = check_action_safety(act) {
                                app.report_error(&reason);
                                app.running.store(false, Ordering::Release);
                                return;
                            }
                            match app.execute_action_on_target(act) {
                                Ok((s, xy)) => {
                                    resolved_xy = xy;
                                    s
                                }
                                Err(e) => {
                                    app.report_error(&e);
                                    app.running.store(false, Ordering::Release);
                                    return;
                                }
                            }
                        };
                        let (dx, dy) = resolved_xy.unwrap_or((act.x, act.y));
                        app.broadcast(&format!(
                            "{{\"type\":\"ai_step\",\"step\":{},\"action\":\"{}\",\"x\":{:.4},\"y\":{:.4},\"thought\":\"{}\",\"message\":\"{}\",\"summary\":\"{}\",\"model\":\"instant-rule\",\"llm_ms\":0,\"vision\":false}}",
                            idx + 1,
                            json_escape(&act.action),
                            dx,
                            dy,
                            json_escape(&act.thought),
                            json_escape(&summary),
                            json_escape(&summary),
                        ));
                        last_inst_msg = if !act.thought.is_empty() {
                            act.thought.clone()
                        } else {
                            summary.clone()
                        };
                        append_dive_trace(
                            "INSTANT",
                            &format!(
                                "action={} key=\"{}\" title=\"{}\" app=\"{}\" -> \"{}\"",
                                act.action, act.key, act.title, act.app, summary
                            ),
                        );
                        if dry_run {
                            break;
                        }
                        if idx + 1 < acts.len() {
                            match app.sleep_interruptible(step_steer_epoch, 120) {
                                BargeInWaitOutcome::Stopped => {
                                    app.running.store(false, Ordering::Release);
                                    return;
                                }
                                BargeInWaitOutcome::Preempted => {
                                    instant_preempted = true;
                                    break;
                                }
                                BargeInWaitOutcome::Proceed => {}
                            }
                        }
                    }
                    if instant_preempted {
                        append_dive_trace("STEER_PREEMPT", "instant action sequence preempted");
                        app.broadcast("{\"type\":\"ai_steer_preempt\"}");
                        force_vision = true;
                        if preempts < MAX_PREEMPTS {
                            preempts += 1;
                            step = step.saturating_sub(1);
                        }
                        continue;
                    }
                    final_msg = last_inst_msg;
                    if !dry_run
                        && (app.steer_epoch.load(Ordering::Acquire) != step_steer_epoch
                            || !app.live_steering.lock().unwrap().is_empty()
                            || app.pending_replace.lock().unwrap().is_some())
                    {
                        force_vision = true;
                        continue;
                    }
                    break;
                }
                InstantResolution::NeedsModel => {}
            }
        }

        let (always_vision, set_of_mark, base_max_w) = {
            let cfg = app.vision.cfg.lock().unwrap();
            (cfg.always_vision, cfg.set_of_mark, cfg.vision_max_width)
        };
        let attach_screenshot = !is_local_win
            || force_vision
            || always_vision
            || (step == 1 && task_prefers_initial_vision(&task, uia_count));
        let want_hi_res = is_korean_explain_request(&task) || annotated_step1.is_some();
        // In remote viewer mode (no local UIA tree), the screenshot is the model's only eyes —
        // keep at least 1280px (1440px for explain) so Korean UI text on HiDPI displays stays crisp.
        let cap_max_w = if !is_local_win {
            if want_hi_res {
                base_max_w.max(1440)
            } else {
                base_max_w.max(1280)
            }
        } else if want_hi_res {
            base_max_w.max(1280)
        } else {
            base_max_w
        };
        let cap_q = if want_hi_res || !is_local_win { 84u8 } else { 78u8 };
        let used_som = is_local_win && attach_screenshot && set_of_mark && {
            #[cfg(windows)]
            {
                !uia_elements.is_empty()
            }
            #[cfg(not(windows))]
            {
                false
            }
        };

        let mut annotated_hint = String::new();
        let (jpg_opt, target_os, hud_hint): (Option<Vec<u8>>, String, Option<String>) =
            if let Some(ann) = annotated_step1 {
                let gx = (ann.center_x * 1000.0).round() as i32;
                let gy = (ann.center_y * 1000.0).round() as i32;
                annotated_hint = if crate::i18n::is_korean() {
                    format!(
                        "\n[빨간 펜 표시 좌표] 사용자가 화면의 ({gx},{gy}) 주변을 빨간 펜으로 직접 동그라미 쳐서 가리켰습니다. 이 영역을 기준으로 분석하고, 설명 요청이면 callout 액션(x:{gx}, y:{gy}) 또는 done.message로 60~160자 한국어 핵심 설명을 남기세요."
                    )
                } else {
                    format!(
                        "\n[Red-Pen Circle Coordinates] The user circled around ({gx},{gy}) on screen with a red pen. Analyze that region, and if asked to explain, return a callout (x:{gx}, y:{gy}) or done.message with a clear 1-3 sentence English explanation."
                    )
                };
                prev_img_hash = Some(fnv1a_64(&ann.jpeg));
                last_screenshot = Some(ann.jpeg.clone());
                (
                    Some(ann.jpeg),
                    "Windows".into(),
                    Some(
                        crate::i18n::tr(
                            "Inspect the actual text and icons inside the red-circled area.",
                            "빨간 펜으로 표시된 영역의 실제 텍스트·아이콘을 확인하세요.",
                        )
                        .into(),
                    ),
                )
            } else if attach_screenshot {
                #[cfg(windows)]
                let snap_res = {
                    let som_slice: &[crate::desktop_ai::local_win::UiaElement] =
                        if set_of_mark { &uia_elements } else { &[] };
                    app.capture_current_snapshot_ex(cap_max_w, cap_q, som_slice)
                };
                #[cfg(not(windows))]
                let snap_res = app.capture_current_snapshot_ex(cap_max_w, cap_q);
                match snap_res {
                    Ok((jpg, os, hud)) => {
                        if mode.starts_with("remote:") {
                            last_frame_seq = app.transcoder.latest_jpeg().map(|(s, _)| s).unwrap_or(last_frame_seq);
                        }
                        let cur_hash = fnv1a_64(&jpg);
                        if let Some(ph) = prev_img_hash {
                            if ph == cur_hash {
                                consecutive_stuck += 1;
                                step_history.push_str(crate::i18n::tr(
                                    "- ⚠️ Screen did not change after the last action. Try click_element, focus_window, or another approach.\n",
                                    "- ⚠️ 직전 행동 후 화면 변화가 없었습니다. click_element·focus_window·다른 접근을 시도하세요.\n",
                                ));
                            } else {
                                consecutive_stuck = 0;
                            }
                        }
                        prev_img_hash = Some(cur_hash);
                        last_screenshot = Some(jpg.clone());
                        (Some(jpg), os, hud)
                    }
                    Err(e) => {
                        app.report_error(&e);
                        app.running.store(false, Ordering::Release);
                        return;
                    }
                }
            } else {
                (
                    None,
                    "Windows".into(),
                    Some(
                        crate::i18n::tr(
                            "Do not click the 'Computer Mirror AI' control window on the edge of the screen.",
                            "화면 가장자리의 'Computer Mirror AI' 제어 창은 클릭하지 마세요.",
                        )
                        .into(),
                    ),
                )
            };

        // Static system prompt keeps Basalt KV prefix cache hot across every step!
        let sys_prompt = desktop_static_system_prompt_ex(&target_os, is_local_win, hud_hint.as_deref());
        let dyn_ctx = desktop_dynamic_context_block(
            &open_windows,
            uia_summary.as_deref(),
            jpg_opt.is_some(),
            used_som,
        );
        let ledger_line = if !ledger_plan.is_empty() || !ledger_completed.is_empty() || !ledger_next_step.is_empty() {
            format!(
                "\nSTATE_LEDGER: plan={:?} completed={:?} next_step=\"{}\"",
                ledger_plan, ledger_completed, ledger_next_step
            )
        } else {
            String::new()
        };
        let stuck_line = if consecutive_stuck >= 2 {
            crate::i18n::tr(
                "\n[STUCK_WARNING]: The same screen/action is repeating! Do NOT repeat the same click/command — switch strategy immediately (focus_window, drag, shortcut, etc.).",
                "\n[STUCK_WARNING]: 같은 화면/행동이 반복되고 있습니다! 동일한 클릭·명령을 절대 반복하지 말고 focus_window·drag·단축키 등 다른 전략으로 즉시 전환하세요.",
            )
        } else {
            ""
        };
        let steer_block = format_steering_directive_block(&active_steering);
        let user_prompt = if step_history.is_empty() {
            if crate::i18n::is_korean() {
                format!("{dyn_ctx}\n사용자 요청: {task}{steer_block}{annotated_hint}{ledger_line}\n가장 빠르고 정확한 1단계 행동(또는 callout/done)을 JSON으로 반환하세요.")
            } else {
                format!("{dyn_ctx}\nUser request: {task}{steer_block}{annotated_hint}{ledger_line}\nReturn the fastest, most accurate next single action (or callout/done) as JSON.")
            }
        } else if crate::i18n::is_korean() {
            format!(
                "{dyn_ctx}\n사용자 요청: {task}{steer_block}{annotated_hint}{ledger_line}{stuck_line}\n[이번 작업 진행 기록]\n{step_history}\n위 도구 결과와 실시간 수정 지시를 반영해 다음 1단계 행동(또는 모든 단계 완료 시 done)을 JSON으로 반환하세요."
            )
        } else {
            format!(
                "{dyn_ctx}\nUser request: {task}{steer_block}{annotated_hint}{ledger_line}{stuck_line}\n[Task Progress Log]\n{step_history}\nBased on the tool results and any live user steering above, return the next single action (or done when finished) as JSON."
            )
        };

        let complex_plan = is_korean_planning_task(&task, step)
            || !active_steering.is_empty()
            || consecutive_stuck > 0;
        let (raw_content, used_model, llm_ms) = match app.vision.plan_step_structured_abortable(
            &sys_prompt,
            &conv_snapshot,
            &user_prompt,
            jpg_opt.as_deref(),
            &profile,
            complex_plan,
            || {
                app.stop_flag.load(Ordering::Acquire)
                    || app.active_run_id.load(Ordering::Acquire) != run_id
                    || app.steer_epoch.load(Ordering::Acquire) != step_steer_epoch
            },
        ) {
            Ok(v) => v,
            Err(e) if e == DUPLEX_ABORT_ERR => {
                if app.stop_flag.load(Ordering::Acquire)
                    || app.active_run_id.load(Ordering::Acquire) != run_id
                {
                    return;
                }
                append_dive_trace("STEER_PREEMPT", "aborted in-flight LLM call for voice steering/replace");
                app.broadcast("{\"type\":\"ai_steer_preempt\"}");
                force_vision = true;
                if preempts < MAX_PREEMPTS {
                    preempts += 1;
                    step = step.saturating_sub(1);
                }
                continue;
            }
            Err(e) => {
                app.report_error(&e);
                return;
            }
        };

        if app.stop_flag.load(Ordering::Acquire)
            || app.active_run_id.load(Ordering::Acquire) != run_id
        {
            return;
        }
        // Stale-action firewall: NEVER execute an LLM decision calculated before a voice steering/replace!
        if app.steer_epoch.load(Ordering::Acquire) != step_steer_epoch {
            append_dive_trace("STEER_PREEMPT", "discarded stale LLM action after voice correction");
            app.broadcast("{\"type\":\"ai_steer_preempt\"}");
            force_vision = true;
            if preempts < MAX_PREEMPTS {
                preempts += 1;
                step = step.saturating_sub(1);
            }
            continue;
        }

        let act = parse_ai_action(&raw_content)
            .unwrap_or_else(|| ParsedAiAction::done(raw_content.clone()));

        // Proactive speech-onset hold before mutating GUI input so we don't click while user is interrupting.
        if !dry_run && is_mutating_action(&act) {
            match app.wait_for_voice_barge_in_verdict(step_steer_epoch, 4500) {
                BargeInWaitOutcome::Stopped => {
                    app.running.store(false, Ordering::Release);
                    return;
                }
                BargeInWaitOutcome::Preempted => {
                    append_dive_trace("STEER_PREEMPT", "discarded action during speech barge-in hold");
                    app.broadcast("{\"type\":\"ai_steer_preempt\"}");
                    force_vision = true;
                    if preempts < MAX_PREEMPTS {
                        preempts += 1;
                        step = step.saturating_sub(1);
                    }
                    continue;
                }
                BargeInWaitOutcome::Proceed => {}
            }
        }

        if !act.plan.is_empty() {
            ledger_plan = act.plan.clone();
        }
        if !act.completed.is_empty() {
            ledger_completed = act.completed.clone();
        }
        if !act.next_step.is_empty() || act.action == "done" {
            ledger_next_step = act.next_step.clone();
        }

        if act.action == "see_screen" {
            force_vision = true;
            let summary = if !act.thought.is_empty() {
                act.thought.clone()
            } else {
                crate::i18n::tr(
                    "Inspecting the live screen.",
                    "실시간 화면을 확인하는 중입니다.",
                )
                .into()
            };
            append_dive_trace(
                &format!("STEP {step}"),
                &format!(
                    "win=\"{uia_win_title}\" uia={uia_count} llm_ms={llm_ms} model={used_model} action=see_screen el=None xy=(0.50,0.50) thought=\"{}\" -> summary=\"{summary}\" streak={same_action_streak}",
                    act.thought
                ),
            );
            app.broadcast(&format!(
                "{{\"type\":\"ai_step\",\"step\":{step},\"action\":\"see_screen\",\"x\":0.5,\"y\":0.5,\"thought\":\"{}\",\"message\":\"\",\"summary\":\"{}\",\"model\":\"{}\",\"llm_ms\":{llm_ms},\"vision\":false}}",
                json_escape(&act.thought),
                json_escape(&summary),
                json_escape(&used_model),
            ));
            step_history.push_str(&format!(
                "- Step {step}: see_screen -> {}\n",
                crate::i18n::tr("Latest screenshot attached", "최신 스크린샷 첨부 완료")
            ));
            continue;
        }

        let cur_sig = format!(
            "{}:{}:{:?}:{:.2}:{:.2}:{}:{}:{}:{}:{}:{}:{}",
            act.action,
            act.key,
            act.element_id,
            act.x,
            act.y,
            act.title,
            act.url,
            act.query,
            act.text,
            act.app,
            act.path,
            act.keys.join(",")
        );
        if !dry_run
            && cur_sig == prev_action_sig
            && !matches!(
                act.action.as_str(),
                "key_sequence" | "scroll" | "key_hold" | "mouse_move_relative"
            )
        {
            same_action_streak += 1;
            consecutive_stuck = consecutive_stuck.max(same_action_streak);
            if same_action_streak >= 3 {
                append_dive_trace(
                    "STUCK_ABORT",
                    &format!(
                        "step={step} action={} streak={same_action_streak} title=\"{}\" app=\"{}\"",
                        act.action, act.title, act.app
                    ),
                );
                app.report_error(&if crate::i18n::is_korean() {
                    format!("같은 동작({})이 3회 반복되어 중단했습니다. 화면 상태를 확인해 주세요.", act.action)
                } else {
                    format!("Stopped after repeating the same action ({}) 3 times. Please check the screen.", act.action)
                });
                app.running.store(false, Ordering::Release);
                return;
            }
            step_history.push_str(crate::i18n::tr(
                "- ⚠️ You repeated the exact same action! Use a different tool, coordinates, or window switch — or report why via done.\n",
                "- ⚠️ 직전과 동일한 행동을 반복했습니다! 다른 도구·좌표·창 전환을 사용하거나 불가능하면 done으로 이유를 보고하세요.\n",
            ));
        } else if !dry_run
            && !matches!(
                act.action.as_str(),
                "key_sequence" | "scroll" | "key_hold" | "mouse_move_relative"
            )
            && is_two_cycle_oscillation(&recent_action_sigs, &cur_sig)
        {
            append_dive_trace(
                "OSCILLATION_ABORT",
                &format!(
                    "step={step} action={} title=\"{}\" app=\"{}\" detected A-B-A-B ping-pong",
                    act.action, act.title, act.app
                ),
            );
            app.report_error(&if crate::i18n::is_korean() {
                format!(
                    "두 동작/창 전환({})이 번갈아 반복(핑퐁)되어 자동 중단했습니다.",
                    act.action
                )
            } else {
                format!(
                    "Stopped automatically after detecting an alternating A-B-A-B loop ({}).",
                    act.action
                )
            });
            app.running.store(false, Ordering::Release);
            return;
        } else if cur_sig != prev_action_sig {
            same_action_streak = 0;
        }
        prev_action_sig = cur_sig.clone();
        recent_action_sigs.push_back(cur_sig);
        while recent_action_sigs.len() > 6 {
            recent_action_sigs.pop_front();
        }

        // Destructive window-close guard: prevent closing unrelated apps after target already closed.
        if !dry_run && act.action != "done" && act.action != "finish" && is_window_close_action(&act, &uia_pairs) {
            if closed_count >= 1 && !task_allows_bulk_close(&full_task_context) {
                append_dive_trace(
                    "GUARD_BLOCK",
                    &format!(
                        "step={step} win=\"{uia_win_title}\" action={} el={:?} key=\"{}\" reason=already_closed_{closed_count}",
                        act.action, act.element_id, act.key
                    ),
                );
                step_history.push_str(crate::i18n::tr(
                    "- ⚠️ [Safety Block] A window/tab was already closed. Do not close additional unrelated windows; check Open Windows or return done.\n",
                    "- ⚠️ [안전 차단] 이미 창/탭을 닫았습니다. 다른 앱 창을 추가로 닫지 말고 열려 있는 창 목록을 확인하거나 done으로 보고하세요.\n",
                ));
                consecutive_stuck += 1;
                continue;
            }
            if is_local_win && !uia_win_title.is_empty() {
                if let Some(named) = extract_named_app_in_task(&full_task_context) {
                    if !crate::desktop_ai::window_title_matches_query(&uia_win_title, named) {
                        append_dive_trace(
                            "GUARD_BLOCK",
                            &format!(
                                "step={step} win=\"{uia_win_title}\" action={} el={:?} key=\"{}\" target_app={named}",
                                act.action, act.element_id, act.key
                            ),
                        );
                        step_history.push_str(&if crate::i18n::is_korean() {
                            format!(
                                "- ⚠️ [안전 차단] 현재 활성 창('{uia_win_title}')은 닫으려는 '{named}' 창이 아니므로 닫지 않았습니다. 엉뚱한 앱을 닫지 말고 열려 있는 창 목록을 확인하거나 done으로 보고하세요.\n"
                            )
                        } else {
                            format!(
                                "- ⚠️ [Safety Block] Active window ('{uia_win_title}') is not the requested '{named}' window, so it was not closed. Check Open Windows or return done.\n"
                            )
                        });
                        consecutive_stuck += 1;
                        continue;
                    }
                }
            }
        }

        let prefer_existing_app = !task_wants_new_window(&full_task_context);
        let mut resolved_xy: Option<(f64, f64)> = None;
        let summary = if dry_run {
            format!(
                "{} {} {}",
                crate::i18n::tr("[Preview]", "[미리보기]"),
                act.action,
                if !act.message.is_empty() {
                    act.message.as_str()
                } else {
                    act.thought.as_str()
                }
            )
        } else if act.action == "callout" {
            let body_txt = if !act.message.is_empty() {
                act.message.clone()
            } else {
                act.thought.clone()
            };
            let title_txt = if !act.label.is_empty() {
                act.label.clone()
            } else {
                crate::i18n::tr("Screen Info", "화면 설명").into()
            };
            app.overlay.show_callout(act.x, act.y, &title_txt, &body_txt, 10_000);
            app.broadcast(&format!(
                "{{\"type\":\"ai_callout\",\"x\":{:.4},\"y\":{:.4},\"label\":\"{}\",\"text\":\"{}\"}}",
                act.x,
                act.y,
                json_escape(&title_txt),
                json_escape(&body_txt)
            ));
            body_txt
        } else if act.action == "annotate" {
            let lbl = if !act.label.is_empty() {
                act.label.clone()
            } else {
                act.thought.clone()
            };
            app.overlay.show_annotate(act.x, act.y, &lbl, 4_000);
            lbl
        } else if act.action == "done" || act.action == "finish" {
            let raw_done = if !act.message.is_empty() {
                act.message.clone()
            } else if !act.thought.is_empty() {
                act.thought.clone()
            } else {
                crate::i18n::tr("Done.", "완료했습니다.").into()
            };
            // Anti-Fake-Explain Guard: if user asked to explain and LLM returned empty filler, force 1 real visual readout!
            if is_korean_explain_request(&task) && is_lazy_explain_reply(&raw_done) {
                if let Some(ref scr) = last_screenshot {
                    let explain_sys = crate::i18n::tr(
                        "You are a grounded vision assistant. Without JSON or code fences, explain the visible text, icons, and functionality accurately in 2-4 concise English sentences. Never give empty filler like 'Done'.",
                        "당신은 화면 내용을 근거로 정확하게 설명하는 한국어 비전 도우미입니다. JSON이나 코드펜스 없이 실제 보이는 텍스트·아이콘·기능을 2~4문장(60~160자)으로 핵심만 설명하세요. '설명했습니다' 같은 빈 말 금지.",
                    );
                    let explain_usr = if crate::i18n::is_korean() {
                        format!("사용자 질문: {task}\n화면 내용을 근거로 지금 바로 핵심 설명을 작성해 주세요.")
                    } else {
                        format!("User question: {task}\nWrite a grounded, concise explanation based on what is actually visible on screen.")
                    };
                    if let Ok((grounded, _, _)) = app.vision.plan_step_structured(
                        explain_sys,
                        &[],
                        &explain_usr,
                        Some(scr),
                        &profile,
                        false,
                    ) {
                        let clean_g = grounded.trim().to_owned();
                        if clean_g.chars().count() >= 20 {
                            app.overlay.show_callout(
                                act.x,
                                act.y,
                                crate::i18n::tr("Screen Guide", "화면 해설"),
                                &clean_g,
                                11_000,
                            );
                            clean_g
                        } else {
                            raw_done
                        }
                    } else {
                        raw_done
                    }
                } else {
                    raw_done
                }
            } else {
                raw_done
            }
        } else if !act.batch.is_empty() {
            for b in &act.batch {
                if let Err(reason) = check_action_safety(b) {
                    app.report_error(&reason);
                    app.running.store(false, Ordering::Release);
                    return;
                }
            }
            let has_gesture = act.batch.iter().any(|b| crate::gestures::is_gesture_action(&b.action));
            if is_local_win && has_gesture {
                #[cfg(windows)]
                {
                    match crate::desktop_ai::local_win::execute_local_gesture_batch(&act.batch, &app.step_abort_flag) {
                        Ok(s) => s,
                        Err(_)
                            if !app.stop_flag.load(Ordering::Acquire)
                                && app.steer_epoch.load(Ordering::Acquire) != step_steer_epoch =>
                        {
                            append_dive_trace("STEER_PREEMPT", "aborted active gesture batch for voice steering");
                            app.broadcast("{\"type\":\"ai_steer_preempt\"}");
                            force_vision = true;
                            if preempts < MAX_PREEMPTS {
                                preempts += 1;
                                step = step.saturating_sub(1);
                            }
                            continue;
                        }
                        Err(e) => {
                            app.report_error(&e);
                            app.running.store(false, Ordering::Release);
                            return;
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    crate::i18n::tr("Unsupported OS", "미지원 OS").into()
                }
            } else {
                let mut logs = Vec::new();
                let mut batch_preempted = false;
                for b in &act.batch {
                    if app.stop_flag.load(Ordering::Acquire) {
                        app.running.store(false, Ordering::Release);
                        return;
                    }
                    if app.steer_epoch.load(Ordering::Acquire) != step_steer_epoch {
                        batch_preempted = true;
                        break;
                    }
                    if is_mutating_action(b) {
                        match app.wait_for_voice_barge_in_verdict(step_steer_epoch, 4500) {
                            BargeInWaitOutcome::Stopped => {
                                app.running.store(false, Ordering::Release);
                                return;
                            }
                            BargeInWaitOutcome::Preempted => {
                                batch_preempted = true;
                                break;
                            }
                            BargeInWaitOutcome::Proceed => {}
                        }
                    }
                    match app.execute_action_on_target_ex(b, prefer_existing_app) {
                        Ok((s, xy)) => {
                            if xy.is_some() {
                                resolved_xy = xy;
                            }
                            logs.push(s);
                        }
                        Err(e) => {
                            app.report_error(&e);
                            app.running.store(false, Ordering::Release);
                            return;
                        }
                    }
                }
                if batch_preempted {
                    append_dive_trace("STEER_PREEMPT", "preempted remaining batch actions for voice steering");
                    app.broadcast("{\"type\":\"ai_steer_preempt\"}");
                    force_vision = true;
                    if preempts < MAX_PREEMPTS {
                        preempts += 1;
                        step = step.saturating_sub(1);
                    }
                    continue;
                }
                logs.join(" → ")
            }
        } else {
            if let Err(reason) = check_action_safety(&act) {
                app.report_error(&reason);
                app.running.store(false, Ordering::Release);
                return;
            }
            if act.action == "scroll" && act.delta != 0 {
                *app.last_scroll_delta.lock().unwrap() = Some(act.delta);
            }
            if is_local_win && crate::gestures::is_gesture_action(&act.action) {
                #[cfg(windows)]
                {
                    match crate::desktop_ai::local_win::execute_local_gesture_batch(
                        std::slice::from_ref(&act),
                        &app.step_abort_flag,
                    ) {
                        Ok(s) => {
                            resolved_xy = Some((act.x, act.y));
                            s
                        }
                        Err(_)
                            if !app.stop_flag.load(Ordering::Acquire)
                                && app.steer_epoch.load(Ordering::Acquire) != step_steer_epoch =>
                        {
                            append_dive_trace("STEER_PREEMPT", "aborted active gesture for voice steering");
                            app.broadcast("{\"type\":\"ai_steer_preempt\"}");
                            force_vision = true;
                            if preempts < MAX_PREEMPTS {
                                preempts += 1;
                                step = step.saturating_sub(1);
                            }
                            continue;
                        }
                        Err(e) => {
                            app.report_error(&e);
                            app.running.store(false, Ordering::Release);
                            return;
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    crate::i18n::tr("Unsupported OS", "미지원 OS").into()
                }
            } else {
                match app.execute_action_on_target_ex(&act, prefer_existing_app) {
                    Ok((s, xy)) => {
                        resolved_xy = xy;
                        s
                    }
                    Err(e) => {
                        app.report_error(&e);
                        app.running.store(false, Ordering::Release);
                        return;
                    }
                }
            }
        };

        let (disp_x, disp_y) = resolved_xy.unwrap_or((act.x, act.y));
        let used_vision = jpg_opt.is_some();
        append_dive_trace(
            &format!("STEP {step}"),
            &format!(
                "win=\"{uia_win_title}\" uia={uia_count} llm_ms={llm_ms} model={used_model} action={} el={:?} xy=({disp_x:.2},{disp_y:.2}) args=\"{}|{}|{}|{}|{}\" thought=\"{}\" -> summary=\"{}\" streak={same_action_streak}",
                act.action, act.element_id, act.title, act.app, act.key, act.text, act.path, act.thought, summary
            ),
        );
        let is_fail_summary = summary.starts_with("[실패") || summary.starts_with("[FAIL");
        if !dry_run && !is_fail_summary && is_tab_or_dismiss_close_action(&act, &uia_pairs) {
            closed_count += 1;
        }
        if !dry_run && (is_fail_summary || summary.contains("UIPI")) {
            consecutive_stuck += 1;
            if summary.contains("UIPI") {
                app.report_error(&summary);
                app.running.store(false, Ordering::Release);
                return;
            }
        }
        let step_lbl = format!("Step {step} · {}", act.action);
        let step_det: String = if !act.thought.is_empty() {
            act.thought.chars().take(24).collect()
        } else {
            summary.chars().take(24).collect()
        };
        app.update_hud("running", &step_lbl, &step_det, 0.0, true);
        app.broadcast(&format!(
            "{{\"type\":\"ai_step\",\"step\":{step},\"action\":\"{}\",\"x\":{:.4},\"y\":{:.4},\"thought\":\"{}\",\"message\":\"{}\",\"summary\":\"{}\",\"model\":\"{}\",\"llm_ms\":{llm_ms},\"vision\":{used_vision}}}",
            json_escape(&act.action),
            disp_x,
            disp_y,
            json_escape(&act.thought),
            json_escape(&act.message),
            json_escape(&summary),
            json_escape(&used_model),
        ));

        final_msg = summary.clone();
        if dry_run || act.action == "done" || act.action == "finish" || act.action == "callout" {
            // If a voice steering or replacement arrived right as the final step finished,
            // do NOT drop it — continue immediately so the user's update is executed!
            if !dry_run
                && (app.steer_epoch.load(Ordering::Acquire) != step_steer_epoch
                    || !app.live_steering.lock().unwrap().is_empty()
                    || app.pending_replace.lock().unwrap().is_some())
            {
                force_vision = true;
                continue;
            }
            break;
        }
        if matches!(
            act.action.as_str(),
            "search_files" | "clipboard_read" | "open_path" | "focus_window" | "open_app" | "open_url" | "click_element"
        ) {
            let short_note: String = summary.chars().take(360).collect();
            memory_notes.push(format!("[{}] {}", act.action, short_note));
        }
        step_history.push_str(&format!("- Step {step} ({}): {summary}\n", act.action));
        // Instant continuation for pure read/query tools; interruptible settle delay for fast voice UX
        let pause_ms = if matches!(
            act.action.as_str(),
            "search_files" | "clipboard_read" | "clipboard_write" | "inspect_ui"
        ) {
            40
        } else if matches!(act.action.as_str(), "key" | "hotkey" | "press" | "scroll" | "type") {
            160
        } else {
            300
        };
        match app.sleep_interruptible(step_steer_epoch, pause_ms) {
            BargeInWaitOutcome::Stopped => {
                app.running.store(false, Ordering::Release);
                return;
            }
            BargeInWaitOutcome::Preempted => {
                force_vision = true;
                continue;
            }
            BargeInWaitOutcome::Proceed => {}
        }
    }

    if app.stop_flag.load(Ordering::Acquire)
        || app.active_run_id.load(Ordering::Acquire) != run_id
    {
        append_dive_trace("STOP", "stopped by stop_flag or superseded run_id");
        return;
    }
    if app.pending_replace.lock().unwrap().is_some() {
        append_dive_trace("REPLACE_EXIT", "yielding to replacement task");
        return;
    }

    if !dry_run && !final_msg.trim().is_empty() {
        let mut assistant_mem = final_msg.clone();
        if !memory_notes.is_empty() {
            let joined = memory_notes.join(" | ");
            let clipped: String = joined.chars().take(480).collect();
            assistant_mem = if crate::i18n::is_korean() {
                format!("{final_msg}\n(실행 결과 참고: {clipped})")
            } else {
                format!("{final_msg}\n(Execution note: {clipped})")
            };
        }
        let mut conv = app.conversation.lock().unwrap();
        conv.push(ChatTurn {
            role: "user".into(),
            content: full_task_context,
        });
        conv.push(ChatTurn {
            role: "assistant".into(),
            content: assistant_mem,
        });
        // Keep last 12 messages (6 full turns) so context stays fast and sharp!
        while conv.len() > 12 {
            conv.remove(0);
        }
    }

    append_dive_trace("DONE", &format!("message=\"{final_msg}\""));

    if let Some(bridge) = ViewerBridgeClient::discover() {
        bridge.set_overlay("");
    }
    app.broadcast(&format!(
        "{{\"type\":\"ai_done\",\"message\":\"{}\"}}",
        json_escape(&final_msg)
    ));

    let will_speak_tts = cfg!(windows)
        && !app.headless
        && !dry_run
        && !final_msg.trim().is_empty()
        && app.tts_enabled.load(Ordering::Acquire)
        && app.clients.lock().unwrap().is_empty();

    if !app.headless && !final_msg.trim().is_empty() {
        let state_tag = if will_speak_tts { "speaking" } else { "done" };
        let marquee_lbl = match app.short_remote_host() {
            Some(host) => format!("AI ({host})"),
            None => "AI".into(),
        };
        app.overlay
            .show_hud_marquee(state_tag, &marquee_lbl, &final_msg, will_speak_tts);
    } else {
        let done_det: String = final_msg.chars().take(24).collect();
        app.update_hud("done", crate::i18n::tr("Done", "완료"), &done_det, 0.0, true);
    }

    // Optional natural-voice TTS report ONLY when explicitly enabled in zero-web native mode.
    #[cfg(windows)]
    if will_speak_tts {
        let tts_app = app.clone();
        let speak_text = final_msg.clone();
        thread::spawn(move || {
            tts_app.tts_speaking.store(true, Ordering::Release);
            let tts_url = env::var("CM_TTS_URL").unwrap_or_default();
            if tts_url.trim().starts_with("http://") {
                let model = env::var("CM_TTS_MODEL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "qwen-custom-voice-1.7B".into());
                let voice = env::var("CM_TTS_VOICE")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "qwen_custom_voice:Sohee".into());
                match crate::desktop_ai::synthesize_openai_tts_wav(
                    tts_url.trim(),
                    &model,
                    &voice,
                    &speak_text,
                ) {
                    Ok(wav) if !tts_app.stop_flag.load(Ordering::Acquire) => {
                        crate::desktop_ai::local_win::play_wav_memory_blocking(&wav);
                    }
                    _ => {}
                }
            } else {
                let _ = crate::desktop_ai::local_win::speak_local_tts_blocking(&speak_text);
            }
            tts_app.tts_speaking.store(false, Ordering::Release);
            tts_app.overlay.clear_hud_marquee();
            if !tts_app.running.load(Ordering::Acquire) && !tts_app.transcribing.load(Ordering::Acquire) {
                tts_app.sync_idle_hud();
            }
        });
    }
}

/// Short utterances (`< 0.55s`) bypass speaker verification ONLY so emergency stop commands
/// ("멈춰!", "스톱", "stop", "cancel") never lag. Any other short filler or bystander syllable
/// (e.g. "네", "어", "음") must be dropped rather than firing an AI command.
fn should_drop_short_bypass_utterance(vp_zone: &str, text: &str) -> bool {
    if vp_zone != "short_bypass" {
        return false;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    !matches!(classify_duplex_intent(trimmed), DuplexIntent::Stop)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn asr_hud_label(endpoint: &str) -> &'static str {
    let ep = endpoint.trim().to_ascii_lowercase();
    if ep.contains(":17495") || ep.contains("tinyasr") {
        crate::i18n::tr("Local TinyASR", "로컬 TinyASR")
    } else if ep.contains(":17496") || ep.contains("cohere") {
        crate::i18n::tr("Local Cohere ASR", "로컬 Cohere ASR")
    } else if ep.starts_with("https://") && ep.contains("/api/asr") {
        crate::i18n::tr("Surface Cohere ASR", "서피스 Cohere ASR")
    } else if ep.contains(":17493") || ep.contains("whisper") {
        crate::i18n::tr("Local Whisper", "로컬 Whisper")
    } else if ep.starts_with("http://127.0.0.1") || ep.starts_with("http://localhost") {
        crate::i18n::tr("Local STT", "로컬 음성인식")
    } else {
        crate::i18n::tr("Remote ASR", "원격 음성인식")
    }
}

fn submit_native_command(app: &Arc<DesktopAppState>, raw_prompt: String, utt_id: &str) {
    let prompt = raw_prompt.trim().to_owned();
    if prompt.is_empty() {
        return;
    }
    let profile = app.profile.lock().unwrap().clone();
    if app.running.load(Ordering::Acquire) {
        let _ = app.route_duplex_during_run(prompt, profile, false, utt_id);
        return;
    }
    if !utt_id.is_empty() {
        app.voiceprint.confirm_owner(utt_id);
    }
    if app
        .running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        let _ = app.route_duplex_during_run(prompt, profile, false, utt_id);
        return;
    }
    let run_id = app.prepare_fresh_task_run();
    let app_bg = app.clone();
    thread::spawn(move || {
        run_ai_loop_chain(app_bg, run_id, prompt, profile, false);
    });
}

#[cfg_attr(not(windows), allow(dead_code))]
fn compute_edge_dock_dips(
    wa_left: i32,
    wa_top: i32,
    wa_right: i32,
    wa_bottom: i32,
    dpi: u32,
) -> (i32, i32, i32, i32) {
    let scale = dpi.max(96) as f64 / 96.0;
    let l = (wa_left as f64 / scale).round() as i32;
    let t = (wa_top as f64 / scale).round() as i32;
    let r = (wa_right as f64 / scale).round() as i32;
    let b = (wa_bottom as f64 / scale).round() as i32;
    let wa_w = (r - l).max(1);
    let wa_h = (b - t).max(1);
    let w = 440.min((wa_w - 24).max(360));
    let h = (wa_h - 64).clamp(520.min(wa_h), 860);
    let wx = (r - w - 16).max(l + 8);
    let wy = (t + 24).min((b - h - 8).max(t));
    (wx, wy, w, h)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn clamp_rect_to_work_area(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    wa_left: i32,
    wa_top: i32,
    wa_right: i32,
    wa_bottom: i32,
) -> Option<(i32, i32)> {
    if left >= wa_left && top >= wa_top && right <= wa_right && bottom <= wa_bottom {
        return None;
    }
    let win_w = (right - left).max(1);
    let win_h = (bottom - top).max(1);
    let max_x = (wa_right - win_w).max(wa_left);
    let max_y = (wa_bottom - win_h).max(wa_top);
    Some((left.clamp(wa_left, max_x), top.clamp(wa_top, max_y)))
}

#[cfg(windows)]
fn get_primary_work_area() -> windows_sys::Win32::Foundation::RECT {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SystemParametersInfoW, SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA,
    };
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        let ok = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            (&mut rect as *mut RECT).cast(),
            0,
        );
        if ok != 0 && rect.right > rect.left && rect.bottom > rect.top {
            return rect;
        }
        RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN).max(1024),
            bottom: GetSystemMetrics(SM_CYSCREEN).max(720),
        }
    }
}

#[cfg(windows)]
fn ensure_edge_window_on_screen(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, SetWindowPos, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    };
    let mut wr = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        if GetWindowRect(hwnd, &mut wr) == 0 {
            return;
        }
        let wa = get_primary_work_area();
        if let Some((nx, ny)) = clamp_rect_to_work_area(
            wr.left, wr.top, wr.right, wr.bottom, wa.left, wa.top, wa.right, wa.bottom,
        ) {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                nx,
                ny,
                0,
                0,
                SWP_NOZORDER | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
        }
    }
}

#[cfg(windows)]
fn focus_edge_app_window() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };
    let title: Vec<u16> = "Computer Mirror AI\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if !hwnd.is_null() {
            ensure_edge_window_on_screen(hwnd);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(windows)]
fn spawn_edge_app_window(port: u16, token: &str) -> Option<std::process::Child> {
    let candidates = [
        PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
    ];
    let edge = candidates.into_iter().find(|p| p.exists())?;
    let profile_dir = env::var("LOCALAPPDATA")
        .map(|d| PathBuf::from(d).join("ComputerMirror").join("ai-app-profile"))
        .unwrap_or_else(|_| std::env::temp_dir().join("cm-ai-profile"));
    let _ = fs::create_dir_all(&profile_dir);

    // Convert physical work area to logical DIPs because Edge interprets
    // `--window-position` / `--window-size` in DIPs and scales them by DPI.
    let wa = get_primary_work_area();
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForSystem() };
    let (wx, wy, ww, wh) = compute_edge_dock_dips(wa.left, wa.top, wa.right, wa.bottom, dpi);

    let url = format!("http://127.0.0.1:{port}/?token={token}");
    let child = std::process::Command::new(edge)
        .arg(format!("--app={url}"))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg(format!("--window-size={ww},{wh}"))
        .arg(format!("--window-position={wx},{wy}"))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .spawn()
        .ok()?;

    // Clamp after launch as well in case the Edge profile cached an off-screen placement.
    thread::Builder::new()
        .name("cm-edge-clamp".into())
        .spawn(move || {
            use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow};
            let title: Vec<u16> = "Computer Mirror AI\0".encode_utf16().collect();
            for _ in 0..20 {
                thread::sleep(Duration::from_millis(250));
                unsafe {
                    let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
                    if !hwnd.is_null() {
                        ensure_edge_window_on_screen(hwnd);
                        SetForegroundWindow(hwnd);
                        break;
                    }
                }
            }
        })
        .ok();

    Some(child)
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

static EMBEDDED_APP: OnceLock<Mutex<Option<Arc<DesktopAppState>>>> = OnceLock::new();

#[cfg(windows)]
fn restore_launcher_hwnd(hwnd_raw: usize) {
    if hwnd_raw == 0 {
        return;
    }
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IsWindow, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };
    unsafe {
        let hwnd = hwnd_raw as windows_sys::Win32::Foundation::HWND;
        if IsWindow(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
}

/// Attaches the floating Dive pill automatically when a remote viewer session opens.
/// Shows the pill in standby mode (`mic_armed = false`) targeting the active remote computer.
pub fn attach_viewer_session(host_name: &str) {
    let host_owned = host_name.trim().to_owned();
    let slot = EMBEDDED_APP.get_or_init(|| Mutex::new(None));
    if let Some(existing) = slot.lock().unwrap().clone() {
        existing.disconnect_remote();
        *existing.mode.lock().unwrap() = "viewer".into();
        *existing.remote_host_label.lock().unwrap() = Some(host_owned);
        existing.conversation.lock().unwrap().clear();
        existing.hud_visible.store(true, Ordering::Release);
        existing.sync_ui_flags();
        existing.sync_idle_hud();
        existing.overlay.bring_hud_to_top();
        return;
    }

    let slot_bg = slot;
    thread::Builder::new()
        .name("cm-dive-viewer-boot".into())
        .spawn(move || {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, DESKTOP_AI_DEFAULT_PORT))
                .or_else(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)));
            let Ok(listener) = listener else { return };
            let port = listener
                .local_addr()
                .map(|a| a.port())
                .unwrap_or(DESKTOP_AI_DEFAULT_PORT);
            let app = start_dive_runtime_core(port, false, false, true, None, true);
            *app.mode.lock().unwrap() = "viewer".into();
            *app.remote_host_label.lock().unwrap() = Some(host_owned);
            app.viewer_auto_opened.store(true, Ordering::Release);
            app.mic_armed.store(false, Ordering::Release);
            app.hud_visible.store(true, Ordering::Release);
            app.sync_ui_flags();
            app.sync_idle_hud();
            app.overlay.bring_hud_to_top();
            *slot_bg.lock().unwrap() = Some(app.clone());
            serve_http_loop(listener, app);
        })
        .ok();
}

/// Updates the remote host name displayed on the floating Dive pill across KVM host switches.
pub fn update_viewer_host_name(host_name: &str) {
    let Some(slot) = EMBEDDED_APP.get() else { return };
    if let Some(app) = slot.lock().unwrap().clone() {
        *app.mode.lock().unwrap() = "viewer".into();
        *app.remote_host_label.lock().unwrap() = Some(host_name.trim().to_owned());
        app.conversation.lock().unwrap().clear();
        if !app.running.load(Ordering::Acquire) && !app.tts_speaking.load(Ordering::Acquire) {
            app.sync_idle_hud();
        }
        app.overlay.bring_hud_to_top();
    }
}

/// Re-raises the floating Dive pill above fullscreen remote viewer windows without stealing focus.
pub fn bring_embedded_hud_to_top() {
    let Some(slot) = EMBEDDED_APP.get() else { return };
    if let Some(app) = slot.lock().unwrap().clone() {
        app.overlay.bring_hud_to_top();
    }
}

/// Detaches the floating Dive pill cleanly when a remote viewer session closes or returns to launcher.
pub fn detach_viewer_session(returning_to_launcher: bool) {
    let Some(slot) = EMBEDDED_APP.get() else { return };
    if let Some(app) = slot.lock().unwrap().clone() {
        app.stop_immediately();
        app.mic_armed.store(false, Ordering::Release);
        *app.mode.lock().unwrap() = "local".into();
        *app.remote_host_label.lock().unwrap() = None;
        app.conversation.lock().unwrap().clear();
        app.sync_ui_flags();
        if returning_to_launcher {
            if app.viewer_auto_opened.load(Ordering::Acquire) {
                app.hud_visible.store(false, Ordering::Release);
                app.sync_ui_flags();
                app.overlay.update_hud("idle", "", "", 0.0, false);
            } else {
                app.hud_visible.store(true, Ordering::Release);
                app.sync_ui_flags();
                app.sync_idle_hud();
            }
        } else {
            app.overlay.shutdown();
        }
    }
}

/// Activates Computer Mirror Dive directly in-process inside `mirror-viewer.exe`!
/// Non-blocking: boots the singleton Dive runtime on first call and morphs from `morph_from` into
/// the interactive top-center floating pill on every activation.
pub fn activate_embedded_dive(
    morph_from: Option<(i32, i32, i32, i32)>,
    launcher_hwnd: Option<usize>,
    attach_viewer: bool,
) {
    let slot = EMBEDDED_APP.get_or_init(|| Mutex::new(None));
    if let Some(existing) = slot.lock().unwrap().clone() {
        if let Some(lh) = launcher_hwnd {
            existing.launcher_hwnd.store(lh, Ordering::Release);
        }
        if attach_viewer && ViewerBridgeClient::discover().is_some() {
            existing.disconnect_remote();
            let was_viewer = existing.mode.lock().unwrap().as_str() == "viewer";
            *existing.mode.lock().unwrap() = "viewer".into();
            if was_viewer && existing.hud_visible.load(Ordering::Acquire) {
                let next_arm = !existing.mic_armed.load(Ordering::Acquire);
                existing.mic_armed.store(next_arm, Ordering::Release);
            } else {
                existing.mic_armed.store(true, Ordering::Release);
            }
            existing.hud_visible.store(true, Ordering::Release);
            existing.sync_ui_flags();
            existing.sync_idle_hud();
            existing.overlay.bring_hud_to_top();
            return;
        }
        *existing.mode.lock().unwrap() = "local".into();
        *existing.remote_host_label.lock().unwrap() = None;
        existing.viewer_auto_opened.store(false, Ordering::Release);
        existing.mic_armed.store(true, Ordering::Release);
        existing.hud_visible.store(true, Ordering::Release);
        existing.sync_ui_flags();
        if let Some((sx, sy, sw, sh)) = morph_from {
            existing.overlay.morph_hud_from_rect(
                sx,
                sy,
                sw,
                sh,
                "listening",
                crate::i18n::tr("Listening", "듣는 중"),
                crate::i18n::tr("Click to stop · Right-click Settings", "클릭 시 중지 · 우클릭 설정"),
            );
        } else {
            existing.sync_idle_hud();
        }
        existing.overlay.bring_hud_to_top();
        return;
    }

    let slot_bg = slot;
    thread::Builder::new()
        .name("cm-dive-boot".into())
        .spawn(move || {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, DESKTOP_AI_DEFAULT_PORT))
                .or_else(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)));
            let Ok(listener) = listener else { return };
            let port = listener
                .local_addr()
                .map(|a| a.port())
                .unwrap_or(DESKTOP_AI_DEFAULT_PORT);
            let app = start_dive_runtime_core(port, false, false, attach_viewer, launcher_hwnd, true);
            app.mic_armed.store(true, Ordering::Release);
            app.hud_visible.store(true, Ordering::Release);
            app.sync_ui_flags();
            if let Some((sx, sy, sw, sh)) = morph_from {
                app.overlay.morph_hud_from_rect(
                    sx,
                    sy,
                    sw,
                    sh,
                    "listening",
                    crate::i18n::tr("Listening", "듣는 중"),
                    crate::i18n::tr("Click to stop · Right-click Settings", "클릭 시 중지 · 우클릭 설정"),
                );
            } else {
                app.sync_idle_hud();
            }
            *slot_bg.lock().unwrap() = Some(app.clone());
            serve_http_loop(listener, app);
        })
        .ok();
}

pub fn run_standalone_main() -> io::Result<()> {
    #[cfg(windows)]
    crate::desktop_ai::local_win::set_dpi_aware();

    let args: Vec<String> = env::args().collect();
    let port = arg_val(&args, "--port")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(DESKTOP_AI_DEFAULT_PORT);
    let attach_viewer = has_flag(&args, "--attach-viewer");
    let headless = has_flag(&args, "--headless");
    let open_web = has_flag(&args, "--web");

    // Single-instance check: if already listening on `port`, focus existing UI and exit cleanly.
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
        Ok(l) => l,
        Err(_) => {
            crate::desktop_ai::launch_or_focus_desktop_ai(attach_viewer);
            return Ok(());
        }
    };

    let app = start_dive_runtime_core(port, headless, open_web, attach_viewer, None, false);
    serve_http_loop(listener, app);
    Ok(())
}

fn serve_http_loop(listener: TcpListener, app: Arc<DesktopAppState>) {
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        if !stream.peer_addr().map(|a| a.ip().is_loopback()).unwrap_or(false) {
            continue;
        }
        let a = app.clone();
        thread::spawn(move || {
            let _ = handle_http(stream, a);
        });
    }
}

fn start_dive_runtime_core(
    port: u16,
    headless: bool,
    open_web: bool,
    attach_viewer: bool,
    launcher_hwnd: Option<usize>,
    skip_initial_hud: bool,
) -> Arc<DesktopAppState> {
    let mut token_bytes = [0u8; 20];
    let _ = getrandom::fill(&mut token_bytes);
    let mut session_token = String::with_capacity(40);
    for b in token_bytes {
        session_token.push_str(&format!("{b:02x}"));
    }

    let mut vcfg = DesktopVisionConfig::default();
    let extras = load_saved_desktop_settings(&mut vcfg);
    let initial_vad_ms = Arc::new(AtomicU32::new(vcfg.vad_silence_ms.clamp(220, 2000)));
    let initial_mode = if attach_viewer && ViewerBridgeClient::discover().is_some() {
        "viewer".to_owned()
    } else {
        "local".to_owned()
    };

    let ffmpeg_bin = env::var("CM_FFMPEG_BIN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("ffmpeg"));
    let pending_ann_shared: Arc<Mutex<Option<AnnotatedCapture>>> = Arc::new(Mutex::new(None));
    let app_weak: Arc<Mutex<Option<std::sync::Weak<DesktopAppState>>>> = Arc::new(Mutex::new(None));
    let cb_ann = pending_ann_shared.clone();
    let cb_weak = app_weak.clone();
    let overlay = OverlayManager::start_with_events(!headless, move |ev| match ev {
        NativeUiEvent::Annotated(cap) => {
            let cx = cap.center_x;
            let cy = cap.center_y;
            *cb_ann.lock().unwrap() = Some(cap);
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    *a.pending_annotated.lock().unwrap() = cb_ann.lock().unwrap().take();
                    a.broadcast(&format!(
                        "{{\"type\":\"annotated_ready\",\"x\":{cx:.4},\"y\":{cy:.4}}}"
                    ));
                    if a.open_web && !a.clients.lock().unwrap().is_empty() {
                        #[cfg(windows)]
                        focus_edge_app_window();
                    } else {
                        a.overlay.show_command_bar(
                            a.mic_armed.load(Ordering::Acquire),
                            crate::i18n::tr(
                                "Red-pen area captured! Type or speak your question",
                                "빨간 펜 영역 캡처됨! 질문을 입력하거나 말씀하세요",
                            ),
                        );
                    }
                }
            }
        }
        NativeUiEvent::HudPrimaryClick => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    let was_busy = a.running.load(Ordering::Acquire)
                        || a.tts_speaking.load(Ordering::Acquire)
                        || a.transcribing.load(Ordering::Acquire);
                    if was_busy {
                        a.stop_immediately();
                        a.mic_armed.store(false, Ordering::Release);
                        a.sync_ui_flags();
                        a.update_hud(
                            "idle",
                            crate::i18n::tr("Stopped", "중단됨"),
                            crate::i18n::tr("Click to restart", "클릭해서 다시 시작"),
                            0.0,
                            true,
                        );
                    } else if a.mic_armed.load(Ordering::Acquire) {
                        a.cancel_epoch.fetch_add(1, Ordering::AcqRel);
                        a.mic_armed.store(false, Ordering::Release);
                        a.overlay.clear_hud_marquee();
                        a.sync_ui_flags();
                        a.sync_idle_hud();
                    } else {
                        a.stop_flag.store(false, Ordering::Release);
                        a.mic_armed.store(true, Ordering::Release);
                        a.sync_ui_flags();
                        a.sync_idle_hud();
                    }
                }
            }
        }
        NativeUiEvent::MarqueeFinished => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    if !a.running.load(Ordering::Acquire)
                        && !a.tts_speaking.load(Ordering::Acquire)
                        && !a.transcribing.load(Ordering::Acquire)
                    {
                        a.sync_idle_hud();
                    }
                }
            }
        }
        NativeUiEvent::RequestOpenOptions => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    a.overlay.open_options_window(a.options_snapshot());
                }
            }
        }
        NativeUiEvent::ApplyOptions(snap) => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    let (old_url, new_url, key_file) = {
                        let mut cfg = a.vision.cfg.lock().unwrap();
                        let old_url = cfg.local_smart_url.clone();
                        let key_file = cfg.local_api_key_file.clone();
                        if !snap.llm_url.trim().is_empty() {
                            let u = snap.llm_url.trim().to_owned();
                            if u.starts_with("https://") && !u.contains("/v1/chat/completions") {
                                cfg.gateway_url = u.trim_end_matches('/').to_owned();
                            } else {
                                cfg.local_smart_url = u.clone();
                                cfg.local_fast_url = u.clone();
                                cfg.local_accurate_url = u;
                            }
                        }
                        if !snap.llm_model.trim().is_empty() {
                            let m = snap.llm_model.trim().to_owned();
                            cfg.local_smart_model = m.clone();
                            cfg.local_fast_model = m.clone();
                            cfg.local_accurate_model = m;
                        }
                        cfg.fast_reasoning_budget = snap.fast_budget.min(512);
                        cfg.complex_reasoning_budget = snap.complex_budget.clamp(16, 1024);
                        cfg.always_vision = snap.always_vision;
                        cfg.set_of_mark = snap.set_of_mark;
                        cfg.vision_max_width = snap.vision_max_width.clamp(640, 1920);
                        cfg.vad_silence_ms = snap.vad_silence_ms.clamp(220, 2000);
                        let new_url = cfg.local_smart_url.clone();
                        (old_url, new_url, key_file)
                    };
                    if old_url != new_url {
                        thread::spawn(move || {
                            crate::desktop_ai::try_unload_local_basalt_switch(
                                &old_url,
                                &new_url,
                                &key_file,
                            );
                        });
                    }
                    a.vision.reset_schema_cache();
                    a.vad_silence_ms
                        .store(snap.vad_silence_ms.clamp(220, 2000), Ordering::Relaxed);
                    a.voiceprint.set_enabled(snap.owner_only);
                    a.tts_enabled.store(snap.tts_enabled, Ordering::Release);
                    a.sync_ui_flags();
                    a.save_settings_file();
                    let short_m: String = snap.llm_model.chars().take(18).collect();
                    a.update_hud("done", crate::i18n::tr("Settings Saved", "설정 저장됨"), &short_m, 0.0, true);
                    let app_reset = a.clone();
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(1400));
                        if !app_reset.running.load(Ordering::Acquire) {
                            app_reset.sync_idle_hud();
                        }
                    });
                }
            }
        }
        NativeUiEvent::RestoreLauncher => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    #[cfg(windows)]
                    restore_launcher_hwnd(a.launcher_hwnd.load(Ordering::Acquire));
                    #[cfg(not(windows))]
                    let _ = &a;
                }
            }
        }
        NativeUiEvent::ResetHudPosition => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    a.overlay.reset_hud_position();
                }
            }
        }
        NativeUiEvent::ToggleMic => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    let prev = a.mic_armed.load(Ordering::Acquire);
                    let next = !prev;
                    a.mic_armed.store(next, Ordering::Release);
                    a.sync_ui_flags();
                    a.sync_idle_hud();
                }
            }
        }
        NativeUiEvent::EmergencyStop => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    a.stop_immediately();
                }
            }
        }
        NativeUiEvent::SubmitCommand(cmd) => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    submit_native_command(&a, cmd, "");
                }
            }
        }
        NativeUiEvent::ToggleHud => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    let next = !a.hud_visible.load(Ordering::Acquire);
                    a.hud_visible.store(next, Ordering::Release);
                    a.sync_ui_flags();
                    if next {
                        a.sync_idle_hud();
                    } else {
                        a.overlay.update_hud("idle", "", "", 0.0, false);
                    }
                }
            }
        }
        NativeUiEvent::ToggleTts => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    let next = !a.tts_enabled.load(Ordering::Acquire);
                    a.tts_enabled.store(next, Ordering::Release);
                    a.sync_ui_flags();
                    a.save_settings_file();
                    a.update_hud(
                        "idle",
                        if next {
                            crate::i18n::tr("Voice Reply ON", "자연음성 보고 ON")
                        } else {
                            crate::i18n::tr("Silent Mode (Default)", "무음 모드 (기본)")
                        },
                        if next {
                            crate::i18n::tr("Speaks on completion", "완료 시 음성 재생")
                        } else {
                            crate::i18n::tr("HUD display only", "HUD로만 표시")
                        },
                        0.0,
                        true,
                    );
                }
            }
        }
        NativeUiEvent::OpenWebDashboard => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    #[cfg(windows)]
                    {
                        if a.clients.lock().unwrap().is_empty() {
                            let _ = spawn_edge_app_window(a.port, &a.session_token);
                        } else {
                            focus_edge_app_window();
                        }
                    }
                    #[cfg(not(windows))]
                    let _ = &a;
                }
            }
        }
        NativeUiEvent::Quit => {
            if let Some(w) = cb_weak.lock().unwrap().as_ref() {
                if let Some(a) = w.upgrade() {
                    a.stop_immediately();
                    a.disconnect_remote();
                    a.overlay.shutdown();
                }
            }
            thread::spawn(|| {
                thread::sleep(Duration::from_millis(80));
                std::process::exit(0);
            });
        }
    });

    let vp = Arc::new(AdaptiveVoiceprintLock::load_default());
    if let Some(owner_en) = extras.owner_only {
        vp.set_enabled(owner_en);
    }

    let app_cfg = AppConfig::load(None);
    let initial_lang = extras
        .language
        .unwrap_or_else(|| crate::i18n::normalize_setting(&app_cfg.language).to_owned());
    crate::i18n::init_from_config(&initial_lang);

    let app = Arc::new(DesktopAppState {
        port,
        headless,
        open_web,
        session_token: session_token.clone(),
        app_cfg,
        vision: Arc::new(DesktopVisionClient::new(vcfg)),
        voiceprint: vp,
        overlay,
        mode: Mutex::new(initial_mode),
        profile: Mutex::new(extras.profile),
        language: Mutex::new(initial_lang),
        conversation: Mutex::new(Vec::new()),
        live_steering: Mutex::new(Vec::new()),
        pending_replace: Mutex::new(None),
        turn_queue: Mutex::new(VecDeque::new()),
        pending_annotated: Mutex::new(None),
        last_scroll_delta: Mutex::new(None),
        running: AtomicBool::new(false),
        active_run_id: AtomicU64::new(0),
        stop_flag: AtomicBool::new(false),
        step_abort_flag: AtomicBool::new(false),
        transcribing: AtomicBool::new(false),
        voice_barge_in_speech: AtomicBool::new(false),
        in_flight_asr: AtomicU32::new(0),
        cancel_epoch: AtomicU64::new(0),
        steer_epoch: AtomicU64::new(0),
        mic_armed: AtomicBool::new(false),
        tts_enabled: AtomicBool::new(extras.tts_enabled),
        tts_speaking: AtomicBool::new(false),
        hud_visible: AtomicBool::new(true),
        vad_silence_ms: initial_vad_ms,
        launcher_hwnd: AtomicUsize::new(launcher_hwnd.unwrap_or(0)),
        remote_host_label: Mutex::new(None),
        viewer_auto_opened: AtomicBool::new(false),
        remote: Mutex::new(None),
        transcoder: Arc::new(JpegTranscoder::new(ffmpeg_bin)),
        clients: Mutex::new(Vec::new()),
        next_client_id: AtomicU64::new(0),
        had_ws_client: AtomicBool::new(false),
        last_ws_disconnect: Mutex::new(None),
    });
    *app_weak.lock().unwrap() = Some(Arc::downgrade(&app));
    app.sync_ui_flags();
    if !skip_initial_hud {
        app.sync_idle_hud();
    }

    // Warm up CAM++ ONNX worker in the background so first spoken command has zero cold lag.
    if !headless {
        let vp_warm = app.voiceprint.clone();
        thread::Builder::new()
            .name("cm-vp-warmup".into())
            .spawn(move || vp_warm.warmup())
            .ok();
    }

    // Save ephemeral token path only when --headless for automated local verification
    if headless {
        let tok_path = config_dir().join("desktop-ai-session.token");
        let _ = fs::create_dir_all(config_dir());
        let _ = fs::write(&tok_path, session_token.as_bytes());
    }

    // Native WASAPI mic -> CAM++ speaker lock -> Surface Whisper-Turbo ASR -> Full-Duplex planner
    #[cfg(windows)]
    if !headless {
        let mic_alive = Arc::new(AtomicBool::new(true));
        let mic_app = app.clone();
        let mic_app_utt = app.clone();
        let armed_flag = Arc::new(AtomicBool::new(false));
        let muted_flag = Arc::new(AtomicBool::new(false));
        let vad_ms_flag = app.vad_silence_ms.clone();
        let sync_armed = armed_flag.clone();
        let sync_muted = muted_flag.clone();
        let sync_app = app.clone();
        thread::Builder::new()
            .name("cm-mic-flag-sync".into())
            .spawn(move || loop {
                let web_active = !sync_app.clients.lock().unwrap().is_empty();
                let armed = sync_app.mic_armed.load(Ordering::Acquire) && !web_active;
                let muted = sync_app.tts_speaking.load(Ordering::Acquire);
                sync_armed.store(armed, Ordering::Release);
                sync_muted.store(muted, Ordering::Release);
                thread::sleep(Duration::from_millis(80));
            })
            .ok();

        let mic_app_diag = app.clone();
        let mic_silent_warned = Arc::new(AtomicBool::new(false));
        let mic_silent_warned_lvl = mic_silent_warned.clone();
        let vp_block_streak = Arc::new(AtomicU32::new(0));
        thread::Builder::new()
            .name("cm-wasapi-mic".into())
            .spawn(move || {
                crate::win_audio::run_wasapi_mic_vad_with_diag(
                    mic_alive,
                    armed_flag,
                    muted_flag,
                    vad_ms_flag,
                    move |level, is_speech| {
                        if !mic_app.mic_armed.load(Ordering::Acquire)
                            || mic_app.tts_speaking.load(Ordering::Acquire)
                        {
                            mic_app.voice_barge_in_speech.store(false, Ordering::Release);
                            return;
                        }
                        if level > 0.004 {
                            mic_silent_warned_lvl.store(false, Ordering::Release);
                        }
                        if mic_app.running.load(Ordering::Acquire) {
                            mic_app.voice_barge_in_speech.store(is_speech, Ordering::Release);
                            if is_speech {
                                let ep = mic_app.vision.cfg.lock().unwrap().asr_endpoint.clone();
                                mic_app.update_hud(
                                    "speech",
                                    crate::i18n::tr("Hearing interrupt…", "끼어들기 듣는 중…"),
                                    asr_hud_label(&ep),
                                    level,
                                    true,
                                );
                            } else if !mic_app.transcribing.load(Ordering::Acquire) {
                                mic_app.update_hud(
                                    "running",
                                    crate::i18n::tr("AI Running", "AI 실행 중"),
                                    crate::i18n::tr("Speak to steer or stop", "말씀하시면 수정·중단"),
                                    0.0,
                                    true,
                                );
                            }
                            return;
                        }
                        mic_app.voice_barge_in_speech.store(false, Ordering::Release);
                        if is_speech {
                            let ep = mic_app.vision.cfg.lock().unwrap().asr_endpoint.clone();
                            mic_app.update_hud(
                                "speech",
                                crate::i18n::tr("Hearing speech…", "말씀 듣는 중…"),
                                asr_hud_label(&ep),
                                level,
                                true,
                            );
                        } else if mic_silent_warned_lvl.load(Ordering::Acquire) {
                            mic_app.update_hud(
                                "listening",
                                crate::i18n::tr("No mic signal", "마이크 신호 없음"),
                                crate::i18n::tr(
                                    "Check default input device / mute",
                                    "Windows 기본 입력 장치·음소거 확인",
                                ),
                                0.0,
                                true,
                            );
                        } else {
                            let (lbl, det) = mic_app.idle_hud_texts();
                            mic_app.update_hud("listening", &lbl, &det, level, true);
                        }
                    },
                    move |pcm16| {
                        let a = mic_app_utt.clone();
                        let vp_streak = vp_block_streak.clone();
                        let my_epoch = a.cancel_epoch.load(Ordering::Acquire);
                        if !a.mic_armed.load(Ordering::Acquire) {
                            a.voice_barge_in_speech.store(false, Ordering::Release);
                            return;
                        }
                        // Enter ASR guard synchronously BEFORE spawning so barge-in action hold sees
                        // `in_flight_asr > 0` with zero race window as `voice_barge_in_speech` drops.
                        let asr_guard = AsrInFlightGuard::enter(a.clone());
                        a.voice_barge_in_speech.store(false, Ordering::Release);
                        thread::spawn(move || {
                            let _asr_guard = asr_guard;
                            if !a.mic_armed.load(Ordering::Acquire)
                                || a.cancel_epoch.load(Ordering::Acquire) != my_epoch
                            {
                                return;
                            }
                            let vp = a.voiceprint.evaluate_pcm16(&pcm16);
                            let vp_score_str = vp
                                .score
                                .map(|s| format!("{s:.3}"))
                                .unwrap_or_else(|| "none".into());
                            if !a.mic_armed.load(Ordering::Acquire)
                                || a.cancel_epoch.load(Ordering::Acquire) != my_epoch
                            {
                                return;
                            }
                            if !vp.pass {
                                let streak = vp_streak.fetch_add(1, Ordering::Relaxed) + 1;
                                append_dive_trace(
                                    "ASR_BLOCK",
                                    &format!(
                                        "voiceprint rejected zone={} score={} engine={} ms={} streak={}",
                                        vp.zone, vp_score_str, vp.engine, vp.ms, streak
                                    ),
                                );
                                let sub = if streak >= 2 {
                                    crate::i18n::tr(
                                        "Right-click Settings to disable/retrain lock",
                                        "우클릭 설정에서 화자 락 해제·재학습",
                                    )
                                } else {
                                    crate::i18n::tr("Voiceprint Lock", "화자 락")
                                };
                                a.update_hud(
                                    "blocked",
                                    crate::i18n::tr("Other voice blocked", "다른 목소리 차단"),
                                    sub,
                                    0.0,
                                    true,
                                );
                                // Release barge-in hold immediately before HUD sleep!
                                drop(_asr_guard);
                                thread::sleep(Duration::from_millis(if streak >= 2 { 2400 } else { 1200 }));
                                if a.cancel_epoch.load(Ordering::Acquire) == my_epoch {
                                    if a.running.load(Ordering::Acquire) {
                                        a.update_hud(
                                            "running",
                                            crate::i18n::tr("AI Running", "AI 실행 중"),
                                            "",
                                            0.0,
                                            true,
                                        );
                                    } else {
                                        a.sync_idle_hud();
                                    }
                                }
                                return;
                            }
                            vp_streak.store(0, Ordering::Relaxed);
                            let ep = a.vision.cfg.lock().unwrap().asr_endpoint.clone();
                            a.update_hud(
                                "transcribing",
                                crate::i18n::tr("Transcribing…", "음성 인식 중…"),
                                asr_hud_label(&ep),
                                0.25,
                                true,
                            );
                            let asr_res = a
                                .transcribe_pcm16_smart(&pcm16, crate::i18n::current_lang().code())
                                .map(|(text, ms, _)| (text, ms));
                            if !a.mic_armed.load(Ordering::Acquire)
                                || a.cancel_epoch.load(Ordering::Acquire) != my_epoch
                            {
                                return;
                            }
                            match asr_res {
                                Ok((text, ms)) => {
                                    let trimmed = text.trim().to_owned();
                                    if should_drop_short_bypass_utterance(&vp.zone, &trimmed) {
                                        append_dive_trace(
                                            "ASR_SHORT_IGNORE",
                                            &format!(
                                                "dropped short non-stop heard=\"{trimmed}\" asr_ms={ms} engine={}",
                                                vp.engine
                                            ),
                                        );
                                        if a.running.load(Ordering::Acquire) {
                                            a.update_hud(
                                                "running",
                                                crate::i18n::tr("AI Running", "AI 실행 중"),
                                                "",
                                                0.0,
                                                true,
                                            );
                                        } else {
                                            a.sync_idle_hud();
                                        }
                                        return;
                                    }
                                    append_dive_trace(
                                        "ASR",
                                        &format!(
                                            "heard=\"{trimmed}\" vp_pass={} zone={} score={} engine={} asr_ms={ms}",
                                            vp.pass, vp.zone, vp_score_str, vp.engine
                                        ),
                                    );
                                    if trimmed.is_empty() {
                                        if a.running.load(Ordering::Acquire) {
                                            a.update_hud(
                                                "running",
                                                crate::i18n::tr("AI Running", "AI 실행 중"),
                                                "",
                                                0.0,
                                                true,
                                            );
                                        } else {
                                            a.sync_idle_hud();
                                        }
                                        return;
                                    }
                                    // `_asr_guard` remains active across `submit_native_command` so
                                    // `stop_flag` / `steer_epoch` updates become visible BEFORE
                                    // `wait_for_voice_barge_in_verdict` sees `transcribing == false`.
                                    submit_native_command(&a, trimmed, &vp.utt_id);
                                }
                                Err(err) => {
                                    append_dive_trace("ASR_ERR", &err);
                                    let short_err: String = err.chars().take(24).collect();
                                    a.update_hud(
                                        "error",
                                        crate::i18n::tr("Voice Recognition Error", "음성 인식 오류"),
                                        &short_err,
                                        0.0,
                                        true,
                                    );
                                    drop(_asr_guard);
                                    thread::sleep(Duration::from_millis(1800));
                                    if a.cancel_epoch.load(Ordering::Acquire) == my_epoch {
                                        if a.running.load(Ordering::Acquire) {
                                            a.update_hud(
                                                "running",
                                                crate::i18n::tr("AI Running", "AI 실행 중"),
                                                "",
                                                0.0,
                                                true,
                                            );
                                        } else {
                                            a.sync_idle_hud();
                                        }
                                    }
                                }
                            }
                        });
                    },
                    move |tag, msg| {
                        append_dive_trace(tag, msg);
                        if tag == "MIC_SILENT" {
                            mic_silent_warned.store(true, Ordering::Release);
                            if mic_app_diag.mic_armed.load(Ordering::Acquire)
                                && !mic_app_diag.running.load(Ordering::Acquire)
                                && !mic_app_diag.tts_speaking.load(Ordering::Acquire)
                            {
                                mic_app_diag.update_hud(
                                    "listening",
                                    crate::i18n::tr("No mic signal", "마이크 신호 없음"),
                                    crate::i18n::tr(
                                        "Check default input device / mute",
                                        "Windows 기본 입력 장치·음소거 확인",
                                    ),
                                    0.0,
                                    true,
                                );
                            }
                        } else if tag == "MIC_SIGNAL_OK" || tag == "MIC_OPEN" {
                            mic_silent_warned.store(false, Ordering::Release);
                        } else if tag == "MIC_ERR"
                            && mic_app_diag.mic_armed.load(Ordering::Acquire)
                            && !mic_app_diag.running.load(Ordering::Acquire)
                        {
                            mic_app_diag.update_hud(
                                "error",
                                crate::i18n::tr("Mic Error", "마이크 열기 실패"),
                                crate::i18n::tr(
                                    "Check Windows mic permissions / device",
                                    "Windows 마이크 권한·입력 장치 확인",
                                ),
                                0.0,
                                true,
                            );
                        }
                    },
                );
            })
            .ok();
    }

    // Optional legacy Edge dashboard ONLY when explicitly invoked with `--web`!
    #[cfg(windows)]
    if !headless && open_web {
        let _ = spawn_edge_app_window(port, &session_token);
        let watchdog_app = app.clone();
        let started_at = Instant::now();
        thread::Builder::new()
            .name("cm-ai-watchdog".into())
            .spawn(move || loop {
                thread::sleep(Duration::from_millis(500));
                let active_ws = !watchdog_app.clients.lock().unwrap().is_empty();
                if active_ws {
                    continue;
                }
                if watchdog_app.had_ws_client.load(Ordering::Acquire) {
                    if let Some(disc_at) = *watchdog_app.last_ws_disconnect.lock().unwrap() {
                        if disc_at.elapsed() >= Duration::from_secs(4) {
                            watchdog_app.disconnect_remote();
                            std::process::exit(0);
                        }
                    }
                } else if started_at.elapsed() >= Duration::from_secs(90) {
                    watchdog_app.disconnect_remote();
                    std::process::exit(0);
                }
            })
            .ok();
    }

    #[cfg(target_os = "macos")]
    if !headless && open_web {
        let url = format!("http://127.0.0.1:{port}/?token={session_token}");
        let _ = std::process::Command::new("open").arg(&url).spawn();
    }

    app
}

#[cfg(test)]
mod tests {
    use super::{
        asr_hud_label, clamp_rect_to_work_area, compute_edge_dock_dips, extract_named_app_in_task,
        format_steering_directive_block, is_mutating_action, is_tab_or_dismiss_close_action,
        is_two_cycle_oscillation, is_window_close_action, should_drop_short_bypass_utterance,
        task_allows_bulk_close, task_wants_new_window, AsrInFlightGuard, BargeInWaitOutcome,
        DesktopAppState, DuplexRouteOutcome,
    };
    use crate::config::AppConfig;
    use crate::desktop_ai::{DesktopVisionClient, DesktopVisionConfig};
    use crate::mobile_ai::{JpegTranscoder, ParsedAiAction};
    use crate::overlay_win::OverlayManager;
    use crate::voiceprint::AdaptiveVoiceprintLock;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    fn make_headless_test_app() -> Arc<DesktopAppState> {
        Arc::new(DesktopAppState {
            port: 0,
            headless: true,
            open_web: false,
            session_token: "test-token".into(),
            app_cfg: AppConfig::default(),
            vision: Arc::new(DesktopVisionClient::new(DesktopVisionConfig::default())),
            voiceprint: Arc::new(AdaptiveVoiceprintLock::load_default()),
            overlay: OverlayManager::start_with_events(false, |_| {}),
            mode: Mutex::new("local".into()),
            profile: Mutex::new("smart".into()),
            language: Mutex::new("ko".into()),
            conversation: Mutex::new(Vec::new()),
            live_steering: Mutex::new(Vec::new()),
            pending_replace: Mutex::new(None),
            turn_queue: Mutex::new(VecDeque::new()),
            pending_annotated: Mutex::new(None),
            last_scroll_delta: Mutex::new(None),
            running: AtomicBool::new(true),
            active_run_id: AtomicU64::new(1),
            stop_flag: AtomicBool::new(false),
            step_abort_flag: AtomicBool::new(false),
            transcribing: AtomicBool::new(false),
            voice_barge_in_speech: AtomicBool::new(false),
            in_flight_asr: AtomicU32::new(0),
            cancel_epoch: AtomicU64::new(0),
            steer_epoch: AtomicU64::new(1),
            mic_armed: AtomicBool::new(true),
            tts_enabled: AtomicBool::new(false),
            tts_speaking: AtomicBool::new(false),
            hud_visible: AtomicBool::new(false),
            vad_silence_ms: Arc::new(AtomicU32::new(750)),
            launcher_hwnd: AtomicUsize::new(0),
            remote_host_label: Mutex::new(None),
            viewer_auto_opened: AtomicBool::new(false),
            remote: Mutex::new(None),
            transcoder: Arc::new(JpegTranscoder::new(PathBuf::from("ffmpeg"))),
            clients: Mutex::new(Vec::new()),
            next_client_id: AtomicU64::new(1),
            had_ws_client: AtomicBool::new(false),
            last_ws_disconnect: Mutex::new(None),
        })
    }

    #[test]
    fn edge_dock_dips_stays_inside_work_area_across_dpi_scales() {
        // 100% (96 DPI): 1920x1080 work area
        let (x, y, w, h) = compute_edge_dock_dips(0, 0, 1920, 1080, 96);
        assert!(x >= 0 && y >= 0 && x + w <= 1920 && y + h <= 1080);

        // 150% (144 DPI): 3171x2180 physical work area -> scaled coords stay inside 3171x2180
        let (x150, y150, w150, h150) = compute_edge_dock_dips(0, 0, 3171, 2180, 144);
        assert!(x150 >= 0 && y150 >= 0);
        assert!(((x150 + w150) as f64 * 1.5).round() as i32 <= 3171);
        assert!(((y150 + h150) as f64 * 1.5).round() as i32 <= 2180);

        // 200% (192 DPI): 3840x2160 physical work area
        let (x200, y200, w200, h200) = compute_edge_dock_dips(0, 0, 3840, 2160, 192);
        assert!(x200 >= 0 && y200 >= 0);
        assert!((x200 + w200) * 2 <= 3840);
        assert!((y200 + h200) * 2 <= 2160);
    }

    #[test]
    fn clamp_rect_brings_offscreen_window_back_inside_work_area() {
        assert_eq!(
            clamp_rect_to_work_area(4221, 42, 4881, 1332, 0, 0, 3171, 2180),
            Some((2511, 42))
        );
        assert_eq!(
            clamp_rect_to_work_area(2487, 36, 3147, 1326, 0, 0, 3171, 2180),
            None
        );
    }

    #[test]
    fn close_guards_and_task_intent_helpers_work() {
        let uia = vec![
            (2u32, "저장하지 않음".into()),
            (3u32, "닫기".into()),
            (19u32, "텍스트 편집기".into()),
        ];

        let mut alt_f4 = ParsedAiAction::done(String::new());
        alt_f4.action = "key".into();
        alt_f4.key = "alt+f4".into();
        assert!(is_window_close_action(&alt_f4, &uia));
        assert!(is_tab_or_dismiss_close_action(&alt_f4, &uia));

        let mut click_close = ParsedAiAction::done(String::new());
        click_close.action = "click_element".into();
        click_close.element_id = Some(3);
        assert!(is_window_close_action(&click_close, &uia));

        let mut dont_save = ParsedAiAction::done(String::new());
        dont_save.action = "click_element".into();
        dont_save.element_id = Some(2);
        assert!(!is_window_close_action(&dont_save, &uia));
        assert!(is_tab_or_dismiss_close_action(&dont_save, &uia));

        let mut editor = ParsedAiAction::done(String::new());
        editor.action = "click_element".into();
        editor.element_id = Some(19);
        assert!(!is_window_close_action(&editor, &uia));
        assert!(!is_tab_or_dismiss_close_action(&editor, &uia));

        assert_eq!(extract_named_app_in_task("메모장 닫고 이어 써"), Some("notepad"));
        assert_eq!(extract_named_app_in_task("크롬 열어줘"), Some("chrome"));
        assert_eq!(extract_named_app_in_task("닫아줘"), None);

        assert!(task_wants_new_window("새 창으로 메모장 열어줘"));
        assert!(!task_wants_new_window("메모장 켜서 이어 써줘"));
        assert!(task_allows_bulk_close("열린 창 다 닫아줘"));
        assert!(!task_allows_bulk_close("지금 띄워놓은 창 닫아줘"));
    }

    #[test]
    fn short_bypass_only_allows_emergency_stop_words() {
        assert!(should_drop_short_bypass_utterance("short_bypass", "네"));
        assert!(should_drop_short_bypass_utterance("short_bypass", "음"));
        assert!(should_drop_short_bypass_utterance("short_bypass", "어"));
        assert!(should_drop_short_bypass_utterance("short_bypass", "   "));
        assert!(!should_drop_short_bypass_utterance("short_bypass", "멈춰!"));
        assert!(!should_drop_short_bypass_utterance("short_bypass", "스톱"));
        assert!(!should_drop_short_bypass_utterance("short_bypass", "취소해"));
        assert!(!should_drop_short_bypass_utterance("short_bypass", "stop"));
        assert!(!should_drop_short_bypass_utterance("owner", "네"));
        assert!(!should_drop_short_bypass_utterance("disabled", "음"));
    }

    #[test]
    fn asr_hud_label_distinguishes_tinyasr_whisper_and_remote() {
        assert!(asr_hud_label("http://127.0.0.1:17495/v1/audio/transcriptions").contains("TinyASR"));
        assert!(asr_hud_label("http://127.0.0.1:17493/v1/audio/transcriptions").contains("Whisper"));
        assert!(!asr_hud_label("100.90.48.42:8765").contains("Whisper"));
    }

    #[test]
    fn route_duplex_during_run_handles_all_five_korean_intents() {
        let app = make_headless_test_app();
        let e0 = app.steer_epoch.load(Ordering::Acquire);

        // 1. Backchannel never bumps steer_epoch, never sets stop/abort, never pollutes live_steering.
        assert_eq!(
            app.route_duplex_during_run("오케이".into(), "smart".into(), false, ""),
            DuplexRouteOutcome::Backchannel
        );
        assert_eq!(app.steer_epoch.load(Ordering::Acquire), e0);
        assert!(!app.step_abort_flag.load(Ordering::Acquire));
        assert!(app.live_steering.lock().unwrap().is_empty());

        // 2. QueueNext queues without preempting active step.
        assert_eq!(
            app.route_duplex_during_run("끝나면 메모장 열어줘".into(), "smart".into(), false, ""),
            DuplexRouteOutcome::QueueNext(1)
        );
        assert_eq!(app.steer_epoch.load(Ordering::Acquire), e0);
        assert_eq!(app.turn_queue.lock().unwrap().len(), 1);

        // 3. LiveSteer immediately bumps steer_epoch + step_abort_flag and pushes correction.
        assert_eq!(
            app.route_duplex_during_run("아니 85로 바꿔줘".into(), "smart".into(), false, ""),
            DuplexRouteOutcome::LiveSteer
        );
        let e1 = app.steer_epoch.load(Ordering::Acquire);
        assert!(e1 > e0);
        assert!(app.step_abort_flag.load(Ordering::Acquire));
        assert_eq!(app.live_steering.lock().unwrap().as_slice(), &["아니 85로 바꿔줘"]);

        // 4. ReplaceTask clears stale steering/queue, stores cleaned replacement task, and preempts.
        app.step_abort_flag.store(false, Ordering::Release);
        assert_eq!(
            app.route_duplex_during_run("아냐 그만하고 유튜브 열어줘".into(), "smart".into(), false, ""),
            DuplexRouteOutcome::Replace("유튜브 열어줘".into())
        );
        let e2 = app.steer_epoch.load(Ordering::Acquire);
        assert!(e2 > e1);
        assert!(app.step_abort_flag.load(Ordering::Acquire));
        assert!(app.live_steering.lock().unwrap().is_empty());
        assert!(app.turn_queue.lock().unwrap().is_empty());
        assert_eq!(
            app.pending_replace.lock().unwrap().as_ref().map(|t| t.prompt.as_str()),
            Some("유튜브 열어줘")
        );

        // 5. Stop halts everything and clears pending_replace.
        assert_eq!(
            app.route_duplex_during_run("멈춰!".into(), "smart".into(), false, ""),
            DuplexRouteOutcome::Stop
        );
        assert!(app.stop_flag.load(Ordering::Acquire));
        assert!(!app.running.load(Ordering::Acquire));
        assert!(app.pending_replace.lock().unwrap().is_none());
    }

    #[test]
    fn barge_in_hold_pauses_mutating_action_until_voice_verdict_preempts_or_proceeds() {
        // Case A: User starts talking -> ASR produces LiveSteer -> mutating action is PREEMPTED (never fires!).
        let app = make_headless_test_app();
        let epoch = app.steer_epoch.load(Ordering::Acquire);
        app.voice_barge_in_speech.store(true, Ordering::Release);

        let bg = app.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            let _guard = AsrInFlightGuard::enter(bg.clone());
            bg.voice_barge_in_speech.store(false, Ordering::Release);
            thread::sleep(Duration::from_millis(50));
            bg.route_duplex_during_run("보내지 말고 저장만 해".into(), "smart".into(), false, "");
        });
        let outcome = app.wait_for_voice_barge_in_verdict(epoch, 2000);
        handle.join().unwrap();
        assert_eq!(outcome, BargeInWaitOutcome::Preempted);
        assert!(!app.transcribing.load(Ordering::Acquire));
        assert_eq!(app.in_flight_asr.load(Ordering::Acquire), 0);

        // Case B: User says backchannel ("응") -> hold releases cleanly and action PROCEEDS.
        let app2 = make_headless_test_app();
        let epoch2 = app2.steer_epoch.load(Ordering::Acquire);
        app2.voice_barge_in_speech.store(true, Ordering::Release);
        let bg2 = app2.clone();
        let h2 = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let _guard = AsrInFlightGuard::enter(bg2.clone());
            bg2.voice_barge_in_speech.store(false, Ordering::Release);
            thread::sleep(Duration::from_millis(40));
            bg2.route_duplex_during_run("응".into(), "smart".into(), false, "");
        });
        let outcome2 = app2.wait_for_voice_barge_in_verdict(epoch2, 2000);
        h2.join().unwrap();
        assert_eq!(outcome2, BargeInWaitOutcome::Proceed);
    }

    #[test]
    fn sleep_interruptible_wakes_immediately_on_live_steer_and_mutating_classifier_works() {
        let app = make_headless_test_app();
        let epoch = app.steer_epoch.load(Ordering::Acquire);
        let bg = app.clone();
        let h = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            bg.steer_epoch.fetch_add(1, Ordering::AcqRel);
        });
        let t0 = Instant::now();
        let out = app.sleep_interruptible(epoch, 1500);
        h.join().unwrap();
        assert_eq!(out, BargeInWaitOutcome::Preempted);
        assert!(t0.elapsed() < Duration::from_millis(400));

        let mut click_act = ParsedAiAction::done(String::new());
        click_act.action = "click".into();
        assert!(is_mutating_action(&click_act));
        assert!(!is_mutating_action(&ParsedAiAction::done("ok".into())));
        let mut see_act = ParsedAiAction::done(String::new());
        see_act.action = "see_screen".into();
        assert!(!is_mutating_action(&see_act));

        let blk = format_steering_directive_block(&["85로 바꿔줘".into()]);
        assert!(blk.contains("85로 바꿔줘"));
        assert!(format_steering_directive_block(&[]).is_empty());

        let mut hist = VecDeque::new();
        hist.push_back("focus_window:Aside".into());
        hist.push_back("focus_window:Twitter".into());
        hist.push_back("focus_window:Aside".into());
        assert!(is_two_cycle_oscillation(&hist, "focus_window:Twitter"));
        assert!(!is_two_cycle_oscillation(&hist, "focus_window:Notepad"));
    }
}
