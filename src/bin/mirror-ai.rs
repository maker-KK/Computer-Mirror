#![cfg_attr(windows, windows_subsystem = "windows")]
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

use computer_mirror::config::{AppConfig, CodecChoice};
use computer_mirror::desktop_ai::{
    config_dir, desktop_system_prompt, transcribe_pcm16_via_zgx_asr, zgx_asr_configured,
    DesktopVisionClient, DesktopVisionConfig, ViewerBridgeClient, DESKTOP_AI_DEFAULT_PORT,
};
use computer_mirror::instant_cmd::{
    check_action_safety, try_resolve, InstantContext, InstantResolution,
};
use computer_mirror::mobile_ai::{
    classify_duplex_intent, execute_action_via_viewer, is_korean_explain_request,
    is_korean_planning_task, is_lazy_explain_reply, parse_ai_action, ChatTurn, DuplexIntent,
    JpegTranscoder, ParsedAiAction,
};
use computer_mirror::mobile_ws::{
    is_cross_site_request, json_escape, parse_json, read_http_request, read_ws_frame, write_http_response,
    write_json_response, write_ws_pong, write_ws_text, ws_accept_key, HttpRequest, WsFrame,
};
use computer_mirror::overlay_win::{AnnotatedCapture, OverlayManager};
use computer_mirror::protocol::{fnv1a_64, VideoCodec};
use computer_mirror::viewer_core::{CoreViewerOptions, ViewerCoreSession, ViewerCoreState};
use computer_mirror::voiceprint::AdaptiveVoiceprintLock;
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const DESKTOP_AI_HTML: &str = include_str!("../../assets/desktop_ai/index.html");
const MAX_LIVE_STEPS: usize = 12;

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

struct DesktopAppState {
    #[cfg_attr(not(windows), allow(dead_code))] // only used to open the Edge app window
    port: u16,
    session_token: String,
    app_cfg: AppConfig,
    vision: Arc<DesktopVisionClient>,
    voiceprint: Arc<AdaptiveVoiceprintLock>,
    overlay: OverlayManager,
    mode: Mutex<String>,         // "local" | "viewer" | "remote:<id>"
    profile: Mutex<String>,      // "smart" | "fast" | "accurate"
    conversation: Mutex<Vec<ChatTurn>>,
    live_steering: Mutex<Vec<String>>,
    turn_queue: Mutex<VecDeque<QueuedTask>>,
    pending_annotated: Mutex<Option<AnnotatedCapture>>,
    last_scroll_delta: Mutex<Option<i16>>,
    running: AtomicBool,
    stop_flag: AtomicBool,
    remote: Mutex<Option<RemoteSession>>,
    transcoder: Arc<JpegTranscoder>,
    clients: Mutex<Vec<WsClient>>,
    next_client_id: AtomicU64,
    had_ws_client: AtomicBool,
    last_ws_disconnect: Mutex<Option<Instant>>,
}

impl DesktopAppState {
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
            .ok_or_else(|| format!("호스트 '{host_id}'를 computer-mirror.toml에서 찾지 못했습니다."))?;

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
        let mut session =
            ViewerCoreSession::start(opts).map_err(|e| format!("원격 연결 실패: {e}"))?;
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
        let mode = self.mode.lock().unwrap().clone();
        if mode == "local" {
            #[cfg(windows)]
            {
                let (jpg, _, _) =
                    computer_mirror::desktop_ai::local_win::capture_local_screen_jpeg(1280, 74)?;
                return Ok((
                    jpg,
                    "Windows".into(),
                    Some("화면 가장자리의 'Computer Mirror AI' 제어 창은 클릭하지 마세요.".into()),
                ));
            }
            #[cfg(target_os = "macos")]
            {
                let tmp = std::env::temp_dir().join("cm-ai-local-cap.jpg");
                let st = std::process::Command::new("screencapture")
                    .args(["-x", "-t", "jpg"])
                    .arg(&tmp)
                    .status()
                    .map_err(|e| format!("screencapture 실패: {e}"))?;
                if !st.success() {
                    return Err("macOS 화면 녹화 권한이 필요합니다.".into());
                }
                let _ = std::process::Command::new("sips")
                    .args(["-Z", "1280"])
                    .arg(&tmp)
                    .output();
                let bytes = fs::read(&tmp).map_err(|e| format!("캡처 읽기 실패: {e}"))?;
                return Ok((bytes, "macOS".into(), None));
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                return Err("현재 OS에서는 로컬 캡처가 지원되지 않습니다.".into());
            }
        }
        if mode == "viewer" {
            let bridge = ViewerBridgeClient::discover()
                .ok_or_else(|| "실행 중인 Computer Mirror 뷰어를 찾지 못했습니다.".to_owned())?;
            let jpg = bridge.snapshot_jpeg()?;
            return Ok((jpg, bridge.host_os, None));
        }
        if let Some(host_id) = mode.strip_prefix("remote:") {
            self.connect_remote(host_id)?;
            let (st, os) = {
                let g = self.remote.lock().unwrap();
                let r = g
                    .as_ref()
                    .ok_or_else(|| "원격 세션이 열려 있지 않습니다.".to_owned())?;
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
                    return Err(
                        "원격 화면 프레임 수신 대기 시간 초과 (호스트 연결 및 ffmpeg 확인).".into(),
                    );
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        Err(format!("알 수 없는 모드: {mode}"))
    }

    fn execute_action_on_target(
        &self,
        act: &ParsedAiAction,
    ) -> Result<(String, Option<(f64, f64)>), String> {
        let mode = self.mode.lock().unwrap().clone();
        if mode == "local" {
            #[cfg(windows)]
            {
                return Ok(computer_mirror::desktop_ai::local_win::execute_local_action_ex(act));
            }
            #[cfg(not(windows))]
            {
                return Err("로컬 입력은 Windows 또는 macOS 네이티브 앱에서 실행됩니다.".into());
            }
        }
        if mode == "viewer" {
            let bridge = ViewerBridgeClient::discover()
                .ok_or_else(|| "연결된 뷰어 세션이 닫혔습니다.".to_owned())?;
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
                .ok_or_else(|| "원격 호스트가 연결되어 있지 않습니다.".to_owned())?;
            execute_action_via_viewer(&st, act);
            return Ok((act.action.clone(), None));
        }
        Err("대상 모드 오류".into())
    }

    fn stop_immediately(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.turn_queue.lock().unwrap().clear();
        self.live_steering.lock().unwrap().clear();
        self.overlay.clear();
        #[cfg(windows)]
        {
            computer_mirror::desktop_ai::local_win::stop_local_tts();
            computer_mirror::desktop_ai::local_win::release_local_all();
        }
        if let Some(bridge) = ViewerBridgeClient::discover() {
            bridge.release_all();
            bridge.set_overlay("");
        }
        if let Some(ref rem) = *self.remote.lock().unwrap() {
            rem.state.release_all();
        }
        self.broadcast("{\"type\":\"ai_stopped\",\"message\":\"즉시 정지 완료 (모든 입력 해제됨)\"}");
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

        let zgx_asr = zgx_asr_configured();
        let chat_turns = self.conversation.lock().unwrap().len();
        let vp_json = self.voiceprint.status_json();
        let has_annotated = self.pending_annotated.lock().unwrap().is_some();

        format!(
            "{{\"ok\":true,\"mode\":\"{}\",\"profile\":\"{}\",\"running\":{running},\"local_llm\":{local_llm},\"has_pin\":{has_pin},\"zgx_asr\":{zgx_asr},\"chat_turns\":{chat_turns},\"has_annotated\":{has_annotated},\"voiceprint\":{vp_json},\"gateway_url\":\"{}\",\"asr_endpoint\":\"{}\",\"viewer_bridge\":{bridge_json},\"targets\":{targets}}}",
            json_escape(&mode),
            json_escape(&profile),
            json_escape(&cfg.gateway_url),
            json_escape(&cfg.asr_endpoint),
        )
    }

    fn save_settings_file(&self) {
        let cfg = self.vision.cfg.lock().unwrap().clone();
        let profile = self.profile.lock().unwrap().clone();
        let path = config_dir().join("desktop-ai.json");
        if let Some(p) = path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let body = format!(
            "{{\"gateway_url\":\"{}\",\"gateway_pin\":\"{}\",\"profile\":\"{}\",\"asr_endpoint\":\"{}\"}}\n",
            json_escape(&cfg.gateway_url),
            json_escape(&cfg.gateway_pin),
            json_escape(&profile),
            json_escape(&cfg.asr_endpoint),
        );
        let _ = fs::write(&path, body.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
    }
}

fn load_saved_desktop_settings(cfg: &mut DesktopVisionConfig) -> String {
    let mut profile = "smart".to_owned();
    let path = config_dir().join("desktop-ai.json");
    if let Ok(raw) = fs::read_to_string(path) {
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
        }
    }
    profile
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
                app.broadcast("{\"type\":\"state_changed\"}");
            }
        }
        #[cfg(windows)]
        {
            if app.clients.lock().unwrap().is_empty() {
                let _ = spawn_edge_app_window(app.port, &app.session_token);
            } else {
                focus_edge_app_window();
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
                return write_json_response(
                    &mut stream,
                    "409 Conflict",
                    "{\"ok\":false,\"error\":\"실행 중인 Computer Mirror 뷰어가 없습니다.\"}",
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
            let lang = req.query_param("lang").unwrap_or_else(|| "ko".into());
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
            let endpoint = app.vision.cfg.lock().unwrap().asr_endpoint.clone();
            match transcribe_pcm16_via_zgx_asr(&endpoint, &req.body, &lang) {
                Ok((text, ms)) => write_json_response(
                    &mut stream,
                    "200 OK",
                    &format!(
                        "{{\"ok\":true,\"text\":\"{}\",\"ms\":{ms},\"engine\":\"qwen3-asr\",{}}}",
                        json_escape(&text),
                        vp.to_json_fields()
                    ),
                ),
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
                let title = v.get_str("title").unwrap_or("안내");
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
                let res = computer_mirror::desktop_ai::local_win::speak_local_tts_blocking(&text);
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
                let _ = std::process::Command::new("say")
                    .args(["-v", "Yuna", &text])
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
            computer_mirror::desktop_ai::local_win::stop_local_tts();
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
                return write_json_response(
                    &mut stream,
                    "400 Bad Request",
                    "{\"ok\":false,\"error\":\"명령을 입력해 주세요.\"}",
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

            // Full-Duplex 3-way routing when a task is ALREADY running:
            // Stop -> barge-in halt | QueueNext -> chained turn_queue | LiveSteer -> step+1 steering!
            if app.running.load(Ordering::Acquire) {
                match classify_duplex_intent(&prompt) {
                    DuplexIntent::Stop => {
                        app.stop_immediately();
                        app.broadcast(&format!(
                            "{{\"type\":\"ai_interrupted\",\"text\":\"{}\"}}",
                            json_escape(&prompt)
                        ));
                        return write_json_response(
                            &mut stream,
                            "200 OK",
                            "{\"ok\":true,\"routed\":\"stop\"}",
                        );
                    }
                    DuplexIntent::QueueNext => {
                        app.voiceprint.confirm_owner(&utt_id);
                        let qlen = {
                            let mut q = app.turn_queue.lock().unwrap();
                            q.push_back(QueuedTask {
                                prompt: prompt.clone(),
                                profile,
                                dry_run,
                            });
                            q.len()
                        };
                        app.broadcast(&format!(
                            "{{\"type\":\"ai_queued\",\"text\":\"{}\",\"queue_len\":{qlen}}}",
                            json_escape(&prompt)
                        ));
                        return write_json_response(
                            &mut stream,
                            "200 OK",
                            &format!("{{\"ok\":true,\"routed\":\"queued\",\"queue_len\":{qlen}}}"),
                        );
                    }
                    DuplexIntent::LiveSteer => {
                        app.voiceprint.confirm_owner(&utt_id);
                        {
                            let mut s = app.live_steering.lock().unwrap();
                            s.push(prompt.clone());
                            while s.len() > 4 {
                                s.remove(0);
                            }
                        }
                        app.broadcast(&format!(
                            "{{\"type\":\"ai_steering\",\"text\":\"{}\"}}",
                            json_escape(&prompt)
                        ));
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
            app.voiceprint.confirm_owner(&utt_id);
            app.stop_flag.store(false, Ordering::Release);

            let app_bg = app.clone();
            thread::spawn(move || {
                run_ai_loop_chain(app_bg, prompt, profile, dry_run);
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

fn run_ai_loop_chain(app: Arc<DesktopAppState>, first_task: String, first_profile: String, first_dry: bool) {
    let mut cur = Some(QueuedTask {
        prompt: first_task,
        profile: first_profile,
        dry_run: first_dry,
    });
    while let Some(t) = cur {
        if app.stop_flag.load(Ordering::Acquire) {
            break;
        }
        run_ai_loop(app.clone(), t.prompt, t.profile, t.dry_run);
        if app.stop_flag.load(Ordering::Acquire) {
            break;
        }
        cur = app.turn_queue.lock().unwrap().pop_front();
        if cur.is_some() {
            app.running.store(true, Ordering::Release);
            app.broadcast("{\"type\":\"state_changed\"}");
        }
    }
    app.running.store(false, Ordering::Release);
}

fn run_ai_loop(app: Arc<DesktopAppState>, task: String, profile: String, dry_run: bool) {
    let max_steps = if dry_run { 1 } else { MAX_LIVE_STEPS };
    let mut step_history = String::new();
    let mut memory_notes: Vec<String> = Vec::new();
    let mut final_msg = String::new();
    let mut prev_img_hash: Option<u64> = None;
    let mut prev_action_sig = String::new();
    let mut consecutive_stuck: usize = 0;
    let mut force_vision = false;
    let mut ledger_plan: Vec<String> = Vec::new();
    let mut ledger_completed: Vec<String> = Vec::new();
    let mut ledger_next_step = String::new();
    let mut last_frame_seq: u64 = app.transcoder.latest_jpeg().map(|(s, _)| s).unwrap_or(0);
    let mut last_screenshot: Option<Vec<u8>> = None;

    let conv_snapshot: Vec<ChatTurn> = app.conversation.lock().unwrap().clone();

    for step in 1..=max_steps {
        if app.stop_flag.load(Ordering::Acquire) {
            app.running.store(false, Ordering::Release);
            return;
        }

        // Full-Duplex live steering injection: drain any mid-flight user corrections before step+1!
        let steer_notes: Vec<String> = app.live_steering.lock().unwrap().drain(..).collect();
        if !steer_notes.is_empty() {
            for sn in &steer_notes {
                step_history.push_str(&format!(
                    "- [실시간 사용자 방향 수정 — 최우선 반영]: {sn}\n"
                ));
            }
            force_vision = true;
        }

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
                computer_mirror::desktop_ai::local_win::list_visible_windows()
            }
            #[cfg(not(windows))]
            {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        let (uia_summary, uia_count, uia_pairs): (Option<String>, usize, Vec<(u32, String)>) =
            if is_local_win {
                #[cfg(windows)]
                {
                    match computer_mirror::desktop_ai::local_win::inspect_active_window_uia(None) {
                        Ok(snap) => {
                            let cnt = snap.elements.len();
                            let pairs: Vec<(u32, String)> = snap
                                .elements
                                .iter()
                                .map(|e| (e.id, e.name.clone()))
                                .collect();
                            (Some(snap.format_for_prompt()), cnt, pairs)
                        }
                        Err(_) => (None, 0, Vec::new()),
                    }
                }
                #[cfg(not(windows))]
                {
                    (None, 0, Vec::new())
                }
            } else {
                (None, 0, Vec::new())
            };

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
                    app.broadcast(&format!(
                        "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                        json_escape(&reason)
                    ));
                    app.running.store(false, Ordering::Release);
                    return;
                }
                InstantResolution::Actions(acts) => {
                    let mut last_inst_msg = String::new();
                    for (idx, act) in acts.iter().enumerate() {
                        if app.stop_flag.load(Ordering::Acquire) {
                            app.running.store(false, Ordering::Release);
                            return;
                        }
                        if act.action == "scroll" && act.delta != 0 {
                            *app.last_scroll_delta.lock().unwrap() = Some(act.delta);
                        }
                        let mut resolved_xy: Option<(f64, f64)> = None;
                        let summary = if dry_run {
                            format!("[미리보기 · 즉시규칙] {} {}", act.action, act.thought)
                        } else {
                            if let Err(reason) = check_action_safety(act) {
                                app.broadcast(&format!(
                                    "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                                    json_escape(&reason)
                                ));
                                app.running.store(false, Ordering::Release);
                                return;
                            }
                            match app.execute_action_on_target(act) {
                                Ok((s, xy)) => {
                                    resolved_xy = xy;
                                    s
                                }
                                Err(e) => {
                                    app.broadcast(&format!(
                                        "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                                        json_escape(&e)
                                    ));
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
                            summary
                        };
                        if dry_run {
                            break;
                        }
                        if idx + 1 < acts.len() {
                            thread::sleep(Duration::from_millis(120));
                        }
                    }
                    final_msg = last_inst_msg;
                    break;
                }
                InstantResolution::NeedsModel => {}
            }
        }

        let attach_screenshot = !is_local_win
            || force_vision
            || (step == 1 && task_prefers_initial_vision(&task, uia_count));

        let mut annotated_hint = String::new();
        let (jpg_opt, target_os, hud_hint): (Option<Vec<u8>>, String, Option<String>) =
            if let Some(ann) = annotated_step1 {
                let gx = (ann.center_x * 1000.0).round() as i32;
                let gy = (ann.center_y * 1000.0).round() as i32;
                annotated_hint = format!(
                    "\n[빨간 펜 표시 좌표] 사용자가 화면의 ({gx},{gy}) 주변을 빨간 펜으로 직접 동그라미 쳐서 가리켰습니다. 이 영역을 기준으로 분석하고, 설명 요청이면 callout 액션(x:{gx}, y:{gy}) 또는 done.message로 60~160자 한국어 핵심 설명을 남기세요."
                );
                prev_img_hash = Some(fnv1a_64(&ann.jpeg));
                last_screenshot = Some(ann.jpeg.clone());
                (Some(ann.jpeg), "Windows".into(), Some("빨간 펜으로 표시된 영역의 실제 텍스트·아이콘을 확인하세요.".into()))
            } else if attach_screenshot {
                match app.capture_current_snapshot() {
                    Ok((jpg, os, hud)) => {
                        if mode.starts_with("remote:") {
                            last_frame_seq = app.transcoder.latest_jpeg().map(|(s, _)| s).unwrap_or(last_frame_seq);
                        }
                        let cur_hash = fnv1a_64(&jpg);
                        if let Some(ph) = prev_img_hash {
                            if ph == cur_hash {
                                consecutive_stuck += 1;
                                step_history.push_str(
                                    "- ⚠️ 직전 행동 후 화면 변화가 없었습니다. click_element·focus_window·다른 접근을 시도하세요.\n",
                                );
                            } else {
                                consecutive_stuck = 0;
                            }
                        }
                        prev_img_hash = Some(cur_hash);
                        last_screenshot = Some(jpg.clone());
                        (Some(jpg), os, hud)
                    }
                    Err(e) => {
                        app.broadcast(&format!(
                            "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                            json_escape(&e)
                        ));
                        app.running.store(false, Ordering::Release);
                        return;
                    }
                }
            } else {
                (
                    None,
                    "Windows".into(),
                    Some("화면 가장자리의 'Computer Mirror AI' 제어 창은 클릭하지 마세요.".into()),
                )
            };

        let sys_prompt = desktop_system_prompt(
            &target_os,
            hud_hint.as_deref(),
            &open_windows,
            uia_summary.as_deref(),
            jpg_opt.is_some(),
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
            "\n[STUCK_WARNING]: 같은 화면/행동이 반복되고 있습니다! 동일한 클릭·명령을 절대 반복하지 말고 focus_window·drag·단축키 등 다른 전략으로 즉시 전환하세요."
        } else {
            ""
        };
        let user_prompt = if step_history.is_empty() {
            format!("사용자 요청: {task}{annotated_hint}{ledger_line}\n가장 빠르고 정확한 1단계 행동(또는 callout/done)을 JSON으로 반환하세요.")
        } else {
            format!(
                "사용자 요청: {task}{annotated_hint}{ledger_line}{stuck_line}\n[이번 작업 진행 기록]\n{step_history}\n위 도구 결과를 반영해 다음 1단계 행동(또는 모든 단계 완료 시 done)을 JSON으로 반환하세요."
            )
        };

        let complex_plan = is_korean_planning_task(&task, step) || !steer_notes.is_empty() || consecutive_stuck > 0;
        let (raw_content, used_model, llm_ms) = match app.vision.plan_step_structured(
            &sys_prompt,
            &conv_snapshot,
            &user_prompt,
            jpg_opt.as_deref(),
            &profile,
            complex_plan,
        ) {
            Ok(v) => v,
            Err(e) => {
                app.broadcast(&format!(
                    "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                    json_escape(&e)
                ));
                app.running.store(false, Ordering::Release);
                return;
            }
        };

        if app.stop_flag.load(Ordering::Acquire) {
            app.running.store(false, Ordering::Release);
            return;
        }

        let act = parse_ai_action(&raw_content)
            .unwrap_or_else(|| ParsedAiAction::done(raw_content.clone()));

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
                "실시간 화면을 확인하는 중입니다.".into()
            };
            app.broadcast(&format!(
                "{{\"type\":\"ai_step\",\"step\":{step},\"action\":\"see_screen\",\"x\":0.5,\"y\":0.5,\"thought\":\"{}\",\"message\":\"\",\"summary\":\"{}\",\"model\":\"{}\",\"llm_ms\":{llm_ms},\"vision\":false}}",
                json_escape(&act.thought),
                json_escape(&summary),
                json_escape(&used_model),
            ));
            step_history.push_str(&format!("- Step {step}: see_screen -> 최신 스크린샷 첨부 완료\n"));
            continue;
        }

        let cur_sig = format!(
            "{}:{}:{:?}:{:.2}:{:.2}:{}:{}:{}",
            act.action, act.key, act.element_id, act.x, act.y, act.title, act.url, act.query
        );
        if !dry_run
            && cur_sig == prev_action_sig
            && !matches!(act.action.as_str(), "key_sequence" | "key" | "scroll")
        {
            step_history.push_str("- ⚠️ 같은 행동을 반복했습니다. 다른 도구·요소나 see_screen을 사용하세요.\n");
        }
        prev_action_sig = cur_sig;

        let mut resolved_xy: Option<(f64, f64)> = None;
        let summary = if dry_run {
            format!(
                "[미리보기] {} {}",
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
                "화면 설명".into()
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
                "완료했습니다.".into()
            };
            // Anti-Fake-Explain Guard: if user asked to explain and LLM returned empty filler, force 1 real visual readout!
            if is_korean_explain_request(&task) && is_lazy_explain_reply(&raw_done) {
                if let Some(ref scr) = last_screenshot {
                    let explain_sys = "당신은 화면 내용을 근거로 정확하게 설명하는 한국어 비전 도우미입니다. JSON이나 코드펜스 없이 실제 보이는 텍스트·아이콘·기능을 2~4문장(60~160자)으로 핵심만 설명하세요. '설명했습니다' 같은 빈 말 금지.";
                    let explain_usr = format!("사용자 질문: {task}\n화면 내용을 근거로 지금 바로 핵심 설명을 작성해 주세요.");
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
                            app.overlay.show_callout(act.x, act.y, "화면 해설", &clean_g, 11_000);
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
                    app.broadcast(&format!(
                        "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                        json_escape(&reason)
                    ));
                    app.running.store(false, Ordering::Release);
                    return;
                }
            }
            let has_gesture = act.batch.iter().any(|b| computer_mirror::gestures::is_gesture_action(&b.action));
            if is_local_win && has_gesture {
                #[cfg(windows)]
                {
                    match computer_mirror::desktop_ai::local_win::execute_local_gesture_batch(&act.batch, &app.stop_flag) {
                        Ok(s) => s,
                        Err(e) => {
                            app.broadcast(&format!(
                                "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                                json_escape(&e)
                            ));
                            app.running.store(false, Ordering::Release);
                            return;
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    "미지원 OS".into()
                }
            } else {
                let mut logs = Vec::new();
                for b in &act.batch {
                    if app.stop_flag.load(Ordering::Acquire) {
                        app.running.store(false, Ordering::Release);
                        return;
                    }
                    match app.execute_action_on_target(b) {
                        Ok((s, xy)) => {
                            if xy.is_some() {
                                resolved_xy = xy;
                            }
                            logs.push(s);
                        }
                        Err(e) => {
                            app.broadcast(&format!(
                                "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                                json_escape(&e)
                            ));
                            app.running.store(false, Ordering::Release);
                            return;
                        }
                    }
                }
                logs.join(" → ")
            }
        } else {
            if let Err(reason) = check_action_safety(&act) {
                app.broadcast(&format!(
                    "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                    json_escape(&reason)
                ));
                app.running.store(false, Ordering::Release);
                return;
            }
            if act.action == "scroll" && act.delta != 0 {
                *app.last_scroll_delta.lock().unwrap() = Some(act.delta);
            }
            if is_local_win && computer_mirror::gestures::is_gesture_action(&act.action) {
                #[cfg(windows)]
                {
                    match computer_mirror::desktop_ai::local_win::execute_local_gesture_batch(
                        std::slice::from_ref(&act),
                        &app.stop_flag,
                    ) {
                        Ok(s) => {
                            resolved_xy = Some((act.x, act.y));
                            s
                        }
                        Err(e) => {
                            app.broadcast(&format!(
                                "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                                json_escape(&e)
                            ));
                            app.running.store(false, Ordering::Release);
                            return;
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    "미지원 OS".into()
                }
            } else {
                match app.execute_action_on_target(&act) {
                    Ok((s, xy)) => {
                        resolved_xy = xy;
                        s
                    }
                    Err(e) => {
                        app.broadcast(&format!(
                            "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                            json_escape(&e)
                        ));
                        app.running.store(false, Ordering::Release);
                        return;
                    }
                }
            }
        };

        let (disp_x, disp_y) = resolved_xy.unwrap_or((act.x, act.y));
        let used_vision = jpg_opt.is_some();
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
        // Instant continuation for pure read/query tools; tighter settle delay for fast voice UX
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
        thread::sleep(Duration::from_millis(pause_ms));
    }

    if !dry_run && !final_msg.trim().is_empty() {
        let mut assistant_mem = final_msg.clone();
        if !memory_notes.is_empty() {
            let joined = memory_notes.join(" | ");
            let clipped: String = joined.chars().take(480).collect();
            assistant_mem = format!("{final_msg}\n(실행 결과 참고: {clipped})");
        }
        let mut conv = app.conversation.lock().unwrap();
        conv.push(ChatTurn {
            role: "user".into(),
            content: task,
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

    if let Some(bridge) = ViewerBridgeClient::discover() {
        bridge.set_overlay("");
    }
    app.running.store(false, Ordering::Release);
    app.broadcast(&format!(
        "{{\"type\":\"ai_done\",\"message\":\"{}\"}}",
        json_escape(&final_msg)
    ));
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

    // Dock neatly to the right edge of primary screen so the user's workspace stays open!
    let (wx, wy, ww, wh) = unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
        };
        let sw = GetSystemMetrics(SM_CXSCREEN).max(1024);
        let sh = GetSystemMetrics(SM_CYSCREEN).max(720);
        let w = 440;
        let h = (sh - 96).clamp(620, 860);
        ((sw - w - 16).max(0), 28, w, h)
    };

    let url = format!("http://127.0.0.1:{port}/?token={token}");
    std::process::Command::new(edge)
        .arg(format!("--app={url}"))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg(format!("--window-size={ww},{wh}"))
        .arg(format!("--window-position={wx},{wy}"))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .spawn()
        .ok()
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn main() -> io::Result<()> {
    #[cfg(windows)]
    computer_mirror::desktop_ai::local_win::set_dpi_aware();

    let args: Vec<String> = env::args().collect();
    let port = arg_val(&args, "--port")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(DESKTOP_AI_DEFAULT_PORT);
    let attach_viewer = has_flag(&args, "--attach-viewer");
    let headless = has_flag(&args, "--headless");

    // Single-instance check: if already listening on `port`, focus existing window and exit cleanly.
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
        Ok(l) => l,
        Err(_) => {
            computer_mirror::desktop_ai::launch_or_focus_desktop_ai(attach_viewer);
            return Ok(());
        }
    };

    let mut token_bytes = [0u8; 20];
    let _ = getrandom::fill(&mut token_bytes);
    let mut session_token = String::with_capacity(40);
    for b in token_bytes {
        session_token.push_str(&format!("{b:02x}"));
    }

    let mut vcfg = DesktopVisionConfig::default();
    let initial_profile = load_saved_desktop_settings(&mut vcfg);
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
    let overlay = OverlayManager::start(!headless, move |cap| {
        let cx = cap.center_x;
        let cy = cap.center_y;
        *cb_ann.lock().unwrap() = Some(cap);
        if let Some(w) = cb_weak.lock().unwrap().as_ref() {
            if let Some(a) = w.upgrade() {
                *a.pending_annotated.lock().unwrap() = cb_ann.lock().unwrap().take();
                a.broadcast(&format!(
                    "{{\"type\":\"annotated_ready\",\"x\":{cx:.4},\"y\":{cy:.4}}}"
                ));
                #[cfg(windows)]
                focus_edge_app_window();
            }
        }
    });
    let app = Arc::new(DesktopAppState {
        port,
        session_token: session_token.clone(),
        app_cfg: AppConfig::load(None),
        vision: Arc::new(DesktopVisionClient::new(vcfg)),
        voiceprint: Arc::new(AdaptiveVoiceprintLock::load_default()),
        overlay,
        mode: Mutex::new(initial_mode),
        profile: Mutex::new(initial_profile),
        conversation: Mutex::new(Vec::new()),
        live_steering: Mutex::new(Vec::new()),
        turn_queue: Mutex::new(VecDeque::new()),
        pending_annotated: Mutex::new(None),
        last_scroll_delta: Mutex::new(None),
        running: AtomicBool::new(false),
        stop_flag: AtomicBool::new(false),
        remote: Mutex::new(None),
        transcoder: Arc::new(JpegTranscoder::new(ffmpeg_bin)),
        clients: Mutex::new(Vec::new()),
        next_client_id: AtomicU64::new(0),
        had_ws_client: AtomicBool::new(false),
        last_ws_disconnect: Mutex::new(None),
    });
    *app_weak.lock().unwrap() = Some(Arc::downgrade(&app));

    // Save ephemeral token path only when --headless for automated local verification
    if headless {
        let tok_path = config_dir().join("desktop-ai-session.token");
        let _ = fs::create_dir_all(config_dir());
        let _ = fs::write(&tok_path, session_token.as_bytes());
    }

    #[cfg(windows)]
    if !headless {
        let _ = spawn_edge_app_window(port, &session_token);
        // Never exit on `child.wait()`: Edge hands off `--app` windows to an existing browser
        // process and exits the launcher child immediately! Track live WebSocket lifecycle instead.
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
    if !headless {
        let url = format!("http://127.0.0.1:{port}/?token={session_token}");
        let _ = std::process::Command::new("open").arg(&url).spawn();
    }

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
    Ok(())
}
