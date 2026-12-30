//! Dual-engine Skydive AI controller & live H.264 -> JPEG transcoder for `mirror-mobile`.
//!
//! Engines:
//! - `native` (Track 3): Feeds live Computer-Mirror frames directly to Surface local Vision LLM
//!   (any local OpenAI-compatible Vision LLM) and executes actions immediately through
//!   `ViewerCoreState` (reaching Winlogon/UAC when connected to `ComputerMirrorService`).
//! - `deskdive` (Track 1): Launches `deskdive.exe run --headless --text-only` with either
//!   `deskdive-spark.toml` (`dry_run`) or `deskdive-spark-live.toml` (`standard`).
//!
//! Safety invariants:
//! - Loopback-only LLM POST (no proxies, no redirects, API key loaded in-memory only).
//! - Instant `<50ms` kill-switch (`trigger_stop`) sets `stop_flag`, calls `release_all()`,
//!   and kills any active `deskdive.exe` child process.
//! - Zero external crate dependencies.

use crate::agent_ipc::{key_name_to_events, norm_f64_to_u16, unicode_text_to_events};
use crate::instant_cmd::{check_action_safety, try_resolve, InstantContext, InstantResolution};
use crate::mobile_ws::{base64_encode, json_escape, parse_json, JsonVal};
use crate::viewer_core::ViewerCoreState;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_STEPS_LIVE: usize = 8;
const SYSTEM_PROMPT_KO: &str = "\
You are a fast desktop computer-use AI controlling a Windows PC screen in real time.\n\
Respond with EXACTLY ONE JSON object and nothing else:\n\
{\"thought\":\"short Korean description\",\"action\":\"click|double_click|right_click|move|type|key|scroll|wait|done\",\"x\":0.5,\"y\":0.5,\"text\":\"\",\"key\":\"\",\"delta\":0,\"message\":\"\"}\n\
Rules:\n\
- x and y are normalized coordinates between 0.0 (left/top) and 1.0 (right/bottom).\n\
- For \"type\", put the literal text to type in \"text\".\n\
- For \"key\", put one chord in \"key\" (examples: \"enter\", \"esc\", \"tab\", \"backspace\", \"win\", \"hangul\", \"ctrl+c\", \"ctrl+v\", \"ctrl+l\").\n\
- For \"scroll\", put \"delta\" (-240 scrolls down, +240 scrolls up).\n\
- When the user task is answered or finished (or if asked to only describe the screen), set \"action\":\"done\" and put the concise Korean answer in \"message\".\n\
- Keep \"thought\" and \"message\" concise and in Korean.";

const SYSTEM_PROMPT_EN: &str = "\
You are a fast desktop computer-use AI controlling a Windows PC screen in real time.\n\
Respond with EXACTLY ONE JSON object and nothing else:\n\
{\"thought\":\"short English description\",\"action\":\"click|double_click|right_click|move|type|key|scroll|wait|done\",\"x\":0.5,\"y\":0.5,\"text\":\"\",\"key\":\"\",\"delta\":0,\"message\":\"\"}\n\
Rules:\n\
- x and y are normalized coordinates between 0.0 (left/top) and 1.0 (right/bottom).\n\
- For \"type\", put the literal text to type in \"text\".\n\
- For \"key\", put one chord in \"key\" (examples: \"enter\", \"esc\", \"tab\", \"backspace\", \"win\", \"ctrl+c\", \"ctrl+v\", \"ctrl+l\").\n\
- For \"scroll\", put \"delta\" (-240 scrolls down, +240 scrolls up).\n\
- When the user task is answered or finished (or if asked to only describe the screen), set \"action\":\"done\" and put the concise English answer in \"message\".\n\
- Keep \"thought\" and \"message\" concise and in English.";

fn default_system_prompt() -> &'static str {
    crate::i18n::tr(SYSTEM_PROMPT_EN, SYSTEM_PROMPT_KO)
}

#[derive(Debug, Clone)]
pub struct AiEngineConfig {
    pub llm_url: String,
    pub llm_model: String,
    pub llm_smart_url: Option<String>,
    pub llm_smart_model: Option<String>,
    pub llm_fallback_url: Option<String>,
    pub llm_fallback_model: Option<String>,
    pub llm_reasoning_effort: String,
    pub llm_reasoning_budget: Option<u32>,
    pub llm_key_file: PathBuf,
    pub deskdive_bin: PathBuf,
    pub deskdive_dry_config: PathBuf,
    pub deskdive_live_config: PathBuf,
    pub ffmpeg_bin: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatTurn {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedAiAction {
    pub thought: String,
    pub action: String,
    pub x: f64,
    pub y: f64,
    pub x2: f64,
    pub y2: f64,
    pub dx: i32,
    pub dy: i32,
    pub duration_ms: u32,
    pub button: String,
    pub label: String,
    pub element_id: Option<u32>,
    pub double: bool,
    pub text: String,
    pub key: String,
    pub keys: Vec<String>,
    pub title: String,
    pub url: String,
    pub app: String,
    pub query: String,
    pub folder: String,
    pub path: String,
    pub delta: i16,
    pub message: String,
    pub plan: Vec<String>,
    pub completed: Vec<String>,
    pub next_step: String,
    pub batch: Vec<ParsedAiAction>,
}

impl ParsedAiAction {
    pub fn done(message: String) -> Self {
        Self {
            thought: message.clone(),
            action: "done".into(),
            x: 0.5,
            y: 0.5,
            x2: 0.5,
            y2: 0.5,
            dx: 0,
            dy: 0,
            duration_ms: 0,
            button: String::new(),
            label: String::new(),
            element_id: None,
            double: false,
            text: String::new(),
            key: String::new(),
            keys: Vec::new(),
            title: String::new(),
            url: String::new(),
            app: String::new(),
            query: String::new(),
            folder: String::new(),
            path: String::new(),
            delta: 0,
            message,
            plan: Vec::new(),
            completed: Vec::new(),
            next_step: String::new(),
            batch: Vec::new(),
        }
    }

    pub fn manual_click(x: f64, y: f64) -> Self {
        let mut a = Self::done(String::new());
        a.thought = crate::i18n::tr("Manual click", "수동 클릭").into();
        a.action = "click".into();
        a.x = x.clamp(0.0, 1.0);
        a.y = y.clamp(0.0, 1.0);
        a
    }
}

/// Korean-first full-duplex classification for speech arriving while an AI task is already running.
/// Modeled on real-time full-duplex delegation (`Backchannel` stays non-intrusive, `Stop` halts,
/// `ReplaceTask` cancels & pivots immediately, `LiveSteer` preempts stale actions & updates the
/// active task, and `QueueNext` appends a follow-up turn).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplexIntent {
    Backchannel,
    Stop,
    ReplaceTask,
    LiveSteer,
    QueueNext,
}

/// Sentinel error message returned when an in-flight local LLM HTTP call is aborted
/// immediately by a duplex `Stop`, `LiveSteer`, or `ReplaceTask` preemption.
pub const DUPLEX_ABORT_ERR: &str = "aborted_by_duplex_preempt";

/// Returns the cleaned replacement task if the utterance cancels the current task and pivots
/// to a new goal in one breath (e.g. "아냐 그만하고 유튜브 열어줘" -> "유튜브 열어줘").
pub fn extract_replace_task(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    const REPLACE_PREFIXES_KO: &[&str] = &[
        "아니야 그만하고",
        "아냐 그만하고",
        "아니 그만하고",
        "아니야 취소하고",
        "아냐 취소하고",
        "아니 취소하고",
        "이거 그만하고",
        "이거 취소하고",
        "이거 중단하고",
        "이거 멈추고",
        "방금 거 취소하고",
        "방금거 취소하고",
        "방금 거 말고",
        "방금거 말고",
        "다 취소하고",
        "전부 취소하고",
        "그만하고",
        "그만두고",
        "취소하고",
        "중단하고",
        "멈추고",
        "이거 말고",
        "이거말고",
        "저거 말고",
        "저거말고",
    ];
    for p in REPLACE_PREFIXES_KO {
        if let Some(rest) = trimmed.strip_prefix(p) {
            let cleaned = rest
                .trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | '~' | '·')
                })
                .trim();
            if cleaned.chars().count() >= 2 {
                return Some(cleaned.to_owned());
            }
        }
    }
    const REPLACE_PREFIXES_EN: &[&str] = &[
        "never mind,",
        "never mind ",
        "nevermind,",
        "nevermind ",
        "forget that,",
        "forget that ",
        "scratch that,",
        "scratch that ",
        "cancel that and ",
        "stop that and ",
        "instead of that,",
        "instead of that ",
    ];
    for p in REPLACE_PREFIXES_EN {
        if low.starts_with(p) {
            let cleaned = trimmed[p.len()..]
                .trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | '-')
                })
                .trim();
            if cleaned.chars().count() >= 2 {
                return Some(cleaned.to_owned());
            }
        }
    }
    None
}

pub fn classify_duplex_intent(text: &str) -> DuplexIntent {
    let clean = text.trim().to_ascii_lowercase();
    let compact: String = clean
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '.' | '!' | '?' | ',' | '。' | '！' | '~'))
        .collect();
    if compact.is_empty() {
        return DuplexIntent::Backchannel;
    }

    // 1. Cancel-and-pivot ("취소하고 ~", "이거 말고 ~", "never mind, ...") beats plain Stop/LiveSteer.
    if extract_replace_task(text).is_some() {
        return DuplexIntent::ReplaceTask;
    }

    // 2. Pure emergency stop utterances (no trailing replacement goal).
    const STOP_EXACT: &[&str] = &[
        "멈춰", "멈춰줘", "멈춰라", "멈춰요", "정지", "정지해", "정지해줘",
        "스톱", "스탑", "스톱해", "스탑해", "그만", "그만해", "그만해줘", "그만둬",
        "취소", "취소해", "취소해줘", "중단", "중단해", "중단해줘",
        "하지마", "하지마요", "하지말아", "잠깐만멈춰", "잠깐멈춰",
        "stop", "cancel", "abort", "halt",
    ];
    let compact_chars = compact.chars().count();
    if STOP_EXACT.iter().any(|w| {
        let wc = w.chars().count();
        compact == *w || (compact.starts_with(w) && compact_chars <= wc + 2)
    }) {
        return DuplexIntent::Stop;
    }

    // 3. Non-intrusive backchannels / brief acknowledgments ("응", "음", "좋아", "오케이", "계속해").
    //    Only match exact short utterances so real commands like "좋아 대신 크롬 열어" still steer!
    const BACKCHANNEL_EXACT: &[&str] = &[
        "응", "응응", "어", "어어", "음", "음음", "흠", "아", "아아", "네", "네네", "예",
        "오케이", "오키", "옥케이", "알겠어", "알겠어요", "알았어", "알았어요",
        "그래", "그래요", "좋아", "좋아요", "굿", "잘하네", "잘했어", "잘했어요",
        "계속", "계속해", "계속해줘", "그대로", "그대로해", "그대로해줘",
        "맞아", "맞아요", "고마워", "고마워요", "감사", "감사해", "감사합니다",
        "ok", "okay", "yes", "yeah", "yep", "yup", "uhhuh", "uh-huh",
        "mmhmm", "mm-hmm", "mhm", "hmm", "nice", "good", "great", "cool",
        "continue", "keepgoing", "goahead", "thanks", "thankyou",
    ];
    if BACKCHANNEL_EXACT.iter().any(|w| compact == *w) {
        return DuplexIntent::Backchannel;
    }

    // 4. Deferred follow-up commands ("그리고 ~", "끝나면 ~", "after that ...").
    const QUEUE_PREFIXES: &[&str] = &[
        "그리고", "그다음", "그 다음", "끝나면", "끝나고", "다 되면", "다되면", "이어서",
        "다음에", "다음으로", "순차", "나중에", "다 하고", "하고 나서",
        "then ", "after that", "next ", "once done", "and then",
    ];
    if QUEUE_PREFIXES.iter().any(|p| clean.starts_with(p)) {
        return DuplexIntent::QueueNext;
    }

    // 5. Everything else spoken mid-flight is an active task steering correction.
    DuplexIntent::LiveSteer
}

pub fn is_korean_planning_task(task: &str, step: usize) -> bool {
    if step >= 4 {
        return true;
    }
    let low = task.to_ascii_lowercase();
    const HINTS: &[&str] = &[
        "그리고", "그다음", "그 다음", "찾아서", "비교", "정리", "분석",
        "확인하고", "열어서", "저장하고", "보내줘", "복사해서", "설치", "디버깅",
        "then", "compare", "analyze", "search and", "find and",
    ];
    HINTS.iter().any(|k| low.contains(k))
}

pub fn is_korean_explain_request(task: &str) -> bool {
    let low = task.to_ascii_lowercase();
    const KWS: &[&str] = &[
        "설명", "뭐야", "무엇", "무슨", "알려줘", "요약", "해설", "어떤 기능", "뭐하는",
        "explain", "what is", "what does", "summarize", "describe",
    ];
    KWS.iter().any(|k| low.contains(k))
}

pub fn is_lazy_explain_reply(reply: &str) -> bool {
    let s = reply.trim();
    if s.chars().count() < 24 {
        return true;
    }
    let low = s.to_ascii_lowercase();
    const LAZY: &[&str] = &[
        "설명했습니다", "설명해 드렸습니다", "확인했습니다", "완료했습니다", "요약했습니다",
        "explained.", "done.", "completed.", "summarized.",
    ];
    LAZY.iter().any(|p| s.contains(p) || low.contains(p)) && s.chars().count() < 40
}

pub const CM_STEP_JSON_SCHEMA: &str = r#"{"type":"object","properties":{"thought":{"type":"string"},"action":{"type":"string","enum":["click_element","inspect_ui","focus_window","search_files","open_path","open_url","open_app","clipboard_read","clipboard_write","see_screen","click","double_click","right_click","move","drag","type","key","key_sequence","key_down","key_up","key_hold","mouse_down","mouse_up","mouse_hold","mouse_move_relative","release_all","scroll","wait","annotate","callout","done"]},"plan":{"type":"array","items":{"type":"string"}},"completed":{"type":"array","items":{"type":"string"}},"next_step":{"type":"string"},"x":{"type":"number"},"y":{"type":"number"},"x2":{"type":"number"},"y2":{"type":"number"},"dx":{"type":"integer"},"dy":{"type":"integer"},"duration_ms":{"type":"integer"},"button":{"type":"string"},"element_id":{"type":"integer"},"double":{"type":"boolean"},"text":{"type":"string"},"key":{"type":"string"},"keys":{"type":"array","items":{"type":"string"}},"title":{"type":"string"},"url":{"type":"string"},"app":{"type":"string"},"query":{"type":"string"},"folder":{"type":"string"},"path":{"type":"string"},"delta":{"type":"integer"},"label":{"type":"string"},"message":{"type":"string"},"actions":{"type":"array","items":{"type":"object","properties":{"action":{"type":"string"},"act":{"type":"string"},"x":{"type":"number"},"y":{"type":"number"},"x2":{"type":"number"},"y2":{"type":"number"},"dx":{"type":"integer"},"dy":{"type":"integer"},"duration_ms":{"type":"integer"},"ms":{"type":"integer"},"button":{"type":"string"},"key":{"type":"string"},"text":{"type":"string"},"element_id":{"type":"integer"},"label":{"type":"string"}},"required":["action"]}}},"required":["action"]}"#;

// --- Live H.264 Annex-B -> JPEG Transcoder (ffmpeg pipe) ---

pub struct JpegFrame {
    pub seq: u64,
    pub data: Vec<u8>,
}

pub struct JpegTranscoder {
    ffmpeg_bin: PathBuf,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    got_idr: AtomicBool,
    seq: AtomicU64,
    latest: Arc<Mutex<Option<JpegFrame>>>,
    on_jpeg: Arc<Mutex<Option<Box<dyn Fn(&[u8]) + Send + Sync>>>>,
    alive: Arc<AtomicBool>,
}

impl JpegTranscoder {
    pub fn new(ffmpeg_bin: PathBuf) -> Self {
        Self {
            ffmpeg_bin,
            stdin: Mutex::new(None),
            child: Mutex::new(None),
            got_idr: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            latest: Arc::new(Mutex::new(None)),
            on_jpeg: Arc::new(Mutex::new(None)),
            alive: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn set_jpeg_callback<F>(&self, cb: F)
    where
        F: Fn(&[u8]) + Send + Sync + 'static,
    {
        *self.on_jpeg.lock().unwrap() = Some(Box::new(cb));
    }

    pub fn reset_stream(&self) {
        self.got_idr.store(false, Ordering::Release);
        *self.stdin.lock().unwrap() = None;
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        *self.latest.lock().unwrap() = None;
    }

    pub fn latest_jpeg(&self) -> Option<(u64, Vec<u8>)> {
        self.latest
            .lock()
            .unwrap()
            .as_ref()
            .map(|f| (f.seq, f.data.clone()))
    }

    pub fn push_h264_chunk(&self, data: &[u8], is_keyframe: bool) {
        if !self.alive.load(Ordering::Acquire) || data.is_empty() {
            return;
        }
        if !self.got_idr.load(Ordering::Acquire) {
            if !is_keyframe {
                return;
            }
            if !self.ensure_ffmpeg_started() {
                return;
            }
            self.got_idr.store(true, Ordering::Release);
        }
        let mut guard = self.stdin.lock().unwrap();
        let write_ok = if let Some(ref mut stdin) = *guard {
            stdin.write_all(data).is_ok() && stdin.flush().is_ok()
        } else {
            false
        };
        if !write_ok {
            drop(guard);
            if is_keyframe && self.ensure_ffmpeg_started() {
                let mut g2 = self.stdin.lock().unwrap();
                if let Some(ref mut stdin) = *g2 {
                    let _ = stdin.write_all(data);
                    let _ = stdin.flush();
                }
            } else {
                self.got_idr.store(false, Ordering::Release);
            }
        }
    }

    fn ensure_ffmpeg_started(&self) -> bool {
        let mut child_guard = self.child.lock().unwrap();
        if let Some(ref mut existing) = *child_guard {
            if let Ok(None) = existing.try_wait() {
                return true;
            }
            *child_guard = None;
        }
        let exe = if self.ffmpeg_bin.exists() {
            self.ffmpeg_bin.as_os_str()
        } else {
            std::ffi::OsStr::new("ffmpeg")
        };
        let mut cmd = Command::new(exe);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-probesize",
            "32768",
            "-analyzeduration",
            "0",
            "-fflags",
            "nobuffer+discardcorrupt",
            "-flags",
            "low_delay",
            "-f",
            "h264",
            "-i",
            "pipe:0",
            "-fps_mode",
            "passthrough",
            "-vf",
            "scale='min(1280,iw)':-2",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-q:v",
            "6",
            "-flush_packets",
            "1",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }

        let Ok(mut child) = cmd.spawn() else {
            eprintln!("[cm-jpeg] failed to spawn ffmpeg");
            return false;
        };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        if let Some(mut err_r) = stderr {
            thread::Builder::new()
                .name("cm-jpeg-err".into())
                .spawn(move || {
                    let mut s = String::new();
                    let _ = err_r.read_to_string(&mut s);
                    if !s.trim().is_empty() {
                        eprintln!("[cm-jpeg/ffmpeg] {}", s.trim());
                    }
                })
                .ok();
        }
        *self.stdin.lock().unwrap() = stdin;
        *child_guard = Some(child);

        if let Some(mut out) = stdout {
            let latest = self.latest.clone();
            let cb_slot = self.on_jpeg.clone();
            let alive = self.alive.clone();
            let seq_counter = Arc::new(AtomicU64::new(self.seq.load(Ordering::Relaxed)));
            let seq_out = seq_counter;
            thread::Builder::new()
                .name("cm-jpeg-rx".into())
                .spawn(move || {
                    let mut acc = Vec::with_capacity(256 * 1024);
                    let mut tmp = [0u8; 32 * 1024];
                    while alive.load(Ordering::Acquire) {
                        let n = match out.read(&mut tmp) {
                            Ok(0) => break,
                            Ok(n) => n,
                            Err(_) => break,
                        };
                        acc.extend_from_slice(&tmp[..n]);
                        while let Some(jpg) = extract_next_jpeg(&mut acc) {
                            let s = seq_out.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                            if let Some(ref cb) = *cb_slot.lock().unwrap() {
                                cb(&jpg);
                            }
                            *latest.lock().unwrap() = Some(JpegFrame { seq: s, data: jpg });
                        }
                        if acc.len() > 4 * 1024 * 1024 {
                            acc.clear();
                        }
                    }
                })
                .ok();
        }
        true
    }
}

impl Drop for JpegTranscoder {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.reset_stream();
    }
}

fn extract_next_jpeg(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let start = buf.windows(2).position(|w| w == [0xFF, 0xD8])?;
    if start > 0 {
        buf.drain(0..start);
    }
    let end = buf[2..].windows(2).position(|w| w == [0xFF, 0xD9])? + 2 + 2;
    let jpg = buf[..end].to_vec();
    buf.drain(0..end);
    Some(jpg)
}

// --- Dual-Engine AI Controller ---

pub type BroadcastFn = Arc<dyn Fn(&str) + Send + Sync>;

pub struct AiController {
    pub cfg: AiEngineConfig,
    pub stop_flag: Arc<AtomicBool>,
    pub running: Arc<AtomicBool>,
    active_child: Arc<Mutex<Option<Child>>>,
    broadcast: BroadcastFn,
}

impl AiController {
    pub fn new(cfg: AiEngineConfig, broadcast: BroadcastFn) -> Self {
        Self {
            cfg,
            stop_flag: Arc::new(AtomicBool::new(false)),
            running: Arc::new(AtomicBool::new(false)),
            active_child: Arc::new(Mutex::new(None)),
            broadcast,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Instant `<50ms` kill-switch: sets stop flag, releases all inputs, kills active DeskDive child.
    pub fn trigger_stop(&self, viewer: Option<&ViewerCoreState>) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(v) = viewer {
            v.release_all();
        }
        if let Some(mut child) = self.active_child.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let stop_msg = crate::i18n::tr(
            "Emergency stop complete (all inputs released)",
            "즉시 정지 완료 (모든 입력 해제됨)",
        );
        (self.broadcast)(&format!(
            "{{\"type\":\"ai_stopped\",\"message\":\"{}\"}}",
            json_escape(stop_msg)
        ));
    }

    /// Calls local LLM with 3-brain routing (`smart` / `fast` / `accurate`), multi-turn history,
    /// and optional vision image (`None` / empty = fast text+UIA path):
    /// - `smart` / `glimmer` / `gui`: smart -> fast -> accurate
    /// - `fast` / `qwen4`: fast -> smart -> accurate
    /// - `accurate` / `mistral`: accurate -> smart -> fast
    fn call_chat_routed(
        &self,
        sys: &str,
        history: &[ChatTurn],
        user_prompt: &str,
        image_b64: Option<&str>,
        max_tokens: u32,
        model_profile: Option<&str>,
    ) -> Result<(String, String, u128), String> {
        let api_key = fs::read_to_string(&self.cfg.llm_key_file)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();

        let eff = if self.cfg.llm_reasoning_effort == "none" {
            "low"
        } else {
            self.cfg.llm_reasoning_effort.as_str()
        };
        let fast_budget = if self.cfg.llm_reasoning_effort == "none" {
            None
        } else {
            self.cfg.llm_reasoning_budget.or(Some(160))
        };
        let fast_ep = (
            self.cfg.llm_url.as_str(),
            self.cfg.llm_model.as_str(),
            self.cfg.llm_reasoning_effort.as_str(),
            fast_budget,
            if self.cfg.llm_reasoning_effort == "none" {
                max_tokens.min(240)
            } else {
                max_tokens
            },
        );
        let smart_ep = match (
            self.cfg.llm_smart_url.as_deref(),
            self.cfg.llm_smart_model.as_deref(),
        ) {
            (Some(u), Some(m)) if !u.is_empty() && !m.is_empty() => {
                Some((u, m, "low", Some(160u32), max_tokens))
            }
            _ => None,
        };
        let accurate_ep = match (
            self.cfg.llm_fallback_url.as_deref(),
            self.cfg.llm_fallback_model.as_deref(),
        ) {
            (Some(u), Some(m)) if !u.is_empty() && !m.is_empty() => Some((
                u,
                m,
                eff,
                self.cfg.llm_reasoning_budget.map(|b| b.max(320)).or(Some(320)),
                max_tokens,
            )),
            _ => None,
        };

        let prof = model_profile
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "fast".into());

        let mut chain: Vec<(&str, &str, &str, Option<u32>, u32)> = Vec::with_capacity(3);
        fn push_unique<'a>(
            list: &mut Vec<(&'a str, &'a str, &'a str, Option<u32>, u32)>,
            ep: (&'a str, &'a str, &'a str, Option<u32>, u32),
        ) {
            if !ep.0.is_empty() && !ep.1.is_empty() && !list.iter().any(|x| x.0 == ep.0) {
                list.push(ep);
            }
        }

        match prof.as_str() {
            "smart" | "glimmer" | "gui" => {
                if let Some(ep) = smart_ep {
                    push_unique(&mut chain, ep);
                }
                push_unique(&mut chain, fast_ep);
                if let Some(ep) = accurate_ep {
                    push_unique(&mut chain, ep);
                }
            }
            "accurate" | "mistral" | "precise" => {
                if let Some(ep) = accurate_ep {
                    push_unique(&mut chain, ep);
                }
                if let Some(ep) = smart_ep {
                    push_unique(&mut chain, ep);
                }
                push_unique(&mut chain, fast_ep);
            }
            _ => {
                push_unique(&mut chain, fast_ep);
                if let Some(ep) = smart_ep {
                    push_unique(&mut chain, ep);
                }
                if let Some(ep) = accurate_ep {
                    push_unique(&mut chain, ep);
                }
            }
        }

        let img_clean = image_b64.map(str::trim).filter(|s| !s.is_empty());
        let t0 = Instant::now();
        let mut last_err = String::new();
        let mut success: Option<(String, String)> = None;

        for (idx, (url, model, effort, budget, ep_max_tokens)) in chain.iter().enumerate() {
            let body = build_chat_body(
                model,
                sys,
                history,
                user_prompt,
                img_clean,
                *ep_max_tokens,
                effort,
                *budget,
            );
            match post_local_openai_chat(url, &api_key, &body) {
                Ok(resp) => {
                    success = Some((resp, (*model).to_owned()));
                    break;
                }
                Err(e) => {
                    if idx + 1 < chain.len() {
                        eprintln!(
                            "[cm-ai] endpoint {model} ({url}) failed ({e}), trying next fallback"
                        );
                    }
                    last_err = format!("{model}: {e}");
                }
            }
        }

        let (raw_resp, used_model) = success.ok_or_else(|| {
            format!(
                "{} ({last_err})",
                crate::i18n::tr("Local LLM request failed", "로컬 LLM 호출 실패")
            )
        })?;
        let llm_ms = t0.elapsed().as_millis();

        let parsed_resp = parse_json(&raw_resp).ok_or_else(|| {
            crate::i18n::tr("Failed to parse LLM JSON response", "LLM 응답 JSON 파싱 실패")
                .to_owned()
        })?;
        let content = parsed_resp
            .get("choices")
            .and_then(JsonVal::as_arr)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get_str("content"))
            .ok_or_else(|| {
                crate::i18n::tr(
                    "LLM response is missing message content.",
                    "LLM 응답에 content가 없습니다.",
                )
                .to_owned()
            })?;
        Ok((content.trim().to_owned(), used_model, llm_ms))
    }

    fn call_vision_chat(
        &self,
        sys: &str,
        user_prompt: &str,
        image_b64: &str,
        max_tokens: u32,
        model_profile: Option<&str>,
    ) -> Result<(String, String, u128), String> {
        self.call_chat_routed(sys, &[], user_prompt, Some(image_b64), max_tokens, model_profile)
    }

    /// Single-step vision planning relay for native mobile/desktop clients (does NOT open a viewer session).
    /// Uses the host's local `.api_key` so clients only need the 6-digit gateway PIN.
    pub fn plan_single_vision_step(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        image_b64: &str,
    ) -> Result<(String, String, u128), String> {
        self.plan_single_vision_step_with_profile(system_prompt, user_prompt, image_b64, None)
    }

    pub fn plan_single_vision_step_with_profile(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        image_b64: &str,
        model_profile: Option<&str>,
    ) -> Result<(String, String, u128), String> {
        self.plan_chat_step_with_history(system_prompt, &[], user_prompt, image_b64, model_profile)
    }

    /// Multi-turn + optional-image planning relay (empty `image_b64` enables fast text+UIA mode!).
    pub fn plan_chat_step_with_history(
        &self,
        system_prompt: &str,
        history: &[ChatTurn],
        user_prompt: &str,
        image_b64: &str,
        model_profile: Option<&str>,
    ) -> Result<(String, String, u128), String> {
        if user_prompt.trim().is_empty() {
            return Err(crate::i18n::tr("user_prompt is empty.", "user_prompt가 비어 있습니다.").into());
        }
        let sys = if system_prompt.trim().is_empty() {
            default_system_prompt()
        } else {
            system_prompt
        };
        let img_opt = if image_b64.trim().is_empty() {
            None
        } else {
            Some(image_b64)
        };
        self.call_chat_routed(sys, history, user_prompt, img_opt, 480, model_profile)
    }

    /// Runs one AI task synchronously (suitable for HTTP `/api/ai/run` or background thread).
    pub fn run_task(
        &self,
        prompt: &str,
        engine: &str,
        dry_run: bool,
        viewer: Option<Arc<ViewerCoreState>>,
        transcoder: Arc<JpegTranscoder>,
    ) -> Result<String, String> {
        let task = prompt.trim();
        if task.is_empty() {
            return Err(crate::i18n::tr("Please enter a command.", "지시 문장을 입력해 주세요.").into());
        }
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(crate::i18n::tr(
                "Another AI task is already running. Press STOP first.",
                "이미 다른 AI 작업이 실행 중입니다. 먼저 STOP을 누르세요.",
            )
            .into());
        }
        self.stop_flag.store(false, Ordering::Release);

        let result = if engine.eq_ignore_ascii_case("deskdive") {
            self.run_deskdive(task, dry_run)
        } else {
            self.run_native(task, dry_run, viewer, transcoder)
        };

        self.running.store(false, Ordering::Release);
        result
    }

    fn run_native(
        &self,
        task: &str,
        dry_run: bool,
        viewer: Option<Arc<ViewerCoreState>>,
        transcoder: Arc<JpegTranscoder>,
    ) -> Result<String, String> {
        let max_steps = if dry_run { 1 } else { MAX_STEPS_LIVE };
        let mut last_summary = String::new();
        let mut history_note = String::new();

        (self.broadcast)(&format!(
            "{{\"type\":\"ai_status\",\"state\":\"running\",\"engine\":\"native\",\"dry_run\":{dry_run},\"prompt\":\"{}\"}}",
            json_escape(task)
        ));

        // Skyfall-inspired Zero-LLM Instant Command Layer (0 ms, no screenshot needed!)
        let inst_ctx = InstantContext {
            target_os: "Windows",
            is_local_win: false,
            open_windows: &[],
            uia_elements: &[],
            last_scroll_delta: None,
        };
        match try_resolve(task, &inst_ctx) {
            InstantResolution::StopRequested => {
                if let Some(ref v) = viewer {
                    v.release_all();
                }
                return Ok(crate::i18n::tr(
                    "Voice stop command processed.",
                    "음성 정지 명령을 처리했습니다.",
                )
                .into());
            }
            InstantResolution::Blocked(reason) => return Err(reason),
            InstantResolution::Actions(acts) => {
                for (i, act) in acts.iter().enumerate() {
                    if self.stop_flag.load(Ordering::Acquire) {
                        return Ok(crate::i18n::tr(
                            "Stopped immediately by user.",
                            "사용자가 즉시 정지했습니다.",
                        )
                        .into());
                    }
                    let step_num = i + 1;
                    let step_msg = format!(
                        "{{\"type\":\"ai_step\",\"engine\":\"instant-rule\",\"step\":{step_num},\"dry_run\":{dry_run},\"llm_ms\":0,\"action\":\"{}\",\"x\":{:.4},\"y\":{:.4},\"thought\":\"{}\",\"text\":\"{}\",\"key\":\"{}\",\"message\":\"{}\"}}",
                        json_escape(&act.action),
                        act.x,
                        act.y,
                        json_escape(&act.thought),
                        json_escape(&act.text),
                        json_escape(&act.key),
                        json_escape(&act.message),
                    );
                    (self.broadcast)(&step_msg);
                    last_summary = if !act.thought.is_empty() {
                        act.thought.clone()
                    } else {
                        act.action.clone()
                    };
                    if dry_run {
                        break;
                    }
                    let Some(ref v) = viewer else {
                        return Err(crate::i18n::tr(
                            "Cannot execute because no remote host is connected.",
                            "원격 호스트가 연결되어 있지 않아 실행할 수 없습니다.",
                        )
                        .into());
                    };
                    check_action_safety(act)?;
                    execute_action_via_viewer(v, act);
                    if i + 1 < acts.len() {
                        thread::sleep(Duration::from_millis(120));
                    }
                }
                (self.broadcast)(&format!(
                    "{{\"type\":\"ai_status\",\"state\":\"done\",\"engine\":\"instant-rule\",\"dry_run\":{dry_run},\"message\":\"{}\"}}",
                    json_escape(&last_summary)
                ));
                return Ok(last_summary);
            }
            InstantResolution::NeedsModel => {}
        }

        for step in 1..=max_steps {
            if self.stop_flag.load(Ordering::Acquire) {
                return Ok(crate::i18n::tr(
                    "Stopped immediately by user.",
                    "사용자가 즉시 정지했습니다.",
                )
                .into());
            }

            if let Some(ref v) = viewer {
                v.request_idr();
            }
            let jpg = wait_for_jpeg(&transcoder, Duration::from_millis(2500)).ok_or_else(|| {
                crate::i18n::tr(
                    "No live screen frame received (check host connection).",
                    "라이브 화면 프레임을 받지 못했습니다 (Host 연결 확인 필요).",
                )
                .to_owned()
            })?;

            let user_prompt = if history_note.is_empty() {
                format!("Task: {task}")
            } else {
                format!("Task: {task}\nPrevious step result: {history_note}")
            };

            let b64_img = base64_encode(&jpg);
            let (content, _used_model, llm_ms) =
                self.call_vision_chat(default_system_prompt(), &user_prompt, &b64_img, 450, None)?;

            if self.stop_flag.load(Ordering::Acquire) {
                return Ok(crate::i18n::tr(
                    "Stopped immediately by user.",
                    "사용자가 즉시 정지했습니다.",
                )
                .into());
            }

            let act = parse_ai_action(&content).unwrap_or_else(|| ParsedAiAction::done(content.trim().to_owned()));

            let step_msg = format!(
                "{{\"type\":\"ai_step\",\"engine\":\"native\",\"step\":{step},\"dry_run\":{dry_run},\"llm_ms\":{llm_ms},\"action\":\"{}\",\"x\":{:.4},\"y\":{:.4},\"thought\":\"{}\",\"text\":\"{}\",\"key\":\"{}\",\"message\":\"{}\"}}",
                json_escape(&act.action),
                act.x,
                act.y,
                json_escape(&act.thought),
                json_escape(&act.text),
                json_escape(&act.key),
                json_escape(&act.message),
            );
            (self.broadcast)(&step_msg);

            last_summary = if !act.message.is_empty() {
                act.message.clone()
            } else if !act.thought.is_empty() {
                format!("{} ({})", act.thought, act.action)
            } else {
                act.action.clone()
            };

            if dry_run || act.action == "done" {
                break;
            }

            let Some(ref v) = viewer else {
                return Err(crate::i18n::tr(
                    "Cannot execute because no remote host is connected.",
                    "원격 호스트가 연결되어 있지 않아 실행할 수 없습니다.",
                )
                .into());
            };
            check_action_safety(&act)?;
            execute_action_via_viewer(v, &act);
            history_note = format!(
                "executed {} at ({:.2}, {:.2}): {}",
                act.action, act.x, act.y, act.thought
            );
            let settle_ms = if matches!(act.action.as_str(), "key" | "hotkey" | "press" | "scroll" | "type") {
                200
            } else {
                380
            };
            thread::sleep(Duration::from_millis(settle_ms));
        }

        (self.broadcast)(&format!(
            "{{\"type\":\"ai_status\",\"state\":\"done\",\"engine\":\"native\",\"dry_run\":{dry_run},\"message\":\"{}\"}}",
            json_escape(&last_summary)
        ));
        Ok(last_summary)
    }

    fn run_deskdive(&self, task: &str, dry_run: bool) -> Result<String, String> {
        let cfg_path = if dry_run {
            &self.cfg.deskdive_dry_config
        } else {
            &self.cfg.deskdive_live_config
        };
        if !self.cfg.deskdive_bin.exists() {
            return Err(format!(
                "{}: {}",
                crate::i18n::tr("DeskDive binary not found", "DeskDive 바이너리가 없습니다"),
                self.cfg.deskdive_bin.display()
            ));
        }
        if !cfg_path.exists() {
            return Err(format!(
                "{}: {}",
                crate::i18n::tr("DeskDive config file not found", "DeskDive 설정 파일이 없습니다"),
                cfg_path.display()
            ));
        }
        let api_key = fs::read_to_string(&self.cfg.llm_key_file)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();

        (self.broadcast)(&format!(
            "{{\"type\":\"ai_status\",\"state\":\"running\",\"engine\":\"deskdive\",\"dry_run\":{dry_run},\"prompt\":\"{}\"}}",
            json_escape(task)
        ));

        let mut cmd = Command::new(&self.cfg.deskdive_bin);
        cmd.args([
            "run",
            "--headless",
            "--text-only",
            "--config",
            &cfg_path.to_string_lossy(),
            "--prompt",
            task,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        if !api_key.is_empty() {
            cmd.env("LOCAL_LLM_API_KEY", api_key);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }

        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "{}: {e}",
                crate::i18n::tr("Failed to launch DeskDive", "DeskDive 실행 실패")
            )
        })?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        *self.active_child.lock().unwrap() = Some(child);

        let deadline = Instant::now() + Duration::from_secs(90);
        let status = loop {
            if self.stop_flag.load(Ordering::Acquire) {
                if let Some(mut c) = self.active_child.lock().unwrap().take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                return Ok(crate::i18n::tr(
                    "DeskDive stopped immediately.",
                    "DeskDive 실행을 즉시 정지했습니다.",
                )
                .into());
            }
            let done = {
                let mut g = self.active_child.lock().unwrap();
                match g.as_mut() {
                    Some(c) => match c.try_wait() {
                        Ok(Some(st)) => Some(st.success()),
                        Ok(None) => None,
                        Err(_) => Some(false),
                    },
                    None => {
                        return Ok(crate::i18n::tr(
                            "DeskDive execution aborted.",
                            "DeskDive 실행이 중단되었습니다.",
                        )
                        .into())
                    }
                }
            };
            if let Some(ok) = done {
                *self.active_child.lock().unwrap() = None;
                break ok;
            }
            if Instant::now() >= deadline {
                if let Some(mut c) = self.active_child.lock().unwrap().take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                return Err(crate::i18n::tr(
                    "DeskDive execution timed out (90s)",
                    "DeskDive 실행 시간 초과(90s)",
                )
                .into());
            }
            thread::sleep(Duration::from_millis(50));
        };

        let mut out_s = String::new();
        if let Some(mut o) = stdout {
            let _ = o.read_to_string(&mut out_s);
        }
        let mut err_s = String::new();
        if let Some(mut e) = stderr {
            let _ = e.read_to_string(&mut err_s);
        }
        let summary = if !out_s.trim().is_empty() {
            out_s.trim().to_owned()
        } else if !status {
            format!(
                "{}: {}",
                crate::i18n::tr("DeskDive error", "DeskDive 오류"),
                err_s.trim()
            )
        } else {
            crate::i18n::tr("DeskDive complete", "DeskDive 완료").into()
        };
        (self.broadcast)(&format!(
            "{{\"type\":\"ai_status\",\"state\":\"done\",\"engine\":\"deskdive\",\"dry_run\":{dry_run},\"message\":\"{}\"}}",
            json_escape(&summary)
        ));
        Ok(summary)
    }
}

fn wait_for_jpeg(transcoder: &JpegTranscoder, timeout: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some((_seq, data)) = transcoder.latest_jpeg() {
            if !data.is_empty() {
                return Some(data);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(40));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteAppLaunchPlan {
    /// Direct Windows `Win+R` command (e.g. `notepad`, `mspaint`, `calc`, `chrome`).
    WinRun(String),
    /// Windows Start Menu search (`Win` -> type app name -> `Enter`), reliable for Store/Electron apps like Aside & KakaoTalk.
    WinStartSearch(String),
    /// macOS Spotlight (`Cmd+Space` -> type app name -> `Enter`).
    MacSpotlight(String),
}

fn sanitize_remote_app_query(raw: &str) -> Option<String> {
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '&' | '|' | ';' | '>' | '<' | '`' | '$'))
        .collect::<String>()
        .trim()
        .chars()
        .take(64)
        .collect();
    if clean.is_empty() || crate::instant_cmd::is_denied_typed_text(&clean) {
        return None;
    }
    Some(clean)
}

/// Resolves an app name (Korean, English, or common STT variant) into a deterministic
/// remote launch sequence for Windows or macOS hosts controlled over a viewer session.
pub fn plan_remote_app_launch(raw_app: &str, is_mac_host: bool) -> Option<RemoteAppLaunchPlan> {
    let clean = sanitize_remote_app_query(raw_app)?;
    let key = clean.to_lowercase().replace(' ', "");
    if is_mac_host {
        let mac_name = match key.as_str() {
            "aside" | "asidebrowser" | "어사이드" | "어싸이드" | "어서이드" | "어사이드브라우저" | "aisrai" | "asrai" => "Aside",
            "chrome" | "크롬" | "구글크롬" => "Google Chrome",
            "safari" | "사파리" => "Safari",
            "edge" | "엣지" | "msedge" => "Microsoft Edge",
            "notepad" | "메모장" | "notes" | "메모" => "Notes",
            "calc" | "calculator" | "계산기" => "Calculator",
            "explorer" | "탐색기" | "파일탐색기" | "finder" | "파인더" => "Finder",
            "terminal" | "터미널" | "wt" => "Terminal",
            "vscode" | "code" | "코드" | "비주얼스튜디오코드" => "Visual Studio Code",
            "kakaotalk" | "카카오톡" | "카톡" => "KakaoTalk",
            "excel" | "엑셀" => "Microsoft Excel",
            "slack" | "슬랙" => "Slack",
            "discord" | "디스코드" => "Discord",
            "notion" | "노션" => "Notion",
            "obsidian" | "옵시디언" => "Obsidian",
            "settings" | "설정" | "ms-settings:" => "System Settings",
            _ => clean.as_str(),
        };
        return Some(RemoteAppLaunchPlan::MacSpotlight(mac_name.to_owned()));
    }

    match key.as_str() {
        "notepad" | "메모장" | "메모" => Some(RemoteAppLaunchPlan::WinRun("notepad".into())),
        "mspaint" | "paint" | "그림판" => Some(RemoteAppLaunchPlan::WinRun("mspaint".into())),
        "calc" | "calculator" | "계산기" => Some(RemoteAppLaunchPlan::WinRun("calc".into())),
        "explorer" | "탐색기" | "파일탐색기" => Some(RemoteAppLaunchPlan::WinRun("explorer".into())),
        "chrome" | "크롬" | "구글크롬" => Some(RemoteAppLaunchPlan::WinRun("chrome".into())),
        "msedge" | "edge" | "엣지" => Some(RemoteAppLaunchPlan::WinRun("msedge".into())),
        "wt" | "terminal" | "터미널" | "윈도우터미널" => Some(RemoteAppLaunchPlan::WinRun("wt".into())),
        "powershell" | "파워셸" => Some(RemoteAppLaunchPlan::WinRun("powershell".into())),
        "cmd" | "명령프롬프트" => Some(RemoteAppLaunchPlan::WinRun("cmd".into())),
        "ms-settings:" | "settings" | "설정" => Some(RemoteAppLaunchPlan::WinRun("ms-settings:".into())),
        "excel" | "엑셀" => Some(RemoteAppLaunchPlan::WinRun("excel".into())),
        "word" | "winword" | "워드" => Some(RemoteAppLaunchPlan::WinRun("winword".into())),
        "powerpoint" | "powerpnt" | "파워포인트" => Some(RemoteAppLaunchPlan::WinRun("powerpnt".into())),
        "code" | "vscode" | "코드" | "비주얼스튜디오코드" => Some(RemoteAppLaunchPlan::WinRun("code".into())),
        "aside" | "asidebrowser" | "어사이드" | "어싸이드" | "어서이드" | "어사이드브라우저" | "aisrai" | "asrai" => {
            Some(RemoteAppLaunchPlan::WinStartSearch("Aside".into()))
        }
        "kakaotalk" | "카카오톡" | "카톡" => Some(RemoteAppLaunchPlan::WinStartSearch("KakaoTalk".into())),
        "slack" | "슬랙" => Some(RemoteAppLaunchPlan::WinStartSearch("Slack".into())),
        "discord" | "디스코드" => Some(RemoteAppLaunchPlan::WinStartSearch("Discord".into())),
        "notion" | "노션" => Some(RemoteAppLaunchPlan::WinStartSearch("Notion".into())),
        "obsidian" | "옵시디언" => Some(RemoteAppLaunchPlan::WinStartSearch("Obsidian".into())),
        _ => Some(RemoteAppLaunchPlan::WinStartSearch(clean)),
    }
}

/// Maps a remote `focus_window` title to a known single-instance app launch/focus plan when possible
/// (e.g. `"Aside"` or `"FocusHub - Aside"` -> Start Menu `"Aside"`). Returns `None` for arbitrary
/// window titles so the caller can return an explicit fallback message.
pub fn plan_remote_focus_known_app(title: &str, is_mac_host: bool) -> Option<RemoteAppLaunchPlan> {
    let low = title.trim().to_lowercase();
    if low.is_empty() {
        return None;
    }
    const KNOWN: &[(&str, &str)] = &[
        ("aside", "Aside"),
        ("어사이드", "Aside"),
        ("어서이드", "Aside"),
        ("어싸이드", "Aside"),
        ("chrome", "chrome"),
        ("크롬", "chrome"),
        ("edge", "msedge"),
        ("엣지", "msedge"),
        ("kakaotalk", "KakaoTalk"),
        ("카카오톡", "KakaoTalk"),
        ("카톡", "KakaoTalk"),
        ("slack", "Slack"),
        ("슬랙", "Slack"),
        ("discord", "Discord"),
        ("디스코드", "Discord"),
        ("notion", "Notion"),
        ("노션", "Notion"),
        ("obsidian", "Obsidian"),
        ("옵시디언", "Obsidian"),
        ("visual studio code", "code"),
        ("vscode", "code"),
        ("그림판", "mspaint"),
        ("paint", "mspaint"),
        ("메모장", "notepad"),
        ("notepad", "notepad"),
    ];
    for &(needle, canonical) in KNOWN {
        if low.contains(needle) {
            return plan_remote_app_launch(canonical, is_mac_host);
        }
    }
    None
}

pub fn execute_action_via_viewer(viewer: &ViewerCoreState, act: &ParsedAiAction) {
    let _ = execute_action_via_viewer_with_summary(viewer, act);
}

pub fn execute_action_via_viewer_with_summary(
    viewer: &ViewerCoreState,
    act: &ParsedAiAction,
) -> String {
    let send_key_spec = |spec: &str| {
        if let Some(keys) = key_name_to_events(spec) {
            for ev in keys {
                viewer.send_key(ev);
                thread::sleep(Duration::from_millis(12));
            }
        }
    };
    let send_text = |text: &str| {
        for ev in unicode_text_to_events(text) {
            viewer.send_key(ev);
            thread::sleep(Duration::from_millis(5));
        }
    };
    let run_app_plan = |plan: &RemoteAppLaunchPlan| -> String {
        match plan {
            RemoteAppLaunchPlan::WinRun(cmd) => {
                send_key_spec("win+r");
                thread::sleep(Duration::from_millis(280));
                send_text(cmd);
                thread::sleep(Duration::from_millis(80));
                send_key_spec("enter");
                format!(
                    "{}: {cmd}",
                    crate::i18n::tr("Remote launch (Win+R)", "원격 앱 실행 (Win+R)")
                )
            }
            RemoteAppLaunchPlan::WinStartSearch(query) => {
                send_key_spec("win");
                thread::sleep(Duration::from_millis(340));
                send_text(query);
                thread::sleep(Duration::from_millis(450));
                send_key_spec("enter");
                format!(
                    "{}: {query}",
                    crate::i18n::tr("Remote launch (Start Menu)", "원격 앱 실행 (시작 메뉴)")
                )
            }
            RemoteAppLaunchPlan::MacSpotlight(app) => {
                send_key_spec("ctrl+space");
                thread::sleep(Duration::from_millis(280));
                send_text(app);
                thread::sleep(Duration::from_millis(320));
                send_key_spec("enter");
                format!(
                    "{}: {app}",
                    crate::i18n::tr("Remote launch (Spotlight)", "원격 앱 실행 (Spotlight)")
                )
            }
        }
    };

    let x = norm_f64_to_u16(act.x);
    let y = norm_f64_to_u16(act.y);
    match act.action.as_str() {
        "move" => {
            viewer.send_mouse(x, y, 0, 0, 0);
            format!("{} ({:.2}, {:.2})", crate::i18n::tr("Move", "이동"), act.x, act.y)
        }
        "click" => {
            viewer.send_mouse(x, y, 0, 0, 0);
            thread::sleep(Duration::from_millis(20));
            viewer.send_mouse(x, y, 1, 0, 0);
            thread::sleep(Duration::from_millis(30));
            viewer.send_mouse(x, y, 0, 0, 0);
            format!("{} ({:.2}, {:.2})", crate::i18n::tr("Click", "클릭"), act.x, act.y)
        }
        "double_click" => {
            for i in 0..2 {
                viewer.send_mouse(x, y, 1, 0, 0);
                thread::sleep(Duration::from_millis(25));
                viewer.send_mouse(x, y, 0, 0, 0);
                if i == 0 {
                    thread::sleep(Duration::from_millis(55));
                }
            }
            format!("{} ({:.2}, {:.2})", crate::i18n::tr("Double-click", "더블클릭"), act.x, act.y)
        }
        "right_click" => {
            viewer.send_mouse(x, y, 0, 0, 0);
            thread::sleep(Duration::from_millis(20));
            viewer.send_mouse(x, y, 2, 0, 0);
            thread::sleep(Duration::from_millis(30));
            viewer.send_mouse(x, y, 0, 0, 0);
            format!("{} ({:.2}, {:.2})", crate::i18n::tr("Right-click", "우클릭"), act.x, act.y)
        }
        "scroll" => {
            let delta = if act.delta == 0 { -240 } else { act.delta };
            viewer.send_mouse(x, y, 0, delta, 0);
            format!("{} ({delta})", crate::i18n::tr("Scroll", "스크롤"))
        }
        "type" => {
            send_text(&act.text);
            format!("{}: {}", crate::i18n::tr("Type", "입력"), act.text.replace('\n', "↵"))
        }
        "key" | "hotkey" | "press" => {
            send_key_spec(&act.key);
            format!("{}: {}", crate::i18n::tr("Hotkey", "단축키"), act.key)
        }
        "key_sequence" => {
            for k in &act.keys {
                send_key_spec(k);
                thread::sleep(Duration::from_millis(55));
            }
            format!("{}: {}", crate::i18n::tr("Key sequence", "연속 키"), act.keys.join(" → "))
        }
        "key_hold" => {
            if let Some(evs) = key_name_to_events(&act.key) {
                let hold_ms = act.duration_ms.clamp(20, 5000) as u64;
                let downs: Vec<_> = evs.iter().copied().filter(|e| e.is_down()).collect();
                let ups: Vec<_> = evs.iter().copied().filter(|e| !e.is_down()).collect();
                for ev in downs {
                    viewer.send_key(ev);
                }
                thread::sleep(Duration::from_millis(hold_ms));
                for ev in ups {
                    viewer.send_key(ev);
                }
            }
            format!("{}: {}", crate::i18n::tr("Key hold", "키 홀드"), act.key)
        }
        "mouse_hold" => {
            let btn_mask = if act.button.eq_ignore_ascii_case("right") { 2 } else { 1 };
            let hold_ms = act.duration_ms.clamp(20, 5000) as u64;
            viewer.send_mouse(x, y, btn_mask, 0, 0);
            thread::sleep(Duration::from_millis(hold_ms));
            viewer.send_mouse(x, y, 0, 0, 0);
            format!("{} ({:.2}, {:.2})", crate::i18n::tr("Mouse hold", "마우스 홀드"), act.x, act.y)
        }
        "drag" => {
            let x2 = norm_f64_to_u16(act.x2);
            let y2 = norm_f64_to_u16(act.y2);
            let dur_ms = if act.duration_ms == 0 { 350 } else { act.duration_ms.clamp(40, 5000) };
            let steps = (dur_ms / 15).clamp(4, 60);
            let step_sleep = (dur_ms / steps).max(8) as u64;
            viewer.send_mouse(x, y, 0, 0, 0);
            thread::sleep(Duration::from_millis(16));
            viewer.send_mouse(x, y, 1, 0, 0);
            for i in 1..=steps {
                let t = i as f64 / steps as f64;
                let cx = norm_f64_to_u16(act.x + (act.x2 - act.x) * t);
                let cy = norm_f64_to_u16(act.y + (act.y2 - act.y) * t);
                viewer.send_mouse(cx, cy, 1, 0, 0);
                thread::sleep(Duration::from_millis(step_sleep));
            }
            viewer.send_mouse(x2, y2, 0, 0, 0);
            format!(
                "{} ({:.2}, {:.2}) → ({:.2}, {:.2})",
                crate::i18n::tr("Drag", "드래그"),
                act.x, act.y, act.x2, act.y2
            )
        }
        "open_app" => {
            if let Some(plan) = plan_remote_app_launch(&act.app, viewer.is_macos_host()) {
                run_app_plan(&plan)
            } else {
                crate::i18n::tr(
                    "[FAIL] Empty or blocked app name for remote open_app.",
                    "[실패] 원격 open_app에 유효하지 않은 앱 이름입니다.",
                )
                .into()
            }
        }
        "open_url" => {
            let u = act.url.trim();
            if !(u.starts_with("http://") || u.starts_with("https://")) {
                return crate::i18n::tr(
                    "[FAIL] open_url requires http:// or https://.",
                    "[실패] open_url은 http:// 또는 https:// 주소만 허용됩니다.",
                )
                .into();
            }
            if viewer.is_macos_host() {
                send_key_spec("ctrl+l");
                thread::sleep(Duration::from_millis(120));
                send_text(u);
                thread::sleep(Duration::from_millis(60));
                send_key_spec("enter");
            } else {
                send_key_spec("win+r");
                thread::sleep(Duration::from_millis(280));
                send_text(u);
                thread::sleep(Duration::from_millis(80));
                send_key_spec("enter");
            }
            format!("{}: {u}", crate::i18n::tr("Remote URL", "원격 URL 열기"))
        }
        "focus_window" => {
            if let Some(plan) = plan_remote_focus_known_app(&act.title, viewer.is_macos_host()) {
                run_app_plan(&plan)
            } else {
                crate::i18n::tr(
                    "[FAIL] focus_window by title is unavailable in remote viewer mode. Click its taskbar icon or use open_app / alt+tab.",
                    "[실패] 원격 뷰어 모드에서는 창 제목 직접 전환이 불가합니다. 작업표시줄 아이콘을 click하거나 open_app / alt+tab을 사용하세요.",
                )
                .into()
            }
        }
        "click_element" | "inspect_ui" | "search_files" | "open_path" | "clipboard_read" | "clipboard_write" => {
            format!(
                "{} ({})",
                crate::i18n::tr(
                    "[FAIL] Local-only tool unavailable in remote viewer mode — use click(x,y), open_app, open_url, type, or key instead",
                    "[실패] 원격 뷰어 모드에서는 지원되지 않는 로컬 전용 도구입니다 — 화면 좌표 click(x,y), open_app, open_url, type, key를 사용하세요",
                ),
                act.action
            )
        }
        "release_all" => {
            viewer.release_all();
            crate::i18n::tr("Released all inputs", "모든 입력 해제").into()
        }
        "wait" => {
            let ms = if act.duration_ms == 0 { 500 } else { act.duration_ms.clamp(40, 1200) };
            thread::sleep(Duration::from_millis(ms as u64));
            crate::i18n::tr("Wait", "대기").into()
        }
        _ => act.message.clone(),
    }
}

/// Smartly normalizes coordinates from any Vision LLM convention into `0.0..=1.0`:
/// - `0.0..=1.0`: already normalized ratio
/// - `>1.0` and `<=1000.0` (both axes): Qwen-VL native `0..1000` normalized grid -> divide by 1000.0
/// - `>1000.0` (either axis): pixel coordinates on a 1280x720 or 1920x1080 screenshot
pub fn normalize_ai_coords(raw_x: f64, raw_y: f64) -> (f64, f64) {
    if !raw_x.is_finite() || !raw_y.is_finite() {
        return (0.5, 0.5);
    }
    if raw_x <= 1.0 && raw_y <= 1.0 {
        return (raw_x.clamp(0.0, 1.0), raw_y.clamp(0.0, 1.0));
    }
    if raw_x <= 1000.0 && raw_y <= 1000.0 {
        return ((raw_x / 1000.0).clamp(0.0, 1.0), (raw_y / 1000.0).clamp(0.0, 1.0));
    }
    // Pixel coordinates fallback (1280x720 resized frame vs 1920x1080 full screen)
    let (w, h) = if raw_x > 1280.0 || raw_y > 720.0 {
        (1920.0, 1080.0)
    } else {
        (1280.0, 720.0)
    };
    ((raw_x / w).clamp(0.0, 1.0), (raw_y / h).clamp(0.0, 1.0))
}

fn parse_element_id_val(v: &JsonVal) -> Option<u32> {
    for k in ["element_id", "id", "target"] {
        if let Some(n) = v.get_f64(k) {
            let r = n.round();
            if (1.0..=10_000.0).contains(&r) {
                return Some(r as u32);
            }
        }
        if let Some(s) = v.get_str(k) {
            let digits = s.trim().trim_start_matches('#').trim();
            if let Ok(n) = digits.parse::<u32>() {
                if (1..=10_000).contains(&n) {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn parse_string_list(v: &JsonVal, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = v.get(key).and_then(JsonVal::as_arr) {
        for item in arr {
            if let JsonVal::Str(s) = item {
                let t = s.trim();
                if !t.is_empty() {
                    out.push(t.to_owned());
                }
            }
        }
    }
    out
}

fn parse_single_action_obj(v: &JsonVal, outer_msg: Option<&str>) -> ParsedAiAction {
    let action = v
        .get_str("action")
        .or_else(|| v.get_str("tool"))
        .or_else(|| v.get_str("act"))
        .unwrap_or("done")
        .trim()
        .to_ascii_lowercase();
    let (x, y) = normalize_ai_coords(
        v.get_f64("x").unwrap_or(0.5),
        v.get_f64("y").unwrap_or(0.5),
    );
    let (x2, y2) = normalize_ai_coords(
        v.get_f64("x2").unwrap_or(x),
        v.get_f64("y2").unwrap_or(y),
    );
    let dx = v.get_f64("dx").unwrap_or(0.0).round().clamp(-5000.0, 5000.0) as i32;
    let dy = v.get_f64("dy").unwrap_or(0.0).round().clamp(-5000.0, 5000.0) as i32;
    let duration_ms = v
        .get_f64("duration_ms")
        .or_else(|| v.get_f64("ms"))
        .unwrap_or(0.0)
        .round()
        .clamp(0.0, 5000.0) as u32;
    let button = v.get_str("button").unwrap_or("").trim().to_ascii_lowercase();
    let label = v.get_str("label").unwrap_or("").trim().to_owned();
    let element_id = parse_element_id_val(v);
    let double = v.get_bool("double").unwrap_or(false);
    let delta = v.get_f64("delta").unwrap_or(0.0).round().clamp(-1200.0, 1200.0) as i16;
    let thought = v
        .get_str("thought")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| v.get_str("reason"))
        .or(outer_msg)
        .unwrap_or("")
        .trim()
        .to_owned();
    let message = v
        .get_str("message")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| v.get_str("reply"))
        .or(outer_msg)
        .unwrap_or("")
        .trim()
        .to_owned();
    let text = v
        .get_str("text")
        .or_else(|| v.get_str("content"))
        .or_else(|| v.get_str("value"))
        .unwrap_or("")
        .to_owned();
    let mut keys: Vec<String> = Vec::new();
    if let Some(arr) = v.get("keys").and_then(JsonVal::as_arr) {
        for item in arr {
            if let JsonVal::Str(s) = item {
                let k = s.trim();
                if !k.is_empty() {
                    keys.push(k.to_owned());
                }
            }
        }
    } else if let Some(ks) = v.get_str("keys") {
        for part in ks.split(|c: char| c == ',' || c.is_whitespace()) {
            let k = part.trim();
            if !k.is_empty() {
                keys.push(k.to_owned());
            }
        }
    }
    ParsedAiAction {
        thought,
        action,
        x,
        y,
        x2,
        y2,
        dx,
        dy,
        duration_ms,
        button,
        label,
        element_id,
        double,
        text,
        key: v.get_str("key").unwrap_or("").trim().to_owned(),
        keys,
        title: v.get_str("title").unwrap_or("").trim().to_owned(),
        url: v.get_str("url").unwrap_or("").trim().to_owned(),
        app: v.get_str("app").unwrap_or("").trim().to_owned(),
        query: v.get_str("query").unwrap_or("").trim().to_owned(),
        folder: v.get_str("folder").unwrap_or("").trim().to_owned(),
        path: v.get_str("path").unwrap_or("").trim().to_owned(),
        delta,
        message,
        plan: parse_string_list(v, "plan"),
        completed: parse_string_list(v, "completed"),
        next_step: v.get_str("next_step").unwrap_or("").trim().to_owned(),
        batch: Vec::new(),
    }
}

pub fn parse_ai_action(raw: &str) -> Option<ParsedAiAction> {
    let candidate = extract_json_object_slice(raw)?;
    let root = parse_json(candidate)?;
    let outer_msg = root.get_str("message").or_else(|| root.get_str("reply"));
    let root_plan = parse_string_list(&root, "plan");
    let root_completed = parse_string_list(&root, "completed");
    let root_next = root.get_str("next_step").unwrap_or("").trim().to_owned();

    let mut parsed_batch: Vec<ParsedAiAction> = Vec::new();
    if let Some(arr) = root.get("actions").and_then(JsonVal::as_arr) {
        for item in arr.iter().take(12) {
            if item.get_str("action").is_some()
                || item.get_str("tool").is_some()
                || item.get_str("act").is_some()
            {
                parsed_batch.push(parse_single_action_obj(item, None));
            }
        }
    }

    let mut act = if root.get_str("action").is_none()
        && root.get_str("tool").is_none()
        && root.get_str("act").is_none()
        && !parsed_batch.is_empty()
    {
        let mut first = parsed_batch[0].clone();
        if first.message.is_empty() {
            if let Some(om) = outer_msg {
                first.message = om.trim().to_owned();
            }
        }
        if first.thought.is_empty() {
            if let Some(th) = root.get_str("thought").or_else(|| root.get_str("reason")) {
                first.thought = th.trim().to_owned();
            }
        }
        first
    } else {
        parse_single_action_obj(&root, outer_msg)
    };

    if act.plan.is_empty() {
        act.plan = root_plan;
    }
    if act.completed.is_empty() {
        act.completed = root_completed;
    }
    if act.next_step.is_empty() {
        act.next_step = root_next;
    }
    if parsed_batch.len() > 1
        || (root.get_str("action").is_none() && !parsed_batch.is_empty())
    {
        act.batch = parsed_batch;
    }
    Some(act)
}

fn extract_json_object_slice(raw: &str) -> Option<&str> {
    let s = raw.trim();
    if let Some(start) = s.find('{') {
        if let Some(end) = s.rfind('}') {
            if end >= start {
                return Some(&s[start..=end]);
            }
        }
    }
    None
}

// --- Pure-Rust Loopback HTTP POST Client (OpenAI /v1/chat/completions) ---

pub fn post_local_openai_chat(url: &str, api_key: &str, body: &str) -> io::Result<String> {
    post_local_openai_chat_abortable(url, api_key, body, || false)
}

/// Loopback-only OpenAI-compatible chat POST that polls `should_abort()` every ~100 ms while
/// waiting for the model response. When a voice `Stop`, `LiveSteer`, or `ReplaceTask` preempts
/// the step, dropping the `TcpStream` cancels generation immediately instead of waiting for a
/// stale multi-second response.
pub fn post_local_openai_chat_abortable<F>(
    url: &str,
    api_key: &str,
    body: &str,
    mut should_abort: F,
) -> io::Result<String>
where
    F: FnMut() -> bool,
{
    if should_abort() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, DUPLEX_ABORT_ERR));
    }
    let without_scheme = url
        .strip_prefix("http://")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "only loopback http:// allowed"))?;
    let (host_port, path) = match without_scheme.find('/') {
        Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
        None => (without_scheme, "/v1/chat/completions"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (
            h.trim_matches(['[', ']']),
            p.parse::<u16>().unwrap_or(80),
        ),
        None => (host_port.trim_matches(['[', ']']), 80),
    };
    // Enforce strict loopback boundary (zero cloud egress!).
    if !(host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing non-loopback LLM endpoint",
        ));
    }

    let addr = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    stream.set_read_timeout(Some(Duration::from_millis(100)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;

    let auth_line = if !api_key.is_empty() {
        format!("Authorization: Bearer {api_key}\r\n")
    } else {
        String::new()
    };
    let req = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         {auth_line}\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    let mut raw = Vec::with_capacity(4096);
    let mut buf = [0u8; 4096];
    loop {
        if should_abort() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, DUPLEX_ABORT_ERR));
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "local LLM response timed out after 90s",
            ));
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let status_line = head.lines().next().unwrap_or("");
    let resp_body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(&raw[sep + 4..])
    } else {
        raw[sep + 4..].to_vec()
    };
    let text = String::from_utf8_lossy(&resp_body).into_owned();
    if !status_line.contains(" 200 ") && !status_line.ends_with(" 200") {
        return Err(io::Error::other(format!(
            "HTTP {}: {}",
            status_line,
            text.chars().take(240).collect::<String>()
        )));
    }
    Ok(text)
}

pub fn decode_chunked(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut pos = 0;
    while pos < data.len() {
        let Some(crlf) = data[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let line = String::from_utf8_lossy(&data[pos..pos + crlf]);
        let hex = line.split(';').next().unwrap_or("").trim();
        let Ok(len) = usize::from_str_radix(hex, 16) else {
            break;
        };
        if len == 0 {
            break;
        }
        pos += crlf + 2;
        if pos + len > data.len() {
            out.extend_from_slice(&data[pos..]);
            break;
        }
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len + 2;
    }
    out
}

pub fn build_chat_body(
    model: &str,
    sys: &str,
    history: &[ChatTurn],
    user_prompt: &str,
    image_b64: Option<&str>,
    max_tokens: u32,
    reasoning_effort: &str,
    reasoning_budget: Option<u32>,
) -> String {
    build_chat_body_ex(
        model,
        sys,
        history,
        user_prompt,
        image_b64,
        max_tokens,
        reasoning_effort,
        reasoning_budget,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_chat_body_ex(
    model: &str,
    sys: &str,
    history: &[ChatTurn],
    user_prompt: &str,
    image_b64: Option<&str>,
    max_tokens: u32,
    reasoning_effort: &str,
    reasoning_budget: Option<u32>,
    json_schema: Option<&str>,
) -> String {
    let effort = if reasoning_effort.trim().is_empty() {
        "low"
    } else {
        reasoning_effort.trim()
    };
    let budget_kv = match reasoning_budget {
        Some(b) if b > 0 && effort != "none" => format!(",\"reasoning_budget_tokens\":{b}"),
        _ => String::new(),
    };
    let template_kv = if effort == "none" {
        ",\"chat_template_kwargs\":{\"enable_thinking\":false}"
    } else {
        ""
    };
    let format_kv = match json_schema {
        Some("json_object") => ",\"response_format\":{\"type\":\"json_object\"}".to_owned(),
        Some(schema) if !schema.trim().is_empty() => format!(
            ",\"response_format\":{{\"type\":\"json_schema\",\"json_schema\":{{\"name\":\"cm_step\",\"schema\":{schema}}}}}"
        ),
        _ => String::new(),
    };

    let mut msgs = String::with_capacity(sys.len() + user_prompt.len() + 512);
    msgs.push_str("{\"role\":\"system\",\"content\":\"");
    msgs.push_str(&json_escape(sys));
    msgs.push_str("\"}");

    for turn in history {
        let role = if turn.role.eq_ignore_ascii_case("assistant") {
            "assistant"
        } else {
            "user"
        };
        if turn.content.trim().is_empty() {
            continue;
        }
        msgs.push_str(",{\"role\":\"");
        msgs.push_str(role);
        msgs.push_str("\",\"content\":\"");
        msgs.push_str(&json_escape(&turn.content));
        msgs.push_str("\"}");
    }

    let img_clean = image_b64.map(str::trim).filter(|s| !s.is_empty());
    if let Some(b64) = img_clean {
        msgs.push_str(",{\"role\":\"user\",\"content\":[{\"type\":\"image_url\",\"image_url\":{\"url\":\"data:image/jpeg;base64,");
        msgs.push_str(b64);
        msgs.push_str("\"}},{\"type\":\"text\",\"text\":\"");
        msgs.push_str(&json_escape(user_prompt));
        msgs.push_str("\"}]}");
    } else {
        msgs.push_str(",{\"role\":\"user\",\"content\":\"");
        msgs.push_str(&json_escape(user_prompt));
        msgs.push_str("\"}");
    }

    format!(
        "{{\"model\":\"{}\",\"max_tokens\":{max_tokens},\"temperature\":0.1,\"reasoning_effort\":\"{}\"{budget_kv}{template_kv}{format_kv},\"messages\":[{msgs}]}}",
        json_escape(model),
        json_escape(effort),
    )
}

pub fn build_vision_chat_body(
    model: &str,
    sys: &str,
    user_prompt: &str,
    image_b64: &str,
    max_tokens: u32,
    reasoning_effort: &str,
    reasoning_budget: Option<u32>,
) -> String {
    build_chat_body(
        model,
        sys,
        &[],
        user_prompt,
        Some(image_b64),
        max_tokens,
        reasoning_effort,
        reasoning_budget,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vision_chat_body_includes_budget_and_omits_when_none() {
        let with_budget = build_vision_chat_body(
            "Qwen4-35B-A3B-Strata-MTP",
            "sys",
            "usr",
            "AAAA",
            380,
            "low",
            Some(96),
        );
        assert!(with_budget.contains("\"reasoning_effort\":\"low\""));
        assert!(with_budget.contains("\"reasoning_budget_tokens\":96"));

        let no_think = build_vision_chat_body(
            "Qwen4-35B-A3B-Strata-MTP",
            "sys",
            "usr",
            "AAAA",
            380,
            "none",
            Some(96),
        );
        assert!(no_think.contains("\"reasoning_effort\":\"none\""));
        assert!(!no_think.contains("reasoning_budget_tokens"));
    }

    #[test]
    fn structured_schema_enable_thinking_and_duplex_classifier() {
        let body = build_chat_body_ex(
            "Qwen4-35B-A3B-Strata-MTP",
            "sys",
            &[],
            "계산기 열어줘",
            None,
            420,
            "none",
            None,
            Some(CM_STEP_JSON_SCHEMA),
        );
        assert!(body.contains("\"enable_thinking\":false"));
        assert!(body.contains("\"response_format\":{\"type\":\"json_schema\""));
        let json_obj_body = build_chat_body_ex(
            "Qwen4-35B-A3B-Strata-MTP",
            "sys",
            &[],
            "계산기 열어줘",
            None,
            420,
            "none",
            None,
            Some("json_object"),
        );
        assert!(json_obj_body.contains("\"response_format\":{\"type\":\"json_object\"}"));

        assert_eq!(classify_duplex_intent("멈춰!"), DuplexIntent::Stop);
        assert_eq!(classify_duplex_intent("stop"), DuplexIntent::Stop);
        assert_eq!(classify_duplex_intent("하지 마"), DuplexIntent::Stop);
        assert_eq!(classify_duplex_intent("응"), DuplexIntent::Backchannel);
        assert_eq!(classify_duplex_intent("오케이"), DuplexIntent::Backchannel);
        assert_eq!(classify_duplex_intent("음..."), DuplexIntent::Backchannel);
        assert_eq!(classify_duplex_intent("계속해줘"), DuplexIntent::Backchannel);
        assert_eq!(classify_duplex_intent("mm-hmm"), DuplexIntent::Backchannel);
        assert_eq!(classify_duplex_intent("아냐 그만하고 유튜브 열어줘"), DuplexIntent::ReplaceTask);
        assert_eq!(
            extract_replace_task("아냐 그만하고 유튜브 열어줘").as_deref(),
            Some("유튜브 열어줘")
        );
        assert_eq!(classify_duplex_intent("취소하고 메모장 켜줘"), DuplexIntent::ReplaceTask);
        assert_eq!(
            extract_replace_task("취소하고 메모장 켜줘").as_deref(),
            Some("메모장 켜줘")
        );
        assert_eq!(classify_duplex_intent("이거 말고 계산기 열어"), DuplexIntent::ReplaceTask);
        assert_eq!(classify_duplex_intent("never mind, open Chrome"), DuplexIntent::ReplaceTask);
        assert_eq!(
            extract_replace_task("never mind, open Chrome").as_deref(),
            Some("open Chrome")
        );
        assert_eq!(classify_duplex_intent("그리고 메모장 열어줘"), DuplexIntent::QueueNext);
        assert_eq!(classify_duplex_intent("끝나면 브라우저 닫아"), DuplexIntent::QueueNext);
        assert_eq!(classify_duplex_intent("아니 왼쪽 버튼 눌러"), DuplexIntent::LiveSteer);
        assert_eq!(classify_duplex_intent("85로 바꿔줘"), DuplexIntent::LiveSteer);
        assert_eq!(classify_duplex_intent("좋아 대신 크롬 열어줘"), DuplexIntent::LiveSteer);

        assert!(is_korean_explain_request("이 버튼 뭐야?"));
        assert!(is_lazy_explain_reply("설명했습니다."));
        assert!(!is_lazy_explain_reply("이 버튼은 현재 선택된 문서를 PDF 형식으로 즉시 내보내는 기능입니다."));

        let batch_json = r#"{"plan":["드래그","확인"],"completed":["창 열기"],"next_step":"저장","actions":[{"act":"key_down","key":"w"},{"act":"mouse_move_relative","dx":200,"dy":-40,"duration_ms":150},{"act":"key_up","key":"w"}]}"#;
        let parsed = parse_ai_action(batch_json).unwrap();
        assert_eq!(parsed.plan, vec!["드래그", "확인"]);
        assert_eq!(parsed.completed, vec!["창 열기"]);
        assert_eq!(parsed.next_step, "저장");
        assert_eq!(parsed.batch.len(), 3);
        assert_eq!(parsed.batch[1].dx, 200);
        assert_eq!(parsed.batch[1].dy, -40);
        assert_eq!(parsed.batch[1].duration_ms, 150);
    }

    #[test]
    fn parse_fenced_json_action_and_clamps_coords() {
        let raw = "```json\n{\"thought\":\"검색창 클릭\",\"action\":\"click\",\"x\":0.95,\"y\":-0.2,\"text\":\"\",\"key\":\"\",\"delta\":0,\"message\":\"클릭합니다\"}\n```";
        let act = parse_ai_action(raw).unwrap();
        assert_eq!(act.action, "click");
        assert!((act.x - 0.95).abs() < 1e-6);
        assert_eq!(act.y, 0.0);
        assert_eq!(act.thought, "검색창 클릭");
        assert_eq!(act.message, "클릭합니다");

        // Qwen-VL 0..1000 native grid must scale cleanly instead of clamping to (1.0, 1.0)!
        let qwen_grid = "{\"action\":\"click\",\"x\":390,\"y\":400}";
        let act_q = parse_ai_action(qwen_grid).unwrap();
        assert!((act_q.x - 0.39).abs() < 1e-6);
        assert!((act_q.y - 0.40).abs() < 1e-6);

        let seq_json = "{\"action\":\"key_sequence\",\"keys\":[\"left\",\"left\",\"up\",\"space\"],\"thought\":\"블록 배치\"}";
        let act_s = parse_ai_action(seq_json).unwrap();
        assert_eq!(act_s.keys, vec!["left", "left", "up", "space"]);

        let reply_only = "{\"action\":\"done\",\"reason\":\"확인 완료\",\"reply\":\"새 탭을 열었습니다.\"}";
        let act2 = parse_ai_action(reply_only).unwrap();
        assert_eq!(act2.thought, "확인 완료");
        assert_eq!(act2.message, "새 탭을 열었습니다.");

        let uia_click = "{\"action\":\"click_element\",\"element_id\":7,\"double\":true,\"thought\":\"파일 더블클릭\"}";
        let act3 = parse_ai_action(uia_click).unwrap();
        assert_eq!(act3.action, "click_element");
        assert_eq!(act3.element_id, Some(7));
        assert!(act3.double);

        let search_act = "{\"tool\":\"search_files\",\"query\":\"report\",\"folder\":\"downloads\"}";
        let act4 = parse_ai_action(search_act).unwrap();
        assert_eq!(act4.action, "search_files");
        assert_eq!(act4.query, "report");
        assert_eq!(act4.folder, "downloads");

        let clip_act = "{\"action\":\"clipboard_write\",\"content\":\"복사 텍스트\"}";
        let act5 = parse_ai_action(clip_act).unwrap();
        assert_eq!(act5.action, "clipboard_write");
        assert_eq!(act5.text, "복사 텍스트");

        // Qwen4 effort=none format variants: string `#2` target & `actions` array wrapper
        let qwen_hash = "{\"action\":\"click_element\",\"target\":\"#2\"}";
        let act6 = parse_ai_action(qwen_hash).unwrap();
        assert_eq!(act6.action, "click_element");
        assert_eq!(act6.element_id, Some(2));

        let qwen_arr = "{\"actions\":[{\"action\":\"click_element\",\"element_id\":\"#3\"}],\"message\":\"새로고침 클릭\"}";
        let act7 = parse_ai_action(qwen_arr).unwrap();
        assert_eq!(act7.action, "click_element");
        assert_eq!(act7.element_id, Some(3));
        assert_eq!(act7.message, "새로고침 클릭");
    }

    #[test]
    fn build_chat_body_supports_multiturn_and_text_only_fast_path() {
        let hist = vec![
            ChatTurn { role: "user".into(), content: "최근 zip 파일 찾아줘".into() },
            ChatTurn { role: "assistant".into(), content: "demo.zip을 찾았습니다.".into() },
        ];
        let text_only = build_chat_body(
            "Muse-Glimmer-1.5-30B",
            "sys",
            &hist,
            "첫 번째 거 열어줘",
            None,
            400,
            "low",
            Some(256),
        );
        assert!(!text_only.contains("image_url"));
        assert!(text_only.contains("최근 zip 파일 찾아줘"));
        assert!(text_only.contains("demo.zip을 찾았습니다."));
        assert!(text_only.contains("\"role\":\"assistant\""));
    }

    #[test]
    fn extract_next_jpeg_handles_leading_noise() {
        let mut buf = vec![0x00, 0x11, 0xFF, 0xD8, 0xAA, 0xBB, 0xFF, 0xD9, 0xFF, 0xD8, 0x01];
        let jpg = extract_next_jpeg(&mut buf).unwrap();
        assert_eq!(jpg, vec![0xFF, 0xD8, 0xAA, 0xBB, 0xFF, 0xD9]);
        assert_eq!(buf, vec![0xFF, 0xD8, 0x01]);
        assert!(extract_next_jpeg(&mut buf).is_none());
    }

    #[test]
    fn decode_chunked_combines_chunks() {
        let raw = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(raw), b"hello world");
    }

    #[test]
    fn refuses_non_loopback_llm_url() {
        let err = post_local_openai_chat("http://example.com/v1/chat/completions", "", "{}")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn unicode_text_and_key_chord_events() {
        let evs = unicode_text_to_events("한A");
        assert_eq!(evs.len(), 4);
        assert_eq!(evs[0].scancode, '한' as u16);
        let chord = key_name_to_events("ctrl+c").unwrap();
        assert_eq!(chord.len(), 4);
        assert_eq!(chord[0].vk, 0xA2);
        assert_eq!(chord[1].vk, 0x43);
        assert!(chord[0].is_down());
        assert!(!chord[3].is_down());
    }

    #[test]
    fn korean_planning_task_keeps_short_flows_fast() {
        assert!(!is_korean_planning_task("크롬 열어줘", 1));
        assert!(!is_korean_planning_task("크롬 열어줘", 2));
        assert!(!is_korean_planning_task("크롬 열어줘", 3));
        assert!(is_korean_planning_task("크롬 열어줘", 4));
        assert!(is_korean_planning_task("파일 찾아서 열어줘", 1));
    }

    #[test]
    fn post_local_openai_chat_abortable_cancels_hung_server_sub_second() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_done = Arc::new(AtomicBool::new(false));
        let srv_flag = server_done.clone();
        let srv = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut tmp = [0u8; 512];
                let _ = s.read(&mut tmp);
                let until = Instant::now() + Duration::from_secs(3);
                while !srv_flag.load(Ordering::Acquire) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let abort = Arc::new(AtomicBool::new(false));
        let abort_bg = abort.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            abort_bg.store(true, Ordering::Release);
        });

        let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
        let t0 = Instant::now();
        let res = post_local_openai_chat_abortable(&url, "", "{}", || {
            abort.load(Ordering::Acquire)
        });
        let elapsed = t0.elapsed();
        server_done.store(true, Ordering::Release);
        let _ = srv.join();

        let err = res.expect_err("expected duplex abort error");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(err.to_string().contains(DUPLEX_ABORT_ERR));
        assert!(
            elapsed < Duration::from_millis(700),
            "abort took too long: {elapsed:?}"
        );
    }

    #[test]
    fn remote_app_launch_plans_cover_korean_and_stt_variants() {
        assert_eq!(
            plan_remote_app_launch("메모장", false),
            Some(RemoteAppLaunchPlan::WinRun("notepad".into()))
        );
        assert_eq!(
            plan_remote_app_launch("그림판", false),
            Some(RemoteAppLaunchPlan::WinRun("mspaint".into()))
        );
        assert_eq!(
            plan_remote_app_launch("어사이드", false),
            Some(RemoteAppLaunchPlan::WinStartSearch("Aside".into()))
        );
        assert_eq!(
            plan_remote_app_launch("Aside Browser", false),
            Some(RemoteAppLaunchPlan::WinStartSearch("Aside".into()))
        );
        assert_eq!(
            plan_remote_app_launch("AISRAI", false),
            Some(RemoteAppLaunchPlan::WinStartSearch("Aside".into()))
        );
        assert_eq!(
            plan_remote_app_launch("어사이드", true),
            Some(RemoteAppLaunchPlan::MacSpotlight("Aside".into()))
        );
        assert_eq!(
            plan_remote_focus_known_app("FocusHub - Aside", false),
            Some(RemoteAppLaunchPlan::WinStartSearch("Aside".into()))
        );
        assert_eq!(plan_remote_focus_known_app("Unknown Random Title", false), None);
    }
}
