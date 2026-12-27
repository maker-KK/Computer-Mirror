//! Shared desktop AI automation core for Computer Mirror Desktop AI (`mirror-ai`)
//! and the embedded `mirror-viewer` Live Viewer Bridge (Windows ARM64/x64 & macOS).
//!
//! Capabilities (zero extra Cargo dependencies):
//! - `ViewerAiBridge` + `ViewerBridgeClient`: loopback IPC (`127.0.0.1:48771` + random token)
//!   allowing `mirror-ai` (or macOS SwiftUI `Computer Mirror AI.app`) to see the live remote
//!   viewport of a running `mirror-viewer` and inject actions through its own UDP control socket
//!   without ever stealing the viewer session.
//! - Native Windows local screen capture (`BitBlt`) + built-in `gdiplus.dll` JPEG encoding
//!   (works on Windows ARM64 and x64 with zero external `ffmpeg` dependency).
//! - Native Windows local input injection (`SendInput`: absolute mouse, Unicode Korean/English,
//!   chords, scroll, state-tracked emergency release).
//! - Native Windows HTTPS client (`winhttp.dll`) for remote private-VPN Gateway `/api/vision/step`
//!   (zero-PIN owner auto-auth + optional 6-digit PIN + `smart`/`fast`/`accurate` profile switching).

use crate::mobile_ai::{
    build_chat_body_ex, parse_ai_action, post_local_openai_chat, ChatTurn,
    ParsedAiAction, CM_STEP_JSON_SCHEMA,
};
use crate::mobile_ws::{
    base64_encode, json_escape, parse_json, read_http_request, read_ws_frame, write_http_response,
    write_json_response, JsonVal, WsFrame,
};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const VIEWER_BRIDGE_DEFAULT_PORT: u16 = 48771;
pub const DESKTOP_AI_DEFAULT_PORT: u16 = 48770;

/// Returns Skydive-grade OS-aware, UIA-first, Multi-Turn Computer-Use system prompt.
pub fn desktop_system_prompt(
    target_os: &str,
    hud_hint: Option<&str>,
    open_windows: &[String],
    uia_summary: Option<&str>,
    has_screenshot: bool,
) -> String {
    let os_lower = target_os.to_ascii_lowercase();
    let os_hint = if os_lower.contains("mac") || os_lower.contains("darwin") {
        "\
대상 OS는 macOS입니다. 원격 제어 프로토콜에서 \"ctrl\" 키가 macOS Command(⌘)로 자동 매핑됩니다.
픽셀 클릭보다 단축키를 우선 사용하세요:
- 앱 실행: {\"action\":\"key\",\"key\":\"ctrl+space\"} (Spotlight) -> 다음 스텝에서 {\"action\":\"type\",\"text\":\"Chrome\\n\"}
- 브라우저 주소창: \"ctrl+l\", 새 탭: \"ctrl+t\", 탭 닫기: \"ctrl+w\", 창 전환: \"ctrl+tab\", 복사/붙여넣기: \"ctrl+c\"/\"ctrl+v\""
    } else if os_lower.contains("linux") || os_lower.contains("ubuntu") {
        "\
대상 OS는 Ubuntu Linux입니다. 픽셀 클릭보다 단축키를 우선 사용하세요:
- 브라우저 주소창: \"ctrl+l\", 새 탭: \"ctrl+t\", 탭 닫기: \"ctrl+w\", 창 전환: \"alt+tab\""
    } else {
        "\
대상 OS는 Windows입니다. Skydive 원칙에 따라 가장 빠르고 정확한 도구를 우선 선택하세요:
1. 아래 [활성 창 UI 요소]에 원하는 버튼·링크·입력창이 있으면 좌표 추측 대신 반드시 click_element(element_id)를 사용하세요!
2. 요청한 앱·게임·창이 [열려 있는 창 목록]에 이미 있으면 focus_window로 즉시 전환하세요!
3. 파일 찾기·열기 요청은 탐색기를 클릭하지 말고 search_files -> open_path로 0.1초 만에 처리하세요!
4. 클립보드 확인·복사는 clipboard_read / clipboard_write를 사용하세요!
5. 웹페이지 열기는 open_url, 앱 실행은 open_app(시작 메뉴 자동 검색 지원)을 사용하세요!"
    };

    let win_block = if open_windows.is_empty() {
        String::new()
    } else {
        let mut s = String::from("\n[열려 있는 창 목록]");
        for w in open_windows.iter().take(12) {
            s.push_str("\n- ");
            s.push_str(w);
        }
        s
    };

    let uia_block = match uia_summary {
        Some(u) if !u.trim().is_empty() => format!("\n{u}"),
        _ => String::new(),
    };

    let vision_note = if has_screenshot {
        "\n[화면 상태] 최신 실시간 스크린샷이 첨부되어 있습니다."
    } else {
        "\n[화면 상태] 빠른 UIA 텍스트 모드입니다(스크린샷 미첨부). 게임·그림·캔버스·시각 확인이나 UI 요소 목록에 없는 버튼을 눌러야 하면 즉시 {\"action\":\"see_screen\",\"thought\":\"화면을 확인하겠습니다\"}를 반환해 실시간 화면을 요청하세요."
    };

    let hud_line = match hud_hint {
        Some(h) if !h.trim().is_empty() => format!("\n주의: {h}"),
        _ => String::new(),
    };

    format!(
        "\
당신은 사용자의 PC를 음성·대화 맥락까지 완벽히 이해해 빠르고 정확하게 조작하는 Computer Mirror Skydive AI 에이전트입니다.
반드시 JSON 객체 하나만 출력하세요 (마크다운 코드펜스나 부가 설명 금지).
{os_hint}{win_block}{uia_block}{vision_note}{hud_line}
허용 action:
- \"click_element\": {{\"action\":\"click_element\",\"element_id\":3,\"double\":false,\"thought\":\"...\"}} (UI 요소 목록의 [#번호] 정확 클릭 — 최우선!)
- \"inspect_ui\": {{\"action\":\"inspect_ui\",\"title\":\"창 제목 일부(선택)\",\"thought\":\"...\"}} (특정 창이나 현재 창의 UI 요소 트리 새로 읽기)
- \"focus_window\": {{\"action\":\"focus_window\",\"title\":\"창 제목 일부\",\"thought\":\"...\"}} (이미 열린 창으로 즉시 전환)
- \"search_files\": {{\"action\":\"search_files\",\"query\":\"검색어(비우면 최근 파일)\",\"folder\":\"downloads|desktop|documents|onedrive|all\",\"thought\":\"...\"}} (파일 초고속 검색)
- \"open_path\": {{\"action\":\"open_path\",\"path\":\"C:\\\\Users\\\\...\",\"thought\":\"...\"}} (찾은 파일·폴더 바로 열기)
- \"open_url\": {{\"action\":\"open_url\",\"url\":\"https://...\",\"thought\":\"...\"}} (웹페이지 바로 열기)
- \"open_app\": {{\"action\":\"open_app\",\"app\":\"chrome|msedge|notepad|calc|explorer|카카오톡|엑셀 등\",\"thought\":\"...\"}} (앱 실행 · 시작 메뉴 자동 탐색)
- \"clipboard_read\": {{\"action\":\"clipboard_read\",\"thought\":\"...\"}} (클립보드 텍스트 읽기)
- \"clipboard_write\": {{\"action\":\"clipboard_write\",\"text\":\"복사할 내용\",\"thought\":\"...\"}} (클립보드에 복사)
- \"see_screen\": {{\"action\":\"see_screen\",\"thought\":\"화면을 직접 확인하겠습니다\"}} (스크린샷이 필요할 때 즉시 촬영 요청)
- \"click\" / \"double_click\" / \"right_click\": {{\"action\":\"click\",\"x\":500,\"y\":500,\"thought\":\"...\"}}
- \"drag\": {{\"action\":\"drag\",\"x\":200,\"y\":300,\"x2\":700,\"y2\":300,\"duration_ms\":350,\"thought\":\"...\"}} (부드러운 드래그)
- \"key_hold\" / \"mouse_hold\" / \"mouse_move_relative\": {{\"action\":\"key_hold\",\"key\":\"w\",\"duration_ms\":600,\"thought\":\"...\"}} / {{\"action\":\"mouse_move_relative\",\"dx\":300,\"dy\":0,\"duration_ms\":150,\"thought\":\"...\"}} (게임·카메라 조작, 포커스 이탈 시 자동 해제)
- \"actions\" 배치: 연속 홀드·이동·드래그가 필요하면 {{\"actions\":[{{\"act\":\"key_down\",\"key\":\"w\"}},{{\"act\":\"wait\",\"ms\":500}},{{\"act\":\"key_up\",\"key\":\"w\"}}]}} 로 한 번에 실행(총 16초 이하).
- \"callout\" / \"annotate\": {{\"action\":\"callout\",\"x\":500,\"y\":400,\"label\":\"핵심 버튼\",\"message\":\"실제 화면 내용을 근거로 60~140자 한국어 핵심 설명\",\"thought\":\"...\"}} (화면 옆 스텔스 설명 카드)
- \"type\": {{\"action\":\"type\",\"text\":\"입력할 텍스트(엔터 포함 시 \\n)\",\"thought\":\"...\"}}
- \"key\": {{\"action\":\"key\",\"key\":\"left|right|up|down|space|enter|esc|ctrl+l|ctrl+t|win+r\",\"thought\":\"...\"}}
- \"key_sequence\": {{\"action\":\"key_sequence\",\"keys\":[\"left\",\"left\",\"up\",\"space\"],\"thought\":\"...\"}} (게임 조작·연속 키)
- \"scroll\": {{\"action\":\"scroll\",\"x\":500,\"y\":500,\"delta\":-360,\"thought\":\"...\"}}
- \"wait\": {{\"action\":\"wait\",\"duration_ms\":400,\"thought\":\"...\"}}
- \"done\": {{\"action\":\"done\",\"message\":\"사용자에게 소리 내어 읽어줄 자연스러운 한국어 1~2문장 보고\"}}
다단계 상태 장부(선택): 2단계 이상 작업이면 \"plan\"(목표 2~4개), \"completed\"(완료 항목), \"next_step\"(남은 단계)을 함께 유지하고 모든 단계가 화면상 끝났을 때만 \"done\"을 반환하세요.
설명 요청 규칙: \"이거 뭐야/설명해/요약해\" 질문에는 \"설명했습니다\" 같은 빈 말 대신 실제 화면의 텍스트·아이콘·기능을 근거로 callout 또는 done.message에 60~160자 한국어 알맹이 설명을 쓰세요.
좌표 규칙: click 등의 x, y는 왼쪽 위 (0, 0) ~ 오른쪽 아래 (1000, 1000) 정규화 정수 좌표(또는 0.0~1.0)를 사용하세요.
대화 규칙:
- 이전 대화 맥락(\"그거 열어줘\", \"첫 번째 파일 이름\", \"옆에 거\")을 이어서 이해하세요.
- 목표가 끝났거나 단순 질문·설명이라면 즉시 \"done\"으로 답하고 \"message\"를 비워 두지 마세요."
    )
}

pub fn config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("ComputerMirror");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("ComputerMirror");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".config").join("computer-mirror");
    }
    PathBuf::from(".")
}

pub fn viewer_bridge_info_path() -> PathBuf {
    config_dir().join("viewer-bridge.json")
}

fn random_hex_token(byte_len: usize) -> String {
    let mut buf = vec![0u8; byte_len];
    let _ = getrandom::fill(&mut buf);
    let mut s = String::with_capacity(byte_len * 2);
    for b in buf {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ============================================================================
// Live Viewer AI Bridge (runs inside `mirror-viewer`, zero session stealing)
// ============================================================================

pub trait ViewerBridgeHandler: Send + Sync + 'static {
    fn info_json(&self) -> String;
    fn capture_snapshot_jpeg(&self) -> Result<Vec<u8>, String>;
    fn execute_action(&self, act: &ParsedAiAction) -> Result<String, String>;
    fn release_all(&self);
    fn set_overlay_banner(&self, text: &str);
}

pub struct ViewerAiBridge {
    alive: Arc<AtomicBool>,
    port: u16,
    pid: u32,
    join: Option<thread::JoinHandle<()>>,
}

impl ViewerAiBridge {
    pub fn start(handler: Arc<dyn ViewerBridgeHandler>) -> Option<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, VIEWER_BRIDGE_DEFAULT_PORT))
            .or_else(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
            .ok()?;
        let port = listener.local_addr().ok()?.port();
        let _ = listener.set_nonblocking(true);

        let token = random_hex_token(24);
        let pid = std::process::id();

        let info_path = viewer_bridge_info_path();
        if let Some(parent) = info_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let meta = format!(
            "{{\"port\":{port},\"token\":\"{token}\",\"pid\":{pid}}}\n"
        );
        let _ = fs::write(&info_path, meta.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&info_path, fs::Permissions::from_mode(0o600));
        }

        let alive = Arc::new(AtomicBool::new(true));
        let alive_bg = alive.clone();
        let tok_bg = Arc::new(token);

        let join = thread::Builder::new()
            .name("cm-viewer-ai-bridge".into())
            .spawn(move || {
                while alive_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, addr)) => {
                            if !addr.ip().is_loopback() {
                                continue;
                            }
                            let h = handler.clone();
                            let tok = tok_bg.clone();
                            thread::spawn(move || {
                                let _ = handle_bridge_conn(stream, h, &tok);
                            });
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(35));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })
            .ok()?;

        Some(Self {
            alive,
            port,
            pid,
            join: Some(join),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for ViewerAiBridge {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        let info_path = viewer_bridge_info_path();
        if let Ok(raw) = fs::read_to_string(&info_path) {
            if parse_json(&raw)
                .and_then(|v| v.get_f64("pid"))
                .map(|p| p as u32 == self.pid)
                .unwrap_or(false)
            {
                let _ = fs::remove_file(&info_path);
            }
        }
    }
}

fn handle_bridge_conn(
    mut stream: TcpStream,
    handler: Arc<dyn ViewerBridgeHandler>,
    expected_token: &str,
) -> io::Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Some(req) = read_http_request(&mut stream)? else {
        return Ok(());
    };
    let supplied = req.header("x-bridge-token").unwrap_or("");
    if !ct_eq(supplied.trim(), expected_token) {
        return write_json_response(
            &mut stream,
            "401 Unauthorized",
            "{\"ok\":false,\"error\":\"unauthorized\"}",
        );
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/info") => write_json_response(&mut stream, "200 OK", &handler.info_json()),
        ("GET", "/snapshot.jpg") => match handler.capture_snapshot_jpeg() {
            Ok(jpg) if !jpg.is_empty() => {
                write_http_response(&mut stream, "200 OK", "image/jpeg", "", &jpg)
            }
            Ok(_) => write_json_response(
                &mut stream,
                "503 Service Unavailable",
                "{\"ok\":false,\"error\":\"empty_snapshot\"}",
            ),
            Err(e) => write_json_response(
                &mut stream,
                "503 Service Unavailable",
                &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
            ),
        },
        ("POST", "/action") => {
            let body = String::from_utf8_lossy(&req.body);
            let Some(act) = parse_ai_action(&body) else {
                return write_json_response(
                    &mut stream,
                    "400 Bad Request",
                    "{\"ok\":false,\"error\":\"invalid_action_json\"}",
                );
            };
            match handler.execute_action(&act) {
                Ok(summary) => write_json_response(
                    &mut stream,
                    "200 OK",
                    &format!("{{\"ok\":true,\"summary\":\"{}\"}}", json_escape(&summary)),
                ),
                Err(e) => write_json_response(
                    &mut stream,
                    "500 Internal Server Error",
                    &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
                ),
            }
        }
        ("POST", "/release") => {
            handler.release_all();
            write_json_response(&mut stream, "200 OK", "{\"ok\":true}")
        }
        ("POST", "/overlay") => {
            let body = String::from_utf8_lossy(&req.body);
            let text = parse_json(&body)
                .and_then(|v| v.get_str("text").map(str::to_owned))
                .unwrap_or_default();
            handler.set_overlay_banner(&text);
            write_json_response(&mut stream, "200 OK", "{\"ok\":true}")
        }
        _ => write_json_response(
            &mut stream,
            "404 Not Found",
            "{\"ok\":false,\"error\":\"not_found\"}",
        ),
    }
}

#[derive(Debug, Clone)]
pub struct ViewerBridgeClient {
    pub port: u16,
    pub token: String,
    pub host_name: String,
    pub host_os: String,
    pub connected: bool,
}

impl ViewerBridgeClient {
    pub fn discover() -> Option<Self> {
        let raw = fs::read_to_string(viewer_bridge_info_path()).ok()?;
        let v = parse_json(&raw)?;
        let port = v.get_f64("port")? as u16;
        let token = v.get_str("token")?.to_owned();
        if port == 0 || token.is_empty() {
            return None;
        }
        let body = loopback_http_request(port, "GET", "/info", &token, None, 400).ok()?;
        let info = parse_json(&String::from_utf8_lossy(&body))?;
        Some(Self {
            port,
            token,
            host_name: info
                .get_str("host_name")
                .unwrap_or("Remote Viewer")
                .to_owned(),
            host_os: info.get_str("host_os").unwrap_or("Windows").to_owned(),
            connected: info.get_bool("connected").unwrap_or(true),
        })
    }

    pub fn snapshot_jpeg(&self) -> Result<Vec<u8>, String> {
        loopback_http_request(self.port, "GET", "/snapshot.jpg", &self.token, None, 4000)
            .map_err(|e| format!("뷰어 화면 스냅샷 오류: {e}"))
    }

    pub fn execute_action(&self, act: &ParsedAiAction) -> Result<String, String> {
        let payload = format!(
            "{{\"action\":\"{}\",\"x\":{:.5},\"y\":{:.5},\"text\":\"{}\",\"key\":\"{}\",\"delta\":{},\"thought\":\"{}\",\"message\":\"{}\"}}",
            json_escape(&act.action),
            act.x,
            act.y,
            json_escape(&act.text),
            json_escape(&act.key),
            act.delta,
            json_escape(&act.thought),
            json_escape(&act.message),
        );
        let resp = loopback_http_request(
            self.port,
            "POST",
            "/action",
            &self.token,
            Some(payload.as_bytes()),
            3000,
        )
        .map_err(|e| format!("뷰어 입력 실행 오류: {e}"))?;
        let s = String::from_utf8_lossy(&resp);
        Ok(parse_json(&s)
            .and_then(|v| v.get_str("summary").map(str::to_owned))
            .unwrap_or_else(|| act.action.clone()))
    }

    pub fn release_all(&self) {
        let _ = loopback_http_request(self.port, "POST", "/release", &self.token, Some(b"{}"), 800);
    }

    pub fn set_overlay(&self, text: &str) {
        let payload = format!("{{\"text\":\"{}\"}}", json_escape(text));
        let _ = loopback_http_request(
            self.port,
            "POST",
            "/overlay",
            &self.token,
            Some(payload.as_bytes()),
            600,
        );
    }
}

fn loopback_http_request(
    port: u16,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&[u8]>,
    timeout_ms: u64,
) -> io::Result<Vec<u8>> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms.min(1000)))?;
    let dur = Duration::from_millis(timeout_ms);
    let _ = stream.set_read_timeout(Some(dur));
    let _ = stream.set_write_timeout(Some(dur));

    let body_bytes = body.unwrap_or(&[]);
    let content_hdr = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         X-Bridge-Token: {token}\r\n\
         {content_hdr}\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body_bytes.len()
    );
    stream.write_all(head.as_bytes())?;
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes)?;
    }
    stream.flush()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed bridge response"))?;
    let head_s = String::from_utf8_lossy(&raw[..sep]);
    let status = head_s.lines().next().unwrap_or("");
    if !status.contains(" 200 ") && !status.ends_with(" 200") {
        let msg = String::from_utf8_lossy(&raw[sep + 4..]);
        return Err(io::Error::other(format!("{status}: {msg}")));
    }
    Ok(raw[sep + 4..].to_vec())
}

// ============================================================================
// Launch / Focus Companion Desktop AI App from `mirror-viewer`
// ============================================================================

pub fn launch_or_focus_desktop_ai(attach_viewer: bool) {
    // 1. If already running on default loopback port, ping `/api/focus` so it switches to viewer mode.
    let path = if attach_viewer {
        "/api/focus?attach=1"
    } else {
        "/api/focus"
    };
    if let Ok(mut stream) = TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, DESKTOP_AI_DEFAULT_PORT)),
        Duration::from_millis(250),
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{DESKTOP_AI_DEFAULT_PORT}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        if stream.write_all(req.as_bytes()).is_ok() {
            let mut buf = [0u8; 64];
            if stream.read(&mut buf).unwrap_or(0) > 0 {
                return;
            }
        }
    }

    // 2. Otherwise spawn the companion executable / app bundle.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let candidates = [
            exe_dir.join("ComputerMirrorAI.exe"),
            exe_dir.join("mirror-ai.exe"),
        ];
        for cand in candidates {
            if cand.exists() {
                let mut cmd = std::process::Command::new(&cand);
                if attach_viewer {
                    cmd.arg("--attach-viewer");
                }
                cmd.creation_flags(CREATE_NO_WINDOW);
                let _ = cmd.spawn();
                return;
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_default();
        let app_candidates = [
            PathBuf::from(&home).join("Applications/Computer Mirror AI.app"),
            PathBuf::from("/Applications/Computer Mirror AI.app"),
        ];
        for app in app_candidates {
            if app.exists() {
                let mut cmd = std::process::Command::new("open");
                cmd.arg(&app);
                if attach_viewer {
                    cmd.args(["--args", "--attach-viewer"]);
                }
                let _ = cmd.spawn();
                return;
            }
        }
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let bin = exe_dir.join("mirror-ai");
        if bin.exists() {
            let mut cmd = std::process::Command::new(&bin);
            if attach_viewer {
                cmd.arg("--attach-viewer");
            }
            let _ = cmd.spawn();
        }
    }
}

// ============================================================================
// Smart Vision Client (Local OpenAI-Compatible LLM + Remote HTTPS Gateway)
// ============================================================================

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn extract_loopback_port(url: &str) -> Option<u16> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("https://"))?;
    let host_port = rest.split('/').next()?;
    let (host, port_str) = host_port.rsplit_once(':')?;
    if host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") {
        port_str.parse::<u16>().ok()
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct DesktopVisionConfig {
    pub local_smart_url: String,
    pub local_smart_model: String,
    pub local_fast_url: String,
    pub local_fast_model: String,
    pub local_accurate_url: String,
    pub local_accurate_model: String,
    pub local_api_key_file: PathBuf,
    pub gateway_url: String,
    pub gateway_pin: String,
    pub asr_endpoint: String,
}

impl Default for DesktopVisionConfig {
    fn default() -> Self {
        let pin = fs::read_to_string(config_dir().join("mobile-pin.txt"))
            .ok()
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let api_key_file = std::env::var("CM_LLM_API_KEY_FILE")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| config_dir().join("llm-api-key.txt"));
        Self {
            local_smart_url: env_or("CM_LLM_SMART_URL", "http://127.0.0.1:8080/v1/chat/completions"),
            local_smart_model: env_or("CM_LLM_SMART_MODEL", "local-smart"),
            local_fast_url: env_or("CM_LLM_FAST_URL", "http://127.0.0.1:8081/v1/chat/completions"),
            local_fast_model: env_or("CM_LLM_FAST_MODEL", "local-fast"),
            local_accurate_url: env_or("CM_LLM_ACCURATE_URL", "http://127.0.0.1:8082/v1/chat/completions"),
            local_accurate_model: env_or("CM_LLM_ACCURATE_MODEL", "local-accurate"),
            local_api_key_file: api_key_file,
            gateway_url: env_or("CM_GATEWAY_URL", ""),
            gateway_pin: pin,
            asr_endpoint: env_or("CM_ASR_ENDPOINT", ""),
        }
    }
}

pub struct DesktopVisionClient {
    pub cfg: Mutex<DesktopVisionConfig>,
    gateway_cookie: Mutex<Option<String>>,
    schema_unsupported_urls: Mutex<Vec<String>>,
}

impl DesktopVisionClient {
    pub fn new(cfg: DesktopVisionConfig) -> Self {
        Self {
            cfg: Mutex::new(cfg),
            gateway_cookie: Mutex::new(None),
            schema_unsupported_urls: Mutex::new(Vec::new()),
        }
    }

    pub fn local_llm_available(&self) -> bool {
        let cfg = self.cfg.lock().unwrap().clone();
        [
            cfg.local_smart_url.as_str(),
            cfg.local_fast_url.as_str(),
            cfg.local_accurate_url.as_str(),
        ]
        .iter()
        .filter_map(|u| extract_loopback_port(u))
        .any(|p| {
            TcpStream::connect_timeout(
                &SocketAddr::from((Ipv4Addr::LOCALHOST, p)),
                Duration::from_millis(100),
            )
            .is_ok()
        })
    }

    pub fn plan_step(
        &self,
        sys_prompt: &str,
        user_prompt: &str,
        jpeg_bytes: &[u8],
        profile: &str,
    ) -> Result<(String, String, u128), String> {
        self.plan_step_ex(sys_prompt, &[], user_prompt, Some(jpeg_bytes), profile)
    }

    /// Multi-turn + optional-image Skydive planner with 3-brain routing (`smart` / `fast` / `accurate`).
    pub fn plan_step_ex(
        &self,
        sys_prompt: &str,
        history: &[ChatTurn],
        user_prompt: &str,
        jpeg_bytes: Option<&[u8]>,
        profile: &str,
    ) -> Result<(String, String, u128), String> {
        self.plan_step_structured(sys_prompt, history, user_prompt, jpeg_bytes, profile, true)
    }

    /// QwenDive-grade structured planner:
    /// - Simple 1-step commands run with `effort="none"` + `enable_thinking: false`.
    /// - Sends `CM_STEP_JSON_SCHEMA` (`response_format: json_schema`) for guaranteed valid JSON.
    /// - Automatically caches & retries without `response_format` if a backend returns HTTP 400/422.
    pub fn plan_step_structured(
        &self,
        sys_prompt: &str,
        history: &[ChatTurn],
        user_prompt: &str,
        jpeg_bytes: Option<&[u8]>,
        profile: &str,
        complex_plan: bool,
    ) -> Result<(String, String, u128), String> {
        let cfg = self.cfg.lock().unwrap().clone();
        let b64_owned = jpeg_bytes
            .filter(|b| !b.is_empty())
            .map(base64_encode);
        let b64_opt = b64_owned.as_deref();
        let prof = match profile.trim().to_ascii_lowercase().as_str() {
            "fast" | "qwen4" => "fast",
            "accurate" | "mistral" | "precise" => "accurate",
            _ => "smart",
        };

        // 1. Direct local 3-profile OpenAI-compatible LLM path (zero proxy/network latency!)
        if self.local_llm_available() {
            let api_key = std::env::var("CM_LLM_API_KEY")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    fs::read_to_string(&cfg.local_api_key_file)
                        .ok()
                        .map(|s| s.trim().to_owned())
                })
                .unwrap_or_default();

            let (s_eff, s_bud) = if complex_plan { ("low", Some(160u32)) } else { ("none", None) };
            let smart = (&cfg.local_smart_url, &cfg.local_smart_model, s_eff, s_bud, 460u32);
            let fast = (&cfg.local_fast_url, &cfg.local_fast_model, "none", None, 320u32);
            let accurate = (&cfg.local_accurate_url, &cfg.local_accurate_model, "low", Some(320u32), 620u32);

            let order = match prof {
                "fast" => [fast, smart, accurate],
                "accurate" => [accurate, smart, fast],
                _ => [smart, fast, accurate],
            };

            let t0 = Instant::now();
            for (url, model, effort, budget, max_tok) in order {
                let use_schema = !self
                    .schema_unsupported_urls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|u| u == url);
                let schema_opt = if use_schema { Some(CM_STEP_JSON_SCHEMA) } else { None };
                let body = build_chat_body_ex(
                    model,
                    sys_prompt,
                    history,
                    user_prompt,
                    b64_opt,
                    max_tok,
                    effort,
                    budget,
                    schema_opt,
                );
                let resp = match post_local_openai_chat(url, &api_key, &body) {
                    Ok(raw) => Ok(raw),
                    Err(e)
                        if use_schema
                            && (e.to_string().contains(" 400")
                                || e.to_string().contains(" 422")
                                || e.to_string().contains("json_schema")
                                || e.to_string().contains("response_format")) =>
                    {
                        self.schema_unsupported_urls
                            .lock()
                            .unwrap()
                            .push(url.clone());
                        let fallback_body = build_chat_body_ex(
                            model,
                            sys_prompt,
                            history,
                            user_prompt,
                            b64_opt,
                            max_tok,
                            effort,
                            budget,
                            None,
                        );
                        post_local_openai_chat(url, &api_key, &fallback_body)
                    }
                    Err(e) => Err(e),
                };
                if let Ok(raw) = resp {
                    let llm_ms = t0.elapsed().as_millis();
                    if let Some(content) = parse_json(&raw).and_then(|v| {
                        v.get("choices")
                            .and_then(JsonVal::as_arr)
                            .and_then(|a| a.first())
                            .and_then(|c| c.get("message"))
                            .and_then(|m| m.get_str("content"))
                            .map(str::to_owned)
                    }) {
                        return Ok((content.trim().to_owned(), model.clone(), llm_ms));
                    }
                }
            }
        }

        // 2. Remote HTTPS Gateway fallback (zero-PIN over private VPN; optional PIN fallback if 401).
        if cfg.gateway_url.trim().is_empty() {
            return Err("로컬 LLM 서버가 실행 중이 아니며 원격 게이트웨이 URL도 설정되지 않았습니다. 설정에서 게이트웨이 URL을 입력하거나 로컬 OpenAI 호환 서버를 실행하세요.".to_owned());
        }
        self.call_remote_gateway(
            &cfg.gateway_url,
            &cfg.gateway_pin,
            sys_prompt,
            history,
            user_prompt,
            b64_opt.unwrap_or(""),
            prof,
        )
    }

    fn call_remote_gateway(
        &self,
        gateway_url: &str,
        pin: &str,
        sys_prompt: &str,
        history: &[ChatTurn],
        user_prompt: &str,
        image_b64: &str,
        profile: &str,
    ) -> Result<(String, String, u128), String> {
        let base = gateway_url.trim_end_matches('/');
        let mut hist_json = String::from("[");
        for (i, t) in history.iter().enumerate() {
            if i > 0 {
                hist_json.push(',');
            }
            hist_json.push_str(&format!(
                "{{\"role\":\"{}\",\"content\":\"{}\"}}",
                json_escape(&t.role),
                json_escape(&t.content)
            ));
        }
        hist_json.push(']');

        let payload = format!(
            "{{\"system_prompt\":\"{}\",\"history\":{hist_json},\"user_prompt\":\"{}\",\"image_base64\":\"{}\",\"model_profile\":\"{}\"}}",
            json_escape(sys_prompt),
            json_escape(user_prompt),
            image_b64,
            json_escape(profile),
        );

        let t0 = Instant::now();
        let step_url = format!("{base}/api/vision/step");
        for attempt in 0..2 {
            let cached_cookie = self.gateway_cookie.lock().unwrap().clone();
            let (status, resp_body, _) = if attempt == 0 {
                if let Some(ref c) = cached_cookie {
                    https_post_json(
                        &step_url,
                        &[("Content-Type", "application/json"), ("Cookie", c.as_str())],
                        &payload,
                        60_000,
                    )?
                } else {
                    // Try direct zero-PIN Tailscale owner auto-auth first!
                    https_post_json(
                        &step_url,
                        &[("Content-Type", "application/json")],
                        &payload,
                        60_000,
                    )?
                }
            } else {
                if pin.trim().is_empty() {
                    return Err("Tailscale 자동 인증이 거부되었습니다. 같은 Tailscale 계정에 로그인되어 있는지 확인하거나 설정에서 PIN을 입력해 주세요.".into());
                }
                let cookie = self.ensure_gateway_cookie(base, pin, true)?;
                https_post_json(
                    &step_url,
                    &[("Content-Type", "application/json"), ("Cookie", cookie.as_str())],
                    &payload,
                    60_000,
                )?
            };
            if status == 401 && attempt == 0 {
                *self.gateway_cookie.lock().unwrap() = None;
                continue;
            }
            if !(200..=299).contains(&status) {
                return Err(format!("게이트웨이 비전 오류 (HTTP {status}): {}", &resp_body[..resp_body.len().min(180)]));
            }
            let parsed = parse_json(&resp_body)
                .ok_or_else(|| "게이트웨이 응답 JSON 파싱 실패".to_owned())?;
            let content = parsed
                .get_str("content")
                .ok_or_else(|| "게이트웨이 응답에 content 없음".to_owned())?
                .trim()
                .to_owned();
            let model = parsed
                .get_str("model")
                .unwrap_or(profile)
                .to_owned();
            let ms = parsed
                .get_f64("llm_ms")
                .map(|m| m as u128)
                .unwrap_or_else(|| t0.elapsed().as_millis());
            return Ok((content, model, ms));
        }
        Err("게이트웨이 인증 실패".into())
    }

    fn ensure_gateway_cookie(
        &self,
        base: &str,
        pin: &str,
        force_refresh: bool,
    ) -> Result<String, String> {
        if !force_refresh {
            if let Some(c) = self.gateway_cookie.lock().unwrap().clone() {
                if !c.is_empty() {
                    return Ok(c);
                }
            }
        }
        let login_url = format!("{base}/api/login");
        let login_body = format!("{{\"pin\":\"{}\"}}", json_escape(pin.trim()));
        let (status, resp_body, headers) = https_post_json(
            &login_url,
            &[("Content-Type", "application/json")],
            &login_body,
            10_000,
        )?;
        if !(200..=299).contains(&status) {
            return Err(format!("게이트웨이 6자리 PIN 로그인 실패 (HTTP {status}): {resp_body}"));
        }
        let cookie = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .and_then(|(_, v)| v.split(';').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "게이트웨이 세션 쿠키 수신 실패".to_owned())?;
        *self.gateway_cookie.lock().unwrap() = Some(cookie.clone());
        Ok(cookie)
    }
}

// ============================================================================
// Pure-Rust Local Qwen3-ASR Oneshot WebSocket Client (`host:port/stream`)
// ============================================================================

pub fn asr_token_path() -> PathBuf {
    config_dir().join("asr-token.txt")
}

pub fn zgx_asr_configured() -> bool {
    fs::read_to_string(asr_token_path())
        .ok()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

pub fn encode_ws_client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut mask = [0u8; 4];
    let _ = getrandom::fill(&mut mask);
    let len = payload.len();
    let mut out = Vec::with_capacity(len + 14);
    out.push(0x80 | (opcode & 0x0F));
    if len <= 125 {
        out.push(0x80 | (len as u8));
    } else if len <= 65535 {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i & 3]);
    }
    out
}

/// Transcribes 16 kHz mono PCM16 LE bytes via a local `Qwen3-ASR` WebSocket server (`oneshot`).
pub fn transcribe_pcm16_via_zgx_asr(
    endpoint: &str,
    pcm16: &[u8],
    lang: &str,
) -> Result<(String, u64), String> {
    let token = fs::read_to_string(asr_token_path())
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ZGX Qwen3-ASR 토큰 파일(asr-token.txt)이 없습니다.".to_owned())?;

    let even_len = pcm16.len() & !1;
    if even_len < 640 {
        return Ok((String::new(), 0));
    }
    let audio = &pcm16[..even_len];

    let ep = endpoint.trim();
    let addr: SocketAddr = ep
        .parse()
        .map_err(|_| format!("잘못된 ASR 주소: {ep}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|e| format!("ZGX ASR 연결 실패 ({ep}): {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_nodelay(true);

    let mut key_bytes = [0u8; 16];
    let _ = getrandom::fill(&mut key_bytes);
    let ws_key = base64_encode(&key_bytes);
    let req = format!(
        "GET /stream HTTP/1.1\r\n\
         Host: {ep}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {ws_key}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Authorization: Bearer {token}\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("ZGX ASR 핸드셰이크 송신 실패: {e}"))?;
    stream.flush().ok();

    // Read HTTP upgrade headers byte-by-byte so the TCP stream stays aligned at WebSocket frame 0.
    let mut hdr = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while hdr.len() < 4096 {
        stream
            .read_exact(&mut byte)
            .map_err(|e| format!("ZGX ASR 핸드셰이크 응답 오류: {e}"))?;
        hdr.push(byte[0]);
        if hdr.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let hdr_str = String::from_utf8_lossy(&hdr);
    let status_line = hdr_str.lines().next().unwrap_or("");
    if !status_line.contains(" 101 ") {
        return Err(format!("ZGX ASR WebSocket 업그레이드 거부: {status_line}"));
    }

    let t0 = Instant::now();
    let lang_clean = if lang.trim().is_empty() { "ko" } else { lang.trim() };
    let start_msg = format!(
        "{{\"type\":\"start\",\"sample_rate\":16000,\"lang\":\"{}\",\"mode\":\"oneshot\"}}",
        json_escape(lang_clean)
    );
    stream
        .write_all(&encode_ws_client_frame(0x1, start_msg.as_bytes()))
        .map_err(|e| format!("ZGX ASR start 전송 실패: {e}"))?;
    stream.flush().ok();

    // Wait for `ready`
    loop {
        match read_ws_frame(&mut stream) {
            Ok(Some(WsFrame::Text(txt))) => {
                if let Some(v) = parse_json(&txt) {
                    match v.get_str("type").unwrap_or("") {
                        "ready" => break,
                        "error" => {
                            let msg = v.get_str("message").unwrap_or("ASR 준비 오류");
                            return Err(msg.to_owned());
                        }
                        _ => {}
                    }
                }
            }
            Ok(Some(WsFrame::Ping(p))) => {
                let _ = stream.write_all(&encode_ws_client_frame(0xA, &p));
            }
            Ok(Some(WsFrame::Close)) | Ok(None) => {
                return Err("ZGX ASR 연결이 준비 전 종료되었습니다.".into());
            }
            Ok(_) => {}
            Err(e) => return Err(format!("ZGX ASR ready 대기 오류: {e}")),
        }
    }

    // Stream raw 16kHz PCM16 LE mono bytes in 32 KiB chunks
    for chunk in audio.chunks(32 * 1024) {
        stream
            .write_all(&encode_ws_client_frame(0x2, chunk))
            .map_err(|e| format!("ZGX ASR 오디오 전송 실패: {e}"))?;
    }
    stream
        .write_all(&encode_ws_client_frame(0x1, b"{\"type\":\"end\"}"))
        .map_err(|e| format!("ZGX ASR end 전송 실패: {e}"))?;
    stream.flush().ok();

    let mut final_text = String::new();
    let mut decode_ms: u64 = 0;
    loop {
        match read_ws_frame(&mut stream) {
            Ok(Some(WsFrame::Text(txt))) => {
                if let Some(v) = parse_json(&txt) {
                    match v.get_str("type").unwrap_or("") {
                        "final" => {
                            if let Some(t) = v.get_str("text") {
                                final_text = t.trim().to_owned();
                            }
                            if let Some(ms) = v.get_f64("decode_ms") {
                                decode_ms = ms.max(0.0) as u64;
                            }
                        }
                        "done" => break,
                        "error" => {
                            let msg = v.get_str("message").unwrap_or("ASR 전사 오류");
                            return Err(msg.to_owned());
                        }
                        _ => {}
                    }
                }
            }
            Ok(Some(WsFrame::Ping(p))) => {
                let _ = stream.write_all(&encode_ws_client_frame(0xA, &p));
            }
            Ok(Some(WsFrame::Close)) | Ok(None) => break,
            Ok(_) => {}
            Err(e) => return Err(format!("ZGX ASR 응답 수신 오류: {e}")),
        }
    }
    let _ = stream.write_all(&encode_ws_client_frame(0x8, &[]));
    let total_ms = if decode_ms > 0 {
        decode_ms
    } else {
        t0.elapsed().as_millis() as u64
    };
    Ok((final_text, total_ms))
}

// ============================================================================
// Native HTTPS POST (Windows: WinHTTP, Unix: curl)
// ============================================================================

#[cfg(windows)]
pub fn https_post_json(
    url: &str,
    headers: &[(&str, &str)],
    body: &str,
    timeout_ms: u32,
) -> Result<(u16, String, Vec<(String, String)>), String> {
    win_https::post_json(url, headers, body, timeout_ms)
}

#[cfg(not(windows))]
pub fn https_post_json(
    url: &str,
    headers: &[(&str, &str)],
    body: &str,
    timeout_ms: u32,
) -> Result<(u16, String, Vec<(String, String)>), String> {
    use std::process::{Command, Stdio};
    let secs = (timeout_ms / 1000).max(5).to_string();
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "-i", "-X", "POST", "--max-time", &secs]);
    for (k, v) in headers {
        cmd.args(["-H", &format!("{k}: {v}")]);
    }
    cmd.args(["--data-binary", "@-", url]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("curl spawn failed: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("curl wait failed: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let Some(sep) = raw.find("\r\n\r\n") else {
        return Err("malformed curl HTTP response".into());
    };
    let head = &raw[..sep];
    let resp_body = raw[sep + 4..].to_owned();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut hdrs = Vec::new();
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            hdrs.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    Ok((status, resp_body, hdrs))
}

#[cfg(windows)]
mod win_https {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_ADDREQ_FLAG_ADD: u32 = 0x2000_0000;
    const WINHTTP_ADDREQ_FLAG_REPLACE: u32 = 0x8000_0000;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const WINHTTP_QUERY_RAW_HEADERS_CRLF: u32 = 22;

    #[link(name = "winhttp")]
    extern "system" {
        fn WinHttpOpen(
            agent: *const u16,
            access_type: u32,
            proxy: *const u16,
            proxy_bypass: *const u16,
            flags: u32,
        ) -> *mut c_void;
        fn WinHttpSetTimeouts(
            handle: *mut c_void,
            resolve_ms: i32,
            connect_ms: i32,
            send_ms: i32,
            recv_ms: i32,
        ) -> i32;
        fn WinHttpConnect(
            session: *mut c_void,
            server_name: *const u16,
            port: u16,
            reserved: u32,
        ) -> *mut c_void;
        fn WinHttpOpenRequest(
            connect: *mut c_void,
            verb: *const u16,
            object_name: *const u16,
            version: *const u16,
            referrer: *const u16,
            accept_types: *const *const u16,
            flags: u32,
        ) -> *mut c_void;
        fn WinHttpAddRequestHeaders(
            req: *mut c_void,
            headers: *const u16,
            len: u32,
            modifiers: u32,
        ) -> i32;
        fn WinHttpSendRequest(
            req: *mut c_void,
            headers: *const u16,
            headers_len: u32,
            optional: *const c_void,
            optional_len: u32,
            total_len: u32,
            context: usize,
        ) -> i32;
        fn WinHttpReceiveResponse(req: *mut c_void, reserved: *mut c_void) -> i32;
        fn WinHttpQueryHeaders(
            req: *mut c_void,
            info_level: u32,
            name: *const u16,
            buffer: *mut c_void,
            buffer_len: *mut u32,
            index: *mut u32,
        ) -> i32;
        fn WinHttpQueryDataAvailable(req: *mut c_void, avail: *mut u32) -> i32;
        fn WinHttpReadData(
            req: *mut c_void,
            buffer: *mut c_void,
            to_read: u32,
            read: *mut u32,
        ) -> i32;
        fn WinHttpCloseHandle(handle: *mut c_void) -> i32;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct WinHttpHandle(*mut c_void);
    impl Drop for WinHttpHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    pub fn post_json(
        url: &str,
        headers: &[(&str, &str)],
        body: &str,
        timeout_ms: u32,
    ) -> Result<(u16, String, Vec<(String, String)>), String> {
        let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("http://") {
            (false, r)
        } else {
            return Err("URL must start with https:// or http://".into());
        };
        let (host_port, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) => (
                h,
                p.parse::<u16>()
                    .map_err(|_| format!("invalid port in URL: {url}"))?,
            ),
            None => (host_port, if secure { 443 } else { 80 }),
        };

        unsafe {
            let agent = to_wide("ComputerMirrorDesktopAI/2.3");
            let session = WinHttpHandle(WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                null(),
                null(),
                0,
            ));
            if session.0.is_null() {
                return Err("WinHttpOpen failed".into());
            }
            let t = timeout_ms.min(i32::MAX as u32) as i32;
            WinHttpSetTimeouts(session.0, 5000, 8000, t, t);

            let host_w = to_wide(host);
            let conn = WinHttpHandle(WinHttpConnect(session.0, host_w.as_ptr(), port, 0));
            if conn.0.is_null() {
                return Err(format!("WinHttpConnect failed for {host}:{port}"));
            }

            let verb_w = to_wide("POST");
            let path_w = to_wide(path);
            let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
            let req = WinHttpHandle(WinHttpOpenRequest(
                conn.0,
                verb_w.as_ptr(),
                path_w.as_ptr(),
                null(),
                null(),
                null(),
                flags,
            ));
            if req.0.is_null() {
                return Err("WinHttpOpenRequest failed".into());
            }

            for (k, v) in headers {
                let h_w = to_wide(&format!("{k}: {v}\r\n"));
                let _ = WinHttpAddRequestHeaders(
                    req.0,
                    h_w.as_ptr(),
                    u32::MAX,
                    WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
                );
            }

            let body_bytes = body.as_bytes();
            let ok = WinHttpSendRequest(
                req.0,
                null(),
                0,
                body_bytes.as_ptr().cast(),
                body_bytes.len() as u32,
                body_bytes.len() as u32,
                0,
            );
            if ok == 0 {
                return Err(format!(
                    "WinHttpSendRequest failed (os err {})",
                    std::io::Error::last_os_error()
                ));
            }
            if WinHttpReceiveResponse(req.0, null_mut()) == 0 {
                return Err(format!(
                    "WinHttpReceiveResponse failed (os err {})",
                    std::io::Error::last_os_error()
                ));
            }

            let mut status_code: u32 = 0;
            let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
            let _ = WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&mut status_code as *mut u32).cast(),
                &mut status_len,
                null_mut(),
            );

            let mut raw_hdr_len: u32 = 0;
            let _ = WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_RAW_HEADERS_CRLF,
                null(),
                null_mut(),
                &mut raw_hdr_len,
                null_mut(),
            );
            let mut resp_headers = Vec::new();
            if raw_hdr_len > 0 {
                let mut hbuf = vec![0u16; (raw_hdr_len as usize / 2) + 2];
                if WinHttpQueryHeaders(
                    req.0,
                    WINHTTP_QUERY_RAW_HEADERS_CRLF,
                    null(),
                    hbuf.as_mut_ptr().cast(),
                    &mut raw_hdr_len,
                    null_mut(),
                ) != 0
                {
                    let hdr_str = String::from_utf16_lossy(&hbuf[..(raw_hdr_len as usize / 2)]);
                    for line in hdr_str.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            resp_headers.push((k.trim().to_owned(), v.trim().to_owned()));
                        }
                    }
                }
            }

            let mut out = Vec::new();
            loop {
                let mut avail: u32 = 0;
                if WinHttpQueryDataAvailable(req.0, &mut avail) == 0 || avail == 0 {
                    break;
                }
                let mut chunk = vec![0u8; avail as usize];
                let mut got: u32 = 0;
                if WinHttpReadData(req.0, chunk.as_mut_ptr().cast(), avail, &mut got) == 0
                    || got == 0
                {
                    break;
                }
                out.extend_from_slice(&chunk[..got as usize]);
            }

            Ok((
                status_code as u16,
                String::from_utf8_lossy(&out).into_owned(),
                resp_headers,
            ))
        }
    }
}

// ============================================================================
// Native Local Screen Capture (JPEG) & Local Input Injection
// ============================================================================

#[cfg(windows)]
pub mod local_win {
    use crate::agent_ipc::key_name_to_events;
    use crate::mobile_ai::ParsedAiAction;
    use crate::mobile_ws::{parse_json, JsonVal};
    use crate::protocol::{ClipboardFormat, KeyEvent, KEY_FLAG_EXTENDED};
    use std::ffi::c_void;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, SystemTime};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT};
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
        MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, VK_LBUTTON, VK_LCONTROL, VK_LMENU,
        VK_LSHIFT, VK_LWIN, VK_RBUTTON, VK_RCONTROL, VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN,
        VK_TAB,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumWindows, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
        GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
        SetForegroundWindow, ShowWindow, SM_CXSCREEN, SM_CYSCREEN, SW_RESTORE, SW_SHOWNORMAL,
    };

    static LAST_TARGET_HWND: AtomicUsize = AtomicUsize::new(0);
    // Bit 1 = left button pressed by AI, Bit 2 = right button pressed by AI.
    static AI_MOUSE_HELD_MASK: AtomicU8 = AtomicU8::new(0);

    fn is_vk_down(vk: u16) -> bool {
        (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0
    }

    pub fn set_dpi_aware() {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    fn hwnd_title(hwnd: HWND) -> String {
        let mut buf = [0u16; 256];
        let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if n <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..n as usize]).trim().to_owned()
    }

    fn is_ignored_window_title(title: &str) -> bool {
        let lower = title.to_ascii_lowercase();
        title.is_empty()
            || lower.contains("computer mirror ai")
            || lower == "program manager"
            || lower.contains("windows 입력 환경")
            || lower.contains("nvidia geforce overlay")
            || lower.contains("computermirrorprivacy")
    }

    /// Returns currently visible top-level desktop window titles (excluding the AI HUD itself).
    pub fn list_visible_windows() -> Vec<String> {
        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> i32 {
            if IsWindowVisible(hwnd) != 0 {
                let title = hwnd_title(hwnd);
                if !is_ignored_window_title(&title) {
                    let list = &mut *(lparam as *mut Vec<String>);
                    if list.len() < 16 && !list.iter().any(|x| x == &title) {
                        list.push(title);
                    }
                }
            }
            1
        }
        let mut out: Vec<String> = Vec::new();
        unsafe {
            EnumWindows(Some(cb), (&mut out as *mut Vec<String>) as LPARAM);
        }
        out
    }

    fn force_foreground(hwnd: HWND) {
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            let fg = GetForegroundWindow();
            let cur_tid = GetCurrentThreadId();
            let fg_tid = if !fg.is_null() {
                GetWindowThreadProcessId(fg, null_mut())
            } else {
                0
            };
            let target_tid = GetWindowThreadProcessId(hwnd, null_mut());
            if fg_tid != 0 && fg_tid != cur_tid {
                AttachThreadInput(cur_tid, fg_tid, 1);
            }
            if target_tid != 0 && target_tid != cur_tid {
                AttachThreadInput(cur_tid, target_tid, 1);
            }
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
            if target_tid != 0 && target_tid != cur_tid {
                AttachThreadInput(cur_tid, target_tid, 0);
            }
            if fg_tid != 0 && fg_tid != cur_tid {
                AttachThreadInput(cur_tid, fg_tid, 0);
            }
        }
        LAST_TARGET_HWND.store(hwnd as usize, Ordering::Release);
    }

    pub fn focus_window_by_title(query: &str) -> Result<String, String> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Err("창 제목이 비어 있습니다.".into());
        }
        struct FindCtx {
            q: String,
            found: Option<(HWND, String)>,
        }
        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> i32 {
            if IsWindowVisible(hwnd) != 0 {
                let title = hwnd_title(hwnd);
                if !is_ignored_window_title(&title) {
                    let ctx = &mut *(lparam as *mut FindCtx);
                    if title.to_ascii_lowercase().contains(&ctx.q) {
                        ctx.found = Some((hwnd, title));
                        return 0;
                    }
                }
            }
            1
        }
        let mut ctx = FindCtx { q, found: None };
        unsafe {
            EnumWindows(Some(cb), (&mut ctx as *mut FindCtx) as LPARAM);
        }
        if let Some((hwnd, matched_title)) = ctx.found {
            force_foreground(hwnd);
            thread::sleep(Duration::from_millis(120));
            Ok(format!("창 전환: {matched_title}"))
        } else {
            Err(format!("'{query}' 제목의 열린 창을 찾지 못했습니다."))
        }
    }

    /// Prevents keyboard shortcuts / game keys from getting trapped inside the `Computer Mirror AI` HUD!
    fn ensure_non_ai_foreground() {
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_null() {
            let title = hwnd_title(fg);
            if !title.to_ascii_lowercase().contains("computer mirror ai") {
                if !is_ignored_window_title(&title) {
                    LAST_TARGET_HWND.store(fg as usize, Ordering::Release);
                }
                return;
            }
        }
        let saved = LAST_TARGET_HWND.load(Ordering::Acquire) as HWND;
        if !saved.is_null() && unsafe { IsWindow(saved) != 0 && IsWindowVisible(saved) != 0 } {
            force_foreground(saved);
            thread::sleep(Duration::from_millis(80));
            return;
        }
        // Fallback: pick the top-most visible non-AI desktop window
        if let Some(first_title) = list_visible_windows().into_iter().next() {
            let _ = focus_window_by_title(&first_title);
        }
    }

    fn shell_open(target: &str) -> Result<(), String> {
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
        let rc = unsafe {
            ShellExecuteW(
                null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            ) as isize
        };
        if rc > 32 {
            Ok(())
        } else {
            Err(format!("ShellExecuteW failed ({rc}) for {target}"))
        }
    }

    fn open_allowed_app(raw: &str) -> Result<String, String> {
        let key = raw.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err("실행할 앱 이름이 비어 있습니다.".into());
        }
        let static_target = match key.as_str() {
            "chrome" | "google chrome" | "크롬" => Some("chrome.exe"),
            "edge" | "msedge" | "microsoft edge" | "엣지" => Some("msedge.exe"),
            "notepad" | "메모장" => Some("notepad.exe"),
            "calc" | "calculator" | "계산기" => Some("calc.exe"),
            "explorer" | "file explorer" | "탐색기" | "파일 탐색기" => Some("explorer.exe"),
            "mspaint" | "paint" | "그림판" => Some("mspaint.exe"),
            "cmd" | "명령 프롬프트" => Some("cmd.exe"),
            "powershell" | "파워셸" => Some("powershell.exe"),
            "wt" | "terminal" | "windows terminal" | "터미널" => Some("wt.exe"),
            "code" | "vscode" | "visual studio code" => Some("code"),
            "excel" | "엑셀" => Some("excel.exe"),
            "word" | "winword" | "워드" => Some("winword.exe"),
            "powerpoint" | "powerpnt" | "파워포인트" => Some("powerpnt.exe"),
            "outlook" | "아웃룩" => Some("outlook.exe"),
            "snippingtool" | "캡처 도구" => Some("snippingtool.exe"),
            "settings" | "설정" => Some("ms-settings:"),
            _ => None,
        };
        if let Some(target) = static_target {
            shell_open(target)?;
            thread::sleep(Duration::from_millis(350));
            return Ok(format!("앱 실행: {target}"));
        }

        // Dynamic Start Menu `.lnk` fuzzy search (supports KakaoTalk, Discord, Slack, Aside, Steam, OBS, etc.)
        if let Some((lnk_name, lnk_path)) = find_start_menu_shortcut(&key) {
            shell_open(&lnk_path.to_string_lossy())?;
            thread::sleep(Duration::from_millis(450));
            return Ok(format!("시작 메뉴 앱 실행: {lnk_name}"));
        }

        Err(format!("'{raw}' 앱을 찾지 못했습니다."))
    }

    fn find_start_menu_shortcut(query_lower: &str) -> Option<(String, PathBuf)> {
        let mut roots = Vec::new();
        if let Ok(appdata) = std::env::var("APPDATA") {
            roots.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
        }
        if let Ok(progdata) = std::env::var("ProgramData") {
            roots.push(PathBuf::from(progdata).join(r"Microsoft\Windows\Start Menu\Programs"));
        }
        let tokens: Vec<&str> = query_lower.split_whitespace().filter(|s| !s.is_empty()).collect();
        if tokens.is_empty() {
            return None;
        }
        let mut best: Option<(i32, String, PathBuf)> = None;
        let mut stack: Vec<(PathBuf, usize)> = roots.into_iter().map(|r| (r, 0)).collect();
        let mut visited = 0usize;
        while let Some((dir, depth)) = stack.pop() {
            if depth > 4 || visited > 1500 {
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for ent in entries.flatten() {
                visited += 1;
                let path = ent.path();
                let Ok(ft) = ent.file_type() else { continue };
                if ft.is_dir() {
                    stack.push((path, depth + 1));
                } else if ft.is_file() {
                    let ext_ok = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("lnk"))
                        .unwrap_or(false);
                    if !ext_ok {
                        continue;
                    }
                    let stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_owned();
                    let lower = stem.to_ascii_lowercase();
                    if lower.contains("uninstall") || lower.contains("제거") {
                        continue;
                    }
                    if tokens.iter().all(|t| lower.contains(t)) {
                        let score = if lower == query_lower {
                            100
                        } else if lower.starts_with(query_lower) {
                            80
                        } else {
                            50 - (lower.len() as i32).min(40)
                        };
                        if best.as_ref().map(|b| score > b.0).unwrap_or(true) {
                            best = Some((score, stem, path));
                        }
                    }
                }
            }
        }
        best.map(|(_, name, path)| (name, path))
    }

    // ========================================================================
    // Persistent Windows UI Automation (UIA) Fast Element Tree Worker (~25-45ms)
    // ========================================================================

    #[derive(Debug, Clone)]
    pub struct UiaElement {
        pub id: u32,
        pub control_type: String,
        pub name: String,
        pub nx: f64,
        pub ny: f64,
        pub px: i32,
        pub py: i32,
    }

    #[derive(Debug, Clone)]
    pub struct UiaSnapshot {
        pub window_title: String,
        pub elapsed_ms: u64,
        pub elements: Vec<UiaElement>,
    }

    impl UiaSnapshot {
        pub fn format_for_prompt(&self) -> String {
            if self.elements.is_empty() {
                return format!(
                    "[활성 창 UI 요소] 창 \"{}\"에서 UIA 요소를 찾지 못했습니다 (캔버스/게임 창일 수 있음 — see_screen 권장).",
                    self.window_title
                );
            }
            let mut out = format!(
                "[활성 창 UI 요소 ({}개, {}ms) — 창: \"{}\"]",
                self.elements.len(),
                self.elapsed_ms,
                self.window_title
            );
            for el in &self.elements {
                let gx = (el.nx * 1000.0).round() as i32;
                let gy = (el.ny * 1000.0).round() as i32;
                let label: String = el.name.chars().take(48).collect();
                out.push_str(&format!(
                    "\n[{}] {} \"{}\" ({},{})",
                    el.id, el.control_type, label, gx, gy
                ));
            }
            out
        }
    }

    struct UiaWorkerProc {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    }

    static UIA_WORKER: Mutex<Option<UiaWorkerProc>> = Mutex::new(None);
    static LAST_UIA_ELEMENTS: Mutex<Vec<UiaElement>> = Mutex::new(Vec::new());

    const UIA_WORKER_PS: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

$utf8 = New-Object System.Text.UTF8Encoding($false)
$writer = New-Object System.IO.StreamWriter([Console]::OpenStandardOutput(), $utf8)
$writer.AutoFlush = $true
$reader = New-Object System.IO.StreamReader([Console]::OpenStandardInput(), $utf8)

$primaryTypeArr = [string[]]@('Button','Edit','Hyperlink','TabItem','MenuItem','ListItem','CheckBox','RadioButton','ComboBox','TreeItem','Slider','SplitButton','ToggleButton')
$secondaryTypeArr = [string[]]@('Document','Text','DataItem')
$primaryTypes = [System.Collections.Generic.HashSet[string]]::new($primaryTypeArr)
$secondaryTypes = [System.Collections.Generic.HashSet[string]]::new($secondaryTypeArr)
$ctObjs = @(
    [System.Windows.Automation.ControlType]::Button,
    [System.Windows.Automation.ControlType]::Edit,
    [System.Windows.Automation.ControlType]::Hyperlink,
    [System.Windows.Automation.ControlType]::TabItem,
    [System.Windows.Automation.ControlType]::MenuItem,
    [System.Windows.Automation.ControlType]::ListItem,
    [System.Windows.Automation.ControlType]::CheckBox,
    [System.Windows.Automation.ControlType]::RadioButton,
    [System.Windows.Automation.ControlType]::ComboBox,
    [System.Windows.Automation.ControlType]::TreeItem,
    [System.Windows.Automation.ControlType]::Slider,
    [System.Windows.Automation.ControlType]::SplitButton,
    [System.Windows.Automation.ControlType]::ToggleButton,
    [System.Windows.Automation.ControlType]::Document,
    [System.Windows.Automation.ControlType]::Text,
    [System.Windows.Automation.ControlType]::DataItem
)
$ctConds = New-Object System.Collections.Generic.List[System.Windows.Automation.Condition]
foreach ($cto in $ctObjs) {
    $ctConds.Add((New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty, $cto)))
}
$orCond = New-Object System.Windows.Automation.OrCondition($ctConds.ToArray())
$isCtrlCond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::IsControlElementProperty, $true)
$onScrCond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::IsOffscreenProperty, $false)
$cond = New-Object System.Windows.Automation.AndCondition($orCond, $isCtrlCond, $onScrCond)
$fallbackCond = [System.Windows.Automation.Condition]::TrueCondition
$inv = [System.Globalization.CultureInfo]::InvariantCulture

function EscJson([string]$s) {
    if ($null -eq $s) { return '' }
    return $s.Replace('\','\\').Replace('"','\"').Replace("`r",' ').Replace("`n",' ').Replace("`t",' ')
}

$writer.WriteLine('READY')

while ($null -ne ($line = $reader.ReadLine())) {
    $line = $line.Trim()
    if ($line -eq 'QUIT') { break }
    $parts = $line -split ' '
    if ($parts.Length -lt 3) {
        $writer.WriteLine('{"ok":false,"err":"bad_args"}')
        continue
    }
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        $hwndVal = [Int64]::Parse($parts[0], $inv)
        $scrW = [double]::Parse($parts[1], $inv); if ($scrW -lt 1.0) { $scrW = 1920.0 }
        $scrH = [double]::Parse($parts[2], $inv); if ($scrH -lt 1.0) { $scrH = 1080.0 }
        $root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]$hwndVal)
        $title = ''
        try { $title = [string]$root.Current.Name } catch {}

        try {
            $items = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond)
        } catch {
            $items = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $fallbackCond)
        }

        $primary = New-Object System.Collections.Generic.List[string]
        $secondary = New-Object System.Collections.Generic.List[string]
        $seen = New-Object System.Collections.Generic.HashSet[string]

        foreach ($el in $items) {
            if ($primary.Count -ge 42 -and $secondary.Count -ge 10) { break }
            try {
                $cur = $el.Current
                if ($cur.IsOffscreen -or -not $cur.IsControlElement) { continue }
                $ct = $cur.ControlType.ProgrammaticName -replace '^ControlType\.', ''
                $isPrim = $primaryTypes.Contains($ct)
                $isSec = (-not $isPrim) -and $secondaryTypes.Contains($ct)
                if (-not $isPrim -and -not $isSec) { continue }

                $r = $cur.BoundingRectangle
                if ([double]::IsInfinity($r.Width) -or [double]::IsNaN($r.Width) -or $r.Width -lt 6 -or $r.Height -lt 6) { continue }
                $cx = $r.X + ($r.Width * 0.5)
                $cy = $r.Y + ($r.Height * 0.5)
                if ($cx -lt 0 -or $cy -lt 0 -or $cx -gt $scrW -or $cy -gt $scrH) { continue }

                $nm = [string]$cur.Name
                if ($nm) { $nm = ($nm -replace '[\r\n\t]+', ' ').Trim() }
                if (-not $nm -and $ct -ne 'Edit' -and $ct -ne 'ComboBox') { continue }
                if ($nm.Length -gt 64) { $nm = $nm.Substring(0, 64) }

                $key = "$ct|$nm|$([int]($cx/8))|$([int]($cy/8))"
                if (-not $seen.Add($key)) { continue }

                $nx = [Math]::Round($cx / $scrW, 4).ToString($inv)
                $ny = [Math]::Round($cy / $scrH, 4).ToString($inv)
                $px = [int]$cx
                $py = [int]$cy
                $entry = "`"t`":`"$(EscJson $ct)`",`"n`":`"$(EscJson $nm)`",`"x`":$nx,`"y`":$ny,`"px`":$px,`"py`":$py"
                if ($isPrim) {
                    if ($primary.Count -lt 42) { $primary.Add($entry) }
                } else {
                    if ($secondary.Count -lt 10) { $secondary.Add($entry) }
                }
            } catch {}
        }

        $sb = New-Object System.Text.StringBuilder 2048
        $sw.Stop()
        [void]$sb.Append('{"ok":true,"title":"')
        [void]$sb.Append((EscJson $title))
        [void]$sb.Append('","ms":')
        [void]$sb.Append($sw.ElapsedMilliseconds)
        [void]$sb.Append(',"items":[')
        $idx = 1
        foreach ($p in $primary) {
            if ($idx -gt 1) { [void]$sb.Append(',') }
            [void]$sb.Append('{"id":').Append($idx).Append(',').Append($p).Append('}')
            $idx++
        }
        foreach ($s in $secondary) {
            if ($idx -gt 45) { break }
            if ($idx -gt 1) { [void]$sb.Append(',') }
            [void]$sb.Append('{"id":').Append($idx).Append(',').Append($s).Append('}')
            $idx++
        }
        [void]$sb.Append(']}')
        $writer.WriteLine($sb.ToString())
    } catch {
        $sw.Stop()
        $errMsg = EscJson ($_.Exception.Message)
        $writer.WriteLine("{`"ok`":false,`"err`":`"$errMsg`",`"ms`":$($sw.ElapsedMilliseconds)}")
    }
}
"#;

    fn spawn_uia_worker() -> Result<UiaWorkerProc, String> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let b64 = crate::mobile_ws::base64_encode(UIA_WORKER_PS.as_bytes());
        let boot = format!(
            "$s=[System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}')); Invoke-Expression $s"
        );
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &boot])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("UIA 워커 시작 실패: {e}"))?;
        let stdin = child.stdin.take().ok_or("UIA stdin 없음")?;
        let stdout_raw = child.stdout.take().ok_or("UIA stdout 없음")?;
        let mut stdout = BufReader::new(stdout_raw);
        let mut ready = String::new();
        stdout
            .read_line(&mut ready)
            .map_err(|e| format!("UIA READY 대기 실패: {e}"))?;
        if !ready.trim().contains("READY") {
            let _ = child.kill();
            return Err(format!("UIA 워커 초기화 응답 오류: {}", ready.trim()));
        }
        Ok(UiaWorkerProc {
            child,
            stdin,
            stdout,
        })
    }

    fn get_target_non_ai_hwnd() -> Option<(HWND, String)> {
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_null() {
            let title = hwnd_title(fg);
            if !is_ignored_window_title(&title) {
                LAST_TARGET_HWND.store(fg as usize, Ordering::Release);
                return Some((fg, title));
            }
        }
        let saved = LAST_TARGET_HWND.load(Ordering::Acquire) as HWND;
        if !saved.is_null() && unsafe { IsWindow(saved) != 0 && IsWindowVisible(saved) != 0 } {
            let title = hwnd_title(saved);
            if !is_ignored_window_title(&title) {
                return Some((saved, title));
            }
        }
        // Fallback: find the top-most visible non-AI window handle
        struct FirstCtx {
            found: Option<(HWND, String)>,
        }
        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> i32 {
            if IsWindowVisible(hwnd) != 0 {
                let title = hwnd_title(hwnd);
                if !is_ignored_window_title(&title) {
                    let ctx = &mut *(lparam as *mut FirstCtx);
                    ctx.found = Some((hwnd, title));
                    return 0;
                }
            }
            1
        }
        let mut ctx = FirstCtx { found: None };
        unsafe {
            EnumWindows(Some(cb), (&mut ctx as *mut FirstCtx) as LPARAM);
        }
        if let Some((h, _)) = ctx.found {
            LAST_TARGET_HWND.store(h as usize, Ordering::Release);
        }
        ctx.found
    }

    /// Queries the persistent Windows UIA worker for the active (or titled) non-AI window (~25-45ms).
    pub fn inspect_active_window_uia(focus_title: Option<&str>) -> Result<UiaSnapshot, String> {
        if let Some(t) = focus_title.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = focus_window_by_title(t)?;
        }
        let Some((hwnd, fallback_title)) = get_target_non_ai_hwnd() else {
            return Err("활성 대상 창을 찾지 못했습니다.".into());
        };
        let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
        let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1);
        let req_line = format!("{} {} {}\n", hwnd as usize, sw, sh);

        let mut line = String::new();
        for attempt in 0..2 {
            let mut guard = UIA_WORKER.lock().unwrap();
            if guard.is_none() {
                *guard = Some(spawn_uia_worker()?);
            }
            let proc = guard.as_mut().unwrap();
            let io_ok = proc.stdin.write_all(req_line.as_bytes()).is_ok()
                && proc.stdin.flush().is_ok()
                && {
                    line.clear();
                    proc.stdout.read_line(&mut line).map(|n| n > 0).unwrap_or(false)
                };
            if io_ok {
                break;
            }
            if let Some(mut dead) = guard.take() {
                let _ = dead.child.kill();
                let _ = dead.child.wait();
            }
            if attempt == 1 {
                return Err("UIA 워커 통신 실패".into());
            }
        }

        let v = parse_json(line.trim())
            .ok_or_else(|| format!("UIA 응답 JSON 파싱 실패: {}", &line[..line.len().min(120)]))?;
        if !v.get_bool("ok").unwrap_or(false) {
            let err = v.get_str("err").unwrap_or("UIA 스캔 실패");
            return Err(err.to_owned());
        }

        let title = v
            .get_str("title")
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or(fallback_title);
        let elapsed_ms = v.get_f64("ms").unwrap_or(0.0).max(0.0) as u64;
        let mut elements = Vec::new();
        if let Some(arr) = v.get("items").and_then(JsonVal::as_arr) {
            for item in arr {
                let id = item.get_f64("id").unwrap_or(0.0) as u32;
                let control_type = item.get_str("t").unwrap_or("Control").to_owned();
                let name = item.get_str("n").unwrap_or("").to_owned();
                let nx = item.get_f64("x").unwrap_or(0.5).clamp(0.0, 1.0);
                let ny = item.get_f64("y").unwrap_or(0.5).clamp(0.0, 1.0);
                let px = item.get_f64("px").unwrap_or(0.0) as i32;
                let py = item.get_f64("py").unwrap_or(0.0) as i32;
                if id > 0 {
                    elements.push(UiaElement {
                        id,
                        control_type,
                        name,
                        nx,
                        ny,
                        px,
                        py,
                    });
                }
            }
        }
        *LAST_UIA_ELEMENTS.lock().unwrap() = elements.clone();
        Ok(UiaSnapshot {
            window_title: title,
            elapsed_ms,
            elements,
        })
    }

    pub fn click_uia_element(element_id: u32, double: bool) -> Result<(String, f64, f64), String> {
        let el = LAST_UIA_ELEMENTS
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.id == element_id)
            .cloned()
            .ok_or_else(|| {
                format!("UI 요소 #{element_id}를 찾지 못했습니다. inspect_ui로 먼저 갱신하세요.")
            })?;

        ensure_non_ai_foreground();
        let dx = (el.nx.clamp(0.0, 1.0) * 65535.0).round() as i32;
        let dy = (el.ny.clamp(0.0, 1.0) * 65535.0).round() as i32;
        send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
        let clicks = if double { 2 } else { 1 };
        for i in 0..clicks {
            thread::sleep(Duration::from_millis(if i == 0 { 22 } else { 45 }));
            send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTDOWN, 0);
            thread::sleep(Duration::from_millis(24));
            send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTUP, 0);
        }
        thread::sleep(Duration::from_millis(45));
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_null() && !is_ignored_window_title(&hwnd_title(fg)) {
            LAST_TARGET_HWND.store(fg as usize, Ordering::Release);
        }
        let kind = if double { "더블클릭" } else { "클릭" };
        let label = if el.name.is_empty() {
            el.control_type.clone()
        } else {
            el.name.clone()
        };
        Ok((
            format!("요소 #{} \"{}\" {} ({},{})", el.id, label, kind, el.px, el.py),
            el.nx,
            el.ny,
        ))
    }

    // ========================================================================
    // Native Fast OS Tools: File Search, Safe Open Path, Clipboard Read/Write
    // ========================================================================

    pub fn search_user_files(query: &str, folder: &str) -> Result<String, String> {
        let profile = std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\Public".into());
        let home = PathBuf::from(&profile);
        let f_lower = folder.trim().to_ascii_lowercase();

        let mut roots: Vec<PathBuf> = Vec::new();
        let push_if_exists = |list: &mut Vec<PathBuf>, p: PathBuf| {
            if p.exists() && !list.iter().any(|x| x == &p) {
                list.push(p);
            }
        };

        match f_lower.as_str() {
            "downloads" | "download" | "다운로드" => push_if_exists(&mut roots, home.join("Downloads")),
            "desktop" | "바탕화면" | "바탕 화면" => {
                push_if_exists(&mut roots, home.join("Desktop"));
                push_if_exists(&mut roots, home.join("OneDrive").join("바탕 화면"));
                push_if_exists(&mut roots, home.join("OneDrive").join("Desktop"));
            }
            "documents" | "docs" | "문서" => {
                push_if_exists(&mut roots, home.join("Documents"));
                push_if_exists(&mut roots, home.join("OneDrive").join("문서"));
                push_if_exists(&mut roots, home.join("OneDrive").join("Documents"));
            }
            "onedrive" | "원드라이브" => {
                push_if_exists(&mut roots, home.join("OneDrive"));
            }
            _ => {
                push_if_exists(&mut roots, home.join("Downloads"));
                push_if_exists(&mut roots, home.join("Desktop"));
                push_if_exists(&mut roots, home.join("Documents"));
                push_if_exists(&mut roots, home.join("OneDrive").join("문서"));
                push_if_exists(&mut roots, home.join("OneDrive").join("바탕 화면"));
            }
        }
        if roots.is_empty() {
            return Err("검색할 사용자 폴더를 찾지 못했습니다.".into());
        }

        let q_lower = query.trim().to_ascii_lowercase();
        let tokens: Vec<&str> = q_lower.split_whitespace().filter(|s| !s.is_empty()).collect();

        let mut hits: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut stack: Vec<(PathBuf, usize)> = roots.into_iter().map(|r| (r, 0)).collect();
        let mut scanned = 0usize;

        while let Some((dir, depth)) = stack.pop() {
            if depth > 3 || scanned >= 4500 {
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for ent in entries.flatten() {
                scanned += 1;
                if scanned >= 4500 {
                    break;
                }
                let path = ent.path();
                let name = ent.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || name.eq_ignore_ascii_case("desktop.ini") {
                    continue;
                }
                let Ok(meta) = ent.metadata() else { continue };
                if meta.is_dir() {
                    if !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "node_modules" | "target" | ".git" | "__pycache__" | ".venv"
                    ) {
                        stack.push((path, depth + 1));
                    }
                    continue;
                }
                let path_lower = path.to_string_lossy().to_ascii_lowercase();
                if tokens.iter().all(|t| path_lower.contains(t)) {
                    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    hits.push((mtime, meta.len(), path));
                }
            }
        }

        hits.sort_by(|a, b| b.0.cmp(&a.0));
        if hits.is_empty() {
            return Ok(format!(
                "파일 검색 결과 없음 (검색어: '{}', 폴더: '{}')",
                query,
                if folder.is_empty() { "전체" } else { folder }
            ));
        }

        let mut out = format!("파일 검색 결과 (상위 {}건):", hits.len().min(8));
        for (i, (_, sz, p)) in hits.iter().take(8).enumerate() {
            let sz_str = if *sz >= 1024 * 1024 {
                format!("{:.1}MB", *sz as f64 / (1024.0 * 1024.0))
            } else if *sz >= 1024 {
                format!("{}KB", sz / 1024)
            } else {
                format!("{sz}B")
            };
            out.push_str(&format!("\n{}. {} ({})", i + 1, p.display(), sz_str));
        }
        Ok(out)
    }

    pub fn open_local_path(raw: &str) -> Result<String, String> {
        let trimmed = raw.trim().trim_matches('"');
        if trimmed.is_empty() {
            return Err("열 경로가 비어 있습니다.".into());
        }
        let expanded = if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
            let home = std::env::var("USERPROFILE").unwrap_or_default();
            PathBuf::from(home).join(rest)
        } else {
            PathBuf::from(trimmed)
        };
        if !expanded.exists() {
            return Err(format!("경로가 존재하지 않습니다: {}", expanded.display()));
        }
        let canon = fs::canonicalize(&expanded).unwrap_or(expanded);
        let canon_str = canon.to_string_lossy();
        let clean = canon_str.strip_prefix(r"\\?\").unwrap_or(&canon_str);
        let clean_lower = clean.to_ascii_lowercase();

        // Safety gate: allow user profile & secondary data drives, block system dirs and auto-exec scripts.
        let user_home_lower = std::env::var("USERPROFILE")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let allowed_root = (!user_home_lower.is_empty() && clean_lower.starts_with(&user_home_lower))
            || clean_lower.starts_with(r"d:\")
            || clean_lower.starts_with(r"e:\");
        if !allowed_root {
            return Err(format!("보안상 허용되지 않은 경로입니다: {clean}"));
        }
        if Path::new(clean).is_file() {
            if let Some(ext) = Path::new(clean).extension().and_then(|e| e.to_str()) {
                let el = ext.to_ascii_lowercase();
                if matches!(
                    el.as_str(),
                    "bat" | "cmd" | "ps1" | "vbs" | "js" | "jse" | "wsf" | "hta" | "reg" | "scr" | "msi"
                ) {
                    return Err(format!("보안상 스크립트/설치 파일(.{el}) 직접 실행은 차단됩니다."));
                }
            }
        }
        shell_open(clean)?;
        thread::sleep(Duration::from_millis(320));
        Ok(format!("열기 완료: {clean}"))
    }

    pub fn clipboard_read_text() -> String {
        match crate::win_clipboard::read_clipboard() {
            Some(p) if p.format == ClipboardFormat::Utf8Text => {
                let s = String::from_utf8_lossy(&p.data).into_owned();
                let clipped: String = s.chars().take(1200).collect();
                format!("클립보드 텍스트: {clipped}")
            }
            Some(_) => "클립보드에 이미지가 들어 있습니다.".into(),
            None => "클립보드가 비어 있습니다.".into(),
        }
    }

    pub fn clipboard_write_text(text: &str) -> Result<String, String> {
        if text.is_empty() {
            return Err("클립보드에 복사할 텍스트가 비어 있습니다.".into());
        }
        if crate::win_clipboard::write_clipboard(ClipboardFormat::Utf8Text, text.as_bytes()) {
            let preview: String = text.chars().take(60).collect();
            Ok(format!("클립보드 복사 완료: \"{preview}\""))
        } else {
            Err("클립보드 쓰기에 실패했습니다.".into())
        }
    }

    const PIXEL_FORMAT_32BPP_RGB: i32 = 0x0002_2009;
    const PIXEL_FORMAT_24BPP_RGB: i32 = 0x0002_1808;
    const INTERPOLATION_HIGH_QUALITY_BICUBIC: i32 = 7;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // Standard GDI+ JPEG encoder CLSID: {557CF401-1A04-11D3-9A73-0000F81EF32E}
    const CLSID_JPEG: Guid = Guid {
        data1: 0x557CF401,
        data2: 0x1A04,
        data3: 0x11D3,
        data4: [0x9A, 0x73, 0x00, 0x00, 0xF8, 0x1E, 0xF3, 0x2E],
    };

    // Standard GDI+ EncoderQuality GUID: {1D5BE4B5-FA4A-452D-9CDD-5DB35105E7EB}
    const GUID_ENCODER_QUALITY: Guid = Guid {
        data1: 0x1D5BE4B5,
        data2: 0xFA4A,
        data3: 0x452D,
        data4: [0x9C, 0xDD, 0x5D, 0xB3, 0x51, 0x05, 0xE7, 0xEB],
    };

    #[repr(C)]
    struct GdiplusStartupInput {
        gdiplus_version: u32,
        debug_event_callback: *const c_void,
        suppress_background_thread: i32,
        suppress_external_codecs: i32,
    }

    #[repr(C)]
    struct EncoderParameter {
        guid: Guid,
        number_of_values: u32,
        value_type: u32,
        value: *const c_void,
    }

    #[repr(C)]
    struct EncoderParameters {
        count: u32,
        parameter: [EncoderParameter; 1],
    }

    #[link(name = "gdiplus")]
    extern "system" {
        fn GdiplusStartup(
            token: *mut usize,
            input: *const GdiplusStartupInput,
            output: *mut c_void,
        ) -> i32;
        fn GdipCreateBitmapFromScan0(
            width: i32,
            height: i32,
            stride: i32,
            format: i32,
            scan0: *const u8,
            bitmap: *mut *mut c_void,
        ) -> i32;
        fn GdipGetImageGraphicsContext(image: *mut c_void, graphics: *mut *mut c_void) -> i32;
        fn GdipSetInterpolationMode(graphics: *mut c_void, mode: i32) -> i32;
        fn GdipDrawImageRectI(
            graphics: *mut c_void,
            image: *mut c_void,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
        ) -> i32;
        fn GdipDeleteGraphics(graphics: *mut c_void) -> i32;
        fn GdipSaveImageToStream(
            image: *mut c_void,
            stream: *mut c_void,
            clsid_encoder: *const Guid,
            encoder_params: *const EncoderParameters,
        ) -> i32;
        fn GdipDisposeImage(image: *mut c_void) -> i32;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CreateStreamOnHGlobal(
            hglobal: *mut c_void,
            delete_on_release: i32,
            ppstm: *mut *mut c_void,
        ) -> i32;
        fn GetHGlobalFromStream(pstm: *mut c_void, phglobal: *mut *mut c_void) -> i32;
    }

    fn ensure_gdiplus() -> Result<(), String> {
        static TOKEN: OnceLock<Result<usize, i32>> = OnceLock::new();
        let res = TOKEN.get_or_init(|| {
            let mut tok: usize = 0;
            let input = GdiplusStartupInput {
                gdiplus_version: 1,
                debug_event_callback: null(),
                suppress_background_thread: 0,
                suppress_external_codecs: 0,
            };
            let st = unsafe { GdiplusStartup(&mut tok, &input, null_mut()) };
            if st == 0 {
                Ok(tok)
            } else {
                Err(st)
            }
        });
        res.map(|_| ()).map_err(|e| format!("GdiplusStartup failed ({e})"))
    }

    /// Encodes top-down 32bpp BGRA/BGRX buffer into resized JPEG bytes via Windows built-in GDI+.
    pub fn encode_bgra_to_jpeg(
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        max_width: u32,
        quality: u8,
    ) -> Result<Vec<u8>, String> {
        ensure_gdiplus()?;
        if width == 0 || height == 0 || stride < width * 4 {
            return Err("invalid BGRA dimensions".into());
        }
        let needed = (stride as usize).saturating_mul(height as usize);
        if bgra.len() < needed {
            return Err("BGRA buffer too small".into());
        }

        unsafe {
            let mut src_bmp: *mut c_void = null_mut();
            let st = GdipCreateBitmapFromScan0(
                width as i32,
                height as i32,
                stride as i32,
                PIXEL_FORMAT_32BPP_RGB,
                bgra.as_ptr(),
                &mut src_bmp,
            );
            if st != 0 || src_bmp.is_null() {
                return Err(format!("GdipCreateBitmapFromScan0(src) failed ({st})"));
            }

            let (dst_w, dst_h) = if max_width > 0 && width > max_width {
                let nh = ((height as u64 * max_width as u64) / width as u64).max(1) as u32;
                (max_width, nh)
            } else {
                (width, height)
            };

            let mut scaled_bmp: *mut c_void = null_mut();
            let img_to_save = if dst_w != width || dst_h != height {
                let st2 = GdipCreateBitmapFromScan0(
                    dst_w as i32,
                    dst_h as i32,
                    0,
                    PIXEL_FORMAT_24BPP_RGB,
                    null(),
                    &mut scaled_bmp,
                );
                if st2 != 0 || scaled_bmp.is_null() {
                    GdipDisposeImage(src_bmp);
                    return Err(format!("GdipCreateBitmapFromScan0(scaled) failed ({st2})"));
                }
                let mut gfx: *mut c_void = null_mut();
                if GdipGetImageGraphicsContext(scaled_bmp, &mut gfx) == 0 && !gfx.is_null() {
                    let _ = GdipSetInterpolationMode(gfx, INTERPOLATION_HIGH_QUALITY_BICUBIC);
                    let _ = GdipDrawImageRectI(gfx, src_bmp, 0, 0, dst_w as i32, dst_h as i32);
                    let _ = GdipDeleteGraphics(gfx);
                }
                scaled_bmp
            } else {
                src_bmp
            };

            let mut istream: *mut c_void = null_mut();
            let hr = CreateStreamOnHGlobal(null_mut(), 1, &mut istream);
            if hr != 0 || istream.is_null() {
                if !scaled_bmp.is_null() {
                    GdipDisposeImage(scaled_bmp);
                }
                GdipDisposeImage(src_bmp);
                return Err(format!("CreateStreamOnHGlobal failed (0x{hr:08x})"));
            }

            let q_val: u32 = quality.clamp(35, 95) as u32;
            let enc_params = EncoderParameters {
                count: 1,
                parameter: [EncoderParameter {
                    guid: GUID_ENCODER_QUALITY,
                    number_of_values: 1,
                    value_type: 4, // EncoderParameterValueTypeLong
                    value: (&q_val as *const u32).cast(),
                }],
            };

            let save_st = GdipSaveImageToStream(img_to_save, istream, &CLSID_JPEG, &enc_params);
            if !scaled_bmp.is_null() {
                GdipDisposeImage(scaled_bmp);
            }
            GdipDisposeImage(src_bmp);

            let mut jpeg_out = Vec::new();
            let res = if save_st == 0 {
                let mut hglobal: *mut c_void = null_mut();
                if GetHGlobalFromStream(istream, &mut hglobal) == 0 && !hglobal.is_null() {
                    let sz = GlobalSize(hglobal);
                    let ptr = GlobalLock(hglobal);
                    if !ptr.is_null() && sz > 0 {
                        let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), sz);
                        jpeg_out.extend_from_slice(slice);
                        GlobalUnlock(hglobal);
                    }
                }
                if jpeg_out.is_empty() {
                    Err("GDI+ produced empty JPEG".into())
                } else {
                    Ok(jpeg_out)
                }
            } else {
                Err(format!("GdipSaveImageToStream failed ({save_st})"))
            };

            // Release COM IStream (vtable slot 2 = IUnknown::Release)
            let vtbl = *(istream as *const *const extern "system" fn(*mut c_void) -> u32);
            let release = *vtbl.add(2);
            let _ = release(istream);
            res
        }
    }

    /// Captures a screen region `(left, top, width, height)` via GDI BitBlt and returns JPEG bytes.
    pub fn capture_screen_rect_jpeg(
        left: i32,
        top: i32,
        width: i32,
        height: i32,
        max_width: u32,
        quality: u8,
    ) -> Result<Vec<u8>, String> {
        if width <= 0 || height <= 0 {
            return Err("invalid capture rect".into());
        }
        unsafe {
            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return Err("GetDC(NULL) failed".into());
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(null_mut(), screen_dc);
                return Err("CreateCompatibleDC failed".into());
            }

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = width;
            bmi.bmiHeader.biHeight = -height; // top-down DIB
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut c_void = null_mut();
            let hbmp = CreateDIBSection(
                mem_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                null_mut(),
                0,
            );
            if hbmp.is_null() || bits.is_null() {
                DeleteDC(mem_dc);
                ReleaseDC(null_mut(), screen_dc);
                return Err("CreateDIBSection failed".into());
            }

            let old = SelectObject(mem_dc, hbmp);
            let blt_ok = BitBlt(mem_dc, 0, 0, width, height, screen_dc, left, top, SRCCOPY);
            let stride = (width as u32) * 4;
            let buf_len = (stride as usize) * (height as usize);
            let res = if blt_ok != 0 {
                let slice = std::slice::from_raw_parts(bits.cast::<u8>(), buf_len);
                encode_bgra_to_jpeg(slice, width as u32, height as u32, stride, max_width, quality)
            } else {
                Err("BitBlt failed".into())
            };

            SelectObject(mem_dc, old);
            DeleteObject(hbmp);
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
            res
        }
    }

    pub fn capture_local_screen_jpeg(
        max_width: u32,
        quality: u8,
    ) -> Result<(Vec<u8>, u32, u32), String> {
        let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        let jpg = capture_screen_rect_jpeg(0, 0, w, h, max_width, quality)?;
        Ok((jpg, w.max(0) as u32, h.max(0) as u32))
    }

    fn send_mouse(dx: i32, dy: i32, flags: u32, mouse_data: i32) {
        if (flags & MOUSEEVENTF_LEFTDOWN) != 0 {
            AI_MOUSE_HELD_MASK.fetch_or(1, Ordering::AcqRel);
        }
        if (flags & MOUSEEVENTF_LEFTUP) != 0 {
            AI_MOUSE_HELD_MASK.fetch_and(!1, Ordering::AcqRel);
        }
        if (flags & MOUSEEVENTF_RIGHTDOWN) != 0 {
            AI_MOUSE_HELD_MASK.fetch_or(2, Ordering::AcqRel);
        }
        if (flags & MOUSEEVENTF_RIGHTUP) != 0 {
            AI_MOUSE_HELD_MASK.fetch_and(!2, Ordering::AcqRel);
        }
        let inp = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn send_vk(vk: u16, key_up: bool) {
        let inp = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if key_up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn send_key_event(ev: KeyEvent) {
        let mut flags = 0u32;
        if !ev.is_down() {
            flags |= KEYEVENTF_KEYUP;
        }
        if (ev.flags & KEY_FLAG_EXTENDED) != 0 {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        let inp = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: ev.vk,
                    wScan: ev.scancode,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn send_unicode_unit(unit: u16) {
        let down = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0,
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let up = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0,
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let pair = [down, up];
        unsafe {
            SendInput(2, pair.as_ptr(), std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn release_local_all() {
        for vk in [
            VK_LCONTROL,
            VK_RCONTROL,
            VK_LSHIFT,
            VK_RSHIFT,
            VK_LMENU,
            VK_RMENU,
            VK_LWIN,
            VK_RWIN,
        ] {
            if is_vk_down(vk) {
                send_vk(vk, true);
            }
        }
        // Only release mouse buttons actually held by the AI!
        // Unconditionally emitting MOUSEEVENTF_RIGHTUP triggers Windows/Edge WM_CONTEXTMENU.
        let held = AI_MOUSE_HELD_MASK.swap(0, Ordering::AcqRel);
        let mut up_flags = 0u32;
        if (held & 1) != 0 && is_vk_down(VK_LBUTTON) {
            up_flags |= MOUSEEVENTF_LEFTUP;
        }
        if (held & 2) != 0 && is_vk_down(VK_RBUTTON) {
            up_flags |= MOUSEEVENTF_RIGHTUP;
        }
        if up_flags != 0 {
            send_mouse(0, 0, up_flags, 0);
        }
    }

    static TTS_CHILD: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);

    /// Stops any active Windows SAPI speech synthesis process immediately.
    pub fn stop_local_tts() {
        if let Some(mut child) = TTS_CHILD.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Speaks Korean text directly via Windows built-in SAPI (`Microsoft Heami Desktop`).
    /// Blocks until speech finishes (or cancelled via `stop_local_tts`) so callers can
    /// re-arm the microphone cleanly without echo!
    pub fn speak_local_tts_blocking(text: &str) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let clean = text.trim();
        if clean.is_empty() {
            return Ok(());
        }
        stop_local_tts();

        // Pass UTF-8 text via base64 env/arg (zero quoting or code-injection risk!)
        let b64 = crate::mobile_ws::base64_encode(clean.as_bytes());
        let ps_script = format!(
            "Add-Type -AssemblyName System.Speech; \
             $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
             $ko = $s.GetInstalledVoices() | Where-Object {{ $_.VoiceInfo.Culture.Name -like 'ko*' }} | Select-Object -First 1; \
             if ($ko) {{ $s.SelectVoice($ko.VoiceInfo.Name) }}; \
             $s.Rate = 1; \
             $txt = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}')); \
             $s.Speak($txt)"
        );

        let child = Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Windows TTS 실행 실패: {e}"))?;

        let pid = child.id();
        *TTS_CHILD.lock().unwrap() = Some(child);

        // Wait without holding the mutex so `stop_local_tts()` can kill it immediately!
        loop {
            let done = {
                let mut g = TTS_CHILD.lock().unwrap();
                match g.as_mut() {
                    Some(c) if c.id() == pid => match c.try_wait() {
                        Ok(Some(_)) => {
                            *g = None;
                            true
                        }
                        Ok(None) => false,
                        Err(_) => {
                            *g = None;
                            true
                        }
                    },
                    _ => true,
                }
            };
            if done {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        Ok(())
    }

    pub fn execute_local_action(act: &ParsedAiAction) -> String {
        execute_local_action_ex(act).0
    }

    /// Executes a local Windows action and optionally returns the resolved normalized click coordinates `(nx, ny)`.
    pub fn execute_local_action_ex(act: &ParsedAiAction) -> (String, Option<(f64, f64)>) {
        let dx = (act.x.clamp(0.0, 1.0) * 65535.0).round() as i32;
        let dy = (act.y.clamp(0.0, 1.0) * 65535.0).round() as i32;

        match act.action.as_str() {
            "click_element" => match act.element_id {
                Some(id) => match click_uia_element(id, act.double) {
                    Ok((msg, nx, ny)) => (msg, Some((nx, ny))),
                    Err(e) => (e, None),
                },
                None => ("click_element에 element_id가 없습니다.".into(), None),
            },
            "inspect_ui" => {
                let title_opt = if act.title.trim().is_empty() {
                    None
                } else {
                    Some(act.title.as_str())
                };
                match inspect_active_window_uia(title_opt) {
                    Ok(snap) => (snap.format_for_prompt(), None),
                    Err(e) => (format!("UI 스캔 실패: {e}"), None),
                }
            }
            "search_files" => match search_user_files(&act.query, &act.folder) {
                Ok(res) => (res, None),
                Err(e) => (e, None),
            },
            "open_path" => match open_local_path(&act.path) {
                Ok(res) => (res, None),
                Err(e) => (e, None),
            },
            "clipboard_read" => (clipboard_read_text(), None),
            "clipboard_write" => match clipboard_write_text(&act.text) {
                Ok(res) => (res, None),
                Err(e) => (e, None),
            },
            "focus_window" => match focus_window_by_title(&act.title) {
                Ok(msg) => (msg, None),
                Err(e) => (e, None),
            },
            "open_url" => {
                let u = act.url.trim();
                if u.starts_with("https://") || u.starts_with("http://") {
                    match shell_open(u) {
                        Ok(()) => {
                            thread::sleep(Duration::from_millis(450));
                            (format!("URL 열기: {u}"), None)
                        }
                        Err(e) => (e, None),
                    }
                } else {
                    ("허용되지 않은 URL 형식입니다 (http/https만 허용)".into(), None)
                }
            }
            "open_app" => match open_allowed_app(&act.app) {
                Ok(msg) => (msg, None),
                Err(e) => (e, None),
            },
            "move" => {
                send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
                (format!("이동 ({:.2}, {:.2})", act.x, act.y), Some((act.x, act.y)))
            }
            "click" => {
                send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
                thread::sleep(Duration::from_millis(20));
                send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTDOWN, 0);
                thread::sleep(Duration::from_millis(25));
                send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTUP, 0);
                thread::sleep(Duration::from_millis(40));
                let fg = unsafe { GetForegroundWindow() };
                if !fg.is_null() && !is_ignored_window_title(&hwnd_title(fg)) {
                    LAST_TARGET_HWND.store(fg as usize, Ordering::Release);
                }
                (format!("클릭 ({:.2}, {:.2})", act.x, act.y), Some((act.x, act.y)))
            }
            "double_click" => {
                send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
                for _ in 0..2 {
                    thread::sleep(Duration::from_millis(25));
                    send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTDOWN, 0);
                    thread::sleep(Duration::from_millis(20));
                    send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTUP, 0);
                }
                (format!("더블클릭 ({:.2}, {:.2})", act.x, act.y), Some((act.x, act.y)))
            }
            "right_click" => {
                send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
                thread::sleep(Duration::from_millis(20));
                send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_RIGHTDOWN, 0);
                thread::sleep(Duration::from_millis(25));
                send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_RIGHTUP, 0);
                (format!("우클릭 ({:.2}, {:.2})", act.x, act.y), Some((act.x, act.y)))
            }
            "scroll" => {
                send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
                let d = if act.delta == 0 { -240 } else { act.delta as i32 };
                send_mouse(0, 0, MOUSEEVENTF_WHEEL, d);
                (format!("스크롤 ({d})"), Some((act.x, act.y)))
            }
            "type" => {
                ensure_non_ai_foreground();
                for ch in act.text.chars() {
                    match ch {
                        '\n' => {
                            send_vk(VK_RETURN, false);
                            send_vk(VK_RETURN, true);
                        }
                        '\r' => {}
                        '\t' => {
                            send_vk(VK_TAB, false);
                            send_vk(VK_TAB, true);
                        }
                        _ => {
                            let mut buf = [0u16; 2];
                            for u in ch.encode_utf16(&mut buf).iter().copied() {
                                send_unicode_unit(u);
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(6));
                }
                (format!("입력: {}", act.text.replace('\n', "↵")), None)
            }
            "key" | "hotkey" | "press" => {
                ensure_non_ai_foreground();
                if let Some(evs) = key_name_to_events(&act.key) {
                    for ev in evs {
                        send_key_event(ev);
                        thread::sleep(Duration::from_millis(16));
                    }
                }
                (format!("키 입력: {}", act.key), None)
            }
            "key_sequence" => {
                ensure_non_ai_foreground();
                for k in &act.keys {
                    if let Some(evs) = key_name_to_events(k) {
                        for ev in evs {
                            send_key_event(ev);
                            thread::sleep(Duration::from_millis(14));
                        }
                    }
                    thread::sleep(Duration::from_millis(55));
                }
                (format!("연속 키: {}", act.keys.join(" → ")), None)
            }
            a if crate::gestures::is_gesture_action(a) => {
                let dummy_abort = std::sync::atomic::AtomicBool::new(false);
                match execute_local_gesture_batch(std::slice::from_ref(act), &dummy_abort) {
                    Ok(msg) => (msg, Some((act.x, act.y))),
                    Err(e) => (e, None),
                }
            }
            "wait" => {
                thread::sleep(Duration::from_millis(500));
                ("대기".into(), None)
            }
            _ => (act.message.clone(), None),
        }
    }

    struct WinLocalGestureDriver;

    impl crate::gestures::GestureDriver for WinLocalGestureDriver {
        fn key_event(&mut self, vk: u16, extended: bool, key_up: bool) {
            let mut flags = 0u32;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if key_up {
                flags |= KEYEVENTF_KEYUP;
            }
            let inp = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            unsafe {
                SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32);
            }
        }

        fn mouse_button(&mut self, btn: crate::gestures::MouseBtn, up: bool) {
            let flag = match (btn, up) {
                (crate::gestures::MouseBtn::Left, false) => MOUSEEVENTF_LEFTDOWN,
                (crate::gestures::MouseBtn::Left, true) => MOUSEEVENTF_LEFTUP,
                (crate::gestures::MouseBtn::Right, false) => MOUSEEVENTF_RIGHTDOWN,
                (crate::gestures::MouseBtn::Right, true) => MOUSEEVENTF_RIGHTUP,
            };
            send_mouse(0, 0, flag, 0);
        }

        fn mouse_move_abs(&mut self, nx: f64, ny: f64) {
            let dx = (nx.clamp(0.0, 1.0) * 65535.0).round() as i32;
            let dy = (ny.clamp(0.0, 1.0) * 65535.0).round() as i32;
            send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
        }

        fn mouse_move_rel(&mut self, dx: i32, dy: i32) {
            send_mouse(dx, dy, MOUSEEVENTF_MOVE, 0);
        }

        fn foreground_id(&self) -> usize {
            unsafe { GetForegroundWindow() as usize }
        }

        fn cursor_in_failsafe_corner(&self) -> bool {
            let mut pt = POINT { x: 100, y: 100 };
            if unsafe { GetCursorPos(&mut pt) } != 0 {
                pt.x <= 4 && pt.y <= 4
            } else {
                false
            }
        }
    }

    /// Executes a bounded batch of timed holds, drags, and relative mouse moves with RAII release.
    pub fn execute_local_gesture_batch(
        actions: &[ParsedAiAction],
        abort: &std::sync::atomic::AtomicBool,
    ) -> Result<String, String> {
        ensure_non_ai_foreground();
        let mut drv = WinLocalGestureDriver;
        let mut runner =
            crate::gestures::GestureRunner::new(&mut drv, abort, crate::gestures::MAX_BATCH_MS);
        let logs = runner.run_batch(actions)?;
        Ok(logs.join(" → "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_prompt_adapts_to_macos_and_windows() {
        let mac = desktop_system_prompt("macOS", Some("HUD 제외"), &[], None, true);
        assert!(mac.contains("Command(⌘)"));
        assert!(mac.contains("ctrl+space"));
        assert!(mac.contains("HUD 제외"));

        let win = desktop_system_prompt(
            "Windows ARM64",
            None,
            &["테트리스 임팩트 - Aside".into()],
            Some("[활성 창 UI 요소 (2개, 30ms)]\n[1] Button \"시작\" (500,500)"),
            false,
        );
        assert!(win.contains("focus_window"));
        assert!(win.contains("click_element"));
        assert!(win.contains("see_screen"));
        assert!(win.contains("테트리스 임팩트 - Aside"));
        assert!(win.contains("Button \"시작\""));
    }

    #[test]
    fn ws_client_frame_sets_mask_bit_and_roundtrips() {
        let payload = b"{\"type\":\"end\"}";
        let frame = encode_ws_client_frame(0x1, payload);
        assert_eq!(frame[0], 0x81);
        assert_eq!(frame[1], 0x80 | (payload.len() as u8));
        let mask = &frame[2..6];
        let unmasked: Vec<u8> = frame[6..]
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ mask[i & 3])
            .collect();
        assert_eq!(unmasked.as_slice(), payload);
    }

    #[cfg(windows)]
    #[test]
    fn open_local_path_blocks_scripts_and_system_dirs() {
        let err1 = local_win::open_local_path(r"C:\Windows\System32\cmd.exe").unwrap_err();
        assert!(err1.contains("허용되지 않은"));
        let err2 = local_win::open_local_path(r"C:\nonexistent_file_xyz_999.txt").unwrap_err();
        assert!(err2.contains("존재하지 않습니다"));
    }

    #[cfg(windows)]
    #[test]
    fn search_user_files_scans_quickly() {
        let res = local_win::search_user_files("", "downloads").unwrap();
        assert!(res.contains("파일 검색 결과"));
    }

    #[cfg(windows)]
    #[test]
    fn uia_worker_extracts_live_window_elements() {
        let snap1 = local_win::inspect_active_window_uia(None).unwrap();
        let snap2 = local_win::inspect_active_window_uia(None).unwrap();
        assert!(!snap2.window_title.is_empty());
        assert!(!snap2.elements.is_empty(), "expected real UIA elements on active window");
        assert!(snap1.elapsed_ms < 5000);
        assert!(snap2.elapsed_ms < 1500);
    }

    #[cfg(windows)]
    #[test]
    fn windows_gdiplus_encodes_solid_bgra_to_valid_jpeg() {
        // 64x36 solid blue BGRA image
        let mut bgra = vec![0u8; 64 * 36 * 4];
        for px in bgra.chunks_exact_mut(4) {
            px[0] = 220; // B
            px[1] = 100; // G
            px[2] = 30;  // R
            px[3] = 0;   // X (alpha 0 as from BitBlt)
        }
        let jpg = local_win::encode_bgra_to_jpeg(&bgra, 64, 36, 64 * 4, 32, 75).unwrap();
        assert!(jpg.len() > 200);
        assert_eq!(&jpg[..2], &[0xFF, 0xD8]); // SOI
        assert_eq!(&jpg[jpg.len() - 2..], &[0xFF, 0xD9]); // EOI
    }
}
