//! Computer Mirror v2.3/v3.0 Mobile Web + Dual-Engine Skydive AI Gateway (`mirror-mobile`).
//!
//! Binds strictly to `127.0.0.1:48765` (designed to sit behind an authenticated private-VPN HTTPS reverse proxy).
//! Connects to any configured Computer-Mirror host (default `local` via loopback
//! `127.0.0.1:48760` to `ComputerMirrorService`), streams live H.264/JPEG + touch/keys to
//! mobile/desktop clients over WebSocket, and executes AI tasks via either:
//!   - `native` (Track 3): direct `ViewerCoreState` + local OpenAI-compatible Vision LLM
//!   - `deskdive` (Track 1): optional external `deskdive` CLI runner

use computer_mirror::agent_ipc::{key_name_to_events, norm_f64_to_u16, unicode_text_to_events};
use computer_mirror::config::{AppConfig, CodecChoice, HostTarget};
use computer_mirror::desktop_ai::transcribe_pcm16_via_openai_http;
use computer_mirror::mobile_ai::{AiController, AiEngineConfig, ChatTurn, JpegTranscoder};
use computer_mirror::mobile_ws::{
    base64_decode, is_cross_site_request, json_escape, parse_json, read_http_request,
    read_ws_frame, write_http_response, write_json_response, write_ws_binary, write_ws_pong,
    write_ws_text, ws_accept_key, AuthStore, HttpRequest, JsonVal, WsFrame,
};
use computer_mirror::protocol::VideoCodec;
use computer_mirror::viewer_core::{CoreViewerOptions, ViewerCoreSession, ViewerCoreState};
use std::env;
use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MOBILE_HTML: &str = include_str!("../../assets/mobile/index.html");

struct WsClient {
    id: u64,
    stream: Arc<Mutex<TcpStream>>,
    /// 0 = auto (H.264 WebCodecs), 1 = jpeg
    video_mode: Arc<AtomicU8>,
    alive: Arc<AtomicBool>,
}

struct ActiveHost {
    id: String,
    session: ViewerCoreSession,
    state: Arc<ViewerCoreState>,
    pump_stop: Arc<AtomicBool>,
}

struct GatewayState {
    app_cfg: AppConfig,
    auth: AuthStore,
    clients: Mutex<Vec<WsClient>>,
    next_client_id: AtomicU64,
    active_host_id: Mutex<String>,
    active_host: Mutex<Option<ActiveHost>>,
    transcoder: Arc<JpegTranscoder>,
    ai: Arc<AiController>,
    asr_url: String,
    last_activity: Mutex<Instant>,
    idle_disconnect: Duration,
}

impl GatewayState {
    fn broadcast_text(&self, text: &str) {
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

    fn broadcast_binary_for_mode(&self, want_mode: u8, payload: &[u8]) {
        let mut dead = Vec::new();
        let clients = self.clients.lock().unwrap();
        for c in clients.iter() {
            if !c.alive.load(Ordering::Acquire) {
                dead.push(c.id);
                continue;
            }
            if c.video_mode.load(Ordering::Acquire) != want_mode {
                continue;
            }
            if let Ok(mut s) = c.stream.try_lock() {
                if write_ws_binary(&mut s, payload).is_err() {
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

    fn touch_activity(&self) {
        *self.last_activity.lock().unwrap() = Instant::now();
    }

    fn active_viewer_state(&self) -> Option<Arc<ViewerCoreState>> {
        self.active_host
            .lock()
            .unwrap()
            .as_ref()
            .map(|h| h.state.clone())
    }

    fn disconnect_host(&self) {
        let prev = self.active_host.lock().unwrap().take();
        if let Some(h) = prev {
            h.pump_stop.store(true, Ordering::Release);
            let _ = h.session.shutdown_for_switch();
        }
        self.transcoder.reset_stream();
    }

    fn ensure_connected(self: &Arc<Self>, requested_id: Option<&str>) -> Result<Arc<ViewerCoreState>, String> {
        self.touch_activity();
        let target_id = requested_id
            .map(str::to_owned)
            .unwrap_or_else(|| self.active_host_id.lock().unwrap().clone());

        {
            let guard = self.active_host.lock().unwrap();
            if let Some(ref h) = *guard {
                if h.id == target_id && h.state.running.load(Ordering::Acquire) {
                    return Ok(h.state.clone());
                }
            }
        }

        // Switching hosts or starting fresh: NEVER lock the user's PC!
        self.disconnect_host();

        let target = self
            .find_target(&target_id)
            .ok_or_else(|| format!("Unknown host target: {target_id}"))?;

        let connect_ip = if target.is_local_machine() || target.id.eq_ignore_ascii_case("surface") {
            Ipv4Addr::LOCALHOST
        } else {
            target.ip
        };
        let psk = target.effective_psk(&self.app_cfg.auth_psk).to_owned();
        let opts = CoreViewerOptions {
            host_name: target.name.clone(),
            host_ip: connect_ip,
            lan_ip: if connect_ip.is_loopback() {
                None
            } else {
                target.lan_ip
            },
            video_port: target.port,
            codec: CodecChoice::H264,
            preferred_auto_codec: VideoCodec::H264,
            fps: target.fps.clamp(15, 60),
            bitrate_mbps: target.bitrate_mbps.clamp(2, 16),
            fec_percent: 15,
            req_width: 1280,
            req_height: 720,
            privacy_curtain: false,
            lock_on_disconnect: false,
            audio_enabled: false,
            auth_psk: psk,
            headless_bench_secs: None,
            targets: Vec::new(),
            current_target_idx: None,
            previous_target_idx: None,
            window_state: None,
            push_clipboard_on_connect: false,
            bridged_clipboard_text: None,
        };

        let mut session = ViewerCoreSession::start(opts)
            .map_err(|e| format!("Failed to start viewer session for {target_id}: {e}"))?;
        let state = session.state.clone();
        let (frame_rx, _audio_rx) = session.take_receivers();
        let pump_stop = Arc::new(AtomicBool::new(false));

        let gw = self.clone();
        let ps = pump_stop.clone();
        let tr = self.transcoder.clone();
        let st_clone = state.clone();
        thread::Builder::new()
            .name(format!("cm-mob-pump-{target_id}"))
            .spawn(move || {
                while !ps.load(Ordering::Acquire) && st_clone.running.load(Ordering::Acquire) {
                    match frame_rx.recv_timeout(Duration::from_millis(120)) {
                        Ok(frame) => {
                            if frame.codec != VideoCodec::H264 {
                                continue;
                            }
                            let mut h264_pkt = Vec::with_capacity(2 + frame.data.len());
                            h264_pkt.push(1); // kind=1 H.264
                            h264_pkt.push(if frame.is_keyframe { 1 } else { 0 });
                            h264_pkt.extend_from_slice(&frame.data);
                            gw.broadcast_binary_for_mode(0, &h264_pkt);
                            tr.push_h264_chunk(&frame.data, frame.is_keyframe);
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .ok();

        *self.active_host_id.lock().unwrap() = target_id.clone();
        *self.active_host.lock().unwrap() = Some(ActiveHost {
            id: target_id,
            session,
            state: state.clone(),
            pump_stop,
        });
        Ok(state)
    }

    fn find_target(&self, id: &str) -> Option<HostTarget> {
        self.app_cfg
            .targets
            .iter()
            .find(|t| t.id.eq_ignore_ascii_case(id))
            .cloned()
    }

    fn status_json(&self) -> String {
        let active_id = self.active_host_id.lock().unwrap().clone();
        let mut targets_json = String::from("[");
        for (i, t) in self.app_cfg.targets.iter().enumerate() {
            if i > 0 {
                targets_json.push(',');
            }
            targets_json.push_str(&format!(
                "{{\"id\":\"{}\",\"name\":\"{}\",\"os\":\"{}\"}}",
                json_escape(&t.id),
                json_escape(&t.name),
                json_escape(&t.os),
            ));
        }
        targets_json.push(']');

        let (connected, fps_x10, rtt_us, codec_name, status_line) =
            if let Some(st) = self.active_viewer_state() {
                let conn = st.telemetry.connected.load(Ordering::Relaxed);
                let fps = st.telemetry.rx_fps_x10.load(Ordering::Relaxed);
                let rtt = st.telemetry.srtt_us.load(Ordering::Relaxed);
                let c = VideoCodec::from_u8(st.telemetry.codec.load(Ordering::Relaxed))
                    .map(VideoCodec::name)
                    .unwrap_or("H.264");
                let sl = st.telemetry.status_line.lock().unwrap().clone();
                (conn, fps, rtt, c, sl)
            } else {
                (false, 0, 0, "H.264", computer_mirror::i18n::tr("Idle", "대기 중").into())
            };

        format!(
            "{{\"ok\":true,\"active_host\":\"{}\",\"connected\":{},\"codec\":\"{}\",\"fps\":{:.1},\"rtt_ms\":{:.1},\"status\":\"{}\",\"ai_running\":{},\"targets\":{targets_json}}}",
            json_escape(&active_id),
            connected,
            json_escape(codec_name),
            fps_x10 as f64 / 10.0,
            rtt_us as f64 / 2000.0,
            json_escape(&status_line),
            self.ai.is_running(),
        )
    }
}

fn default_pin_file() -> PathBuf {
    if let Ok(appdata) = env::var("APPDATA") {
        return PathBuf::from(appdata)
            .join("ComputerMirror")
            .join("mobile-pin.txt");
    }
    PathBuf::from("mobile-pin.txt")
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    for i in 0..args.len() {
        if args[i] == flag {
            return args.get(i + 1).cloned();
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{flag}=")) {
            return Some(rest.to_owned());
        }
    }
    None
}

fn handle_http(stream: TcpStream, gw: Arc<GatewayState>) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(95)));
    let _ = stream.set_nodelay(true);

    let mut stream = stream;
    let Some(req) = read_http_request(&mut stream)? else {
        return Ok(());
    };

    if req.method == "GET" && req.path == "/" {
        return write_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            "",
            MOBILE_HTML.as_bytes(),
        );
    }

    if is_cross_site_request(&req) {
        return write_json_response(
            &mut stream,
            "403 Forbidden",
            "{\"ok\":false,\"error\":\"cross_site_request\"}",
        );
    }

    if req.method == "POST" && req.path == "/api/login" {
        let auth_res = if gw.auth.is_trusted_tailscale_request(&req) {
            gw.auth.issue_trusted_session()
        } else {
            let body_s = String::from_utf8_lossy(&req.body);
            let pin = parse_json(&body_s)
                .and_then(|v| v.get_str("pin").map(str::to_owned))
                .unwrap_or_default();
            gw.auth.verify_pin_and_issue_session(&pin)
        };
        return match auth_res {
            Ok(tok) => {
                let cookie = format!(
                    "Set-Cookie: cm_mob_sess={tok}; Path=/; HttpOnly; SameSite=Strict; Max-Age=86400\r\n"
                );
                let json = format!("{{\"ok\":true,\"token\":\"{tok}\"}}");
                write_http_response(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &cookie,
                    json.as_bytes(),
                )
            }
            Err(code) => {
                let status = if code == "locked_out" {
                    "429 Too Many Requests"
                } else {
                    "401 Unauthorized"
                };
                write_json_response(
                    &mut stream,
                    status,
                    &format!("{{\"ok\":false,\"error\":\"{code}\"}}"),
                )
            }
        };
    }

    // Everything below requires valid session authentication (fail-closed!).
    if !gw.auth.is_request_authorized(&req) {
        return write_json_response(
            &mut stream,
            "401 Unauthorized",
            "{\"ok\":false,\"error\":\"unauthorized\"}",
        );
    }

    if req.method == "GET" && req.path == "/ws" {
        return handle_ws_upgrade(stream, &req, gw);
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/status") => {
            write_json_response(&mut stream, "200 OK", &gw.status_json())
        }
        ("GET", "/api/snapshot.jpg") => {
            let st = match gw.ensure_connected(None) {
                Ok(s) => s,
                Err(e) => {
                    return write_json_response(
                        &mut stream,
                        "503 Service Unavailable",
                        &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
                    );
                }
            };
            st.request_idr();
            let deadline = Instant::now() + Duration::from_secs(6);
            let jpg_opt = loop {
                if let Some((_seq, bytes)) = gw.transcoder.latest_jpeg() {
                    if !bytes.is_empty() {
                        break Some(bytes);
                    }
                }
                if Instant::now() >= deadline {
                    break None;
                }
                thread::sleep(Duration::from_millis(50));
            };
            match jpg_opt {
                Some(bytes) => write_http_response(
                    &mut stream,
                    "200 OK",
                    "image/jpeg",
                    "",
                    &bytes,
                ),
                None => {
                    let err_detail = st.take_fatal_error().unwrap_or_else(|| "no_jpeg_frame".into());
                    write_json_response(
                        &mut stream,
                        "503 Service Unavailable",
                        &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&err_detail)),
                    )
                }
            }
        }
        ("POST", "/api/host/switch") => {
            let body_s = String::from_utf8_lossy(&req.body);
            let id = parse_json(&body_s)
                .and_then(|v| v.get_str("id").map(str::to_owned))
                .unwrap_or_default();
            match gw.ensure_connected(Some(&id)) {
                Ok(_) => write_json_response(&mut stream, "200 OK", &gw.status_json()),
                Err(e) => write_json_response(
                    &mut stream,
                    "400 Bad Request",
                    &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
                ),
            }
        }
        ("POST", "/api/asr") => {
            let body_s = String::from_utf8_lossy(&req.body);
            let parsed = parse_json(&body_s);
            let audio_b64 = parsed
                .as_ref()
                .and_then(|v| v.get_str("audio_base64").map(str::to_owned))
                .unwrap_or_default();
            let lang = parsed
                .as_ref()
                .and_then(|v| v.get_str("language").map(str::to_owned))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "ko".into());
            let Some(pcm16) = base64_decode(&audio_b64) else {
                return write_json_response(
                    &mut stream,
                    "400 Bad Request",
                    "{\"ok\":false,\"error\":\"invalid_audio_base64\"}",
                );
            };
            if pcm16.len() < 640 {
                return write_json_response(&mut stream, "200 OK", "{\"ok\":true,\"text\":\"\",\"ms\":0}");
            }
            match transcribe_pcm16_via_openai_http(&gw.asr_url, &pcm16, &lang) {
                Ok((text, ms)) => write_json_response(
                    &mut stream,
                    "200 OK",
                    &format!(
                        "{{\"ok\":true,\"text\":\"{}\",\"ms\":{ms}}}",
                        json_escape(&text)
                    ),
                ),
                Err(e) => write_json_response(
                    &mut stream,
                    "503 Service Unavailable",
                    &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
                ),
            }
        }
        ("POST", "/api/vision/step") => {
            let body_s = String::from_utf8_lossy(&req.body);
            let parsed = parse_json(&body_s);
            let system_prompt = parsed
                .as_ref()
                .and_then(|v| v.get_str("system_prompt").map(str::to_owned))
                .unwrap_or_default();
            let user_prompt = parsed
                .as_ref()
                .and_then(|v| v.get_str("user_prompt").map(str::to_owned))
                .unwrap_or_default();
            let image_b64 = parsed
                .as_ref()
                .and_then(|v| v.get_str("image_base64").map(str::to_owned))
                .unwrap_or_default();
            let model_profile = parsed
                .as_ref()
                .and_then(|v| v.get_str("model_profile").map(str::to_owned));
            let mut history: Vec<ChatTurn> = Vec::new();
            if let Some(arr) = parsed
                .as_ref()
                .and_then(|v| v.get("history"))
                .and_then(JsonVal::as_arr)
            {
                for item in arr.iter().take(16) {
                    let role = item.get_str("role").unwrap_or("user").to_owned();
                    let content = item.get_str("content").unwrap_or("").to_owned();
                    if !content.trim().is_empty() {
                        history.push(ChatTurn { role, content });
                    }
                }
            }

            match gw.ai.plan_chat_step_with_history(
                &system_prompt,
                &history,
                &user_prompt,
                &image_b64,
                model_profile.as_deref(),
            ) {
                Ok((content, used_model, llm_ms)) => write_json_response(
                    &mut stream,
                    "200 OK",
                    &format!(
                        "{{\"ok\":true,\"model\":\"{}\",\"llm_ms\":{llm_ms},\"content\":\"{}\"}}",
                        json_escape(&used_model),
                        json_escape(&content)
                    ),
                ),
                Err(e) => write_json_response(
                    &mut stream,
                    "500 Internal Server Error",
                    &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
                ),
            }
        }
        ("POST", "/api/ai/run") => {
            let body_s = String::from_utf8_lossy(&req.body);
            let parsed = parse_json(&body_s);
            let prompt = parsed
                .as_ref()
                .and_then(|v| v.get_str("prompt").map(str::to_owned))
                .unwrap_or_default();
            let engine = parsed
                .as_ref()
                .and_then(|v| v.get_str("engine").map(str::to_owned))
                .unwrap_or_else(|| "native".into());
            let dry_run = parsed
                .as_ref()
                .and_then(|v| v.get_bool("dry_run"))
                .unwrap_or(true);

            let viewer_opt = if engine.eq_ignore_ascii_case("native") {
                match gw.ensure_connected(None) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        return write_json_response(
                            &mut stream,
                            "503 Service Unavailable",
                            &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
                        );
                    }
                }
            } else {
                gw.active_viewer_state()
            };

            match gw
                .ai
                .run_task(&prompt, &engine, dry_run, viewer_opt, gw.transcoder.clone())
            {
                Ok(msg) => write_json_response(
                    &mut stream,
                    "200 OK",
                    &format!(
                        "{{\"ok\":true,\"engine\":\"{}\",\"dry_run\":{dry_run},\"message\":\"{}\"}}",
                        json_escape(&engine),
                        json_escape(&msg)
                    ),
                ),
                Err(e) => {
                    gw.broadcast_text(&format!(
                        "{{\"type\":\"ai_error\",\"error\":\"{}\"}}",
                        json_escape(&e)
                    ));
                    write_json_response(
                        &mut stream,
                        "500 Internal Server Error",
                        &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
                    )
                }
            }
        }
        ("POST", "/api/stop") => {
            let v = gw.active_viewer_state();
            gw.ai.trigger_stop(v.as_deref());
            write_json_response(&mut stream, "200 OK", "{\"ok\":true,\"stopped\":true}")
        }
        _ => write_json_response(
            &mut stream,
            "404 Not Found",
            "{\"ok\":false,\"error\":\"not_found\"}",
        ),
    }
}

fn handle_ws_upgrade(
    mut stream: TcpStream,
    req: &HttpRequest,
    gw: Arc<GatewayState>,
) -> io::Result<()> {
    let Some(ws_key) = req.header("sec-websocket-key") else {
        return write_json_response(
            &mut stream,
            "400 Bad Request",
            "{\"ok\":false,\"error\":\"missing_ws_key\"}",
        );
    };
    let accept = ws_accept_key(ws_key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()?;

    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let write_stream = Arc::new(Mutex::new(stream.try_clone()?));
    let client_id = gw.next_client_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let video_mode = Arc::new(AtomicU8::new(0));
    let alive = Arc::new(AtomicBool::new(true));

    gw.clients.lock().unwrap().push(WsClient {
        id: client_id,
        stream: write_stream.clone(),
        video_mode: video_mode.clone(),
        alive: alive.clone(),
    });

    if let Ok(st) = gw.ensure_connected(None) {
        st.request_idr();
    }

    while alive.load(Ordering::Acquire) {
        let frame = match read_ws_frame(&mut stream) {
            Ok(Some(f)) => f,
            Ok(None) | Err(_) => break,
        };
        gw.touch_activity();
        match frame {
            WsFrame::Close => break,
            WsFrame::Ping(data) => {
                if let Ok(mut s) = write_stream.lock() {
                    let _ = write_ws_pong(&mut s, &data);
                }
            }
            WsFrame::Text(txt) => {
                handle_ws_command(&txt, &gw, &video_mode);
            }
            _ => {}
        }
    }

    alive.store(false, Ordering::Release);
    gw.clients.lock().unwrap().retain(|c| c.id != client_id);
    Ok(())
}

fn handle_ws_command(raw: &str, gw: &Arc<GatewayState>, video_mode: &AtomicU8) {
    let Some(v) = parse_json(raw) else {
        return;
    };
    let kind = v.get_str("type").unwrap_or("");
    match kind {
        "video_mode" => {
            let mode = v.get_str("mode").unwrap_or("auto");
            let flag = if mode == "jpeg" { 1 } else { 0 };
            video_mode.store(flag, Ordering::Release);
            if let Some(st) = gw.active_viewer_state() {
                st.request_idr();
            }
        }
        "stop" => {
            let st = gw.active_viewer_state();
            gw.ai.trigger_stop(st.as_deref());
        }
        "mouse" => {
            let Some(st) = gw.active_viewer_state() else {
                return;
            };
            let action = v.get_str("action").unwrap_or("click");
            let x = norm_f64_to_u16(v.get_f64("x").unwrap_or(0.5));
            let y = norm_f64_to_u16(v.get_f64("y").unwrap_or(0.5));
            match action {
                "move" => st.send_mouse(x, y, 0, 0, 0),
                "click" => {
                    st.send_mouse(x, y, 0, 0, 0);
                    thread::sleep(Duration::from_millis(12));
                    st.send_mouse(x, y, 1, 0, 0);
                    thread::sleep(Duration::from_millis(20));
                    st.send_mouse(x, y, 0, 0, 0);
                }
                "double_click" => {
                    for i in 0..2 {
                        st.send_mouse(x, y, 1, 0, 0);
                        thread::sleep(Duration::from_millis(20));
                        st.send_mouse(x, y, 0, 0, 0);
                        if i == 0 {
                            thread::sleep(Duration::from_millis(45));
                        }
                    }
                }
                "right_click" => {
                    st.send_mouse(x, y, 0, 0, 0);
                    thread::sleep(Duration::from_millis(12));
                    st.send_mouse(x, y, 2, 0, 0);
                    thread::sleep(Duration::from_millis(20));
                    st.send_mouse(x, y, 0, 0, 0);
                }
                _ => {}
            }
        }
        "scroll" => {
            if let Some(st) = gw.active_viewer_state() {
                let delta = v.get_f64("delta").unwrap_or(-240.0).round().clamp(-1200.0, 1200.0) as i16;
                st.send_mouse(32767, 32767, 0, delta, 0);
            }
        }
        "key" => {
            if let Some(st) = gw.active_viewer_state() {
                if let Some(key) = v.get_str("key") {
                    if let Some(events) = key_name_to_events(key) {
                        for ev in events {
                            st.send_key(ev);
                            thread::sleep(Duration::from_millis(8));
                        }
                    }
                }
            }
        }
        "text" => {
            if let Some(st) = gw.active_viewer_state() {
                if let Some(text) = v.get_str("text") {
                    for ev in unicode_text_to_events(text) {
                        st.send_key(ev);
                        thread::sleep(Duration::from_millis(4));
                    }
                }
            }
        }
        _ => {}
    }
}

fn detect_tailscale_owner_login() -> Option<String> {
    let mut cmd = std::process::Command::new("tailscale");
    cmd.args(["status", "--json"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let raw_s = String::from_utf8_lossy(&out.stdout);
    let clean = raw_s.trim_start_matches('\u{feff}');
    let v = parse_json(clean)?;
    let self_uid = v
        .get("Self")
        .and_then(|s| s.get_f64("UserID"))
        .map(|id| format!("{}", id as u64))?;
    v.get("User")
        .and_then(|u| u.get(&self_uid))
        .and_then(|entry| entry.get_str("LoginName"))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let port = arg_val(&args, "--port")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(48765);
    let default_host = arg_val(&args, "--host").unwrap_or_else(|| "local".into());
    let pin_file = arg_val(&args, "--pin-file")
        .map(PathBuf::from)
        .unwrap_or_else(default_pin_file);
    let llm_url = arg_val(&args, "--llm-url")
        .or_else(|| env::var("CM_LLM_FAST_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:8080/v1/chat/completions".into());
    let llm_model = arg_val(&args, "--llm-model")
        .or_else(|| env::var("CM_LLM_FAST_MODEL").ok())
        .unwrap_or_else(|| "local-fast".into());
    let llm_smart_url = arg_val(&args, "--llm-smart-url")
        .or_else(|| env::var("CM_LLM_SMART_URL").ok())
        .filter(|s| !s.trim().is_empty() && s.trim() != "none");
    let llm_smart_model = arg_val(&args, "--llm-smart-model")
        .or_else(|| env::var("CM_LLM_SMART_MODEL").ok())
        .or_else(|| Some("local-smart".into()))
        .filter(|s| !s.trim().is_empty() && s.trim() != "none");
    let llm_fallback_url = arg_val(&args, "--llm-fallback-url")
        .or_else(|| env::var("CM_LLM_ACCURATE_URL").ok())
        .filter(|s| !s.trim().is_empty() && s.trim() != "none");
    let llm_fallback_model = arg_val(&args, "--llm-fallback-model")
        .or_else(|| env::var("CM_LLM_ACCURATE_MODEL").ok())
        .or_else(|| Some("local-accurate".into()))
        .filter(|s| !s.trim().is_empty() && s.trim() != "none");
    let llm_reasoning_effort = arg_val(&args, "--llm-reasoning-effort")
        .unwrap_or_else(|| "none".into());
    let llm_reasoning_budget = if llm_reasoning_effort == "none" {
        arg_val(&args, "--llm-reasoning-budget")
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&b| b > 0)
    } else {
        arg_val(&args, "--llm-reasoning-budget")
            .and_then(|s| s.parse::<u32>().ok())
            .or(Some(256))
            .filter(|&b| b > 0)
    };
    let llm_key_file = arg_val(&args, "--llm-key-file")
        .or_else(|| env::var("CM_LLM_API_KEY_FILE").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            default_pin_file()
                .parent()
                .map(|d| d.join("llm-api-key.txt"))
                .unwrap_or_else(|| PathBuf::from("llm-api-key.txt"))
        });
    let deskdive_bin = arg_val(&args, "--deskdive-bin")
        .or_else(|| env::var("CM_DESKDIVE_BIN").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("deskdive"));
    let deskdive_dry_config = arg_val(&args, "--deskdive-dry-config")
        .or_else(|| env::var("CM_DESKDIVE_DRY_CONFIG").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("deskdive.toml"));
    let deskdive_live_config = arg_val(&args, "--deskdive-live-config")
        .or_else(|| env::var("CM_DESKDIVE_LIVE_CONFIG").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("deskdive-live.toml"));
    let ffmpeg_bin = arg_val(&args, "--ffmpeg-bin")
        .or_else(|| env::var("CM_FFMPEG_BIN").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("ffmpeg"));
    let asr_url = arg_val(&args, "--asr-url")
        .or_else(|| env::var("CM_ASR_URL").ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:17496/v1/audio/transcriptions".into());

    let mut app_cfg = AppConfig::load(None);
    // Ensure a sane default target list if config has no targets.
    if app_cfg.targets.is_empty() {
        app_cfg.targets.push(HostTarget {
            id: "local".into(),
            name: "Local Desktop".into(),
            os: std::env::consts::OS.into(),
            ip: Ipv4Addr::LOCALHOST,
            lan_ip: None,
            port: 48760,
            codec: CodecChoice::H264,
            fps: 30,
            bitrate_mbps: 8,
            match_viewer_resolution: false,
            auth_psk: String::new(),
        });
    }

    let require_pin_always = args.iter().any(|a| a == "--require-pin");
    let mut auth = AuthStore::load_or_create(&pin_file)?;
    let ts_auto_auth = if require_pin_always {
        false
    } else if let Some(owner) = arg_val(&args, "--trust-tailscale-user").or_else(detect_tailscale_owner_login) {
        auth.set_trusted_tailscale_login(Some(owner));
        true
    } else {
        false
    };
    let transcoder = Arc::new(JpegTranscoder::new(ffmpeg_bin));
    let ai_cfg = AiEngineConfig {
        llm_url,
        llm_model: llm_model.clone(),
        llm_smart_url,
        llm_smart_model: llm_smart_model.clone(),
        llm_fallback_url,
        llm_fallback_model: llm_fallback_model.clone(),
        llm_reasoning_effort: llm_reasoning_effort.clone(),
        llm_reasoning_budget,
        llm_key_file,
        deskdive_bin,
        deskdive_dry_config,
        deskdive_live_config,
        ffmpeg_bin: PathBuf::new(),
    };

    // Placeholder broadcast replaced immediately once `gw` Arc is constructed via Weak.
    let weak_holder: Arc<Mutex<Option<std::sync::Weak<GatewayState>>>> =
        Arc::new(Mutex::new(None));
    let wh_ai = weak_holder.clone();
    let broadcast: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |msg: &str| {
        if let Some(weak) = wh_ai.lock().unwrap().as_ref() {
            if let Some(g) = weak.upgrade() {
                g.broadcast_text(msg);
            }
        }
    });
    let ai = Arc::new(AiController::new(ai_cfg, broadcast));

    let gw = Arc::new(GatewayState {
        app_cfg,
        auth,
        clients: Mutex::new(Vec::new()),
        next_client_id: AtomicU64::new(0),
        active_host_id: Mutex::new(default_host),
        active_host: Mutex::new(None),
        transcoder: transcoder.clone(),
        ai,
        asr_url,
        last_activity: Mutex::new(Instant::now()),
        idle_disconnect: Duration::from_secs(180),
    });
    *weak_holder.lock().unwrap() = Some(Arc::downgrade(&gw));

    let wh_jpg = Arc::downgrade(&gw);
    transcoder.set_jpeg_callback(move |jpg: &[u8]| {
        if let Some(g) = wh_jpg.upgrade() {
            let mut pkt = Vec::with_capacity(1 + jpg.len());
            pkt.push(2); // kind=2 JPEG fallback
            pkt.extend_from_slice(jpg);
            g.broadcast_binary_for_mode(1, &pkt);
        }
    });

    // Background telemetry + idle disconnect ticker (never locks host!).
    let gw_tick = gw.clone();
    thread::Builder::new()
        .name("cm-mob-tick".into())
        .spawn(move || loop {
            thread::sleep(Duration::from_secs(1));
            let has_ws = !gw_tick.clients.lock().unwrap().is_empty();
            if has_ws {
                gw_tick.touch_activity();
                let st = gw_tick.status_json();
                let telem = format!("{{\"type\":\"telemetry\",{}", &st[1..]);
                gw_tick.broadcast_text(&telem);
            } else {
                let idle = gw_tick.last_activity.lock().unwrap().elapsed();
                if idle >= gw_tick.idle_disconnect && !gw_tick.ai.is_running() {
                    gw_tick.disconnect_host();
                }
            }
        })?;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    eprintln!(
        "[mirror-mobile] Listening on http://127.0.0.1:{port} (smart: {:?} | fast: {llm_model} [effort={llm_reasoning_effort}, budget={:?}] | accurate: {:?}; tailscale_zero_pin={ts_auto_auth}; PIN at {}; never printed)",
        llm_smart_model.as_deref().unwrap_or("none"),
        llm_reasoning_budget,
        llm_fallback_model.as_deref().unwrap_or("none"),
        gw.auth.pin_file.display()
    );

    for conn in listener.incoming() {
        let Ok(stream) = conn else {
            continue;
        };
        if !stream.peer_addr().map(|a| a.ip().is_loopback()).unwrap_or(false) {
            continue;
        }
        let g = gw.clone();
        thread::spawn(move || {
            let _ = handle_http(stream, g);
        });
    }
    Ok(())
}
