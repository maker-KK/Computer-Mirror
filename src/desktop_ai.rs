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
    build_chat_body_ex, parse_ai_action, ChatTurn, ParsedAiAction, CM_STEP_JSON_SCHEMA,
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

/// Returns the static, prefix-cache-friendly OS-aware system prompt for Computer Mirror Dive.
/// Per-step dynamic data (open windows, UIA list, screenshot state) belongs in the user prompt
/// via `desktop_dynamic_context_block` so local KV prefix caches hit 85%+ across turns!
pub fn desktop_static_system_prompt(target_os: &str, hud_hint: Option<&str>) -> String {
    desktop_static_system_prompt_ex(target_os, true, hud_hint)
}

/// Mode-aware variant of `desktop_static_system_prompt`:
/// - `has_local_tools = true`: local Windows desktop mode (full UIA `click_element`, `focus_window`, `search_files`, etc.).
/// - `has_local_tools = false`: remote viewer mode (`mode=viewer` / `mode=remote:*`) where only remote
///   screen vision + keyboard/mouse + `open_app` / `open_url` are available (never advertises unavailable UIA tools!).
pub fn desktop_static_system_prompt_ex(
    target_os: &str,
    has_local_tools: bool,
    hud_hint: Option<&str>,
) -> String {
    let os_lower = target_os.to_ascii_lowercase();
    let hud_line = match hud_hint {
        Some(h) if !h.trim().is_empty() => {
            if crate::i18n::is_korean() {
                format!("\n주의: {h}")
            } else {
                format!("\nNote: {h}")
            }
        }
        _ => String::new(),
    };

    if !has_local_tools {
        if !crate::i18n::is_korean() {
            let os_hint = if os_lower.contains("mac") || os_lower.contains("darwin") {
                "Target is a remote macOS PC controlled via viewer screen & keyboard/mouse (ctrl maps to Cmd). Use open_app (Spotlight), open_url, click(x,y), type, key, scroll, callout, done."
            } else {
                "Target is a remote Windows PC controlled via viewer screen & keyboard/mouse (NO local UIA tree or window list — NEVER call click_element, focus_window, search_files, open_path, or clipboard_read).\n\
1. To open or switch to an app (Notepad, Paint, Aside Browser, Chrome, KakaoTalk, etc.), ALWAYS use open_app (runs Win+R or Start Menu search directly on the remote PC!).\n\
2. Note: Korean \"어사이드\" / \"어서이드\" refers to the \"Aside\" browser app ({\"action\":\"open_app\",\"app\":\"Aside\"}), NOT a sidebar toggle! \"그림판\" = \"mspaint\", \"메모장\" = \"notepad\".\n\
3. To open a website, use open_url. To click visible buttons or taskbar icons, use click(x,y) on the 0..1000 grid. Use alt+tab / win+tab to switch windows if needed."
            };
            return format!(
                "\
You are the Computer Mirror Dive AI agent controlling a remote PC quickly and accurately via live video and keyboard/mouse.
Output EXACTLY ONE JSON object and nothing else (no markdown code fences or extra prose).
{os_hint}{hud_line}
Allowed actions:
- \"open_app\": {{\"action\":\"open_app\",\"app\":\"notepad|mspaint|Aside|chrome|msedge|calc|explorer|KakaoTalk|...\",\"thought\":\"...\"}} (launches/focuses app on remote PC via Win+R or Start Menu search)
- \"open_url\": {{\"action\":\"open_url\",\"url\":\"https://...\",\"thought\":\"...\"}} (opens URL directly on remote PC)
- \"click\" / \"double_click\" / \"right_click\": {{\"action\":\"click\",\"x\":500,\"y\":500,\"thought\":\"...\"}}
- \"drag\": {{\"action\":\"drag\",\"x\":200,\"y\":300,\"x2\":700,\"y2\":300,\"duration_ms\":350,\"thought\":\"...\"}}
- \"type\": {{\"action\":\"type\",\"text\":\"text to type (use \\n for Enter)\",\"thought\":\"...\"}}
- \"key\": {{\"action\":\"key\",\"key\":\"enter|esc|tab|space|alt+tab|win+tab|ctrl+l|ctrl+t|ctrl+w|win+d\",\"thought\":\"...\"}}
- \"key_sequence\": {{\"action\":\"key_sequence\",\"keys\":[\"left\",\"up\",\"space\"],\"thought\":\"...\"}}
- \"scroll\": {{\"action\":\"scroll\",\"x\":500,\"y\":500,\"delta\":-360,\"thought\":\"...\"}}
- \"wait\": {{\"action\":\"wait\",\"duration_ms\":400,\"thought\":\"...\"}}
- \"see_screen\": {{\"action\":\"see_screen\",\"thought\":\"Checking the screen\"}}
- \"callout\" / \"annotate\": {{\"action\":\"callout\",\"x\":500,\"y\":400,\"label\":\"Info\",\"message\":\"Concise 1-3 sentence grounded explanation\",\"thought\":\"...\"}}
- \"done\": {{\"action\":\"done\",\"message\":\"Natural 1-2 sentence report for the user\"}}
Coordinate rule: x, y are integers 0..1000 (top-left 0,0 to bottom-right 1000,1000).
Conversation rule:
- If [Live User Steering] appears, it immediately supersedes earlier plans.
- When finished or answering a question, immediately return \"done\" with a non-empty \"message\"."
            );
        }

        let os_hint = if os_lower.contains("mac") || os_lower.contains("darwin") {
            "대상은 원격 macOS PC입니다(원격 뷰어 화면 + 키보드/마우스 제어, ctrl은 Cmd로 자동 매핑). open_app(Spotlight), open_url, click(x,y), type, key, scroll, callout, done을 사용하세요."
        } else {
            "대상은 원격 Windows PC입니다(원격 뷰어 화면 + 키보드/마우스 제어 모드 — 로컬 UIA 요소 번호나 창 목록이 없으므로 click_element·focus_window·search_files·open_path·clipboard_read는 절대 사용하지 마세요!).\n\
1. 앱 실행·전환(메모장, 그림판, Aside 브라우저, 크롬, 카카오톡 등)은 반드시 open_app을 사용하세요(원격 PC에서 Win+R 또는 시작 메뉴 검색으로 즉시 실행됩니다).\n\
2. 중요: 사용자가 \"어사이드\"/\"어서이드\"/\"어싸이드\"라고 말하면 사이드바가 아니라 **Aside 브라우저 앱**({{\"action\":\"open_app\",\"app\":\"Aside\"}})입니다! \"그림판\"은 \"mspaint\", \"메모장\"은 \"notepad\"입니다.\n\
3. 웹페이지 열기는 open_url, 화면 버튼·작업표시줄 아이콘은 click(x,y)(0~1000 좌표), 열린 창 전환은 작업표시줄 클릭 또는 alt+tab·win+tab을 사용하세요."
        };
        return format!(
            "\
당신은 원격 PC 화면을 실시간으로 보면서 음성·대화 맥락에 맞춰 빠르고 정확하게 조작하는 Computer Mirror Dive AI 에이전트입니다.
반드시 JSON 객체 하나만 출력하세요 (마크다운 코드펜스나 부가 설명 금지).
{os_hint}{hud_line}
허용 action:
- \"open_app\": {{\"action\":\"open_app\",\"app\":\"notepad|mspaint|Aside|chrome|msedge|calc|explorer|카카오톡|...\",\"thought\":\"...\"}} (원격 PC에서 Win+R 또는 시작 메뉴 검색으로 앱 실행)
- \"open_url\": {{\"action\":\"open_url\",\"url\":\"https://...\",\"thought\":\"...\"}} (원격 PC에서 URL 바로 열기)
- \"click\" / \"double_click\" / \"right_click\": {{\"action\":\"click\",\"x\":500,\"y\":500,\"thought\":\"...\"}}
- \"drag\": {{\"action\":\"drag\",\"x\":200,\"y\":300,\"x2\":700,\"y2\":300,\"duration_ms\":350,\"thought\":\"...\"}}
- \"type\": {{\"action\":\"type\",\"text\":\"입력할 텍스트(엔터 포함 시 \\n)\",\"thought\":\"...\"}}
- \"key\": {{\"action\":\"key\",\"key\":\"enter|esc|tab|space|alt+tab|win+tab|ctrl+l|ctrl+t|ctrl+w|win+d\",\"thought\":\"...\"}}
- \"key_sequence\": {{\"action\":\"key_sequence\",\"keys\":[\"left\",\"up\",\"space\"],\"thought\":\"...\"}}
- \"scroll\": {{\"action\":\"scroll\",\"x\":500,\"y\":500,\"delta\":-360,\"thought\":\"...\"}}
- \"wait\": {{\"action\":\"wait\",\"duration_ms\":400,\"thought\":\"...\"}}
- \"see_screen\": {{\"action\":\"see_screen\",\"thought\":\"화면 확인\"}}
- \"callout\" / \"annotate\": {{\"action\":\"callout\",\"x\":500,\"y\":400,\"label\":\"화면 설명\",\"message\":\"실제 화면 내용을 근거로 60~140자 한국어 핵심 설명\",\"thought\":\"...\"}}
- \"done\": {{\"action\":\"done\",\"message\":\"사용자에게 보고할 자연스러운 한국어 1~2문장\"}}
좌표 규칙: click 등의 x, y는 왼쪽 위 (0, 0) ~ 오른쪽 아래 (1000, 1000) 정규화 정수 좌표로 대상 정중앙을 지정하고 thought는 짧게 쓰세요.
대화 규칙:
- [실시간 사용자 방향 수정]이 있으면 이전 계획보다 최우선으로 즉시 반영하세요.
- 목표가 끝났거나 단순 질문·설명이라면 즉시 \"done\"으로 답하고 \"message\"를 비워 두지 마세요."
        );
    }

    if !crate::i18n::is_korean() {
        let os_hint = if os_lower.contains("mac") || os_lower.contains("darwin") {
            "\
Target OS is macOS. The remote control protocol maps \"ctrl\" automatically to macOS Command(⌘).
Prefer keyboard shortcuts over pixel clicking:
- Launch app: {\"action\":\"key\",\"key\":\"ctrl+space\"} (Spotlight) -> next step {\"action\":\"type\",\"text\":\"Chrome\\n\"}
- Browser address bar: \"ctrl+l\", new tab: \"ctrl+t\", close tab: \"ctrl+w\", switch window: \"ctrl+tab\", copy/paste: \"ctrl+c\"/\"ctrl+v\""
        } else if os_lower.contains("linux") || os_lower.contains("ubuntu") {
            "\
Target OS is Ubuntu Linux. Prefer keyboard shortcuts over pixel clicking:
- Browser address bar: \"ctrl+l\", new tab: \"ctrl+t\", close tab: \"ctrl+w\", switch window: \"alt+tab\""
        } else {
            "\
Target OS is Windows. Follow Skydive principles to choose the fastest, most accurate tool:
1. Numbered tags [1], [2], ... drawn on the screenshot match [Active Window UI Elements] 1:1. Always prefer click_element(element_id) over guessing coordinates!
2. If the requested app, game, or window is already in [Open Windows], switch to it immediately with focus_window!
3. To find or open files, use search_files -> open_path instead of clicking File Explorer!
4. Use clipboard_read / clipboard_write for clipboard tasks!
5. Use open_url for websites and open_app (with Start Menu search) for launching apps!"
        };

        let hud_line = match hud_hint {
            Some(h) if !h.trim().is_empty() => format!("\nNote: {h}"),
            _ => String::new(),
        };

        return format!(
            "\
You are the Computer Mirror Dive AI agent controlling the user's PC quickly and accurately with full voice and multi-turn conversation awareness.
Output EXACTLY ONE JSON object and nothing else (no markdown code fences or extra prose).
{os_hint}{hud_line}
Allowed actions:
- \"click_element\": {{\"action\":\"click_element\",\"element_id\":3,\"double\":false,\"thought\":\"...\"}} (exact click on numbered UI element — highest priority!)
- \"inspect_ui\": {{\"action\":\"inspect_ui\",\"title\":\"optional window title substring\",\"thought\":\"...\"}} (refresh UI element tree)
- \"focus_window\": {{\"action\":\"focus_window\",\"title\":\"window title substring\",\"thought\":\"...\"}} (switch immediately to an already open window)
- \"search_files\": {{\"action\":\"search_files\",\"query\":\"query (empty for recent files)\",\"folder\":\"downloads|desktop|documents|onedrive|all\",\"thought\":\"...\"}} (fast file search)
- \"open_path\": {{\"action\":\"open_path\",\"path\":\"C:\\\\Users\\\\...\",\"thought\":\"...\"}} (open found file or folder)
- \"open_url\": {{\"action\":\"open_url\",\"url\":\"https://...\",\"thought\":\"...\"}} (open URL directly)
- \"open_app\": {{\"action\":\"open_app\",\"app\":\"chrome|msedge|notepad|calc|explorer|excel|...\",\"thought\":\"...\"}} (launch app via Start Menu search)
- \"clipboard_read\": {{\"action\":\"clipboard_read\",\"thought\":\"...\"}}
- \"clipboard_write\": {{\"action\":\"clipboard_write\",\"text\":\"text to copy\",\"thought\":\"...\"}}
- \"see_screen\": {{\"action\":\"see_screen\",\"thought\":\"Checking the screen directly\"}} (request fresh screenshot when visual context is needed)
- \"click\" / \"double_click\" / \"right_click\": {{\"action\":\"click\",\"x\":500,\"y\":500,\"thought\":\"...\"}}
- \"drag\": {{\"action\":\"drag\",\"x\":200,\"y\":300,\"x2\":700,\"y2\":300,\"duration_ms\":350,\"thought\":\"...\"}}
- \"key_hold\" / \"mouse_hold\" / \"mouse_move_relative\": {{\"action\":\"key_hold\",\"key\":\"w\",\"duration_ms\":600,\"thought\":\"...\"}} / {{\"action\":\"mouse_move_relative\",\"dx\":300,\"dy\":0,\"duration_ms\":150,\"thought\":\"...\"}} (auto-released on focus loss)
- \"actions\" batch: chain timed holds/moves/drags in one turn (total <= 16s): {{\"actions\":[{{\"act\":\"key_down\",\"key\":\"w\"}},{{\"act\":\"wait\",\"ms\":500}},{{\"act\":\"key_up\",\"key\":\"w\"}}]}}
- \"callout\" / \"annotate\": {{\"action\":\"callout\",\"x\":500,\"y\":400,\"label\":\"Key button\",\"message\":\"Concise 1-3 sentence grounded English explanation\",\"thought\":\"...\"}}
- \"type\": {{\"action\":\"type\",\"text\":\"text to type (use \\n for Enter)\",\"thought\":\"...\"}}
- \"key\": {{\"action\":\"key\",\"key\":\"left|right|up|down|space|enter|esc|ctrl+l|ctrl+t|win+r\",\"thought\":\"...\"}}
- \"key_sequence\": {{\"action\":\"key_sequence\",\"keys\":[\"left\",\"left\",\"up\",\"space\"],\"thought\":\"...\"}}
- \"scroll\": {{\"action\":\"scroll\",\"x\":500,\"y\":500,\"delta\":-360,\"thought\":\"...\"}}
- \"wait\": {{\"action\":\"wait\",\"duration_ms\":400,\"thought\":\"...\"}}
- \"done\": {{\"action\":\"done\",\"message\":\"Natural 1-2 sentence English report for the user\"}}
Multi-step ledger (optional): for multi-step tasks maintain \"plan\" (2-4 goals), \"completed\", and \"next_step\", returning \"done\" only when all steps are finished on screen.
Explanation rule: for \"what is this / explain / summarize\" questions, give a concrete, grounded 1-3 sentence English explanation of actual visible text/icons/features in callout or done.message — never empty filler like \"Done\".
Coordinate rule: x, y for click etc. are integer coordinates normalized from top-left (0, 0) to bottom-right (1000, 1000) targeting the center of the button/icon; keep thought brief.
Safety rule: if an app is already in [Open Windows], use focus_window instead of open_app. Only close a window (alt+f4/close) at most once when that requested app is actively focused; never close unrelated apps.
Conversation rule:
- Follow references to previous turns (\"open that\", \"the first file\", \"the one next to it\").
- If [Live User Steering] appears, it immediately supersedes any earlier plan or pending step — obey the latest user correction on the current screen.
- Reply in English (or match the user's language if they write in Korean). When finished or answering a question, immediately return \"done\" with a non-empty \"message\"."
        );
    }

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
1. 스크린샷 위에 표시된 번호 태그 [1], [2], ...는 [활성 창 UI 요소]의 번호와 1:1로 일치합니다. 해당 요소를 클릭할 때는 좌표 추측 대신 반드시 click_element(element_id)를 사용하세요!
2. 요청한 앱·게임·창이 [열려 있는 창 목록]에 이미 있으면 focus_window로 즉시 전환하세요!
3. 파일 찾기·열기 요청은 탐색기를 클릭하지 말고 search_files -> open_path로 0.1초 만에 처리하세요!
4. 클립보드 확인·복사는 clipboard_read / clipboard_write를 사용하세요!
5. 웹페이지 열기는 open_url, 앱 실행은 open_app(시작 메뉴 자동 검색 지원)을 사용하세요!"
    };

    let hud_line = match hud_hint {
        Some(h) if !h.trim().is_empty() => format!("\n주의: {h}"),
        _ => String::new(),
    };

    format!(
        "\
당신은 사용자의 PC를 음성·대화 맥락까지 완벽히 이해해 빠르고 정확하게 조작하는 Computer Mirror Dive AI 에이전트입니다.
반드시 JSON 객체 하나만 출력하세요 (마크다운 코드펜스나 부가 설명 금지).
{os_hint}{hud_line}
허용 action:
- \"click_element\": {{\"action\":\"click_element\",\"element_id\":3,\"double\":false,\"thought\":\"...\"}} (스크린샷 번호표 및 UI 요소 목록의 [번호] 정확 클릭 — 최우선!)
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
좌표 규칙: click 등의 x, y는 왼쪽 위 (0, 0) ~ 오른쪽 아래 (1000, 1000) 정규화 정수 좌표로 대상 버튼·아이콘의 정중앙을 지정하고, thought는 15자 이내 핵심 이유만 짧게 쓰세요.
안전 규칙: 이미 [열려 있는 창 목록]에 있는 앱은 open_app 대신 focus_window로 전환하세요. alt+f4·창 닫기는 요청한 앱 창이 실제 활성 상태일 때만 최대 1회 수행하고 다른 앱은 절대 닫지 마세요.
대화 규칙:
- 이전 대화 맥락(\"그거 열어줘\", \"첫 번째 파일 이름\", \"옆에 거\")을 이어서 이해하세요.
- [실시간 사용자 방향 수정]이 있으면 이전 계획·남은 단계보다 최우선으로 즉시 반영해 현재 화면 기준으로 수정 수행하세요.
- 목표가 끝났거나 단순 질문·설명이라면 즉시 \"done\"으로 답하고 \"message\"를 비워 두지 마세요."
    )
}

/// Formats per-step dynamic window list, UIA element tree, and visual state for the `user` message.
pub fn desktop_dynamic_context_block(
    open_windows: &[String],
    uia_summary: Option<&str>,
    has_screenshot: bool,
    has_som: bool,
) -> String {
    let mut out = String::new();
    if !open_windows.is_empty() {
        out.push_str(crate::i18n::tr("\n[Open Windows]", "\n[열려 있는 창 목록]"));
        for w in open_windows.iter().take(12) {
            out.push_str("\n- ");
            out.push_str(w);
        }
    }
    if let Some(u) = uia_summary {
        if !u.trim().is_empty() {
            out.push('\n');
            out.push_str(u);
        }
    }
    if has_screenshot {
        if has_som {
            out.push_str(crate::i18n::tr(
                "\n[Screen State] Live screenshot attached (with Set-of-Mark numbered tags). Prefer click_element(element_id) for any visible tag.",
                "\n[화면 상태] 최신 실시간 스크린샷(Set-of-Mark 번호표 표시됨)이 첨부되어 있습니다. 보이는 번호표를 클릭하려면 click_element(element_id)를 최우선 사용하세요.",
            ));
        } else {
            out.push_str(crate::i18n::tr(
                "\n[Screen State] Live screenshot is attached.",
                "\n[화면 상태] 최신 실시간 스크린샷이 첨부되어 있습니다.",
            ));
        }
    } else {
        out.push_str(crate::i18n::tr(
            "\n[Screen State] Fast UIA text mode (no screenshot attached). For games, canvas, visual inspection, or buttons missing from the UI list, return {\"action\":\"see_screen\",\"thought\":\"Checking the screen\"} to request a live screenshot.",
            "\n[화면 상태] 빠른 UIA 텍스트 모드입니다(스크린샷 미첨부). 게임·그림·캔버스·시각 확인이나 UI 요소 목록에 없는 버튼을 눌러야 하면 즉시 {\"action\":\"see_screen\",\"thought\":\"화면을 확인하겠습니다\"}를 반환해 실시간 화면을 요청하세요.",
        ));
    }
    out
}

/// Returns Skydive-grade OS-aware, UIA-first, Multi-Turn Computer-Use system prompt (combined form).
pub fn desktop_system_prompt(
    target_os: &str,
    hud_hint: Option<&str>,
    open_windows: &[String],
    uia_summary: Option<&str>,
    has_screenshot: bool,
) -> String {
    let base = desktop_static_system_prompt(target_os, hud_hint);
    let dyn_block = desktop_dynamic_context_block(open_windows, uia_summary, has_screenshot, false);
    format!("{base}{dyn_block}")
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
    fn capture_snapshot_jpeg_sized(&self, _max_width: u32) -> Result<Vec<u8>, String> {
        self.capture_snapshot_jpeg()
    }
    fn execute_action(&self, act: &ParsedAiAction) -> Result<String, String>;
    fn release_all(&self);
    fn set_overlay_banner(&self, text: &str);
}

fn parse_snapshot_max_width(query: Option<&str>) -> u32 {
    query
        .and_then(|q| {
            q.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                if k == "max_width" {
                    v.parse::<u32>().ok()
                } else {
                    None
                }
            })
        })
        .unwrap_or(960)
        .clamp(640, 1920)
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

    let (route, query_opt) = match req.path.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (req.path.as_str(), None),
    };
    match (req.method.as_str(), route) {
        ("GET", "/info") => write_json_response(&mut stream, "200 OK", &handler.info_json()),
        ("GET", "/snapshot.jpg") => {
            let max_width = parse_snapshot_max_width(query_opt);
            match handler.capture_snapshot_jpeg_sized(max_width) {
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
            }
        }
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

pub fn format_bridge_action_json(act: &ParsedAiAction) -> String {
    let mut keys_json = String::from("[");
    for (i, k) in act.keys.iter().enumerate() {
        if i > 0 {
            keys_json.push(',');
        }
        keys_json.push('"');
        keys_json.push_str(&json_escape(k));
        keys_json.push('"');
    }
    keys_json.push(']');
    format!(
        "{{\"action\":\"{}\",\"x\":{:.5},\"y\":{:.5},\"x2\":{:.5},\"y2\":{:.5},\"dx\":{},\"dy\":{},\"duration_ms\":{},\"button\":\"{}\",\"label\":\"{}\",\"double\":{},\"text\":\"{}\",\"key\":\"{}\",\"keys\":{keys_json},\"app\":\"{}\",\"url\":\"{}\",\"title\":\"{}\",\"query\":\"{}\",\"folder\":\"{}\",\"path\":\"{}\",\"delta\":{},\"thought\":\"{}\",\"message\":\"{}\"}}",
        json_escape(&act.action),
        act.x,
        act.y,
        act.x2,
        act.y2,
        act.dx,
        act.dy,
        act.duration_ms,
        json_escape(&act.button),
        json_escape(&act.label),
        act.double,
        json_escape(&act.text),
        json_escape(&act.key),
        json_escape(&act.app),
        json_escape(&act.url),
        json_escape(&act.title),
        json_escape(&act.query),
        json_escape(&act.folder),
        json_escape(&act.path),
        act.delta,
        json_escape(&act.thought),
        json_escape(&act.message),
    )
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

    pub fn snapshot_jpeg_sized(&self, max_width: u32) -> Result<Vec<u8>, String> {
        let mw = max_width.clamp(640, 1920);
        let path = format!("/snapshot.jpg?max_width={mw}");
        loopback_http_request(self.port, "GET", &path, &self.token, None, 4000).map_err(|e| {
            format!(
                "{}: {e}",
                crate::i18n::tr("Viewer screen snapshot error", "뷰어 화면 스냅샷 오류")
            )
        })
    }

    pub fn snapshot_jpeg(&self) -> Result<Vec<u8>, String> {
        self.snapshot_jpeg_sized(960)
    }

    pub fn execute_action(&self, act: &ParsedAiAction) -> Result<String, String> {
        let payload = format_bridge_action_json(act);
        let resp = loopback_http_request(
            self.port,
            "POST",
            "/action",
            &self.token,
            Some(payload.as_bytes()),
            3000,
        )
        .map_err(|e| {
            format!(
                "{}: {e}",
                crate::i18n::tr("Viewer input execution error", "뷰어 입력 실행 오류")
            )
        })?;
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

/// Best-effort unload of the previously selected local Basalt server when switching presets
/// to a different loopback port so two large models do not collide in unified memory / commit charge.
pub fn try_unload_local_basalt_switch(old_url: &str, new_url: &str, api_key_file: &std::path::Path) {
    let Some(old_port) = extract_loopback_port(old_url) else {
        return;
    };
    if Some(old_port) == extract_loopback_port(new_url) {
        return;
    }
    let api_key = std::env::var("CM_LLM_API_KEY")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fs::read_to_string(api_key_file)
                .ok()
                .map(|s| s.trim().to_owned())
        })
        .unwrap_or_default();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, old_port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(2500)));
    let auth_hdr = if api_key.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {api_key}\r\n")
    };
    let req = format!(
        "POST /v1/unload HTTP/1.1\r\nHost: 127.0.0.1:{old_port}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n{auth_hdr}Connection: close\r\n\r\n{{}}"
    );
    let _ = stream.write_all(req.as_bytes());
    let _ = stream.flush();
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmPreset {
    pub name: String,
    pub url: String,
    pub model: String,
}

/// Loads user-defined local LLM presets from `%APPDATA%\ComputerMirror\llm-presets.json`
/// (falling back to `<exe_dir>\llm-presets.json` for portable installs).
/// Keeps the public repository free of personal ports or model paths.
pub fn load_llm_presets() -> Vec<LlmPreset> {
    let mut candidates = vec![config_dir().join("llm-presets.json")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("llm-presets.json"));
        }
    }
    for path in candidates {
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Some(JsonVal::Arr(items)) = parse_json(&raw) {
                let mut out = Vec::new();
                for item in items {
                    let Some(url) = item.get_str("url").map(str::trim).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let Some(model) = item.get_str("model").map(str::trim).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let name = item
                        .get_str("name")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(model);
                    out.push(LlmPreset {
                        name: name.to_owned(),
                        url: url.to_owned(),
                        model: model.to_owned(),
                    });
                }
                if !out.is_empty() {
                    return out;
                }
            }
        }
    }
    vec![LlmPreset {
        name: "Local OpenAI-Compatible (Default)".into(),
        url: env_or("CM_LLM_SMART_URL", "http://127.0.0.1:8080/v1/chat/completions"),
        model: env_or("CM_LLM_SMART_MODEL", "local-smart"),
    }]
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
    pub fast_reasoning_budget: u32,
    pub complex_reasoning_budget: u32,
    pub always_vision: bool,
    pub set_of_mark: bool,
    pub vision_max_width: u32,
    pub vad_silence_ms: u32,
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
            fast_reasoning_budget: 28,
            complex_reasoning_budget: 72,
            always_vision: true,
            set_of_mark: true,
            vision_max_width: 960,
            vad_silence_ms: 750,
        }
    }
}

pub struct DesktopVisionClient {
    pub cfg: Mutex<DesktopVisionConfig>,
    gateway_cookie: Mutex<Option<String>>,
    schema_unsupported_urls: Mutex<Vec<String>>,
}

impl DesktopVisionClient {
    pub fn reset_schema_cache(&self) {
        self.schema_unsupported_urls.lock().unwrap().clear();
    }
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
        self.plan_step_structured_abortable(
            sys_prompt,
            history,
            user_prompt,
            jpeg_bytes,
            profile,
            complex_plan,
            || false,
        )
    }

    /// Abortable variant of `plan_step_structured` that cancels in-flight local LLM HTTP
    /// inference within ~100 ms when `should_abort()` triggers (voice `Stop`, `LiveSteer`,
    /// or `ReplaceTask` preemption). Never falls through to backup models once aborted.
    #[allow(clippy::too_many_arguments)]
    pub fn plan_step_structured_abortable<F>(
        &self,
        sys_prompt: &str,
        history: &[ChatTurn],
        user_prompt: &str,
        jpeg_bytes: Option<&[u8]>,
        profile: &str,
        complex_plan: bool,
        mut should_abort: F,
    ) -> Result<(String, String, u128), String>
    where
        F: FnMut() -> bool,
    {
        if should_abort() {
            return Err(crate::mobile_ai::DUPLEX_ABORT_ERR.to_owned());
        }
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

            let route_params = |model: &str, is_fast_slot: bool, is_acc_slot: bool| -> (&str, Option<u32>, u32) {
                let low = model.to_ascii_lowercase();
                // Agent-Venus defaults to xhigh reasoning; cap to "low" for fast GUI step latency.
                let force_low_think =
                    low.contains("glimmer") || low.contains("mistral") || low.contains("venus");
                let want_complex = complex_plan || is_acc_slot;
                if force_low_think {
                    if want_complex && !is_fast_slot {
                        ("low", Some(cfg.complex_reasoning_budget.max(48)), 480u32)
                    } else {
                        ("low", Some(cfg.fast_reasoning_budget.max(16)), 280u32)
                    }
                } else if !want_complex && (cfg.fast_reasoning_budget == 0 || is_fast_slot) {
                    ("none", None, 280u32)
                } else if want_complex {
                    ("low", Some(cfg.complex_reasoning_budget.max(32)), 460u32)
                } else {
                    ("low", Some(cfg.fast_reasoning_budget.max(16)), 300u32)
                }
            };
            let (s_eff, s_bud, s_max) = route_params(&cfg.local_smart_model, false, false);
            let (f_eff, f_bud, f_max) = route_params(&cfg.local_fast_model, true, false);
            let (a_eff, a_bud, a_max) = route_params(&cfg.local_accurate_model, false, true);
            let smart = (&cfg.local_smart_url, &cfg.local_smart_model, s_eff, s_bud, s_max);
            let fast = (&cfg.local_fast_url, &cfg.local_fast_model, f_eff, f_bud, f_max);
            let accurate = (&cfg.local_accurate_url, &cfg.local_accurate_model, a_eff, a_bud, a_max);

            let order = match prof {
                "fast" => [fast, smart, accurate],
                "accurate" => [accurate, smart, fast],
                _ => [smart, fast, accurate],
            };

            let strict_schema = std::env::var("CM_LLM_STRICT_SCHEMA")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            let extract_content = |raw: &str| -> Option<String> {
                parse_json(raw).and_then(|v| {
                    v.get("choices")
                        .and_then(JsonVal::as_arr)
                        .and_then(|a| a.first())
                        .and_then(|c| c.get("message"))
                        .and_then(|m| m.get_str("content"))
                        .map(str::to_owned)
                })
            };

            let t0 = Instant::now();
            let mut tried_urls: Vec<String> = Vec::new();
            let mut last_local_err: Option<String> = None;
            for (url, model, effort, budget, max_tok) in order {
                if should_abort() {
                    return Err(crate::mobile_ai::DUPLEX_ABORT_ERR.to_owned());
                }
                if tried_urls.iter().any(|u| u == url) {
                    continue;
                }
                tried_urls.push(url.clone());
                let use_schema = !self
                    .schema_unsupported_urls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|u| u == url);
                let schema_opt = if use_schema {
                    if strict_schema {
                        Some(CM_STEP_JSON_SCHEMA)
                    } else {
                        Some("json_object")
                    }
                } else {
                    None
                };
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
                let resp = match crate::mobile_ai::post_local_openai_chat_abortable(
                    url,
                    &api_key,
                    &body,
                    &mut should_abort,
                ) {
                    Ok(raw) => Ok(raw),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        return Err(crate::mobile_ai::DUPLEX_ABORT_ERR.to_owned());
                    }
                    Err(e)
                        if use_schema
                            && (e.to_string().contains(" 400")
                                || e.to_string().contains(" 422")
                                || e.to_string().contains("json_schema")
                                || e.to_string().contains("response_format")) =>
                    {
                        {
                            let mut unsupported = self.schema_unsupported_urls.lock().unwrap();
                            if !unsupported.iter().any(|u| u == url) {
                                unsupported.push(url.clone());
                            }
                        }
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
                        match crate::mobile_ai::post_local_openai_chat_abortable(
                            url,
                            &api_key,
                            &fallback_body,
                            &mut should_abort,
                        ) {
                            Err(ie) if ie.kind() == io::ErrorKind::Interrupted => {
                                return Err(crate::mobile_ai::DUPLEX_ABORT_ERR.to_owned());
                            }
                            other => other,
                        }
                    }
                    Err(e) => Err(e),
                };
                match resp {
                    Ok(raw) => {
                        if should_abort() {
                            return Err(crate::mobile_ai::DUPLEX_ABORT_ERR.to_owned());
                        }
                        if let Some(content) = extract_content(&raw) {
                            let trimmed = content.trim();
                            if use_schema && parse_json(trimmed).is_none() {
                                {
                                    let mut unsupported = self.schema_unsupported_urls.lock().unwrap();
                                    if !unsupported.iter().any(|u| u == url) {
                                        unsupported.push(url.clone());
                                    }
                                }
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
                                match crate::mobile_ai::post_local_openai_chat_abortable(
                                    url,
                                    &api_key,
                                    &fallback_body,
                                    &mut should_abort,
                                ) {
                                    Ok(retry_raw) => {
                                        if let Some(retry_content) = extract_content(&retry_raw) {
                                            let llm_ms = t0.elapsed().as_millis();
                                            return Ok((retry_content.trim().to_owned(), model.clone(), llm_ms));
                                        }
                                    }
                                    Err(ie) if ie.kind() == io::ErrorKind::Interrupted => {
                                        return Err(crate::mobile_ai::DUPLEX_ABORT_ERR.to_owned());
                                    }
                                    Err(_) => {}
                                }
                            }
                            let llm_ms = t0.elapsed().as_millis();
                            return Ok((trimmed.to_owned(), model.clone(), llm_ms));
                        } else {
                            last_local_err = Some(format!(
                                "{model}: {}",
                                crate::i18n::tr("empty or unparseable response", "빈 응답 또는 파싱 불가")
                            ));
                        }
                    }
                    Err(e) => {
                        last_local_err = Some(format!("{model}: {e}"));
                    }
                }
            }
            if cfg.gateway_url.trim().is_empty() {
                if let Some(err) = last_local_err {
                    return Err(format!(
                        "{} ({err})",
                        crate::i18n::tr("Local LLM error", "로컬 LLM 오류")
                    ));
                }
            }
        }

        if should_abort() {
            return Err(crate::mobile_ai::DUPLEX_ABORT_ERR.to_owned());
        }

        // 2. Remote HTTPS Gateway fallback (zero-PIN over private VPN; optional PIN fallback if 401).
        if cfg.gateway_url.trim().is_empty() {
            return Err(crate::i18n::tr(
                "No local LLM server is running and no remote gateway URL is configured. Enter a gateway URL in Settings or start a local OpenAI-compatible server.",
                "로컬 LLM 서버가 실행 중이 아니며 원격 게이트웨이 URL도 설정되지 않았습니다. 설정에서 게이트웨이 URL을 입력하거나 로컬 OpenAI 호환 서버를 실행하세요.",
            )
            .to_owned());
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
                    return Err(crate::i18n::tr(
                        "Tailscale auto-auth was rejected. Verify you are signed into the same Tailscale account or enter the PIN in Settings.",
                        "Tailscale 자동 인증이 거부되었습니다. 같은 Tailscale 계정에 로그인되어 있는지 확인하거나 설정에서 PIN을 입력해 주세요.",
                    )
                    .into());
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
                return Err(format!(
                    "{} (HTTP {status}): {}",
                    crate::i18n::tr("Gateway vision error", "게이트웨이 비전 오류"),
                    &resp_body[..resp_body.len().min(180)]
                ));
            }
            let parsed = parse_json(&resp_body).ok_or_else(|| {
                crate::i18n::tr("Failed to parse gateway JSON response", "게이트웨이 응답 JSON 파싱 실패")
                    .to_owned()
            })?;
            let content = parsed
                .get_str("content")
                .ok_or_else(|| {
                    crate::i18n::tr("Gateway response missing content", "게이트웨이 응답에 content 없음")
                        .to_owned()
                })?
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
        Err(crate::i18n::tr("Gateway authentication failed", "게이트웨이 인증 실패").into())
    }

    /// Transcribes 16 kHz mono PCM16 LE bytes via an authenticated HTTPS gateway `/api/asr`
    /// endpoint (e.g. Surface RTX Spark N1X Cohere Transcribe 2.0 behind Tailscale Serve `:8475`),
    /// reusing the exact same Zero-PIN Tailscale + PIN cookie authentication as `/api/vision/step`.
    pub fn transcribe_via_gateway(
        &self,
        endpoint_override: Option<&str>,
        pcm16: &[u8],
        lang: &str,
    ) -> Result<(String, u64), String> {
        let even_len = pcm16.len() & !1;
        if even_len < 640 {
            return Ok((String::new(), 0));
        }
        let cfg = self.cfg.lock().unwrap().clone();
        let raw_ep = endpoint_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        let (base, asr_url) = if raw_ep.starts_with("https://") {
            let trimmed = raw_ep.trim_end_matches('/');
            if let Some(idx) = trimmed.find("/api/asr") {
                (trimmed[..idx].to_owned(), trimmed.to_owned())
            } else {
                (trimmed.to_owned(), format!("{trimmed}/api/asr"))
            }
        } else {
            let gw = cfg.gateway_url.trim().trim_end_matches('/');
            if gw.is_empty() {
                return Err(crate::i18n::tr(
                    "No HTTPS gateway URL configured for remote ASR.",
                    "원격 ASR용 HTTPS 게이트웨이 URL이 설정되지 않았습니다.",
                )
                .into());
            }
            (gw.to_owned(), format!("{gw}/api/asr"))
        };

        let lang_clean = if lang.trim().is_empty() {
            crate::i18n::current_lang().code()
        } else {
            lang.trim()
        };
        let audio_b64 = base64_encode(&pcm16[..even_len]);
        let payload = format!(
            "{{\"audio_base64\":\"{audio_b64}\",\"language\":\"{}\"}}",
            json_escape(lang_clean)
        );

        let t0 = Instant::now();
        for attempt in 0..2 {
            let cached_cookie = self.gateway_cookie.lock().unwrap().clone();
            let (status, resp_body, _) = if attempt == 0 {
                if let Some(ref c) = cached_cookie {
                    https_post_json(
                        &asr_url,
                        &[("Content-Type", "application/json"), ("Cookie", c.as_str())],
                        &payload,
                        25_000,
                    )?
                } else {
                    https_post_json(
                        &asr_url,
                        &[("Content-Type", "application/json")],
                        &payload,
                        25_000,
                    )?
                }
            } else {
                if cfg.gateway_pin.trim().is_empty() {
                    return Err(crate::i18n::tr(
                        "Gateway ASR auth rejected (check Tailscale login or PIN).",
                        "게이트웨이 ASR 인증이 거부되었습니다 (Tailscale 로그인 또는 PIN 확인).",
                    )
                    .into());
                }
                let cookie = self.ensure_gateway_cookie(&base, &cfg.gateway_pin, true)?;
                https_post_json(
                    &asr_url,
                    &[("Content-Type", "application/json"), ("Cookie", cookie.as_str())],
                    &payload,
                    25_000,
                )?
            };
            if status == 401 && attempt == 0 {
                *self.gateway_cookie.lock().unwrap() = None;
                continue;
            }
            if !(200..=299).contains(&status) {
                return Err(format!(
                    "{} (HTTP {status}): {}",
                    crate::i18n::tr("Gateway ASR error", "게이트웨이 ASR 오류"),
                    &resp_body[..resp_body.len().min(180)]
                ));
            }
            let text = parse_json(&resp_body)
                .and_then(|v| v.get_str("text").map(str::to_owned))
                .unwrap_or_default()
                .trim()
                .to_owned();
            return Ok((text, t0.elapsed().as_millis() as u64));
        }
        Err(crate::i18n::tr("Gateway ASR authentication failed", "게이트웨이 ASR 인증 실패").into())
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
            return Err(format!(
                "{} (HTTP {status}): {resp_body}",
                crate::i18n::tr("Gateway 6-digit PIN login failed", "게이트웨이 6자리 PIN 로그인 실패")
            ));
        }
        let cookie = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .and_then(|(_, v)| v.split(';').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                crate::i18n::tr("Failed to receive gateway session cookie", "게이트웨이 세션 쿠키 수신 실패")
                    .to_owned()
            })?;
        *self.gateway_cookie.lock().unwrap() = Some(cookie.clone());
        Ok(cookie)
    }
}

// ============================================================================
// Pure-Rust Local Qwen3-ASR Oneshot WebSocket Client (`host:port/stream`)
// ============================================================================

pub fn asr_token_path() -> PathBuf {
    let primary = config_dir().join("asr-token.txt");
    if primary.exists() {
        return primary;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let portable = dir.join("asr-token.txt");
            if portable.exists() {
                return portable;
            }
        }
    }
    primary
}

pub fn asr_endpoint_configured(ep: &str) -> bool {
    let t = ep.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        return true;
    }
    zgx_asr_configured()
}

pub fn zgx_asr_configured() -> bool {
    if std::env::var("CM_ASR_ENDPOINT")
        .ok()
        .map(|s| {
            let t = s.trim();
            t.starts_with("http://") || t.starts_with("https://")
        })
        .unwrap_or(false)
    {
        return true;
    }
    fs::read_to_string(asr_token_path())
        .ok()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

/// Encodes raw 16-bit signed LE mono PCM bytes into a standard 44-byte RIFF WAV container.
pub fn pcm16_to_wav_bytes(pcm16: &[u8], sample_rate: u32) -> Vec<u8> {
    let even_len = pcm16.len() & !1;
    let data_len = even_len as u32;
    let sr = sample_rate.max(8_000);
    let byte_rate = sr * 2;
    let mut out = Vec::with_capacity(44 + even_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32.saturating_add(data_len)).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    out.extend_from_slice(&1u16.to_le_bytes());  // PCM format
    out.extend_from_slice(&1u16.to_le_bytes());  // mono
    out.extend_from_slice(&sr.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());  // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm16[..even_len]);
    out
}

fn parse_loopback_http_url(url: &str) -> Result<(String, u16, String), String> {
    let trimmed = url.trim();
    let rest = trimmed.strip_prefix("http://").ok_or_else(|| {
        format!(
            "{}: {trimmed}",
            crate::i18n::tr(
                "Only local HTTP URLs (http://127.0.0.1/localhost) are supported",
                "로컬 HTTP URL(http://127.0.0.1/localhost)만 지원합니다"
            )
        )
    })?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .map_err(|_| format!("{}: {host_port}", crate::i18n::tr("Invalid port", "잘못된 포트")))?,
        ),
        None => (host_port, 80u16),
    };
    if host != "127.0.0.1" && !host.eq_ignore_ascii_case("localhost") {
        return Err(format!(
            "{}: {host}",
            crate::i18n::tr(
                "Only loopback addresses are allowed for security",
                "보안상 루프백 주소만 허용됩니다"
            )
        ));
    }
    Ok((host_port.to_owned(), port, path.to_owned()))
}

fn read_http_raw_response(stream: &mut TcpStream) -> Result<(u16, String, Vec<u8>), String> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let hdr_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => {
                return Err(crate::i18n::tr(
                    "Local HTTP server closed without a response.",
                    "로컬 HTTP 서버가 응답 없이 종료되었습니다.",
                )
                .into())
            }
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
                if raw.len() > 64 * 1024 {
                    return Err(crate::i18n::tr(
                        "HTTP header is unexpectedly large.",
                        "HTTP 헤더가 비정상적으로 큽니다.",
                    )
                    .into());
                }
            }
            Err(e) => {
                return Err(format!(
                    "{}: {e}",
                    crate::i18n::tr("Local HTTP response receive error", "로컬 HTTP 응답 수신 오류")
                ))
            }
        }
    };
    let hdr_str = String::from_utf8_lossy(&raw[..hdr_end]).into_owned();
    let status = hdr_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let is_chunked = hdr_str.lines().any(|l| {
        let low = l.to_ascii_lowercase();
        low.starts_with("transfer-encoding:") && low.contains("chunked")
    });
    let content_len = hdr_str.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim().eq_ignore_ascii_case("content-length") {
            v.trim().parse::<usize>().ok()
        } else {
            None
        }
    });

    let mut body = raw[hdr_end + 4..].to_vec();
    if let Some(need) = content_len {
        while body.len() < need {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => break,
                Err(e) => return Err(format!("{}: {e}", crate::i18n::tr("HTTP body read error", "HTTP 본문 수신 오류"))),
            }
        }
        body.truncate(need);
    } else {
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => break,
                Err(e) => return Err(format!("{}: {e}", crate::i18n::tr("HTTP body read error", "HTTP 본문 수신 오류"))),
            }
        }
    }
    let decoded = if is_chunked {
        crate::mobile_ai::decode_chunked(&body)
    } else {
        body
    };
    Ok((status, hdr_str, decoded))
}

/// Transcribes 16 kHz mono PCM16 LE bytes via a local OpenAI-compatible HTTP endpoint
/// (e.g. local Whisper server `http://127.0.0.1:8000/v1/audio/transcriptions`).
pub fn transcribe_pcm16_via_openai_http(
    url: &str,
    pcm16: &[u8],
    lang: &str,
) -> Result<(String, u64), String> {
    let even_len = pcm16.len() & !1;
    if even_len < 640 {
        return Ok((String::new(), 0));
    }
    let (host_hdr, port, path) = parse_loopback_http_url(url)?;
    let wav = pcm16_to_wav_bytes(&pcm16[..even_len], 16_000);
    let model = env_or("CM_ASR_MODEL", "whisper-turbo");
    let lang_clean = if lang.trim().is_empty() {
        crate::i18n::current_lang().code()
    } else {
        lang.trim()
    };

    let mut rand_b = [0u8; 8];
    let _ = getrandom::fill(&mut rand_b);
    let mut boundary = String::from("----CMBoundary");
    for b in rand_b {
        boundary.push_str(&format!("{b:02x}"));
    }

    let mut body = Vec::with_capacity(wav.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&wav);
    body.extend_from_slice(
        format!(
            "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{lang_clean}\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );

    let t0 = Instant::now();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| {
        format!(
            "{} ({url}): {e}",
            crate::i18n::tr("Local HTTP ASR connection failed", "로컬 HTTP ASR 연결 실패")
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(25)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_nodelay(true);

    let req_hdr = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host_hdr}\r\n\
         Content-Type: multipart/form-data; boundary={boundary}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(req_hdr.as_bytes())
        .and_then(|_| stream.write_all(&body))
        .and_then(|_| stream.flush())
        .map_err(|e| {
            format!(
                "{}: {e}",
                crate::i18n::tr("Local HTTP ASR request failed", "로컬 HTTP ASR 요청 전송 실패")
            )
        })?;

    let (status, _hdr, resp_body) = read_http_raw_response(&mut stream)?;
    let resp_str = String::from_utf8_lossy(&resp_body);
    if !(200..300).contains(&status) {
        return Err(format!(
            "{} (HTTP {status}): {}",
            crate::i18n::tr("Local HTTP ASR error", "로컬 HTTP ASR 오류"),
            resp_str.trim().chars().take(160).collect::<String>()
        ));
    }
    let text = parse_json(resp_str.trim())
        .and_then(|v| v.get_str("text").map(str::to_owned))
        .unwrap_or_default()
        .trim()
        .to_owned();
    Ok((text, t0.elapsed().as_millis() as u64))
}

/// Synthesizes natural speech WAV bytes via a local OpenAI-compatible `/v1/audio/speech` server
/// (e.g. Surface Voicebox `Qwen3-TTS 1.7B` or a future `Supertonic-2` ONNX local server).
pub fn synthesize_openai_tts_wav(
    url: &str,
    model: &str,
    voice: &str,
    text: &str,
) -> Result<Vec<u8>, String> {
    let clean = text.trim();
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    let (host_hdr, port, path) = parse_loopback_http_url(url)?;
    let payload = format!(
        "{{\"model\":\"{}\",\"input\":\"{}\",\"voice\":\"{}\",\"response_format\":\"wav\"}}",
        json_escape(model),
        json_escape(clean),
        json_escape(voice),
    );
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| {
        format!(
            "{} ({url}): {e}",
            crate::i18n::tr("Local TTS connection failed", "로컬 TTS 연결 실패")
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let req_hdr = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host_hdr}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        payload.len()
    );
    stream
        .write_all(req_hdr.as_bytes())
        .and_then(|_| stream.write_all(payload.as_bytes()))
        .and_then(|_| stream.flush())
        .map_err(|e| {
            format!(
                "{}: {e}",
                crate::i18n::tr("Local TTS request failed", "로컬 TTS 요청 전송 실패")
            )
        })?;
    let (status, _hdr, body) = read_http_raw_response(&mut stream)?;
    if !(200..300).contains(&status) {
        let msg = String::from_utf8_lossy(&body);
        return Err(format!(
            "{} (HTTP {status}): {}",
            crate::i18n::tr("Local TTS error", "로컬 TTS 오류"),
            msg.chars().take(120).collect::<String>()
        ));
    }
    if !body.starts_with(b"RIFF") {
        return Err(crate::i18n::tr(
            "Local TTS response is not a valid RIFF WAV.",
            "로컬 TTS 응답이 유효한 RIFF WAV가 아닙니다.",
        )
        .into());
    }
    Ok(body)
}

/// Pure-Rust adaptive 16 kHz mono PCM16 Voice Activity Detector (`20ms` = 320 samples/frame).
pub struct MicVad {
    speaking: bool,
    hot_frames: usize,
    silence_ms: u32,
    silence_cutoff_ms: u32,
    speech_ms: u32,
    noise_floor: f32,
    pre_roll: std::collections::VecDeque<Vec<u8>>,
    chunks: Vec<u8>,
}

impl Default for MicVad {
    fn default() -> Self {
        Self::new()
    }
}

impl MicVad {
    pub fn new() -> Self {
        Self {
            speaking: false,
            hot_frames: 0,
            silence_ms: 0,
            silence_cutoff_ms: 450,
            speech_ms: 0,
            noise_floor: 0.008,
            pre_roll: std::collections::VecDeque::with_capacity(14),
            chunks: Vec::with_capacity(320 * 2 * 100),
        }
    }

    pub fn set_silence_cutoff_ms(&mut self, ms: u32) {
        self.silence_cutoff_ms = ms.clamp(220, 2000);
    }

    pub fn reset(&mut self) {
        self.speaking = false;
        self.hot_frames = 0;
        self.silence_ms = 0;
        self.speech_ms = 0;
        self.pre_roll.clear();
        self.chunks.clear();
    }

    /// Feeds one frame of 16 kHz mono `i16` samples and returns `(level_0_1, is_speech, Option<utterance_pcm16>)`.
    pub fn feed_pcm16_frame(&mut self, samples: &[i16]) -> (f32, bool, Option<Vec<u8>>) {
        if samples.is_empty() {
            return (0.0, self.speaking, None);
        }
        let mut sum_sq: f64 = 0.0;
        let mut frame_bytes = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            let x = s as f64 / 32768.0;
            sum_sq += x * x;
            frame_bytes.extend_from_slice(&s.to_le_bytes());
        }
        let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
        let frame_ms = ((samples.len() as u64 * 1000) / 16_000).max(1) as u32;
        let start_thresh = (self.noise_floor * 2.4).max(0.011);
        let hold_thresh = (self.noise_floor * 1.5).max(0.007);
        let level_0_1 = (rms * 10.0).clamp(0.0, 1.0);

        if !self.speaking {
            self.pre_roll.push_back(frame_bytes);
            while self.pre_roll.len() > 13 {
                // ~260ms pre-roll at 20ms/frame
                self.pre_roll.pop_front();
            }
            if rms > start_thresh {
                self.hot_frames += 1;
                if self.hot_frames >= 2 {
                    self.speaking = true;
                    self.silence_ms = 0;
                    self.speech_ms = frame_ms * (self.pre_roll.len() as u32);
                    self.chunks.clear();
                    for pr in self.pre_roll.drain(..) {
                        self.chunks.extend_from_slice(&pr);
                    }
                    return (level_0_1, true, None);
                }
            } else {
                self.hot_frames = 0;
                self.noise_floor = (self.noise_floor * 0.94 + rms * 0.06).clamp(0.003, 0.016);
            }
            return (level_0_1, false, None);
        }

        self.chunks.extend_from_slice(&frame_bytes);
        self.speech_ms = self.speech_ms.saturating_add(frame_ms);
        if rms > hold_thresh {
            self.silence_ms = 0;
        } else {
            self.silence_ms = self.silence_ms.saturating_add(frame_ms);
        }

        if self.silence_ms >= self.silence_cutoff_ms || self.speech_ms >= 14_000 {
            let captured = std::mem::take(&mut self.chunks);
            let dur = self.speech_ms;
            self.speaking = false;
            self.hot_frames = 0;
            self.silence_ms = 0;
            self.speech_ms = 0;
            self.pre_roll.clear();
            if dur >= 300 && !captured.is_empty() {
                return (level_0_1, false, Some(captured));
            }
            return (level_0_1, false, None);
        }

        (level_0_1, true, None)
    }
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

/// Transcribes 16 kHz mono PCM16 LE bytes via either:
/// - a local OpenAI-compatible HTTP endpoint (`http://127.0.0.1:.../v1/audio/transcriptions`), or
/// - a legacy `Qwen3-ASR` WebSocket server (`host:port/stream`).
pub fn transcribe_pcm16_via_zgx_asr(
    endpoint: &str,
    pcm16: &[u8],
    lang: &str,
) -> Result<(String, u64), String> {
    if endpoint.trim().starts_with("http://") {
        return transcribe_pcm16_via_openai_http(endpoint, pcm16, lang);
    }
    let token = fs::read_to_string(asr_token_path())
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            crate::i18n::tr(
                "Missing ASR token file (asr-token.txt).",
                "ZGX Qwen3-ASR 토큰 파일(asr-token.txt)이 없습니다.",
            )
            .to_owned()
        })?;

    let even_len = pcm16.len() & !1;
    if even_len < 640 {
        return Ok((String::new(), 0));
    }
    let audio = &pcm16[..even_len];

    let ep = endpoint.trim();
    let addr: SocketAddr = ep
        .parse()
        .map_err(|_| format!("{}: {ep}", crate::i18n::tr("Invalid ASR address", "잘못된 ASR 주소")))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| {
        format!(
            "{} ({ep}): {e}",
            crate::i18n::tr("ASR connection failed", "ZGX ASR 연결 실패")
        )
    })?;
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
    stream.write_all(req.as_bytes()).map_err(|e| {
        format!(
            "{}: {e}",
            crate::i18n::tr("ASR handshake send failed", "ZGX ASR 핸드셰이크 송신 실패")
        )
    })?;
    stream.flush().ok();

    // Read HTTP upgrade headers byte-by-byte so the TCP stream stays aligned at WebSocket frame 0.
    let mut hdr = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while hdr.len() < 4096 {
        stream.read_exact(&mut byte).map_err(|e| {
            format!(
                "{}: {e}",
                crate::i18n::tr("ASR handshake response error", "ZGX ASR 핸드셰이크 응답 오류")
            )
        })?;
        hdr.push(byte[0]);
        if hdr.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let hdr_str = String::from_utf8_lossy(&hdr);
    let status_line = hdr_str.lines().next().unwrap_or("");
    if !status_line.contains(" 101 ") {
        return Err(format!(
            "{}: {status_line}",
            crate::i18n::tr("ASR WebSocket upgrade rejected", "ZGX ASR WebSocket 업그레이드 거부")
        ));
    }

    let t0 = Instant::now();
    let lang_clean = if lang.trim().is_empty() {
        crate::i18n::current_lang().code()
    } else {
        lang.trim()
    };
    let start_msg = format!(
        "{{\"type\":\"start\",\"sample_rate\":16000,\"lang\":\"{}\",\"mode\":\"oneshot\"}}",
        json_escape(lang_clean)
    );
    stream
        .write_all(&encode_ws_client_frame(0x1, start_msg.as_bytes()))
        .map_err(|e| {
            format!(
                "{}: {e}",
                crate::i18n::tr("ASR start send failed", "ZGX ASR start 전송 실패")
            )
        })?;
    stream.flush().ok();

    // Wait for `ready`
    loop {
        match read_ws_frame(&mut stream) {
            Ok(Some(WsFrame::Text(txt))) => {
                if let Some(v) = parse_json(&txt) {
                    match v.get_str("type").unwrap_or("") {
                        "ready" => break,
                        "error" => {
                            let msg = v
                                .get_str("message")
                                .unwrap_or(crate::i18n::tr("ASR ready error", "ASR 준비 오류"));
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
                return Err(crate::i18n::tr(
                    "ASR connection closed before ready.",
                    "ZGX ASR 연결이 준비 전 종료되었습니다.",
                )
                .into());
            }
            Ok(_) => {}
            Err(e) => {
                return Err(format!(
                    "{}: {e}",
                    crate::i18n::tr("ASR ready wait error", "ZGX ASR ready 대기 오류")
                ))
            }
        }
    }

    // Stream raw 16kHz PCM16 LE mono bytes in 32 KiB chunks
    for chunk in audio.chunks(32 * 1024) {
        stream
            .write_all(&encode_ws_client_frame(0x2, chunk))
            .map_err(|e| {
                format!(
                    "{}: {e}",
                    crate::i18n::tr("ASR audio send failed", "ZGX ASR 오디오 전송 실패")
                )
            })?;
    }
    stream
        .write_all(&encode_ws_client_frame(0x1, b"{\"type\":\"end\"}"))
        .map_err(|e| {
            format!(
                "{}: {e}",
                crate::i18n::tr("ASR end send failed", "ZGX ASR end 전송 실패")
            )
        })?;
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
                            let msg = v.get_str("message").unwrap_or(crate::i18n::tr(
                                "ASR transcription error",
                                "ASR 전사 오류",
                            ));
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
            Err(e) => {
                return Err(format!(
                    "{}: {e}",
                    crate::i18n::tr("ASR response receive error", "ZGX ASR 응답 수신 오류")
                ))
            }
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

/// Compact 5x7 pixel glyphs for digits `'0'..='9'` used by pure-Rust Set-of-Mark overlays.
const DIGIT_5X7: [[u8; 7]; 10] = [
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110], // 0
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110], // 1
    [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111], // 2
    [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110], // 3
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010], // 4
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110], // 5
    [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110], // 6
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000], // 7
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110], // 8
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100], // 9
];

/// Draws crisp Set-of-Mark numbered bounding boxes onto a top-down 32bpp BGRA buffer in pure Rust.
/// Each mark is `(element_id, bx, by, bw, bh)` in pixel coordinates matching `(w, h)`.
pub fn draw_set_of_mark_bgra(
    bgra: &mut [u8],
    w: u32,
    h: u32,
    marks: &[(u32, i32, i32, i32, i32)],
) {
    if w == 0 || h == 0 || bgra.len() < (w as usize) * (h as usize) * 4 {
        return;
    }
    let wi = w as i32;
    let hi = h as i32;
    let dot_scale = if w >= 2200 { 2i32 } else { 1i32 };
    let put_px = |buf: &mut [u8], x: i32, y: i32, b: u8, g: u8, r: u8| {
        if x >= 0 && y >= 0 && x < wi && y < hi {
            let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
            buf[idx] = b;
            buf[idx + 1] = g;
            buf[idx + 2] = r;
            buf[idx + 3] = 0xFF;
        }
    };

    let mut placed_badges: Vec<(i32, i32, i32, i32)> = Vec::new();
    for &(id, bx, by, bw, bh) in marks.iter().take(60) {
        if id == 0 || bw < 8 || bh < 8 {
            continue;
        }
        // Skip huge full-screen containers so they never clutter the screenshot.
        if (bw as u64) * 10 > (w as u64) * 6 && (bh as u64) * 10 > (h as u64) * 6 {
            continue;
        }
        let x0 = bx.clamp(0, wi - 1);
        let y0 = by.clamp(0, hi - 1);
        let x1 = (bx + bw).clamp(x0 + 1, wi - 1);
        let y1 = (by + bh).clamp(y0 + 1, hi - 1);

        // Subtle high-contrast amber box border (#f59e0b -> BGR 0x0B, 0x9E, 0xF5)
        for px in x0..=x1 {
            put_px(bgra, px, y0, 0x0B, 0x9E, 0xF5);
            put_px(bgra, px, y1, 0x0B, 0x9E, 0xF5);
        }
        for py in y0..=y1 {
            put_px(bgra, x0, py, 0x0B, 0x9E, 0xF5);
            put_px(bgra, x1, py, 0x0B, 0x9E, 0xF5);
        }

        let label = id.to_string();
        let num_chars = label.len() as i32;
        let glyph_w = 5 * dot_scale;
        let glyph_h = 7 * dot_scale;
        let gap = dot_scale;
        let pad_x = 3 * dot_scale;
        let pad_y = 2 * dot_scale;
        let badge_w = num_chars * glyph_w + (num_chars - 1) * gap + pad_x * 2;
        let badge_h = glyph_h + pad_y * 2;

        let mut tx = x0.clamp(0, (wi - badge_w).max(0));
        let mut ty = (y0 - badge_h / 2).clamp(0, (hi - badge_h).max(0));
        // Simple nudge to avoid covering a previously placed badge
        for _ in 0..3 {
            let overlaps = placed_badges.iter().any(|&(px, py, pw, ph)| {
                tx < px + pw && tx + badge_w > px && ty < py + ph && ty + badge_h > py
            });
            if !overlaps {
                break;
            }
            ty = (ty + badge_h + 2).clamp(0, (hi - badge_h).max(0));
        }
        if placed_badges.iter().any(|&(px, py, pw, ph)| {
            tx < px + pw && tx + badge_w > px && ty < py + ph && ty + badge_h > py
        }) {
            tx = (x1 - badge_w).clamp(0, (wi - badge_w).max(0));
        }
        placed_badges.push((tx, ty, badge_w, badge_h));

        // Dark slate fill (#0f172a -> BGR 0x2A, 0x17, 0x0F) + amber border
        for py in ty..(ty + badge_h) {
            for px in tx..(tx + badge_w) {
                let border = px == tx || py == ty || px == tx + badge_w - 1 || py == ty + badge_h - 1;
                if border {
                    put_px(bgra, px, py, 0x0B, 0x9E, 0xF5);
                } else {
                    put_px(bgra, px, py, 0x2A, 0x17, 0x0F);
                }
            }
        }
        // Crisp white digits
        for (ci, ch) in label.bytes().enumerate() {
            if !(b'0'..=b'9').contains(&ch) {
                continue;
            }
            let glyph = &DIGIT_5X7[(ch - b'0') as usize];
            let gx = tx + pad_x + (ci as i32) * (glyph_w + gap);
            let gy = ty + pad_y;
            for (row, &bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if (bits & (1 << (4 - col))) != 0 {
                        for sy in 0..dot_scale {
                            for sx in 0..dot_scale {
                                put_px(
                                    bgra,
                                    gx + col * dot_scale + sx,
                                    gy + (row as i32) * dot_scale + sy,
                                    0xFF,
                                    0xFF,
                                    0xFF,
                                );
                            }
                        }
                    }
                }
            }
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
        GetWindowLongW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
        IsWindowVisible, SetForegroundWindow, ShowWindow, GWL_EXSTYLE, SM_CXSCREEN, SM_CYSCREEN,
        SW_RESTORE, SW_SHOWNORMAL,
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
            || lower.contains("computer mirror dive")
            || lower.contains("computer mirror v2")
            || lower == "cmtophud"
            || lower == "cmcmdbar"
            || lower == "cmoptionswnd"
            || lower == "cmredpen"
            || lower == "cmoverlay"
            || lower == "smooth"
            || lower == "program manager"
            || lower.contains("windows 셸 환경 호스트")
            || lower.contains("windows 입력 환경")
            || lower.contains("nvidia geforce overlay")
            || lower.contains("computermirrorprivacy")
    }

    fn is_ignored_hwnd(hwnd: HWND, title: &str, skip_minimized: bool) -> bool {
        if is_ignored_window_title(title) {
            return true;
        }
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if super::is_ignored_ex_style(ex_style) {
            return true;
        }
        skip_minimized && unsafe { IsIconic(hwnd) != 0 }
    }

    /// Returns currently visible top-level desktop window titles (excluding AI HUDs & overlays).
    pub fn list_visible_windows() -> Vec<String> {
        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> i32 {
            if IsWindowVisible(hwnd) != 0 {
                let title = hwnd_title(hwnd);
                if !is_ignored_hwnd(hwnd, &title, false) {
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
        let q = query.trim();
        if q.is_empty() {
            return Err(crate::i18n::tr("Window title is empty.", "창 제목이 비어 있습니다.").into());
        }
        struct FindCtx {
            q: String,
            found_active: Option<(HWND, String)>,
            found_minimized: Option<(HWND, String)>,
        }
        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> i32 {
            if IsWindowVisible(hwnd) != 0 {
                let title = hwnd_title(hwnd);
                if !is_ignored_hwnd(hwnd, &title, false) {
                    let ctx = &mut *(lparam as *mut FindCtx);
                    if super::window_title_matches_query(&title, &ctx.q) {
                        if IsIconic(hwnd) == 0 {
                            ctx.found_active = Some((hwnd, title));
                            return 0;
                        } else if ctx.found_minimized.is_none() {
                            ctx.found_minimized = Some((hwnd, title));
                        }
                    }
                }
            }
            1
        }
        let mut ctx = FindCtx {
            q: q.to_owned(),
            found_active: None,
            found_minimized: None,
        };
        unsafe {
            EnumWindows(Some(cb), (&mut ctx as *mut FindCtx) as LPARAM);
        }
        if let Some((hwnd, matched_title)) = ctx.found_active.or(ctx.found_minimized) {
            force_foreground(hwnd);
            thread::sleep(Duration::from_millis(120));
            Ok(format!(
                "{}: {matched_title}",
                crate::i18n::tr("Switched window", "창 전환")
            ))
        } else {
            Err(if crate::i18n::is_korean() {
                format!("'{query}' 제목의 열린 창을 찾지 못했습니다.")
            } else {
                format!("No open window matching '{query}' was found.")
            })
        }
    }

    /// Prevents keyboard shortcuts / game keys from getting trapped in overlays or AI HUDs!
    fn ensure_non_ai_foreground() {
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_null() {
            let title = hwnd_title(fg);
            if !is_ignored_hwnd(fg, &title, true) {
                LAST_TARGET_HWND.store(fg as usize, Ordering::Release);
                return;
            }
        }
        let saved = LAST_TARGET_HWND.load(Ordering::Acquire) as HWND;
        if !saved.is_null() && unsafe { IsWindow(saved) != 0 && IsWindowVisible(saved) != 0 } {
            let title = hwnd_title(saved);
            if !is_ignored_hwnd(saved, &title, false) {
                force_foreground(saved);
                thread::sleep(Duration::from_millis(80));
                return;
            }
        }
        // Fallback: pick the top-most non-minimized, non-overlay desktop window
        if let Some((hwnd, _)) = get_target_non_ai_hwnd() {
            force_foreground(hwnd);
            thread::sleep(Duration::from_millis(80));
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

    fn open_allowed_app(raw: &str, prefer_existing: bool) -> Result<String, String> {
        let key = raw.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(crate::i18n::tr("App name is empty.", "실행할 앱 이름이 비어 있습니다.").into());
        }
        // Map common bilingual app names before existing-window check and Start Menu `.lnk` search.
        let alias_key = match key.as_str() {
            "kakaotalk" | "카카오" => "카카오톡",
            "디스코드" => "discord",
            "노션" => "notion",
            "옵시디언" => "obsidian",
            "텔레그램" => "telegram",
            "사이드" | "어사이드" => "aside",
            other => other,
        };
        if prefer_existing {
            fn strip_title(m: &str) -> &str {
                m.strip_prefix("창 전환: ")
                    .or_else(|| m.strip_prefix("Switched window: "))
                    .unwrap_or(m)
            }
            if let Ok(msg) = focus_window_by_title(raw) {
                return Ok(format!(
                    "{}: {}",
                    crate::i18n::tr("Switched to open window", "이미 열린 창으로 전환"),
                    strip_title(&msg)
                ));
            }
            if alias_key != key {
                if let Ok(msg) = focus_window_by_title(alias_key) {
                    return Ok(format!(
                        "{}: {}",
                        crate::i18n::tr("Switched to open window", "이미 열린 창으로 전환"),
                        strip_title(&msg)
                    ));
                }
            }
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
            thread::sleep(Duration::from_millis(450));
            let _ = get_target_non_ai_hwnd();
            return Ok(format!("{}: {target}", crate::i18n::tr("Launched app", "앱 실행")));
        }

        if let Some((lnk_name, lnk_path)) = find_start_menu_shortcut(alias_key) {
            shell_open(&lnk_path.to_string_lossy())?;
            thread::sleep(Duration::from_millis(450));
            let _ = get_target_non_ai_hwnd();
            return Ok(format!(
                "{}: {lnk_name}",
                crate::i18n::tr("Launched Start Menu app", "시작 메뉴 앱 실행")
            ));
        }

        Err(if crate::i18n::is_korean() {
            format!("'{raw}' 앱을 찾지 못했습니다.")
        } else {
            format!("App '{raw}' was not found.")
        })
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
        pub bx: i32,
        pub by: i32,
        pub bw: i32,
        pub bh: i32,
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
                return if crate::i18n::is_korean() {
                    format!(
                        "[활성 창 UI 요소] 창 \"{}\"에서 UIA 요소를 찾지 못했습니다 (캔버스/게임 창일 수 있음 — see_screen 권장).",
                        self.window_title
                    )
                } else {
                    format!(
                        "[Active Window UI Elements] No UIA elements found in \"{}\" (may be a canvas/game — use see_screen).",
                        self.window_title
                    )
                };
            }
            let mut out = if crate::i18n::is_korean() {
                format!(
                    "[활성 창 UI 요소 ({}개, {}ms) — 창: \"{}\"]",
                    self.elements.len(),
                    self.elapsed_ms,
                    self.window_title
                )
            } else {
                format!(
                    "[Active Window UI Elements ({} items, {}ms) — Window: \"{}\"]",
                    self.elements.len(),
                    self.elapsed_ms,
                    self.window_title
                )
            };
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
            if ($primary.Count -ge 68 -and $secondary.Count -ge 12) { break }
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
                $bx = [int]$r.X
                $by = [int]$r.Y
                $bw = [int]$r.Width
                $bh = [int]$r.Height
                $entry = "`"t`":`"$(EscJson $ct)`",`"n`":`"$(EscJson $nm)`",`"x`":$nx,`"y`":$ny,`"px`":$px,`"py`":$py,`"bx`":$bx,`"by`":$by,`"bw`":$bw,`"bh`":$bh"
                if ($isPrim) {
                    if ($primary.Count -lt 68) { $primary.Add($entry) }
                } else {
                    if ($secondary.Count -lt 12) { $secondary.Add($entry) }
                }
            } catch {}
        }

        $sb = New-Object System.Text.StringBuilder 4096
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
            if ($idx -gt 75) { break }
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
            .map_err(|e| format!("{}: {e}", crate::i18n::tr("Failed to start UIA worker", "UIA 워커 시작 실패")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| crate::i18n::tr("Missing UIA stdin", "UIA stdin 없음"))?;
        let stdout_raw = child
            .stdout
            .take()
            .ok_or_else(|| crate::i18n::tr("Missing UIA stdout", "UIA stdout 없음"))?;
        let mut stdout = BufReader::new(stdout_raw);
        let mut ready = String::new();
        stdout
            .read_line(&mut ready)
            .map_err(|e| format!("{}: {e}", crate::i18n::tr("Failed waiting for UIA READY", "UIA READY 대기 실패")))?;
        if !ready.trim().contains("READY") {
            let _ = child.kill();
            return Err(format!(
                "{}: {}",
                crate::i18n::tr("Invalid UIA worker init response", "UIA 워커 초기화 응답 오류"),
                ready.trim()
            ));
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
            if !is_ignored_hwnd(fg, &title, true) {
                LAST_TARGET_HWND.store(fg as usize, Ordering::Release);
                return Some((fg, title));
            }
        }
        let saved = LAST_TARGET_HWND.load(Ordering::Acquire) as HWND;
        if !saved.is_null() && unsafe { IsWindow(saved) != 0 && IsWindowVisible(saved) != 0 } {
            let title = hwnd_title(saved);
            if !is_ignored_hwnd(saved, &title, true) {
                return Some((saved, title));
            }
        }
        // Fallback: find the top-most visible non-minimized, non-overlay window handle
        struct FirstCtx {
            found: Option<(HWND, String)>,
        }
        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> i32 {
            if IsWindowVisible(hwnd) != 0 {
                let title = hwnd_title(hwnd);
                if !is_ignored_hwnd(hwnd, &title, true) {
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
            return Err(crate::i18n::tr("No active target window found.", "활성 대상 창을 찾지 못했습니다.").into());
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
                return Err(crate::i18n::tr("UIA worker communication failed", "UIA 워커 통신 실패").into());
            }
        }

        let v = parse_json(line.trim()).ok_or_else(|| {
            format!(
                "{}: {}",
                crate::i18n::tr("Failed to parse UIA JSON response", "UIA 응답 JSON 파싱 실패"),
                &line[..line.len().min(120)]
            )
        })?;
        if !v.get_bool("ok").unwrap_or(false) {
            let err = v
                .get_str("err")
                .unwrap_or(crate::i18n::tr("UIA scan failed", "UIA 스캔 실패"));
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
                let bx = item.get_f64("bx").unwrap_or(0.0) as i32;
                let by = item.get_f64("by").unwrap_or(0.0) as i32;
                let bw = item.get_f64("bw").unwrap_or(0.0) as i32;
                let bh = item.get_f64("bh").unwrap_or(0.0) as i32;
                if id > 0 {
                    elements.push(UiaElement {
                        id,
                        control_type,
                        name,
                        nx,
                        ny,
                        px,
                        py,
                        bx,
                        by,
                        bw,
                        bh,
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
                if crate::i18n::is_korean() {
                    format!("UI 요소 #{element_id}를 찾지 못했습니다. inspect_ui로 먼저 갱신하세요.")
                } else {
                    format!("UI element #{element_id} not found. Run inspect_ui first to refresh.")
                }
            })?;

        ensure_non_ai_foreground();
        let dx = (el.nx.clamp(0.0, 1.0) * 65535.0).round() as i32;
        let dy = (el.ny.clamp(0.0, 1.0) * 65535.0).round() as i32;
        send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
        let clicks = if double { 2 } else { 1 };
        let mut sent_click = false;
        for i in 0..clicks {
            thread::sleep(Duration::from_millis(if i == 0 { 22 } else { 45 }));
            let d_ok = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTDOWN, 0);
            thread::sleep(Duration::from_millis(24));
            let u_ok = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTUP, 0);
            if d_ok && u_ok {
                sent_click = true;
            }
        }
        if !sent_click {
            return Err(crate::i18n::tr(
                "[FAIL · UIPI Blocked] Input to an elevated administrator window was blocked. Run as Administrator or choose a standard window.",
                "[실패 · UIPI 권한 차단] 관리자 권한 창에는 입력이 차단되었습니다. 관리자 권한으로 실행하거나 일반 창을 선택해 주세요.",
            )
            .into());
        }
        thread::sleep(Duration::from_millis(45));
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_null() && !is_ignored_hwnd(fg, &hwnd_title(fg), true) {
            LAST_TARGET_HWND.store(fg as usize, Ordering::Release);
        }
        let kind = if double {
            crate::i18n::tr("double-click", "더블클릭")
        } else {
            crate::i18n::tr("click", "클릭")
        };
        let label = if el.name.is_empty() {
            el.control_type.clone()
        } else {
            el.name.clone()
        };
        Ok((
            if crate::i18n::is_korean() {
                format!("요소 #{} \"{}\" {} ({},{})", el.id, label, kind, el.px, el.py)
            } else {
                format!("Element #{} \"{}\" {} ({},{})", el.id, label, kind, el.px, el.py)
            },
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
            return Err(crate::i18n::tr(
                "No user folders found to search.",
                "검색할 사용자 폴더를 찾지 못했습니다.",
            )
            .into());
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
            return Ok(if crate::i18n::is_korean() {
                format!(
                    "파일 검색 결과 없음 (검색어: '{}', 폴더: '{}')",
                    query,
                    if folder.is_empty() { "전체" } else { folder }
                )
            } else {
                format!(
                    "No file search results (query: '{}', folder: '{}')",
                    query,
                    if folder.is_empty() { "all" } else { folder }
                )
            });
        }

        let mut out = if crate::i18n::is_korean() {
            format!("파일 검색 결과 (상위 {}건):", hits.len().min(8))
        } else {
            format!("File search results (top {}):", hits.len().min(8))
        };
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
            return Err(crate::i18n::tr("Path to open is empty.", "열 경로가 비어 있습니다.").into());
        }
        let expanded = if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
            let home = std::env::var("USERPROFILE").unwrap_or_default();
            PathBuf::from(home).join(rest)
        } else {
            PathBuf::from(trimmed)
        };
        if !expanded.exists() {
            return Err(format!(
                "{}: {}",
                crate::i18n::tr("Path does not exist", "경로가 존재하지 않습니다"),
                expanded.display()
            ));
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
            return Err(format!(
                "{}: {clean}",
                crate::i18n::tr("Path is not allowed for security reasons", "보안상 허용되지 않은 경로입니다")
            ));
        }
        if Path::new(clean).is_file() {
            if let Some(ext) = Path::new(clean).extension().and_then(|e| e.to_str()) {
                let el = ext.to_ascii_lowercase();
                if matches!(
                    el.as_str(),
                    "bat" | "cmd" | "ps1" | "vbs" | "js" | "jse" | "wsf" | "hta" | "reg" | "scr" | "msi"
                ) {
                    return Err(if crate::i18n::is_korean() {
                        format!("보안상 스크립트/설치 파일(.{el}) 직접 실행은 차단됩니다.")
                    } else {
                        format!("Direct execution of script/installer (.{el}) is blocked for security.")
                    });
                }
            }
        }
        shell_open(clean)?;
        thread::sleep(Duration::from_millis(320));
        Ok(format!("{}: {clean}", crate::i18n::tr("Opened", "열기 완료")))
    }

    pub fn clipboard_read_text() -> String {
        match crate::win_clipboard::read_clipboard() {
            Some(p) if p.format == ClipboardFormat::Utf8Text => {
                let s = String::from_utf8_lossy(&p.data).into_owned();
                let clipped: String = s.chars().take(1200).collect();
                format!("{}: {clipped}", crate::i18n::tr("Clipboard text", "클립보드 텍스트"))
            }
            Some(_) => crate::i18n::tr("Clipboard contains an image.", "클립보드에 이미지가 들어 있습니다.").into(),
            None => crate::i18n::tr("Clipboard is empty.", "클립보드가 비어 있습니다.").into(),
        }
    }

    pub fn clipboard_write_text(text: &str) -> Result<String, String> {
        if text.is_empty() {
            return Err(crate::i18n::tr(
                "Text to copy to clipboard is empty.",
                "클립보드에 복사할 텍스트가 비어 있습니다.",
            )
            .into());
        }
        if crate::win_clipboard::write_clipboard(ClipboardFormat::Utf8Text, text.as_bytes()) {
            let preview: String = text.chars().take(60).collect();
            Ok(format!(
                "{}: \"{preview}\"",
                crate::i18n::tr("Copied to clipboard", "클립보드 복사 완료")
            ))
        } else {
            Err(crate::i18n::tr("Failed to write to clipboard.", "클립보드 쓰기에 실패했습니다.").into())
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
        capture_local_screen_jpeg_with_som(max_width, quality, &[])
    }

    pub fn capture_local_screen_jpeg_with_som(
        max_width: u32,
        quality: u8,
        elements: &[UiaElement],
    ) -> Result<(Vec<u8>, u32, u32), String> {
        let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        if elements.is_empty() {
            let jpg = capture_screen_rect_jpeg(0, 0, w, h, max_width, quality)?;
            return Ok((jpg, w.max(0) as u32, h.max(0) as u32));
        }
        if w <= 0 || h <= 0 {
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
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut c_void = null_mut();
            let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if hbmp.is_null() || bits.is_null() {
                DeleteDC(mem_dc);
                ReleaseDC(null_mut(), screen_dc);
                return Err("CreateDIBSection failed".into());
            }
            let old = SelectObject(mem_dc, hbmp);
            let blt_ok = BitBlt(mem_dc, 0, 0, w, h, screen_dc, 0, 0, SRCCOPY);
            let stride = (w as u32) * 4;
            let buf_len = (stride as usize) * (h as usize);
            let res = if blt_ok != 0 {
                let slice = std::slice::from_raw_parts_mut(bits.cast::<u8>(), buf_len);
                let marks: Vec<(u32, i32, i32, i32, i32)> = elements
                    .iter()
                    .filter(|e| e.bw >= 8 && e.bh >= 8)
                    .map(|e| (e.id, e.bx, e.by, e.bw, e.bh))
                    .collect();
                super::draw_set_of_mark_bgra(slice, w as u32, h as u32, &marks);
                encode_bgra_to_jpeg(slice, w as u32, h as u32, stride, max_width, quality)
            } else {
                Err("BitBlt failed".into())
            };
            SelectObject(mem_dc, old);
            DeleteObject(hbmp);
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
            res.map(|jpg| (jpg, w.max(0) as u32, h.max(0) as u32))
        }
    }

    fn send_mouse(dx: i32, dy: i32, flags: u32, mouse_data: i32) -> bool {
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
        unsafe { SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32) > 0 }
    }

    fn send_vk(vk: u16, key_up: bool) -> bool {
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
        unsafe { SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32) > 0 }
    }

    fn send_key_event(ev: KeyEvent) -> bool {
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
        unsafe { SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32) > 0 }
    }

    fn send_unicode_unit(unit: u16) -> bool {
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
        unsafe { SendInput(2, pair.as_ptr(), std::mem::size_of::<INPUT>() as i32) > 0 }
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

    #[link(name = "winmm")]
    extern "system" {
        fn PlaySoundW(psz_sound: *const u16, hmod: *mut c_void, fdw_sound: u32) -> i32;
    }

    /// Plays an in-memory RIFF WAV buffer synchronously; cancelled immediately by `stop_local_tts()`.
    pub fn play_wav_memory_blocking(wav: &[u8]) {
        const SND_SYNC: u32 = 0x0000;
        const SND_MEMORY: u32 = 0x0004;
        if wav.len() >= 44 && wav.starts_with(b"RIFF") {
            unsafe {
                let _ = PlaySoundW(wav.as_ptr().cast(), null_mut(), SND_MEMORY | SND_SYNC);
            }
        }
    }

    /// Stops any active Windows SAPI speech synthesis process or in-memory WAV playback immediately.
    pub fn stop_local_tts() {
        unsafe {
            let _ = PlaySoundW(null(), null_mut(), 0);
        }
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
        let has_hangul = clean.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
        let voice_pattern = if has_hangul || crate::i18n::is_korean() {
            "ko*"
        } else {
            "en*"
        };
        let ps_script = format!(
            "Add-Type -AssemblyName System.Speech; \
             $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
             $v = $s.GetInstalledVoices() | Where-Object {{ $_.VoiceInfo.Culture.Name -like '{voice_pattern}' }} | Select-Object -First 1; \
             if ($v) {{ $s.SelectVoice($v.VoiceInfo.Name) }}; \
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
            .map_err(|e| {
                format!(
                    "{}: {e}",
                    crate::i18n::tr("Windows TTS launch failed", "Windows TTS 실행 실패")
                )
            })?;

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
        execute_local_action_with_opts(act, true)
    }

    pub fn execute_local_action_with_opts(
        act: &ParsedAiAction,
        prefer_existing_app: bool,
    ) -> (String, Option<(f64, f64)>) {
        let dx = (act.x.clamp(0.0, 1.0) * 65535.0).round() as i32;
        let dy = (act.y.clamp(0.0, 1.0) * 65535.0).round() as i32;
        let prefix_fail = |e: String| -> String {
            if e.starts_with("[실패") || e.starts_with("[FAIL") {
                e
            } else {
                format!("{} {e}", crate::i18n::tr("[FAIL]", "[실패]"))
            }
        };
        let uipi_err = || -> (String, Option<(f64, f64)>) {
            (
                crate::i18n::tr(
                    "[FAIL · UIPI Blocked] Windows privilege isolation blocked input to this window.",
                    "[실패 · UIPI 권한 차단] Windows 권한 제한으로 이 창에 입력할 수 없습니다.",
                )
                .into(),
                None,
            )
        };

        match act.action.as_str() {
            "click_element" => match act.element_id {
                Some(id) => match click_uia_element(id, act.double) {
                    Ok((msg, nx, ny)) => (msg, Some((nx, ny))),
                    Err(e) => (prefix_fail(e), None),
                },
                None => (
                    crate::i18n::tr(
                        "[FAIL] click_element is missing element_id.",
                        "[실패] click_element에 element_id가 없습니다.",
                    )
                    .into(),
                    None,
                ),
            },
            "inspect_ui" => {
                let title_opt = if act.title.trim().is_empty() {
                    None
                } else {
                    Some(act.title.as_str())
                };
                match inspect_active_window_uia(title_opt) {
                    Ok(snap) => (snap.format_for_prompt(), None),
                    Err(e) => (
                        prefix_fail(format!("{}: {e}", crate::i18n::tr("UI scan failed", "UI 스캔 실패"))),
                        None,
                    ),
                }
            }
            "search_files" => match search_user_files(&act.query, &act.folder) {
                Ok(res) => (res, None),
                Err(e) => (prefix_fail(e), None),
            },
            "open_path" => match open_local_path(&act.path) {
                Ok(res) => (res, None),
                Err(e) => (prefix_fail(e), None),
            },
            "clipboard_read" => (clipboard_read_text(), None),
            "clipboard_write" => match clipboard_write_text(&act.text) {
                Ok(res) => (res, None),
                Err(e) => (prefix_fail(e), None),
            },
            "focus_window" => match focus_window_by_title(&act.title) {
                Ok(msg) => (msg, None),
                Err(e) => (prefix_fail(e), None),
            },
            "open_url" => {
                let u = act.url.trim();
                if u.starts_with("https://") || u.starts_with("http://") {
                    match shell_open(u) {
                        Ok(()) => {
                            thread::sleep(Duration::from_millis(450));
                            (format!("{}: {u}", crate::i18n::tr("Opened URL", "URL 열기")), None)
                        }
                        Err(e) => (prefix_fail(e), None),
                    }
                } else {
                    (
                        crate::i18n::tr(
                            "[FAIL] Disallowed URL scheme (only http/https allowed)",
                            "[실패] 허용되지 않은 URL 형식입니다 (http/https만 허용)",
                        )
                        .into(),
                        None,
                    )
                }
            }
            "open_app" => match open_allowed_app(&act.app, prefer_existing_app) {
                Ok(msg) => (msg, None),
                Err(e) => (prefix_fail(e), None),
            },
            "move" => {
                let ok = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
                if !ok {
                    return uipi_err();
                }
                (
                    format!("{} ({:.2}, {:.2})", crate::i18n::tr("Move", "이동"), act.x, act.y),
                    Some((act.x, act.y)),
                )
            }
            "click" => {
                let m = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
                thread::sleep(Duration::from_millis(20));
                let d = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTDOWN, 0);
                thread::sleep(Duration::from_millis(25));
                let u = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTUP, 0);
                if !(m || d || u) {
                    return uipi_err();
                }
                thread::sleep(Duration::from_millis(40));
                let fg = unsafe { GetForegroundWindow() };
                if !fg.is_null() && !is_ignored_hwnd(fg, &hwnd_title(fg), true) {
                    LAST_TARGET_HWND.store(fg as usize, Ordering::Release);
                }
                (
                    format!("{} ({:.2}, {:.2})", crate::i18n::tr("Click", "클릭"), act.x, act.y),
                    Some((act.x, act.y)),
                )
            }
            "double_click" => {
                let mut any_sent = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
                for _ in 0..2 {
                    thread::sleep(Duration::from_millis(25));
                    any_sent |= send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTDOWN, 0);
                    thread::sleep(Duration::from_millis(20));
                    any_sent |= send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_LEFTUP, 0);
                }
                if !any_sent {
                    return uipi_err();
                }
                (
                    format!("{} ({:.2}, {:.2})", crate::i18n::tr("Double-click", "더블클릭"), act.x, act.y),
                    Some((act.x, act.y)),
                )
            }
            "right_click" => {
                let m = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
                thread::sleep(Duration::from_millis(20));
                let d = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_RIGHTDOWN, 0);
                thread::sleep(Duration::from_millis(25));
                let u = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_RIGHTUP, 0);
                if !(m || d || u) {
                    return uipi_err();
                }
                (
                    format!("{} ({:.2}, {:.2})", crate::i18n::tr("Right-click", "우클릭"), act.x, act.y),
                    Some((act.x, act.y)),
                )
            }
            "scroll" => {
                let m = send_mouse(dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, 0);
                let d = if act.delta == 0 { -240 } else { act.delta as i32 };
                let w = send_mouse(0, 0, MOUSEEVENTF_WHEEL, d);
                if !(m || w) {
                    return uipi_err();
                }
                (format!("{} ({d})", crate::i18n::tr("Scroll", "스크롤")), Some((act.x, act.y)))
            }
            "type" => {
                ensure_non_ai_foreground();
                let char_count = act.text.chars().count();
                let use_paste = char_count > 24 || act.text.trim_end_matches('\n').contains('\n');
                if use_paste {
                    let prev_clip = crate::win_clipboard::read_clipboard();
                    let clip_text = act.text.replace("\r\n", "\n").replace('\n', "\r\n");
                    if crate::win_clipboard::write_clipboard(
                        ClipboardFormat::Utf8Text,
                        clip_text.as_bytes(),
                    ) {
                        thread::sleep(Duration::from_millis(35));
                        let cd = send_vk(VK_LCONTROL, false);
                        thread::sleep(Duration::from_millis(12));
                        let vd = send_vk(0x56, false);
                        thread::sleep(Duration::from_millis(16));
                        let vu = send_vk(0x56, true);
                        thread::sleep(Duration::from_millis(12));
                        let cu = send_vk(VK_LCONTROL, true);
                        thread::sleep(Duration::from_millis(120));
                        if let Some(prev) = prev_clip {
                            let _ = crate::win_clipboard::write_clipboard(prev.format, &prev.data);
                        }
                        if !(cd || vd || vu || cu) {
                            return uipi_err();
                        }
                        return (
                            if crate::i18n::is_korean() {
                                format!("붙여넣기 입력 ({char_count}자)")
                            } else {
                                format!("Pasted text ({char_count} chars)")
                            },
                            None,
                        );
                    }
                }
                let mut any_attempted = false;
                let mut any_sent = false;
                for ch in act.text.chars() {
                    match ch {
                        '\n' => {
                            any_attempted = true;
                            any_sent |= send_vk(VK_RETURN, false);
                            any_sent |= send_vk(VK_RETURN, true);
                        }
                        '\r' => {}
                        '\t' => {
                            any_attempted = true;
                            any_sent |= send_vk(VK_TAB, false);
                            any_sent |= send_vk(VK_TAB, true);
                        }
                        _ => {
                            let mut buf = [0u16; 2];
                            for u in ch.encode_utf16(&mut buf).iter().copied() {
                                any_attempted = true;
                                any_sent |= send_unicode_unit(u);
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                if any_attempted && !any_sent {
                    return uipi_err();
                }
                (
                    format!("{}: {}", crate::i18n::tr("Type", "입력"), act.text.replace('\n', "↵")),
                    None,
                )
            }
            "key" | "hotkey" | "press" => {
                ensure_non_ai_foreground();
                let mut any_attempted = false;
                let mut any_sent = false;
                if let Some(evs) = key_name_to_events(&act.key) {
                    for ev in evs {
                        any_attempted = true;
                        any_sent |= send_key_event(ev);
                        thread::sleep(Duration::from_millis(16));
                    }
                }
                if any_attempted && !any_sent {
                    return uipi_err();
                }
                (format!("{}: {}", crate::i18n::tr("Key", "키 입력"), act.key), None)
            }
            "key_sequence" => {
                ensure_non_ai_foreground();
                let mut any_attempted = false;
                let mut any_sent = false;
                for k in &act.keys {
                    if let Some(evs) = key_name_to_events(k) {
                        for ev in evs {
                            any_attempted = true;
                            any_sent |= send_key_event(ev);
                            thread::sleep(Duration::from_millis(14));
                        }
                    }
                    thread::sleep(Duration::from_millis(55));
                }
                if any_attempted && !any_sent {
                    return uipi_err();
                }
                (
                    format!("{}: {}", crate::i18n::tr("Key sequence", "연속 키"), act.keys.join(" → ")),
                    None,
                )
            }
            a if crate::gestures::is_gesture_action(a) => {
                let dummy_abort = std::sync::atomic::AtomicBool::new(false);
                match execute_local_gesture_batch(std::slice::from_ref(act), &dummy_abort) {
                    Ok(msg) => (msg, Some((act.x, act.y))),
                    Err(e) => (prefix_fail(e), None),
                }
            }
            "wait" => {
                thread::sleep(Duration::from_millis(500));
                (crate::i18n::tr("Wait", "대기").into(), None)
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

/// Returns true when a Win32 extended window style marks an overlay/tool/non-activating window
/// (`WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT`).
#[cfg(any(windows, test))]
pub(crate) fn is_ignored_ex_style(ex_style: u32) -> bool {
    const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
    (ex_style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT)) != 0
}

/// Bidirectional Korean/English window title matcher so LLM queries like `"Notepad"` match `"제목 없음 - 메모장"`.
pub(crate) fn window_title_matches_query(title: &str, query: &str) -> bool {
    let t = title.trim().to_ascii_lowercase();
    let q = query.trim().to_ascii_lowercase();
    if t.is_empty() || q.is_empty() {
        return false;
    }
    if t.contains(&q) {
        return true;
    }
    const ALIAS_PAIRS: &[(&str, &str)] = &[
        ("notepad", "메모장"),
        ("explorer", "파일 탐색기"),
        ("explorer", "탐색기"),
        ("calc", "계산기"),
        ("calculator", "계산기"),
        ("kakaotalk", "카카오톡"),
        ("kakao", "카카오톡"),
        ("chrome", "크롬"),
        ("edge", "엣지"),
        ("settings", "설정"),
        ("terminal", "터미널"),
        ("paint", "그림판"),
        ("word", "워드"),
        ("excel", "엑셀"),
        ("powerpoint", "파워포인트"),
        ("aside", "어사이드"),
        ("slack", "슬랙"),
        ("notion", "노션"),
        ("discord", "디스코드"),
    ];
    ALIAS_PAIRS.iter().any(|&(a, b)| {
        (q.contains(a) && t.contains(b)) || (q.contains(b) && t.contains(a))
    })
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
        assert!(err1.contains("허용되지 않은") || err1.contains("not allowed"));
        let err2 = local_win::open_local_path(r"C:\nonexistent_file_xyz_999.txt").unwrap_err();
        assert!(err2.contains("존재하지 않습니다") || err2.contains("does not exist"));
    }

    #[cfg(windows)]
    #[test]
    fn search_user_files_scans_quickly() {
        let res = local_win::search_user_files("", "downloads").unwrap();
        assert!(res.contains("파일 검색 결과") || res.contains("file search results") || res.contains("File search results"));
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

    #[test]
    fn pcm16_to_wav_bytes_produces_valid_16khz_mono_header() {
        let pcm = vec![0u8; 640];
        let wav = pcm16_to_wav_bytes(&pcm, 16_000);
        assert_eq!(wav.len(), 44 + 640);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes([wav[20], wav[21]]), 1);
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1);
        assert_eq!(u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]), 16_000);
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]), 640);
    }

    #[test]
    fn mic_vad_captures_speech_with_preroll_and_emits_after_silence() {
        let mut vad = MicVad::new();
        let quiet = vec![40i16; 320]; // ~0.0012 RMS
        let loud = vec![6000i16; 320]; // ~0.183 RMS
        for _ in 0..5 {
            assert!(vad.feed_pcm16_frame(&quiet).2.is_none());
        }
        // Trigger speech across 20 frames (400 ms)
        let mut saw_speech = false;
        for _ in 0..20 {
            let (_, sp, out) = vad.feed_pcm16_frame(&loud);
            if sp { saw_speech = true; }
            assert!(out.is_none());
        }
        assert!(saw_speech);
        // Feed 50 silent frames (1000 ms) -> should emit complete utterance including pre-roll!
        let mut emitted = None;
        for _ in 0..50 {
            if let Some(u) = vad.feed_pcm16_frame(&quiet).2 {
                emitted = Some(u);
                break;
            }
        }
        let pcm = emitted.expect("expected VAD utterance emission");
        assert!(pcm.len() > 20 * 320 * 2, "expected pre-roll bytes included");
    }

    #[test]
    fn mic_vad_captures_quiet_laptop_speech_without_false_trigger_on_idle_hiss() {
        let mut vad = MicVad::new();
        let idle = vec![80i16; 320]; // ~0.0024 RMS (typical laptop mic floor)
        let quiet_voice = vec![650i16; 320]; // ~0.0198 RMS (soft speech from laptop distance)
        for _ in 0..15 {
            let (_, sp, out) = vad.feed_pcm16_frame(&idle);
            assert!(!sp && out.is_none());
        }
        let mut saw_speech = false;
        for _ in 0..20 {
            let (_, sp, _) = vad.feed_pcm16_frame(&quiet_voice);
            if sp {
                saw_speech = true;
            }
        }
        assert!(saw_speech, "quiet laptop speech must trigger VAD");
        let mut emitted = None;
        for _ in 0..50 {
            if let Some(u) = vad.feed_pcm16_frame(&idle).2 {
                emitted = Some(u);
                break;
            }
        }
        assert!(emitted.is_some(), "expected quiet speech utterance emission");
    }

    #[test]
    fn bridge_action_json_preserves_remote_app_url_and_title() {
        let app_act = parse_ai_action(r#"{"action":"open_app","app":"Aside","thought":"open aside"}"#)
            .expect("parse open_app");
        let app_rt = parse_ai_action(&format_bridge_action_json(&app_act))
            .expect("roundtrip open_app");
        assert_eq!(app_rt.action, "open_app");
        assert_eq!(app_rt.app, "Aside");

        let url_act = parse_ai_action(r#"{"action":"open_url","url":"https://hisoka.blog"}"#)
            .expect("parse open_url");
        let url_rt = parse_ai_action(&format_bridge_action_json(&url_act))
            .expect("roundtrip open_url");
        assert_eq!(url_rt.action, "open_url");
        assert_eq!(url_rt.url, "https://hisoka.blog");

        let focus_act = parse_ai_action(r#"{"action":"focus_window","title":"메모장"}"#)
            .expect("parse focus_window");
        let focus_rt = parse_ai_action(&format_bridge_action_json(&focus_act))
            .expect("roundtrip focus_window");
        assert_eq!(focus_rt.action, "focus_window");
        assert_eq!(focus_rt.title, "메모장");
    }

    #[test]
    fn static_system_prompt_is_invariant_to_dynamic_windows_and_uia() {
        let s1 = desktop_static_system_prompt("Windows", Some("HUD"));
        let s2 = desktop_static_system_prompt("Windows", Some("HUD"));
        assert_eq!(s1, s2);
        assert!(!s1.contains("테트리스"));
        assert!(s1.contains("click_element"));
        let d1 = desktop_dynamic_context_block(&["WinA".into()], Some("[1] Button \"OK\""), true, true);
        let d2 = desktop_dynamic_context_block(&["WinB".into()], Some("[2] Button \"Cancel\""), true, true);
        assert_ne!(d1, d2);
        assert!(d1.contains("Set-of-Mark"));

        let remote_p = desktop_static_system_prompt_ex("Windows", false, None);
        assert!(remote_p.contains("\"open_app\""));
        assert!(remote_p.contains("Aside"));
        assert!(!remote_p.contains("- \"click_element\":"));
        assert!(!remote_p.contains("- \"search_files\":"));
    }

    #[test]
    fn draw_set_of_mark_bgra_paints_border_and_badge_without_oob() {
        let (w, h) = (320u32, 200u32);
        let mut buf = vec![0x80u8; (w * h * 4) as usize];
        draw_set_of_mark_bgra(
            &mut buf,
            w,
            h,
            &[
                (1, 40, 40, 80, 32),
                (2, 290, 180, 60, 40), // clips past right/bottom edge — must stay safe
                (3, 0, 0, 310, 190),   // huge container — must be skipped
            ],
        );
        // Box 1 top border pixel must be amber BGR (0x0B, 0x9E, 0xF5, 0xFF)
        let idx = ((40 * w + 80) * 4) as usize;
        assert_eq!(&buf[idx..idx + 4], &[0x0B, 0x9E, 0xF5, 0xFF]);
        // Container 3 bottom-right non-overlapping area remains untouched
        let untouched = ((10 * w + 300) * 4) as usize;
        assert_eq!(buf[untouched], 0x80);
    }

    #[test]
    fn bridge_action_json_preserves_drag_hold_and_key_sequence() {
        let mut act = ParsedAiAction::done(String::new());
        act.action = "drag".into();
        act.x = 0.2;
        act.y = 0.3;
        act.x2 = 0.8;
        act.y2 = 0.7;
        act.duration_ms = 420;
        act.button = "left".into();
        act.keys = vec!["ctrl+a".into(), "enter".into()];
        let raw = format_bridge_action_json(&act);
        let parsed = parse_json(&raw).expect("valid bridge action json");
        assert_eq!(parsed.get_str("action"), Some("drag"));
        assert!((parsed.get_f64("x2").unwrap_or(0.0) - 0.8).abs() < 1e-4);
        assert!((parsed.get_f64("y2").unwrap_or(0.0) - 0.7).abs() < 1e-4);
        assert_eq!(parsed.get_f64("duration_ms").unwrap_or(0.0) as u32, 420);
        assert_eq!(parsed.get("keys").and_then(JsonVal::as_arr).map(|a| a.len()), Some(2));
    }

    #[test]
    fn parse_snapshot_max_width_clamps_and_defaults() {
        assert_eq!(parse_snapshot_max_width(None), 960);
        assert_eq!(parse_snapshot_max_width(Some("foo=bar")), 960);
        assert_eq!(parse_snapshot_max_width(Some("max_width=1280")), 1280);
        assert_eq!(parse_snapshot_max_width(Some("a=1&max_width=320")), 640);
        assert_eq!(parse_snapshot_max_width(Some("max_width=4096")), 1920);
        assert_eq!(parse_snapshot_max_width(Some("max_width=bad")), 960);
    }

    #[test]
    fn window_title_matches_bilingual_korean_english_aliases() {
        assert!(window_title_matches_query("제목 없음 - 메모장", "Notepad"));
        assert!(window_title_matches_query("제목 없음 - 메모장", "메모장"));
        assert!(window_title_matches_query("카카오톡", "KakaoTalk"));
        assert!(window_title_matches_query("Computer-Mirror - 파일 탐색기", "explorer"));
        assert!(!window_title_matches_query("제목 없음 - 메모장", "Chrome"));
    }

    #[test]
    fn ignored_ex_style_filters_overlays_but_allows_normal_apps() {
        assert!(is_ignored_ex_style(0x820_0088)); // Smooth overlay (NOACTIVATE + TOOLWINDOW)
        assert!(is_ignored_ex_style(0x808_0088)); // CMTopHud
        assert!(is_ignored_ex_style(0x000_0020)); // WS_EX_TRANSPARENT
        assert!(!is_ignored_ex_style(0x000_0110)); // Notepad
        assert!(!is_ignored_ex_style(0x020_0100)); // Aside
    }
}
