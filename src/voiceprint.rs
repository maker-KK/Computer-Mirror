//! Zero-registration Adaptive 3-Zone Speaker Voiceprint Lock (`CAM++` 27MB ONNX + pure-Rust fallback).
//!
//! Absorbed from QwenDive's `AdaptiveVoiceprintLock`, redesigned to keep Korean `Qwen3-ASR` untouched:
//! - Short utterances (`< 0.55s` = `< 17_600` bytes of 16 kHz mono PCM16 LE) ALWAYS bypass the gate
//!   (`zone = "short_bypass"`, `pass = true`) so emergency stop words ("멈춰!") never lag or get blocked.
//! - First 2 confirmed real commands auto-learn & L2-normalize the owner's voiceprint (zero setup!).
//! - 3-zone cosine similarity gate:
//!   - `score >= 0.48`          -> `"owner"` (pass + gentle EMA adaptation when `>= 0.45`)
//!   - `0.40 <= score < 0.48`   -> `"uncertain"` (pass with warning note, never rigidly locks out owner)
//!   - `score < 0.40`           -> `"stranger"` (blocked locally in ~25-50ms before ASR call!)
//! - Uses persistent `scripts/voiceprint_worker.py` + `3dspeaker_campplus.onnx` when available,
//!   falling back cleanly to a pure-Rust 32-dim spectral/energy/ZCR fingerprint with zero deps.

use crate::desktop_ai::config_dir;
use crate::mobile_ws::{base64_encode, json_escape, parse_json, JsonVal};
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

pub const OWNER_THRESHOLD: f32 = 0.48;
pub const STRANGER_THRESHOLD: f32 = 0.40;
pub const EMA_MIN_SCORE: f32 = 0.45;
pub const SHORT_BYPASS_BYTES: usize = 17_600; // 0.55s at 16 kHz mono PCM16 LE

#[derive(Debug, Clone)]
pub struct VoiceprintVerdict {
    pub utt_id: String,
    pub zone: String,
    pub score: Option<f32>,
    pub pass: bool,
    pub ms: u64,
    pub engine: String,
}

impl VoiceprintVerdict {
    pub fn to_json_fields(&self) -> String {
        let sc = match self.score {
            Some(s) => format!("{s:.4}"),
            None => "null".into(),
        };
        format!(
            "\"utt_id\":\"{}\",\"voiceprint_zone\":\"{}\",\"voiceprint_score\":{sc},\"voiceprint_pass\":{},\"voiceprint_ms\":{},\"voiceprint_engine\":\"{}\"",
            json_escape(&self.utt_id),
            json_escape(&self.zone),
            self.pass,
            self.ms,
            json_escape(&self.engine),
        )
    }
}

struct OnnxWorkerProc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    engine_name: String,
}

struct VoiceState {
    enabled: bool,
    engine: String,
    owner_emb: Option<Vec<f32>>,
    seed_embs: Vec<Vec<f32>>,
    samples_seen: usize,
    pending: VecDeque<(String, Vec<f32>, String)>,
    worker: Option<OnnxWorkerProc>,
    worker_init_failed: bool,
}

pub struct AdaptiveVoiceprintLock {
    profile_path: PathBuf,
    owner_threshold: f32,
    stranger_threshold: f32,
    disable_onnx_for_test: bool,
    seq: AtomicU64,
    state: Mutex<VoiceState>,
}

fn l2_normalize(v: &mut [f32]) {
    let sum_sq: f32 = v.iter().map(|x| x * x).sum();
    let norm = sum_sq.sqrt();
    if norm > 1e-8 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

fn cosine_sim(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na < 1e-8 || nb < 1e-8 {
        return None;
    }
    Some(dot / (na * nb))
}

/// Pure-Rust fallback 32-dim spectral/energy/ZCR fingerprint (used only if ONNX worker unavailable).
pub fn fallback_rust_embedding(pcm16: &[u8]) -> Option<Vec<f32>> {
    let even = pcm16.len() & !1;
    if even < 3200 {
        return None;
    }
    let n_samples = even / 2;
    let mut samples = Vec::with_capacity(n_samples);
    for chunk in pcm16[..even].chunks_exact(2) {
        samples.push(i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32768.0);
    }

    let frame = 400usize;
    let hop = 200usize;
    if samples.len() < frame {
        return None;
    }
    let mut feat = vec![0.0f32; 32];
    let mut count = 0.0f32;
    let mut start = 0usize;
    while start + frame <= samples.len() {
        let sl = &samples[start..start + frame];
        let mut energy = 0.0f32;
        let mut zcr = 0.0f32;
        for i in 0..frame {
            energy += sl[i] * sl[i];
            if i > 0 && ((sl[i] >= 0.0) != (sl[i - 1] >= 0.0)) {
                zcr += 1.0;
            }
        }
        let rms = (energy / frame as f32).sqrt();
        if rms > 0.008 {
            // 16 sub-band difference energies + ZCR/RMS stats for coarse speaker envelope
            for b in 0..16 {
                let mut be = 0.0f32;
                let mut bd = 0.0f32;
                let b0 = b * (frame / 16);
                let b1 = b0 + (frame / 16);
                for i in b0..b1 {
                    be += sl[i] * sl[i];
                    if i > 0 {
                        let d = sl[i] - sl[i - 1];
                        bd += d * d;
                    }
                }
                feat[b] += be.sqrt();
                feat[16 + b] += bd.sqrt() + (zcr / frame as f32) * 0.05;
            }
            count += 1.0;
        }
        start += hop;
    }
    if count < 1.0 {
        return None;
    }
    for x in feat.iter_mut() {
        *x /= count;
    }
    l2_normalize(&mut feat);
    Some(feat)
}

fn locate_voiceprint_paths() -> Option<(Vec<PathBuf>, PathBuf, PathBuf)> {
    let model = env::var("CM_VOICEPRINT_MODEL")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let p = config_dir().join("models").join("3dspeaker_campplus.onnx");
            p.is_file().then_some(p)
        })?;

    let script = env::var("CM_VOICEPRINT_SCRIPT")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let mut cands = Vec::new();
            if let Ok(exe) = env::current_exe() {
                if let Some(dir) = exe.parent() {
                    cands.push(dir.join("voiceprint_worker.py"));
                    cands.push(dir.join("scripts").join("voiceprint_worker.py"));
                    if let Some(up1) = dir.parent() {
                        if let Some(up2) = up1.parent() {
                            cands.push(up2.join("scripts").join("voiceprint_worker.py"));
                        }
                    }
                }
            }
            if let Ok(cwd) = env::current_dir() {
                cands.push(cwd.join("scripts").join("voiceprint_worker.py"));
            }
            cands.push(config_dir().join("voiceprint_worker.py"));
            cands.into_iter().find(|p| p.is_file())
        })?;

    let venv_python = |root: &Path| {
        #[cfg(windows)]
        {
            root.join("Scripts").join("python.exe")
        }
        #[cfg(not(windows))]
        {
            root.join("bin").join("python")
        }
    };

    let mut py_cands = Vec::new();
    if let Ok(custom) = env::var("CM_VOICEPRINT_PYTHON") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            py_cands.push(PathBuf::from(trimmed));
        }
    }
    if let Ok(venv) = env::var("VIRTUAL_ENV") {
        let trimmed = venv.trim();
        if !trimmed.is_empty() {
            let p = venv_python(Path::new(trimmed));
            if p.is_file() {
                py_cands.push(p);
            }
        }
    }
    let cfg_root = config_dir();
    for venv_name in [".venv", "venv"] {
        let p = venv_python(&cfg_root.join(venv_name));
        if p.is_file() {
            py_cands.push(p);
        }
    }
    #[cfg(windows)]
    {
        py_cands.push(PathBuf::from("python"));
        py_cands.push(PathBuf::from("python3"));
    }
    #[cfg(not(windows))]
    {
        py_cands.push(PathBuf::from("python3"));
        py_cands.push(PathBuf::from("python"));
    }

    py_cands.retain(|p| !p.is_absolute() || p.is_file());
    if py_cands.is_empty() {
        return None;
    }
    Some((py_cands, script, model))
}

fn spawn_onnx_worker(py: &Path, script: &Path, model: &Path) -> Result<OnnxWorkerProc, String> {
    let mut cmd = Command::new(py);
    cmd.arg(script)
        .arg(model)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("CAM++ worker spawn failed: {e}"))?;
    let stdin = child.stdin.take().ok_or("CAM++ stdin missing")?;
    let stdout_raw = child.stdout.take().ok_or("CAM++ stdout missing")?;
    let mut stdout = BufReader::new(stdout_raw);
    let mut ready_line = String::new();
    stdout
        .read_line(&mut ready_line)
        .map_err(|e| format!("CAM++ ready read failed: {e}"))?;
    let parsed = parse_json(ready_line.trim()).ok_or("CAM++ invalid ready json")?;
    if !parsed.get_bool("ready").unwrap_or(false) {
        let _ = child.kill();
        return Err(parsed
            .get_str("error")
            .unwrap_or("CAM++ worker not ready")
            .to_owned());
    }
    Ok(OnnxWorkerProc {
        child,
        stdin,
        stdout,
        engine_name: "campplus-onnx".into(),
    })
}

impl AdaptiveVoiceprintLock {
    pub fn load_default() -> Self {
        Self::new(config_dir().join("owner_voiceprint.json"), false)
    }

    pub fn new(profile_path: PathBuf, disable_onnx_for_test: bool) -> Self {
        let mut engine = String::from("rust-fallback");
        let mut owner_emb = None;
        let mut samples_seen = 0usize;
        let mut enabled = true;
        if let Ok(raw) = fs::read_to_string(&profile_path) {
            if let Some(v) = parse_json(&raw) {
                if let Some(en) = v.get_bool("enabled") {
                    enabled = en;
                }
                if let Some(eng) = v.get_str("engine") {
                    if !eng.trim().is_empty() {
                        engine = eng.trim().to_owned();
                    }
                }
                if let Some(n) = v.get_f64("samples_seen") {
                    samples_seen = n.max(0.0) as usize;
                }
                if let Some(arr) = v.get("vector").and_then(JsonVal::as_arr) {
                    let mut vec: Vec<f32> = arr
                        .iter()
                        .filter_map(|item| match item {
                            JsonVal::Num(x) => Some(*x as f32),
                            _ => None,
                        })
                        .collect();
                    if !vec.is_empty() {
                        l2_normalize(&mut vec);
                        owner_emb = Some(vec);
                    }
                }
            }
        }
        Self {
            profile_path,
            owner_threshold: OWNER_THRESHOLD,
            stranger_threshold: STRANGER_THRESHOLD,
            disable_onnx_for_test,
            seq: AtomicU64::new(1),
            state: Mutex::new(VoiceState {
                enabled,
                engine,
                owner_emb,
                seed_embs: Vec::new(),
                samples_seen,
                pending: VecDeque::new(),
                worker: None,
                worker_init_failed: false,
            }),
        }
    }

    fn save_locked(path: &Path, st: &VoiceState) {
        if let Some(p) = path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let vec_json = match st.owner_emb {
            Some(ref v) => {
                let parts: Vec<String> = v.iter().map(|x| format!("{x:.6}")).collect();
                format!("[{}]", parts.join(","))
            }
            None => "null".into(),
        };
        let body = format!(
            "{{\"enabled\":{},\"engine\":\"{}\",\"samples_seen\":{},\"vector\":{vec_json}}}\n",
            st.enabled,
            json_escape(&st.engine),
            st.samples_seen,
        );
        let _ = fs::write(path, body.as_bytes());
    }

    fn extract_embedding_locked(&self, st: &mut VoiceState, pcm16: &[u8]) -> Option<(Vec<f32>, String)> {
        if !self.disable_onnx_for_test {
            if st.worker.is_none() && !st.worker_init_failed {
                if let Some((py_cands, script, model)) = locate_voiceprint_paths() {
                    for py in py_cands {
                        if let Ok(w) = spawn_onnx_worker(&py, &script, &model) {
                            st.worker = Some(w);
                            break;
                        }
                    }
                    if st.worker.is_none() {
                        st.worker_init_failed = true;
                    }
                } else {
                    st.worker_init_failed = true;
                }
            }
            if let Some(ref mut w) = st.worker {
                let b64 = base64_encode(pcm16);
                let req = format!("{{\"op\":\"embed\",\"pcm16_b64\":\"{b64}\"}}\n");
                if w.stdin.write_all(req.as_bytes()).is_ok() && w.stdin.flush().is_ok() {
                    let mut line = String::new();
                    if w.stdout.read_line(&mut line).is_ok() {
                        if let Some(v) = parse_json(line.trim()) {
                            if v.get_bool("ok").unwrap_or(false) {
                                if let Some(arr) = v.get("embedding").and_then(JsonVal::as_arr) {
                                    let mut emb: Vec<f32> = arr
                                        .iter()
                                        .filter_map(|item| match item {
                                            JsonVal::Num(x) => Some(*x as f32),
                                            _ => None,
                                        })
                                        .collect();
                                    if !emb.is_empty() {
                                        l2_normalize(&mut emb);
                                        return Some((emb, w.engine_name.clone()));
                                    }
                                }
                            }
                        }
                    } else {
                        let _ = w.child.kill();
                        st.worker = None;
                        st.worker_init_failed = true;
                    }
                } else {
                    let _ = w.child.kill();
                    st.worker = None;
                    st.worker_init_failed = true;
                }
            }
        }
        fallback_rust_embedding(pcm16).map(|e| (e, "rust-fallback".into()))
    }

    pub fn evaluate_pcm16(&self, pcm16: &[u8]) -> VoiceprintVerdict {
        let t0 = Instant::now();
        let utt_id = format!("utt-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let mut st = self.state.lock().unwrap();
        if !st.enabled {
            return VoiceprintVerdict {
                utt_id,
                zone: "disabled".into(),
                score: None,
                pass: true,
                ms: t0.elapsed().as_millis() as u64,
                engine: st.engine.clone(),
            };
        }
        // Short emergency phrases ("멈춰!", "스톱!") always bypass speaker lock.
        if pcm16.len() < SHORT_BYPASS_BYTES {
            return VoiceprintVerdict {
                utt_id,
                zone: "short_bypass".into(),
                score: None,
                pass: true,
                ms: t0.elapsed().as_millis() as u64,
                engine: st.engine.clone(),
            };
        }

        let Some((emb, eng)) = self.extract_embedding_locked(&mut st, pcm16) else {
            return VoiceprintVerdict {
                utt_id,
                zone: "uncalibrated".into(),
                score: None,
                pass: true,
                ms: t0.elapsed().as_millis() as u64,
                engine: st.engine.clone(),
            };
        };

        // Reset stale profile if engine vector dimension changed (e.g. rust-fallback -> campplus-onnx)
        if let Some(ref owner) = st.owner_emb {
            if owner.len() != emb.len() || st.engine != eng {
                st.owner_emb = None;
                st.seed_embs.clear();
                st.samples_seen = 0;
            }
        }
        st.engine = eng.clone();

        let (zone, score, pass) = if let Some(ref owner) = st.owner_emb {
            let sim = cosine_sim(owner, &emb).unwrap_or(1.0);
            if sim >= self.owner_threshold {
                ("owner", Some(sim), true)
            } else if sim >= self.stranger_threshold {
                ("uncertain", Some(sim), true)
            } else {
                ("stranger", Some(sim), false)
            }
        } else {
            ("uncalibrated", None, true)
        };

        // Stash candidate embedding for `confirm_owner(utt_id)` once ASR/command succeeds
        st.pending.push_back((utt_id.clone(), emb, eng.clone()));
        while st.pending.len() > 16 {
            st.pending.pop_front();
        }

        VoiceprintVerdict {
            utt_id,
            zone: zone.into(),
            score,
            pass,
            ms: t0.elapsed().as_millis() as u64,
            engine: eng,
        }
    }

    /// Confirms an utterance as a genuine owner command to self-learn or gently EMA-adapt.
    pub fn confirm_owner(&self, utt_id: &str) {
        if utt_id.trim().is_empty() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        if !st.enabled {
            return;
        }
        let Some(pos) = st.pending.iter().position(|(id, _, _)| id == utt_id) else {
            return;
        };
        let (_, emb, eng) = st.pending.remove(pos).unwrap();
        if st.engine != eng {
            st.engine = eng;
            st.owner_emb = None;
            st.seed_embs.clear();
            st.samples_seen = 0;
        }

        if let Some(ref mut owner) = st.owner_emb {
            if owner.len() == emb.len() {
                if let Some(sim) = cosine_sim(owner, &emb) {
                    if sim >= EMA_MIN_SCORE {
                        for (o, e) in owner.iter_mut().zip(emb.iter()) {
                            *o = 0.90 * (*o) + 0.10 * (*e);
                        }
                        l2_normalize(owner);
                        st.samples_seen += 1;
                        if st.samples_seen % 4 == 0 {
                            Self::save_locked(&self.profile_path, &st);
                        }
                    }
                }
            }
        } else {
            if let Some(first) = st.seed_embs.first() {
                if first.len() != emb.len() {
                    st.seed_embs.clear();
                }
            }
            st.seed_embs.push(emb);
            if st.seed_embs.len() >= 2 {
                let dim = st.seed_embs[0].len();
                let mut avg = vec![0.0f32; dim];
                for s in &st.seed_embs {
                    for (a, x) in avg.iter_mut().zip(s.iter()) {
                        *a += *x;
                    }
                }
                l2_normalize(&mut avg);
                st.samples_seen = st.seed_embs.len();
                st.owner_emb = Some(avg);
                st.seed_embs.clear();
                Self::save_locked(&self.profile_path, &st);
            }
        }
    }

    pub fn warmup(&self) {
        if self.disable_onnx_for_test {
            return;
        }
        let mut st = self.state.lock().unwrap();
        if st.worker.is_none() && !st.worker_init_failed {
            if let Some((py_cands, script, model)) = locate_voiceprint_paths() {
                for py in py_cands {
                    if let Ok(w) = spawn_onnx_worker(&py, &script, &model) {
                        st.worker = Some(w);
                        break;
                    }
                }
                if st.worker.is_none() {
                    st.worker_init_failed = true;
                }
            } else {
                st.worker_init_failed = true;
            }
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.state.lock().unwrap().enabled
    }

    pub fn set_enabled(&self, enabled: bool) {
        let mut st = self.state.lock().unwrap();
        st.enabled = enabled;
        Self::save_locked(&self.profile_path, &st);
    }

    pub fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        st.owner_emb = None;
        st.seed_embs.clear();
        st.pending.clear();
        st.samples_seen = 0;
        let _ = fs::remove_file(&self.profile_path);
    }

    pub fn status_json(&self) -> String {
        let st = self.state.lock().unwrap();
        let locked = st.owner_emb.is_some();
        let label = if !st.enabled {
            crate::i18n::tr("Off", "꺼짐").into()
        } else if locked {
            if crate::i18n::is_korean() {
                format!("자동 학습 완료 ({}회)", st.samples_seen)
            } else {
                format!("Enrolled ({} samples)", st.samples_seen)
            }
        } else if crate::i18n::is_korean() {
            format!("자동 학습 중 ({}/2)", st.seed_embs.len())
        } else {
            format!("Learning ({}/2)", st.seed_embs.len())
        };
        format!(
            "{{\"ok\":true,\"enabled\":{},\"locked\":{locked},\"samples_seen\":{},\"seeds\":{},\"engine\":\"{}\",\"label\":\"{}\"}}",
            st.enabled,
            st.samples_seen,
            st.seed_embs.len(),
            json_escape(&st.engine),
            json_escape(&label),
        )
    }

    #[cfg(test)]
    fn evaluate_and_confirm_vec(&self, emb: Vec<f32>, confirm: bool) -> (String, Option<f32>, bool) {
        let utt_id = format!("t-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let mut st = self.state.lock().unwrap();
        st.engine = "test-vec".into();
        let (zone, score, pass) = if let Some(ref owner) = st.owner_emb {
            let sim = cosine_sim(owner, &emb).unwrap_or(1.0);
            if sim >= self.owner_threshold {
                ("owner", Some(sim), true)
            } else if sim >= self.stranger_threshold {
                ("uncertain", Some(sim), true)
            } else {
                ("stranger", Some(sim), false)
            }
        } else {
            ("uncalibrated", None, true)
        };
        st.pending.push_back((utt_id.clone(), emb, "test-vec".into()));
        drop(st);
        if confirm && pass {
            self.confirm_owner(&utt_id);
        }
        (zone.into(), score, pass)
    }
}

impl Drop for AdaptiveVoiceprintLock {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            if let Some(mut w) = st.worker.take() {
                let _ = w.stdin.write_all(b"{\"op\":\"quit\"}\n");
                let _ = w.stdin.flush();
                let _ = w.child.kill();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_profile(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("cm-vp-test-{}-{}.json", std::process::id(), name))
    }

    #[test]
    fn three_zone_gate_learns_from_two_confirmed_commands_and_blocks_stranger() {
        let path = temp_profile("gate");
        let _ = fs::remove_file(&path);
        let vp = AdaptiveVoiceprintLock::new(path.clone(), true);

        let owner_a = vec![1.0, 0.0, 0.0, 0.0];
        let owner_b = vec![0.98, 0.2, 0.0, 0.0];
        let uncertain = vec![0.38, 0.92, 0.0, 0.0]; // cos ~0.38
        let stranger = vec![0.0, 0.0, 1.0, 0.0];   // cos ~0.0

        assert_eq!(vp.evaluate_and_confirm_vec(owner_a.clone(), true).0, "uncalibrated");
        assert_eq!(vp.evaluate_and_confirm_vec(owner_b, true).0, "uncalibrated");
        let (z_own, sc_own, p_own) = vp.evaluate_and_confirm_vec(owner_a, true);
        assert_eq!(z_own, "owner");
        assert!(p_own && sc_own.unwrap() > 0.9);

        let (z_unc, _sc_unc, p_unc) = vp.evaluate_and_confirm_vec(uncertain, false);
        assert_eq!(z_unc, "uncertain");
        assert!(p_unc);

        let (z_str, sc_str, p_str) = vp.evaluate_and_confirm_vec(stranger, false);
        assert_eq!(z_str, "stranger");
        assert!(!p_str && sc_str.unwrap() < 0.30);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn tightened_threshold_blocks_similar_stranger_below_0_40() {
        let path = temp_profile("tight-stranger");
        let _ = fs::remove_file(&path);
        let vp = AdaptiveVoiceprintLock::new(path.clone(), true);

        let owner = vec![1.0, 0.0, 0.0, 0.0];
        assert_eq!(vp.evaluate_and_confirm_vec(owner.clone(), true).0, "uncalibrated");
        assert_eq!(vp.evaluate_and_confirm_vec(owner, true).0, "uncalibrated");

        // Similar-tone bystander (~0.35 cosine) must be blocked as stranger under 0.40 threshold
        let bystander = vec![0.35, 0.9367, 0.0, 0.0];
        let (z, sc, pass) = vp.evaluate_and_confirm_vec(bystander, false);
        assert_eq!(z, "stranger");
        assert!(!pass);
        assert!(sc.unwrap() > 0.30 && sc.unwrap() < STRANGER_THRESHOLD);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn short_emergency_utterance_bypasses_voiceprint() {
        let path = temp_profile("short");
        let _ = fs::remove_file(&path);
        let vp = AdaptiveVoiceprintLock::new(path.clone(), true);
        let tiny = vec![0u8; 4000]; // 0.125s
        let v = vp.evaluate_pcm16(&tiny);
        assert_eq!(v.zone, "short_bypass");
        assert!(v.pass);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn reset_clears_owner_embedding() {
        let path = temp_profile("reset");
        let _ = fs::remove_file(&path);
        let vp = AdaptiveVoiceprintLock::new(path.clone(), true);
        vp.evaluate_and_confirm_vec(vec![1.0, 0.0, 0.0], true);
        vp.evaluate_and_confirm_vec(vec![1.0, 0.0, 0.0], true);
        assert!(vp.status_json().contains("\"locked\":true"));
        vp.reset();
        assert!(vp.status_json().contains("\"locked\":false"));
        let _ = fs::remove_file(&path);
    }
}
