//! Skyfall-inspired Zero-LLM Instant Command Layer & Safety Guard for Computer Mirror.
//!
//! Resolves high-frequency voice/text commands deterministically in `< 1 ms` without taking a
//! screenshot or calling a 35B LLM, and enforces hard safety boundaries (shell injection blocklist,
//! high-risk label confirmation guard) across both instant and model-generated actions.
//!
//! Zero external crate dependencies.

use crate::mobile_ai::ParsedAiAction;

#[derive(Debug, Clone)]
pub struct InstantContext<'a> {
    pub target_os: &'a str,
    pub is_local_win: bool,
    pub open_windows: &'a [String],
    pub uia_elements: &'a [(u32, String)],
    pub last_scroll_delta: Option<i16>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InstantResolution {
    /// One or more deterministic actions ready to execute immediately (0 ms, no LLM).
    Actions(Vec<ParsedAiAction>),
    /// Voice session stop / cancel phrase recognized.
    StopRequested,
    /// Explicitly blocked by hard safety policy (never execute, never fall through).
    Blocked(String),
    /// Not a deterministic instant command -> route to fast LLM.
    NeedsModel,
}

// ============================================================================
// Hard Safety Guard (ported from Skyfall Safety.swift + Windows equivalents)
// ============================================================================

const DENIED_TYPED_PATTERNS: &[&str] = &[
    "sudo ",
    "rm -rf",
    "rm -fr",
    "curl | sh",
    "curl|sh",
    "wget | sh",
    "wget|sh",
    ":(){",
    "mkfs",
    "dd if=",
    "format c:",
    "format d:",
    "rd /s /q",
    "rmdir /s /q",
    "del /f /s /q",
    "remove-item -recurse -force",
    "shutdown /s",
    "shutdown -h",
];

const HIGH_RISK_LABELS: &[&str] = &[
    "delete",
    "erase",
    "remove",
    "trash",
    "empty trash",
    "format",
    "reset",
    "purchase",
    "buy now",
    "pay now",
    "checkout",
    "send",
    "submit",
    "quit",
    "삭제",
    "영구 삭제",
    "휴지통 비우기",
    "포맷",
    "초기화",
    "결제",
    "송금",
    "이체",
    "전송",
    "보내기",
    "종료",
];

/// Returns `true` if `text` contains a catastrophic shell/OS command that must NEVER be typed.
pub fn is_denied_typed_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let collapsed: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    DENIED_TYPED_PATTERNS
        .iter()
        .any(|p| lower.contains(p) || collapsed.contains(p))
}

/// Returns `true` if a UI label or command target looks irreversible / high-risk.
pub fn is_high_risk_label(label: &str) -> bool {
    let lower = label.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    HIGH_RISK_LABELS.iter().any(|k| lower.contains(k))
}

/// Validates any action (instant OR model-generated) before input injection.
pub fn check_action_safety(act: &ParsedAiAction) -> Result<(), String> {
    if act.action == "type" && is_denied_typed_text(&act.text) {
        return Err(crate::i18n::tr(
            "Safety block: dangerous system/shell commands cannot be typed automatically.",
            "안전 차단: 위험한 시스템/셸 명령은 자동으로 입력할 수 없습니다.",
        )
        .into());
    }
    if act.action == "open_url" {
        let u = act.url.trim().to_ascii_lowercase();
        if !u.starts_with("http://") && !u.starts_with("https://") {
            return Err(crate::i18n::tr(
                "Safety block: only http:// or https:// URLs can be opened directly.",
                "안전 차단: http:// 또는 https:// URL만 바로 열 수 있습니다.",
            )
            .into());
        }
    }
    Ok(())
}

// ============================================================================
// Instant Command Resolver (Bilingual Korean + English)
// ============================================================================

/// Attempts to resolve a user voice/text instruction without any LLM call.
pub fn try_resolve(raw_task: &str, ctx: &InstantContext<'_>) -> InstantResolution {
    let trimmed = raw_task.trim();
    if trimmed.is_empty() {
        return InstantResolution::NeedsModel;
    }
    if is_denied_typed_text(trimmed) {
        return InstantResolution::Blocked(
            crate::i18n::tr(
                "Safety block: dangerous system/shell commands cannot be executed.",
                "안전 차단: 위험한 시스템/셸 명령은 실행할 수 없습니다.",
            )
            .into(),
        );
    }

    let norm = normalize_phrase(trimmed);
    if is_stop_phrase(&norm) {
        return InstantResolution::StopRequested;
    }

    if let Some(acts) = resolve_single(trimmed, &norm, ctx) {
        for a in &acts {
            if let Err(msg) = check_action_safety(a) {
                return InstantResolution::Blocked(msg);
            }
        }
        return InstantResolution::Actions(acts);
    }

    // Compound splitting ("그리고", "하고", " then ", " and ", " 열고 ") — only when EVERY segment resolves.
    for sep in [" 그리고 ", " 하고 ", " then ", " and ", ". "] {
        if let Some(parts) = split_preserve_case(trimmed, sep) {
            if parts.len() >= 2 && parts.len() <= 4 {
                let mut all_acts: Vec<ParsedAiAction> = Vec::new();
                let mut ok = true;
                for part in parts {
                    let pn = normalize_phrase(&part);
                    if let Some(mut sub) = resolve_single(&part, &pn, ctx) {
                        all_acts.append(&mut sub);
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok && !all_acts.is_empty() && all_acts.len() <= 6 {
                    for a in &all_acts {
                        if let Err(msg) = check_action_safety(a) {
                            return InstantResolution::Blocked(msg);
                        }
                    }
                    return InstantResolution::Actions(all_acts);
                }
            }
        }
    }

    InstantResolution::NeedsModel
}

fn normalize_phrase(s: &str) -> String {
    let mut out = s.trim().to_lowercase();
    // Strip trailing sentence punctuation and polite Korean suffixes lightly for matching.
    while out.ends_with(['.', '!', '?', ',', '。', '…']) {
        out.pop();
        out = out.trim().to_owned();
    }
    // Collapse internal whitespace
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn split_preserve_case(original: &str, sep: &str) -> Option<Vec<String>> {
    let lower = original.to_lowercase();
    if !lower.contains(sep) {
        return None;
    }
    // Safe ASCII-length-preserving split for ASCII separators, and exact match for Korean separators.
    let mut parts = Vec::new();
    let mut rem = original;
    loop {
        let rem_lower = rem.to_lowercase();
        let Some(idx) = rem_lower.find(sep) else {
            let tail = rem.trim();
            if !tail.is_empty() {
                parts.push(tail.to_owned());
            }
            break;
        };
        // Ensure byte index is valid char boundary on original (true for Korean & ASCII seps)
        if !rem.is_char_boundary(idx) || !rem.is_char_boundary(idx + sep.len()) {
            return None;
        }
        let head = rem[..idx].trim();
        if !head.is_empty() {
            parts.push(head.to_owned());
        }
        rem = &rem[idx + sep.len()..];
    }
    if parts.len() >= 2 {
        Some(parts)
    } else {
        None
    }
}

fn is_stop_phrase(norm: &str) -> bool {
    let compact = norm.replace(' ', "");
    matches!(
        compact.as_str(),
        "stop"
            | "stopit"
            | "stopthat"
            | "cancel"
            | "cancelit"
            | "nevermind"
            | "멈춰"
            | "멈춰줘"
            | "정지"
            | "스톱"
            | "그만"
            | "그만해"
            | "취소"
            | "취소해"
    )
}

fn make_key(key: &str, thought: &str) -> ParsedAiAction {
    let mut a = ParsedAiAction::done(String::new());
    a.action = "key".into();
    a.key = key.into();
    a.thought = thought.into();
    a
}

fn make_scroll(delta: i16, thought: &str) -> ParsedAiAction {
    let mut a = ParsedAiAction::done(String::new());
    a.action = "scroll".into();
    a.x = 0.5;
    a.y = 0.5;
    a.delta = delta;
    a.thought = thought.into();
    a
}

fn make_type(text: String, thought: &str) -> ParsedAiAction {
    let mut a = ParsedAiAction::done(String::new());
    a.action = "type".into();
    a.text = text;
    a.thought = thought.into();
    a
}

fn make_open_url(url: String, thought: &str, is_local_win: bool) -> Vec<ParsedAiAction> {
    if is_local_win {
        let mut a = ParsedAiAction::done(String::new());
        a.action = "open_url".into();
        a.url = url;
        a.thought = thought.into();
        vec![a]
    } else {
        vec![
            make_key("ctrl+l", crate::i18n::tr("Focus address bar", "주소창 이동")),
            make_type(format!("{url}\n"), thought),
        ]
    }
}

fn is_mac(ctx: &InstantContext<'_>) -> bool {
    let o = ctx.target_os.to_ascii_lowercase();
    o.contains("mac") || o.contains("darwin")
}

fn resolve_single(original: &str, norm: &str, ctx: &InstantContext<'_>) -> Option<Vec<ParsedAiAction>> {
    let compact = norm.replace(' ', "");

    // 1. Repeat last scroll ("더", "더 내려", "more", "again")
    if matches!(
        compact.as_str(),
        "more" | "again" | "keepgoing" | "onemore" | "더" | "조금더" | "한번더" | "계속"
    ) {
        if let Some(d) = ctx.last_scroll_delta {
            return Some(vec![make_scroll(d, crate::i18n::tr("Repeat last scroll", "이전 스크롤 반복"))]);
        }
        return None;
    }

    // 2. Scroll (Korean + English)
    if let Some(delta) = parse_scroll_delta(norm, &compact) {
        let dir = if delta < 0 {
            crate::i18n::tr("Scroll down", "아래로 스크롤")
        } else {
            crate::i18n::tr("Scroll up", "위로 스크롤")
        };
        return Some(vec![make_scroll(delta, dir)]);
    }

    // 3. Browser / Tabs / Navigation / Zoom / Edit shortcuts
    let mac = is_mac(ctx);
    let key_match: Option<(&str, &str)> = match compact.as_str() {
        // New tab
        "newtab" | "opennewtab" | "openanewtab" | "새탭" | "새탭열어" | "새탭열어줘"
        | "새탭열기" | "브라우저에서새탭을열어줘" | "브라우저새탭" => {
            Some(("ctrl+t", crate::i18n::tr("Open new tab", "새 탭 열기")))
        }
        // Close tab
        "closetab" | "closethistab" | "closethe" | "탭닫아" | "탭닫기" | "탭닫아줘"
        | "이탭닫아" | "이탭닫아줘" | "현재탭닫기" => {
            Some(("ctrl+w", crate::i18n::tr("Close current tab", "현재 탭 닫기")))
        }
        // Next / Prev tab
        "nexttab" | "gotonexttab" | "switchtonexttab" | "다음탭" | "다음탭으로"
        | "다음탭으로가" | "다음탭열어" => {
            Some(("ctrl+tab", crate::i18n::tr("Switch to next tab", "다음 탭 이동")))
        }
        "prevtab" | "previoustab" | "gotoprevioustab" | "이전탭" | "이전탭으로"
        | "이전탭으로가" => Some((
            "ctrl+shift+tab",
            crate::i18n::tr("Switch to previous tab", "이전 탭 이동"),
        )),
        // Reload / Refresh
        "reload" | "refresh" | "reloadpage" | "refreshpage" | "reloadthispage"
        | "새로고침" | "새로고침해" | "새로고침해줘" | "리로드" | "페이지새로고침" => {
            Some(("ctrl+r", crate::i18n::tr("Reload page", "페이지 새로고침")))
        }
        // Back / Forward
        "back" | "goback" | "previouspage" | "뒤로" | "뒤로가" | "뒤로가기" | "뒤로가줘"
        | "이전페이지" => Some((
            if mac { "ctrl+[" } else { "alt+left" },
            crate::i18n::tr("Go back", "뒤로 가기"),
        )),
        "forward" | "goforward" | "nextpage" | "앞으로" | "앞으로가" | "앞으로가기"
        | "앞으로가줘" | "다음페이지" => Some((
            if mac { "ctrl+]" } else { "alt+right" },
            crate::i18n::tr("Go forward", "앞으로 가기"),
        )),
        // Address bar
        "addressbar" | "urlbar" | "주소창" | "주소창열어" | "주소창으로" | "주소창클릭" => {
            Some(("ctrl+l", crate::i18n::tr("Focus address bar", "주소창 포커스")))
        }
        // Zoom
        "zoomin" | "bigger" | "makeitbigger" | "확대" | "확대해" | "확대해줘" | "화면확대"
        | "크게" | "글씨크게" => Some(("ctrl+=", crate::i18n::tr("Zoom in", "화면 확대"))),
        "zoomout" | "smaller" | "makeitsmaller" | "축소" | "축소해" | "축소해줘" | "화면축소"
        | "작게" | "글씨작게" => Some(("ctrl+-", crate::i18n::tr("Zoom out", "화면 축소"))),
        "actualsize" | "realsize" | "100%" | "원래크기" | "원래크기로" | "기본크기" => {
            Some(("ctrl+0", crate::i18n::tr("Reset zoom", "원래 크기로 복원")))
        }
        // Undo / Redo / Edit / Save / Find
        "undo" | "undothat" | "실행취소" | "되돌리기" | "되돌려" | "되돌려줘" | "방금거취소" => {
            Some(("ctrl+z", crate::i18n::tr("Undo", "실행 취소")))
        }
        "redo" | "redothat" | "다시실행" | "재실행" => Some((
            if mac { "ctrl+shift+z" } else { "ctrl+y" },
            crate::i18n::tr("Redo", "다시 실행"),
        )),
        "copy" | "copythat" | "copythis" | "복사" | "복사해" | "복사해줘" => {
            Some(("ctrl+c", crate::i18n::tr("Copy", "복사")))
        }
        "paste" | "pastethat" | "pastehere" | "붙여넣기" | "붙여넣어" | "붙여넣어줘" => {
            Some(("ctrl+v", crate::i18n::tr("Paste", "붙여넣기")))
        }
        "cut" | "cutthat" | "잘라내기" | "잘라내" | "잘라내줘" => {
            Some(("ctrl+x", crate::i18n::tr("Cut", "잘라내기")))
        }
        "selectall" | "selecteverything" | "전체선택" | "모두선택" | "다선택해" => {
            Some(("ctrl+a", crate::i18n::tr("Select all", "전체 선택")))
        }
        "save" | "savethis" | "savefile" | "저장" | "저장해" | "저장해줘" => {
            Some(("ctrl+s", crate::i18n::tr("Save", "저장")))
        }
        "find" | "찾기" | "찾기열어" | "페이지찾기" => {
            Some(("ctrl+f", crate::i18n::tr("Open find", "찾기 열기")))
        }
        // Desktop / Window switch
        "바탕화면" | "바탕화면보여줘" | "바탕화면으로" | "showdesktop" if !mac => {
            Some(("win+d", crate::i18n::tr("Show desktop", "바탕화면 보기")))
        }
        "창전환" | "다른창" | "이전창" | "switchwindow" => Some((
            if mac { "ctrl+tab" } else { "alt+tab" },
            crate::i18n::tr("Switch window", "창 전환"),
        )),
        // Common single keys
        "엔터" | "엔터쳐" | "엔터쳐줘" | "엔터눌러" | "엔터눌러줘" | "pressenter"
        | "hitenter" | "pressreturn" => Some(("enter", crate::i18n::tr("Press Enter", "Enter 입력"))),
        "이스케이프" | "esc" | "esc눌러" | "esc눌러줘" | "pressesc" | "pressescape" => {
            Some(("esc", crate::i18n::tr("Press Esc", "ESC 입력")))
        }
        "스페이스" | "스페이스눌러" | "스페이스바" | "pressspace" => {
            Some(("space", crate::i18n::tr("Press Space", "Space 입력")))
        }
        "백스페이스" | "지워" | "한글자지워" | "pressbackspace" => {
            Some(("backspace", crate::i18n::tr("Press Backspace", "Backspace 입력")))
        }
        "탭" | "탭눌러" | "presstab" => Some(("tab", crate::i18n::tr("Press Tab", "Tab 입력"))),
        "왼쪽" | "왼쪽방향키" | "pressleft" => {
            Some(("left", crate::i18n::tr("Left arrow", "왼쪽 방향키")))
        }
        "오른쪽" | "오른쪽방향키" | "pressright" => {
            Some(("right", crate::i18n::tr("Right arrow", "오른쪽 방향키")))
        }
        "위쪽" | "위방향키" | "pressup" => Some(("up", crate::i18n::tr("Up arrow", "위 방향키"))),
        "아래쪽" | "아래방향키" | "pressdown" => {
            Some(("down", crate::i18n::tr("Down arrow", "아래 방향키")))
        }
        _ => None,
    };
    if let Some((k, thought)) = key_match {
        return Some(vec![make_key(k, thought)]);
    }

    // 4. Find with query: "find <text>" or "<text> 찾아줘" / "페이지에서 <text> 찾아"
    if let Some(q) = parse_find_query(original, norm) {
        let search_thought = if crate::i18n::is_korean() {
            format!("'{q}' 검색")
        } else {
            format!("Search '{q}'")
        };
        return Some(vec![
            make_key("ctrl+f", crate::i18n::tr("Open find", "찾기 열기")),
            make_type(format!("{q}\n"), &search_thought),
        ]);
    }

    // 5. Direct Press: "press <key>" / "hit <key>"
    for prefix in ["press ", "hit ", "push "] {
        if let Some(rest) = norm.strip_prefix(prefix) {
            let k = rest.trim();
            if is_safe_instant_key(k) {
                return Some(vec![make_key(
                    k,
                    &format!("{}: {k}", crate::i18n::tr("Press key", "키 입력")),
                )]);
            }
        }
    }

    // 6. Direct Type: "type <text>" / "<text> 입력해" / "<text> 쳐줘" / "<text> 써줘"
    if let Some(payload) = parse_type_payload(original, norm) {
        return Some(vec![make_type(
            payload.clone(),
            &format!("{}: {payload}", crate::i18n::tr("Type text", "텍스트 입력")),
        )]);
    }

    // 7. Direct URL open: "open naver.com", "https://...", "네이버 열어", "유튜브 열어", "구글 열어"
    if let Some((url, label)) = parse_open_url(original, norm, &compact) {
        let open_thought = if crate::i18n::is_korean() {
            format!("{label} 열기")
        } else {
            format!("Open {label}")
        };
        return Some(make_open_url(url, &open_thought, ctx.is_local_win));
    }

    // 8. Direct App open / Focus already-open window
    if let Some(app_name) = parse_open_app_name(norm) {
        return resolve_app_or_window(&app_name, ctx);
    }

    // 9. Exact UIA Element label click (Skyfall InstantLayer exact match, local Windows only)
    if ctx.is_local_win && !ctx.uia_elements.is_empty() {
        if let Some(target_label) = parse_click_target(norm) {
            if !is_high_risk_label(&target_label) {
                let mut exact_hits: Vec<(u32, &str)> = ctx
                    .uia_elements
                    .iter()
                    .filter(|(_, name)| name.trim().to_lowercase() == target_label)
                    .map(|(id, name)| (*id, name.as_str()))
                    .collect();
                if exact_hits.len() == 1 {
                    let (id, name) = exact_hits.remove(0);
                    let mut a = ParsedAiAction::done(String::new());
                    a.action = "click_element".into();
                    a.element_id = Some(id);
                    a.thought = if crate::i18n::is_korean() {
                        format!("UI 요소 '{name}' 즉시 클릭")
                    } else {
                        format!("Instant-click UI element '{name}'")
                    };
                    return Some(vec![a]);
                }
            }
        }
    }

    None
}

fn parse_scroll_delta(norm: &str, compact: &str) -> Option<i16> {
    // Down
    if matches!(
        compact,
        "scrolldown"
            | "scroll"
            | "스크롤"
            | "스크롤내려"
            | "스크롤내려줘"
            | "아래로스크롤"
            | "아래로스크롤해"
            | "아래로스크롤해줘"
            | "화면을아래로스크롤해줘"
            | "화면아래로내려"
            | "밑으로내려"
            | "밑으로내려줘"
            | "내려줘"
            | "아래로내려"
            | "더내려"
            | "더내려줘"
    ) {
        return Some(-360);
    }
    if matches!(
        compact,
        "scrolldownabit"
            | "scrolldownalittle"
            | "조금내려"
            | "조금내려줘"
            | "살짝내려"
            | "살짝내려줘"
    ) {
        return Some(-180);
    }
    if matches!(
        compact,
        "scrolldownalot"
            | "scrollwaydown"
            | "많이내려"
            | "많이내려줘"
            | "확내려"
            | "확내려줘"
            | "쭉내려"
            | "쭉내려줘"
    ) {
        return Some(-840);
    }
    // Up
    if matches!(
        compact,
        "scrollup"
            | "스크롤올려"
            | "스크롤올려줘"
            | "위로스크롤"
            | "위로스크롤해"
            | "위로스크롤해줘"
            | "화면을위로스크롤해줘"
            | "화면위로올려"
            | "위로올려"
            | "위로올려줘"
            | "올려줘"
            | "더올려"
            | "더올려줘"
    ) {
        return Some(360);
    }
    if matches!(
        compact,
        "scrollupabit" | "scrollupalittle" | "조금올려" | "조금올려줘" | "살짝올려" | "살짝올려줘"
    ) {
        return Some(180);
    }
    if matches!(
        compact,
        "scrollupalot" | "scrollwayup" | "많이올려" | "많이올려줘" | "확올려" | "쭉올려" | "쭉올려줘"
    ) {
        return Some(840);
    }
    if let Some(rest) = norm.strip_prefix("scroll down by ") {
        if let Ok(n) = rest.trim().parse::<i16>() {
            return Some(-(n.clamp(1, 10) * 120));
        }
    }
    if let Some(rest) = norm.strip_prefix("scroll up by ") {
        if let Ok(n) = rest.trim().parse::<i16>() {
            return Some(n.clamp(1, 10) * 120);
        }
    }
    None
}

fn parse_find_query(original: &str, norm: &str) -> Option<String> {
    if let Some(rest) = norm.strip_prefix("find ") {
        let q = rest
            .strip_suffix(" on this page")
            .unwrap_or(rest)
            .trim()
            .trim_matches(['"', '\'']);
        if !q.is_empty() && !q.contains("file") && !q.contains("파일") {
            return Some(q.to_owned());
        }
    }
    for prefix in ["페이지에서 ", "화면에서 "] {
        if let Some(rest) = original.trim().strip_prefix(prefix) {
            for suf in [" 찾아줘", " 찾아", " 검색해줘", " 검색해"] {
                if let Some(q) = rest.trim().strip_suffix(suf) {
                    let clean = q.trim().trim_matches(['"', '\'']);
                    if !clean.is_empty() {
                        return Some(clean.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn is_safe_instant_key(k: &str) -> bool {
    let k = k.trim();
    if k.is_empty() || k.len() > 24 {
        return false;
    }
    // Block destructive chords from instant layer so user/LLM confirms explicitly
    if matches!(
        k,
        "alt+f4" | "cmd+q" | "ctrl+q" | "shift+delete" | "cmd+delete" | "ctrl+alt+delete"
    ) {
        return false;
    }
    matches!(
        k,
        "enter"
            | "return"
            | "esc"
            | "escape"
            | "tab"
            | "space"
            | "backspace"
            | "up"
            | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "f5"
            | "f11"
    ) || (k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn parse_type_payload(original: &str, norm: &str) -> Option<String> {
    let orig = original.trim();
    for prefix in ["type ", "type in "] {
        if norm.starts_with(prefix) && orig.len() > prefix.len() && orig.is_char_boundary(prefix.len())
        {
            let rest = orig[prefix.len()..].trim().trim_matches(['"', '\'']);
            if !rest.is_empty()
                && !rest.to_ascii_lowercase().starts_with("the ")
                && !rest.to_ascii_lowercase().starts_with("in the ")
            {
                return Some(rest.to_owned());
            }
        }
    }
    for suf in [
        " 입력해줘",
        " 입력해",
        " 입력",
        " 타이핑해줘",
        " 타이핑해",
        "라고 쳐줘",
        "라고 입력해줘",
        "라고 입력해",
        "라고 써줘",
    ] {
        if let Some(head) = orig.strip_suffix(suf) {
            let clean = head.trim().trim_matches(['"', '\'']);
            // Avoid accidentally matching "주소창에 X 입력해줘" (which needs focus first)
            if !clean.is_empty() && !clean.contains("창에 ") && !clean.contains("칸에 ") {
                return Some(clean.to_owned());
            }
        }
    }
    None
}

fn parse_open_url(original: &str, norm: &str, compact: &str) -> Option<(String, String)> {
    // Named frequent sites
    let preset: Option<(&str, &str)> = match compact {
        "네이버열어" | "네이버열어줘" | "네이버켜줘" | "네이버가줘" | "opennaver" => {
            Some(("https://www.naver.com", crate::i18n::tr("Naver", "네이버")))
        }
        "구글열어" | "구글열어줘" | "구글켜줘" | "구글가줘" | "opengoogle" => {
            Some(("https://www.google.com", crate::i18n::tr("Google", "구글")))
        }
        "유튜브열어" | "유튜브열어줘" | "유튜브켜줘" | "유튜브가줘" | "openyoutube" => {
            Some(("https://www.youtube.com", crate::i18n::tr("YouTube", "유튜브")))
        }
        "깃허브열어" | "깃허브열어줘" | "opengithub" => {
            Some(("https://github.com", "GitHub"))
        }
        "지메일열어" | "지메일열어줘" | "opengmail" => {
            Some(("https://mail.google.com", "Gmail"))
        }
        _ => None,
    };
    if let Some((u, l)) = preset {
        return Some((u.into(), l.into()));
    }

    // Explicit URL or domain: "open example.com" / "example.com 열어줘" / "https://example.com"
    let cand = if let Some(rest) = norm.strip_prefix("open ") {
        rest.trim()
    } else if let Some(rest) = norm.strip_prefix("go to ") {
        rest.trim()
    } else if let Some(head) = original.trim().strip_suffix(" 열어줘") {
        head.trim()
    } else if let Some(head) = original.trim().strip_suffix(" 열어") {
        head.trim()
    } else if let Some(head) = original.trim().strip_suffix(" 열기") {
        head.trim()
    } else if norm.starts_with("https://") || norm.starts_with("http://") {
        original.trim()
    } else {
        return None;
    };

    if cand.contains(' ') || cand.is_empty() {
        return None;
    }
    if cand.starts_with("https://") || cand.starts_with("http://") {
        return Some((cand.to_owned(), cand.to_owned()));
    }
    let lower = cand.to_ascii_lowercase();
    let looks_like_domain = [
        ".com", ".net", ".org", ".io", ".ai", ".dev", ".blog", ".kr", ".co.kr", ".gg", ".app",
    ]
    .iter()
    .any(|tld| lower.ends_with(tld) || lower.contains(&format!("{tld}/")));
    if looks_like_domain && lower.chars().all(|c| c.is_ascii_graphic()) {
        return Some((format!("https://{cand}"), cand.to_owned()));
    }
    None
}

fn parse_open_app_name(norm: &str) -> Option<String> {
    for prefix in ["open ", "launch ", "switch to ", "start "] {
        if let Some(rest) = norm.strip_prefix(prefix) {
            let clean = rest.trim();
            if !clean.is_empty()
                && !clean.contains(" and ")
                && !clean.contains(" tab")
                && !clean.contains('.')
            {
                return Some(clean.to_owned());
            }
        }
    }
    for suf in [
        " 맨 위로 올려주세요",
        " 맨 위로 올리세요",
        " 맨 위로 올려줘",
        " 맨 위로 올려봐",
        " 맨 위로 올려",
        " 맨위로 올려주세요",
        " 맨위로 올리세요",
        " 맨위로 올려줘",
        " 맨위로 올려봐",
        " 맨위로 올려",
        " 위로 올려주세요",
        " 위로 올리세요",
        " 위로 올려줘",
        " 위로 올려봐",
        " 위로 올려",
        " 앞으로 올려주세요",
        " 앞으로 올리세요",
        " 앞으로 올려줘",
        " 앞으로 올려",
        " 앞으로 띄워주세요",
        " 앞으로 띄워줘",
        " 앞으로 띄워봐",
        " 앞으로 띄워",
        " 앞으로 가져와줘",
        " 앞으로 가져와",
        " 창 올려주세요",
        " 창 올려줘",
        " 창 올려",
        " 창 띄워주세요",
        " 창 띄워줘",
        " 창 띄워봐",
        " 창 띄워",
        " 열어주세요",
        " 열어줘요",
        " 열어봐줘",
        " 열어봐",
        " 열어줘",
        " 열어",
        " 켜주세요",
        " 켜줘요",
        " 켜봐줘",
        " 켜봐",
        " 켜줘",
        " 켜",
        " 실행해주세요",
        " 실행해봐",
        " 실행해줘",
        " 실행해",
        " 실행",
        " 띄워주세요",
        " 띄워줘요",
        " 띄워봐줘",
        " 띄워봐",
        " 띄워줘",
        " 띄워",
        " 뛰어봐",
        " 뛰어줘",
        " 올려주세요",
        " 올리세요",
        " 올려줘요",
        " 올려봐",
        " 올려줘",
        " 올려",
        " 창으로 가줘",
        " 창으로 가",
        "로 전환해줘",
        "으로 전환해줘",
    ] {
        if let Some(head) = norm.strip_suffix(suf) {
            let mut clean = head.trim();
            for particle in [" 창을", " 창를", " 창", "을", "를"] {
                if let Some(stripped) = clean.strip_suffix(particle) {
                    let s = stripped.trim();
                    if !s.is_empty() {
                        clean = s;
                        break;
                    }
                }
            }
            if !clean.is_empty()
                && !clean.contains("파일")
                && !clean.contains("폴더")
                && !matches!(clean, "화면" | "스크롤" | "볼륨" | "소리" | "음량" | "밝기" | "조금" | "살짝" | "많이" | "더")
            {
                return Some(clean.to_owned());
            }
        }
    }
    None
}

fn canonical_app_alias(name: &str, mac: bool) -> Option<(&'static str, &'static [&'static str])> {
    let key = name.trim().replace(' ', "");
    match key.as_str() {
        "aside" | "asidebrowser" | "어사이드" | "어싸이드" | "어서이드" | "어사이드브라우저" => {
            Some(("Aside", &["aside", "어사이드"]))
        }
        "chrome" | "크롬" | "구글크롬" => Some((if mac { "Google Chrome" } else { "chrome" }, &["chrome", "크롬"])),
        "edge" | "엣지" | "msedge" => Some((if mac { "Microsoft Edge" } else { "msedge" }, &["edge", "엣지"])),
        "safari" | "사파리" => Some(("Safari", &["safari", "사파리"])),
        "notepad" | "메모장" => Some((if mac { "Notes" } else { "notepad" }, &["notepad", "메모장", "notes"])),
        "notes" | "메모" => Some((if mac { "Notes" } else { "notepad" }, &["notes", "메모"])),
        "mspaint" | "paint" | "그림판" => Some((if mac { "Preview" } else { "mspaint" }, &["paint", "그림판"])),
        "calc" | "calculator" | "계산기" => Some((if mac { "Calculator" } else { "calc" }, &["calculator", "계산기"])),
        "explorer" | "탐색기" | "파일탐색기" => Some((if mac { "Finder" } else { "explorer" }, &["explorer", "탐색기", "finder"])),
        "finder" | "파인더" => Some(("Finder", &["finder", "파인더"])),
        "terminal" | "터미널" | "파워셸" | "powershell" => Some((if mac { "Terminal" } else { "wt" }, &["terminal", "터미널", "powershell"])),
        "vscode" | "코드" | "비주얼스튜디오코드" => Some((if mac { "Visual Studio Code" } else { "code" }, &["visual studio code", "vscode"])),
        "kakaotalk" | "카카오톡" | "카톡" => Some((if mac { "KakaoTalk" } else { "카카오톡" }, &["kakaotalk", "카카오톡"])),
        "excel" | "엑셀" => Some((if mac { "Microsoft Excel" } else { "excel" }, &["excel", "엑셀"])),
        "slack" | "슬랙" => Some(("Slack", &["slack", "슬랙"])),
        "discord" | "디스코드" => Some(("Discord", &["discord", "디스코드"])),
        "notion" | "노션" => Some(("Notion", &["notion", "노션"])),
        "obsidian" | "옵시디언" => Some(("Obsidian", &["obsidian", "옵시디언"])),
        "settings" | "설정" => Some((if mac { "System Settings" } else { "ms-settings:" }, &["settings", "설정"])),
        _ => None,
    }
}

fn resolve_app_or_window(name: &str, ctx: &InstantContext<'_>) -> Option<Vec<ParsedAiAction>> {
    let mac = is_mac(ctx);
    let Some((canonical, window_needles)) = canonical_app_alias(name, mac) else {
        // Fallback: if the user named an already-open window directly (e.g. "FocusHub 올려"),
        // switch straight to it in 0 ms without invoking the LLM!
        let needle = name.trim().to_lowercase();
        if ctx.is_local_win && needle.chars().count() >= 2 {
            for win in ctx.open_windows {
                if win.to_lowercase().contains(&needle) {
                    let mut a = ParsedAiAction::done(String::new());
                    a.action = "focus_window".into();
                    a.title = win.clone();
                    a.thought = if crate::i18n::is_korean() {
                        format!("열린 창 '{win}' 즉시 전환")
                    } else {
                        format!("Focus open window '{win}'")
                    };
                    return Some(vec![a]);
                }
            }
        }
        return None;
    };

    if ctx.is_local_win {
        // Prefer focusing an already-open window (instant 0ms switch!)
        for win in ctx.open_windows {
            let wl = win.to_lowercase();
            if window_needles.iter().any(|n| wl.contains(n)) {
                let mut a = ParsedAiAction::done(String::new());
                a.action = "focus_window".into();
                a.title = win.clone();
                a.thought = if crate::i18n::is_korean() {
                    format!("열린 창 '{win}' 즉시 전환")
                } else {
                    format!("Focus open window '{win}'")
                };
                return Some(vec![a]);
            }
        }
        let mut a = ParsedAiAction::done(String::new());
        a.action = "open_app".into();
        a.app = canonical.to_owned();
        a.thought = if crate::i18n::is_korean() {
            format!("앱 '{canonical}' 즉시 실행")
        } else {
            format!("Launch app '{canonical}'")
        };
        return Some(vec![a]);
    }

    if mac {
        // Remote macOS host via Spotlight (ctrl -> Cmd mapping in Computer Mirror)
        let launch_thought = if crate::i18n::is_korean() {
            format!("macOS 앱 '{canonical}' 실행")
        } else {
            format!("Launch macOS app '{canonical}'")
        };
        return Some(vec![
            make_key("ctrl+space", crate::i18n::tr("Open Spotlight", "Spotlight 열기")),
            make_type(format!("{canonical}\n"), &launch_thought),
        ]);
    }

    // Remote Windows host: delegate directly to `open_app` (handled via Win+R or Start Menu search
    // in WinViewerAiHandler and execute_action_via_viewer for ALL canonical apps including Aside & mspaint!).
    let mut a = ParsedAiAction::done(String::new());
    a.action = "open_app".into();
    a.app = canonical.to_owned();
    a.thought = if crate::i18n::is_korean() {
        format!("원격 앱 '{canonical}' 실행")
    } else {
        format!("Launch remote app '{canonical}'")
    };
    Some(vec![a])
}

fn parse_click_target(norm: &str) -> Option<String> {
    for prefix in ["click ", "tap ", "press button "] {
        if let Some(rest) = norm.strip_prefix(prefix) {
            let clean = rest.trim().trim_matches(['"', '\'']);
            if !clean.is_empty() {
                return Some(clean.to_owned());
            }
        }
    }
    for suf in [" 눌러줘", " 눌러", " 클릭해줘", " 클릭해", " 클릭"] {
        if let Some(head) = norm.strip_suffix(suf) {
            let clean = head.trim().trim_matches(['"', '\'']);
            if !clean.is_empty() {
                return Some(clean.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win_local_ctx<'a>(
        wins: &'a [String],
        uia: &'a [(u32, String)],
        last_scroll: Option<i16>,
    ) -> InstantContext<'a> {
        InstantContext {
            target_os: "Windows",
            is_local_win: true,
            open_windows: wins,
            uia_elements: uia,
            last_scroll_delta: last_scroll,
        }
    }

    #[test]
    fn resolves_korean_and_english_instant_commands_without_llm() {
        let ctx = win_local_ctx(&[], &[], Some(-360));

        match try_resolve("스크롤 내려줘", &ctx) {
            InstantResolution::Actions(a) => {
                assert_eq!(a.len(), 1);
                assert_eq!(a[0].action, "scroll");
                assert_eq!(a[0].delta, -360);
            }
            other => panic!("unexpected: {other:?}"),
        }

        match try_resolve("더", &ctx) {
            InstantResolution::Actions(a) => {
                assert_eq!(a[0].action, "scroll");
                assert_eq!(a[0].delta, -360);
            }
            other => panic!("unexpected: {other:?}"),
        }

        match try_resolve("새 탭 열어줘", &ctx) {
            InstantResolution::Actions(a) => {
                assert_eq!(a[0].action, "key");
                assert_eq!(a[0].key, "ctrl+t");
            }
            other => panic!("unexpected: {other:?}"),
        }

        match try_resolve("네이버 열어줘", &ctx) {
            InstantResolution::Actions(a) => {
                assert_eq!(a[0].action, "open_url");
                assert_eq!(a[0].url, "https://www.naver.com");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn resolves_os_aware_mac_remote_shortcuts_and_compound() {
        let mac_ctx = InstantContext {
            target_os: "macOS",
            is_local_win: false,
            open_windows: &[],
            uia_elements: &[],
            last_scroll_delta: None,
        };

        match try_resolve("뒤로 가기", &mac_ctx) {
            InstantResolution::Actions(a) => {
                assert_eq!(a[0].key, "ctrl+[");
            }
            other => panic!("unexpected: {other:?}"),
        }

        match try_resolve("새 탭 열어줘 그리고 naver.com 열어줘", &mac_ctx) {
            InstantResolution::Actions(a) => {
                assert_eq!(a.len(), 3);
                assert_eq!(a[0].key, "ctrl+t");
                assert_eq!(a[1].key, "ctrl+l");
                assert_eq!(a[2].text, "https://naver.com\n");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn exact_uia_label_click_skips_llm_but_blocks_high_risk_labels() {
        let uia = vec![
            (3, "새로고침".to_owned()),
            (9, "영구 삭제".to_owned()),
        ];
        let ctx = win_local_ctx(&[], &uia, None);

        match try_resolve("새로고침 눌러줘", &ctx) {
            InstantResolution::Actions(a) => {
                assert_eq!(a[0].action, "click_element");
                assert_eq!(a[0].element_id, Some(3));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // High-risk label must NOT fire via instant layer blindly
        assert_eq!(try_resolve("영구 삭제 눌러줘", &ctx), InstantResolution::NeedsModel);
    }

    #[test]
    fn safety_guard_blocks_catastrophic_shell_commands() {
        let ctx = win_local_ctx(&[], &[], None);
        assert!(matches!(
            try_resolve("type rm -rf /", &ctx),
            InstantResolution::Blocked(_)
        ));
        assert!(matches!(
            try_resolve("sudo rm -rf ~ 입력해줘", &ctx),
            InstantResolution::Blocked(_)
        ));
        let mut bad = ParsedAiAction::done(String::new());
        bad.action = "type".into();
        bad.text = "Remove-Item -Recurse -Force C:\\".into();
        assert!(check_action_safety(&bad).is_err());
    }

    #[test]
    fn open_app_focuses_existing_window_first() {
        let wins = vec!["Google Chrome - Naver".to_owned()];
        let ctx = win_local_ctx(&wins, &[], None);
        match try_resolve("크롬 열어줘", &ctx) {
            InstantResolution::Actions(a) => {
                assert_eq!(a[0].action, "focus_window");
                assert_eq!(a[0].title, "Google Chrome - Naver");
            }
            other => panic!("unexpected: {other:?}"),
        }

        let aside_wins = vec![
            "Twitter Post Verification".to_owned(),
            "FocusHub · 프로젝트 - Aside".to_owned(),
        ];
        let aside_ctx = win_local_ctx(&aside_wins, &[], None);
        for cmd in ["어사이드 올려", "어사이드를 맨 위로 올려줘", "FocusHub 올려"] {
            match try_resolve(cmd, &aside_ctx) {
                InstantResolution::Actions(a) => {
                    assert_eq!(a[0].action, "focus_window", "cmd={cmd}");
                    assert!(a[0].title.contains("Aside"), "cmd={cmd}");
                }
                other => panic!("expected instant focus_window for {cmd}, got {other:?}"),
            }
        }
        match try_resolve("화면 위로 올려", &aside_ctx) {
            InstantResolution::Actions(a) => assert_eq!(a[0].action, "scroll"),
            other => panic!("expected scroll, got {other:?}"),
        }

        // Remote Windows viewer mode (is_local_win = false): Aside, mspaint, notepad resolve via open_app!
        let remote_win = InstantContext {
            target_os: "Windows",
            is_local_win: false,
            open_windows: &[],
            uia_elements: &[],
            last_scroll_delta: None,
        };
        for (cmd, expected_app) in [
            ("어사이드 켜봐.", "Aside"),
            ("어서이드 위로 올리세요.", "Aside"),
            ("어사이드 띄워봐", "Aside"),
            ("그림판 열어줘", "mspaint"),
            ("메모장 켜봐", "notepad"),
        ] {
            match try_resolve(cmd, &remote_win) {
                InstantResolution::Actions(a) => {
                    assert_eq!(a[0].action, "open_app", "cmd={cmd}");
                    assert_eq!(a[0].app, expected_app, "cmd={cmd}");
                }
                other => panic!("expected remote open_app for {cmd}, got {other:?}"),
            }
        }
    }
}
