//! Bounded timed keyboard/mouse gestures, smooth drag, and relative mouse motion.
//!
//! Absorbed from QwenDive's `gestures.py` safety contract, implemented in pure Rust
//! with zero extra crate dependencies and strict RAII `Drop` release semantics:
//! - Every batch pre-validates total duration (`<= 16_000 ms`) BEFORE sending any input.
//! - Every hold/drag/relative move checks:
//!   1. `abort` flag (`STOP` kill-switch)
//!   2. top-left corner failsafe (`x <= 4 && y <= 4`)
//!   3. foreground window focus-loss (`foreground_id() != initial_fg`)
//!   4. shared 6-second continuous hold deadline (`MAX_HOLD_MS`)
//!   5. shared 16-second batch deadline (`MAX_BATCH_MS`)
//! - On completion, error, focus loss, timeout, or drop, ONLY keys/buttons pressed by
//!   THIS batch are released in LIFO order (zero phantom `MOUSEEVENTF_RIGHTUP`).

use crate::agent_ipc::key_name_to_events;
use crate::mobile_ai::ParsedAiAction;
use crate::protocol::KEY_FLAG_EXTENDED;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_GESTURE_MS: u32 = 5_000;
pub const MAX_HOLD_MS: u64 = 6_000;
pub const MAX_BATCH_MS: u64 = 16_000;
pub const MAX_DELTA: i32 = 5_000;
pub const MOVE_DEFAULT_MS: u32 = 100;
pub const DRAG_DEFAULT_MS: u32 = 350;
pub const STEP_MS: u64 = 10;
pub const POLL_MS: u64 = 15;
pub const MIN_WAIT_MS: u32 = 40;
pub const MAX_WAIT_MS: u32 = 1_200;
pub const DEFAULT_WAIT_MS: u32 = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseBtn {
    Left,
    Right,
}

impl MouseBtn {
    pub fn from_name(name: &str) -> Self {
        if name.trim().eq_ignore_ascii_case("right") {
            Self::Right
        } else {
            Self::Left
        }
    }
}

pub trait GestureDriver {
    fn key_event(&mut self, vk: u16, extended: bool, key_up: bool);
    fn mouse_button(&mut self, btn: MouseBtn, up: bool);
    fn mouse_move_abs(&mut self, nx: f64, ny: f64);
    fn mouse_move_rel(&mut self, dx: i32, dy: i32);
    fn foreground_id(&self) -> usize;
    fn cursor_in_failsafe_corner(&self) -> bool;
}

pub fn is_gesture_action(act: &str) -> bool {
    matches!(
        act,
        "key_down"
            | "key_up"
            | "key_hold"
            | "mouse_down"
            | "mouse_up"
            | "mouse_hold"
            | "mouse_move_relative"
            | "drag"
            | "release_all"
    )
}

pub fn clamped_gesture_ms(act: &str, requested: u32) -> u32 {
    let raw = match act {
        "wait" => {
            if requested == 0 {
                DEFAULT_WAIT_MS
            } else {
                requested
            }
        }
        "drag" => {
            if requested == 0 {
                DRAG_DEFAULT_MS
            } else {
                requested
            }
        }
        "mouse_move_relative" => {
            if requested == 0 {
                MOVE_DEFAULT_MS
            } else {
                requested
            }
        }
        "key_hold" | "mouse_hold" => requested.max(1),
        _ => 0,
    };
    match act {
        "wait" => raw.clamp(MIN_WAIT_MS, MAX_WAIT_MS),
        "key_hold" | "mouse_hold" | "drag" | "mouse_move_relative" => {
            raw.clamp(1, MAX_GESTURE_MS)
        }
        _ => 0,
    }
}

pub fn estimate_batch_ms(actions: &[ParsedAiAction]) -> u64 {
    actions
        .iter()
        .map(|a| clamped_gesture_ms(&a.action, a.duration_ms) as u64)
        .sum()
}

fn resolve_single_vk(key_name: &str) -> Result<(u16, bool), String> {
    let evs = key_name_to_events(key_name).ok_or_else(|| {
        if crate::i18n::is_korean() {
            format!("지원하지 않는 키 이름입니다: '{key_name}'")
        } else {
            format!("Unsupported key name: '{key_name}'")
        }
    })?;
    let first_down = evs.iter().find(|e| e.is_down()).ok_or_else(|| {
        if crate::i18n::is_korean() {
            format!("키 이벤트를 해석할 수 없습니다: '{key_name}'")
        } else {
            format!("Failed to parse key event: '{key_name}'")
        }
    })?;
    Ok((first_down.vk, (first_down.flags & KEY_FLAG_EXTENDED) != 0))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HeldToken {
    Key { vk: u16, extended: bool },
    Mouse(MouseBtn),
}

pub struct GestureRunner<'a, D: GestureDriver> {
    driver: &'a mut D,
    abort: &'a AtomicBool,
    initial_fg: usize,
    batch_deadline: Instant,
    hold_deadline: Option<Instant>,
    held: Vec<HeldToken>,
    step_ms: u64,
    poll_ms: u64,
}

impl<'a, D: GestureDriver> GestureRunner<'a, D> {
    pub fn new(driver: &'a mut D, abort: &'a AtomicBool, batch_budget_ms: u64) -> Self {
        let budget = batch_budget_ms.min(MAX_BATCH_MS);
        let initial_fg = driver.foreground_id();
        Self {
            driver,
            abort,
            initial_fg,
            batch_deadline: Instant::now() + Duration::from_millis(budget),
            hold_deadline: None,
            held: Vec::new(),
            step_ms: STEP_MS,
            poll_ms: POLL_MS,
        }
    }

    #[cfg(test)]
    fn with_fast_timing(mut self) -> Self {
        self.step_ms = 0;
        self.poll_ms = 0;
        self
    }

    fn has_held(&self) -> bool {
        !self.held.is_empty()
    }

    fn check_batch(&self) -> Result<(), String> {
        if self.abort.load(Ordering::Acquire) {
            return Err(crate::i18n::tr("Stopped by user.", "사용자가 즉시 정지했습니다.").into());
        }
        if self.driver.cursor_in_failsafe_corner() {
            return Err(crate::i18n::tr(
                "Input aborted by top-left emergency corner failsafe.",
                "좌상단 비상 정지 코너 감지로 입력을 중단했습니다.",
            )
            .into());
        }
        if Instant::now() >= self.batch_deadline {
            return Err(if crate::i18n::is_korean() {
                format!("입력 배치 시간({MAX_BATCH_MS}ms) 초과")
            } else {
                format!("Input batch timeout ({MAX_BATCH_MS}ms) exceeded")
            });
        }
        Ok(())
    }

    fn check_focus_and_hold(&mut self) -> Result<(), String> {
        self.check_batch()?;
        let cur_fg = self.driver.foreground_id();
        if self.initial_fg != 0 && cur_fg != self.initial_fg {
            return Err(crate::i18n::tr(
                "Active window focus changed; released held/dragged inputs immediately.",
                "활성 창 포커스가 변경되어 홀드/드래그 입력을 즉시 해제했습니다.",
            )
            .into());
        }
        if let Some(dl) = self.hold_deadline {
            if Instant::now() >= dl {
                return Err(if crate::i18n::is_korean() {
                    format!("연속 홀드 제한({MAX_HOLD_MS}ms) 초과로 입력을 해제했습니다.")
                } else {
                    format!("Continuous hold limit ({MAX_HOLD_MS}ms) exceeded; released inputs.")
                });
            }
        }
        Ok(())
    }

    fn pause_ms(&mut self, ms: u64, watch_focus: bool) -> Result<(), String> {
        if ms == 0 {
            return if watch_focus {
                self.check_focus_and_hold()
            } else {
                self.check_batch()
            };
        }
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            if watch_focus {
                self.check_focus_and_hold()?;
            } else {
                self.check_batch()?;
            }
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            let rem = (end - now).min(Duration::from_millis(self.poll_ms.max(1)));
            thread::sleep(rem);
        }
    }

    fn press_token(&mut self, tok: HeldToken) -> Result<(), String> {
        if self.held.contains(&tok) {
            return Ok(());
        }
        self.check_focus_and_hold()?;
        match tok {
            HeldToken::Key { vk, extended } => self.driver.key_event(vk, extended, false),
            HeldToken::Mouse(btn) => self.driver.mouse_button(btn, false),
        }
        self.held.push(tok);
        if self.hold_deadline.is_none() {
            self.hold_deadline = Some(Instant::now() + Duration::from_millis(MAX_HOLD_MS));
        }
        Ok(())
    }

    fn release_token(&mut self, tok: &HeldToken) {
        if let Some(pos) = self.held.iter().rposition(|t| t == tok) {
            let removed = self.held.remove(pos);
            match removed {
                HeldToken::Key { vk, extended } => self.driver.key_event(vk, extended, true),
                HeldToken::Mouse(btn) => self.driver.mouse_button(btn, true),
            }
        }
        if self.held.is_empty() {
            self.hold_deadline = None;
        }
    }

    pub fn release_all(&mut self) {
        while let Some(tok) = self.held.pop() {
            match tok {
                HeldToken::Key { vk, extended } => self.driver.key_event(vk, extended, true),
                HeldToken::Mouse(btn) => self.driver.mouse_button(btn, true),
            }
        }
        self.hold_deadline = None;
    }

    pub fn run_one(&mut self, act: &ParsedAiAction) -> Result<String, String> {
        match act.action.as_str() {
            "release_all" => {
                self.release_all();
                Ok(crate::i18n::tr("Released all held inputs", "보유 중인 입력 전체 해제 완료").into())
            }
            "wait" => {
                let ms = clamped_gesture_ms("wait", act.duration_ms);
                self.pause_ms(ms as u64, self.has_held())?;
                Ok(format!("{} ({ms}ms)", crate::i18n::tr("Wait", "대기")))
            }
            "key_down" => {
                let (vk, ext) = resolve_single_vk(&act.key)?;
                self.press_token(HeldToken::Key { vk, extended: ext })?;
                Ok(format!("{}: {}", crate::i18n::tr("Key down", "키 누름 유지"), act.key))
            }
            "key_up" => {
                let (vk, ext) = resolve_single_vk(&act.key)?;
                self.release_token(&HeldToken::Key { vk, extended: ext });
                Ok(format!("{}: {}", crate::i18n::tr("Key up", "키 해제"), act.key))
            }
            "key_hold" => {
                let (vk, ext) = resolve_single_vk(&act.key)?;
                let ms = clamped_gesture_ms("key_hold", act.duration_ms);
                let tok = HeldToken::Key { vk, extended: ext };
                self.press_token(tok.clone())?;
                let res = self.pause_ms(ms as u64, true);
                self.release_token(&tok);
                res?;
                Ok(format!("{}: {} ({ms}ms)", crate::i18n::tr("Key hold", "키 홀드 완료"), act.key))
            }
            "mouse_down" => {
                let btn = MouseBtn::from_name(&act.button);
                self.press_token(HeldToken::Mouse(btn))?;
                Ok(format!("{}: {:?}", crate::i18n::tr("Mouse down", "마우스 누름 유지"), btn))
            }
            "mouse_up" => {
                let btn = MouseBtn::from_name(&act.button);
                self.release_token(&HeldToken::Mouse(btn));
                Ok(format!("{}: {:?}", crate::i18n::tr("Mouse up", "마우스 해제"), btn))
            }
            "mouse_hold" => {
                let btn = MouseBtn::from_name(&act.button);
                let ms = clamped_gesture_ms("mouse_hold", act.duration_ms);
                let tok = HeldToken::Mouse(btn);
                self.press_token(tok.clone())?;
                let res = self.pause_ms(ms as u64, true);
                self.release_token(&tok);
                res?;
                Ok(format!("{}: {:?} ({ms}ms)", crate::i18n::tr("Mouse hold", "마우스 홀드 완료"), btn))
            }
            "mouse_move_relative" => {
                let dx = act.dx.clamp(-MAX_DELTA, MAX_DELTA);
                let dy = act.dy.clamp(-MAX_DELTA, MAX_DELTA);
                let ms = clamped_gesture_ms("mouse_move_relative", act.duration_ms);
                let steps = if self.step_ms == 0 {
                    (ms / 10).clamp(1, 20) as i32
                } else {
                    ((ms as u64) / self.step_ms).clamp(1, 500) as i32
                };
                let step_sleep = if self.step_ms == 0 {
                    0
                } else {
                    (ms as u64) / (steps as u64)
                };
                let mut sent_x = 0i32;
                let mut sent_y = 0i32;
                for i in 1..=steps {
                    self.check_focus_and_hold()?;
                    let target_x = ((dx as i64 * i as i64) / steps as i64) as i32;
                    let target_y = ((dy as i64 * i as i64) / steps as i64) as i32;
                    let mx = target_x - sent_x;
                    let my = target_y - sent_y;
                    if mx != 0 || my != 0 {
                        self.driver.mouse_move_rel(mx, my);
                        sent_x += mx;
                        sent_y += my;
                    }
                    if i < steps && step_sleep > 0 {
                        self.pause_ms(step_sleep, true)?;
                    }
                }
                Ok(format!("{}: ({dx}, {dy}) {ms}ms", crate::i18n::tr("Relative move", "상대 이동 완료")))
            }
            "drag" => {
                let x1 = act.x.clamp(0.0, 1.0);
                let y1 = act.y.clamp(0.0, 1.0);
                let x2 = act.x2.clamp(0.0, 1.0);
                let y2 = act.y2.clamp(0.0, 1.0);
                let ms = clamped_gesture_ms("drag", act.duration_ms);
                let steps = if self.step_ms == 0 {
                    10u32
                } else {
                    ((ms as u64) / self.step_ms).clamp(2, 240) as u32
                };
                let step_sleep = if self.step_ms == 0 {
                    0
                } else {
                    (ms as u64) / (steps as u64)
                };
                self.check_focus_and_hold()?;
                self.driver.mouse_move_abs(x1, y1);
                let tok = HeldToken::Mouse(MouseBtn::Left);
                self.press_token(tok.clone())?;
                let mut res = Ok(());
                for i in 1..=steps {
                    if let Err(e) = self.check_focus_and_hold() {
                        res = Err(e);
                        break;
                    }
                    let t = (i as f64) / (steps as f64);
                    let nx = x1 + (x2 - x1) * t;
                    let ny = y1 + (y2 - y1) * t;
                    self.driver.mouse_move_abs(nx, ny);
                    if i < steps && step_sleep > 0 {
                        if let Err(e) = self.pause_ms(step_sleep, true) {
                            res = Err(e);
                            break;
                        }
                    }
                }
                self.release_token(&tok);
                res?;
                Ok(format!(
                    "{}: ({x1:.2},{y1:.2}) → ({x2:.2},{y2:.2}) {ms}ms",
                    crate::i18n::tr("Drag", "드래그 완료")
                ))
            }
            other => Err(if crate::i18n::is_korean() {
                format!("제스처 러너 미지원 액션: '{other}'")
            } else {
                format!("Unsupported gesture action: '{other}'")
            }),
        }
    }

    pub fn run_batch(&mut self, actions: &[ParsedAiAction]) -> Result<Vec<String>, String> {
        let total_ms = estimate_batch_ms(actions);
        if total_ms >= MAX_BATCH_MS {
            return Err(if crate::i18n::is_korean() {
                format!("배치 총 시간({total_ms}ms)이 상한({MAX_BATCH_MS}ms)을 초과해 실행 전 차단했습니다.")
            } else {
                format!("Batch duration ({total_ms}ms) exceeded limit ({MAX_BATCH_MS}ms); blocked before execution.")
            });
        }
        let mut logs = Vec::with_capacity(actions.len());
        for a in actions {
            logs.push(self.run_one(a)?);
        }
        self.release_all();
        Ok(logs)
    }
}

impl<'a, D: GestureDriver> Drop for GestureRunner<'a, D> {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockDriver {
        events: Vec<String>,
        fg: usize,
        corner: bool,
        rel_sum: (i32, i32),
        fg_after_moves: Option<(usize, usize)>,
        moves_seen: usize,
    }

    impl GestureDriver for MockDriver {
        fn key_event(&mut self, vk: u16, _extended: bool, key_up: bool) {
            self.events
                .push(format!("key:{vk}:{}", if key_up { "up" } else { "down" }));
        }
        fn mouse_button(&mut self, btn: MouseBtn, up: bool) {
            self.events.push(format!(
                "btn:{:?}:{}",
                btn,
                if up { "up" } else { "down" }
            ));
        }
        fn mouse_move_abs(&mut self, nx: f64, ny: f64) {
            self.moves_seen += 1;
            self.events.push(format!("abs:{nx:.2},{ny:.2}"));
            if let Some((at, new_fg)) = self.fg_after_moves {
                if self.moves_seen == at {
                    self.fg = new_fg;
                }
            }
        }
        fn mouse_move_rel(&mut self, dx: i32, dy: i32) {
            self.rel_sum.0 += dx;
            self.rel_sum.1 += dy;
            self.moves_seen += 1;
            self.events.push(format!("rel:{dx},{dy}"));
        }
        fn foreground_id(&self) -> usize {
            self.fg
        }
        fn cursor_in_failsafe_corner(&self) -> bool {
            self.corner
        }
    }

    fn base(act: &str) -> ParsedAiAction {
        let mut a = ParsedAiAction::done(String::new());
        a.action = act.into();
        a
    }

    #[test]
    fn key_hold_and_mouse_hold_press_and_release_in_order() {
        let mut drv = MockDriver {
            fg: 42,
            ..Default::default()
        };
        let abort = AtomicBool::new(false);
        let mut k = base("key_hold");
        k.key = "w".into();
        k.duration_ms = 20;
        let mut m = base("mouse_hold");
        m.button = "left".into();
        m.duration_ms = 15;
        let mut runner = GestureRunner::new(&mut drv, &abort, MAX_BATCH_MS).with_fast_timing();
        let res = runner.run_batch(&[k, m]);
        drop(runner);
        assert!(res.is_ok());
        assert_eq!(drv.events.len(), 4);
        assert!(drv.events[0].ends_with(":down"));
        assert!(drv.events[1].ends_with(":up"));
        assert_eq!(drv.events[2], "btn:Left:down");
        assert_eq!(drv.events[3], "btn:Left:up");
    }

    #[test]
    fn mouse_move_relative_sums_to_exact_delta_without_drift() {
        let mut drv = MockDriver {
            fg: 10,
            ..Default::default()
        };
        let abort = AtomicBool::new(false);
        let mut r = base("mouse_move_relative");
        r.dx = 353;
        r.dy = -97;
        r.duration_ms = 130;
        let mut runner = GestureRunner::new(&mut drv, &abort, MAX_BATCH_MS).with_fast_timing();
        runner.run_one(&r).unwrap();
        drop(runner);
        assert_eq!(drv.rel_sum, (353, -97));
    }

    #[test]
    fn drag_interpolates_and_releases_left_button() {
        let mut drv = MockDriver {
            fg: 7,
            ..Default::default()
        };
        let abort = AtomicBool::new(false);
        let mut d = base("drag");
        d.x = 0.2;
        d.y = 0.3;
        d.x2 = 0.8;
        d.y2 = 0.7;
        d.duration_ms = 100;
        let mut runner = GestureRunner::new(&mut drv, &abort, MAX_BATCH_MS).with_fast_timing();
        runner.run_one(&d).unwrap();
        drop(runner);
        assert_eq!(drv.events.first().map(String::as_str), Some("abs:0.20,0.30"));
        assert_eq!(drv.events.get(1).map(String::as_str), Some("btn:Left:down"));
        assert_eq!(drv.events.last().map(String::as_str), Some("btn:Left:up"));
        assert!(drv.events.iter().any(|e| e == "abs:0.80,0.70"));
    }

    #[test]
    fn focus_loss_aborts_and_releases_held_keys_only() {
        let mut drv = MockDriver {
            fg: 100,
            fg_after_moves: Some((3, 999)),
            ..Default::default()
        };
        let abort = AtomicBool::new(false);
        let mut kd = base("key_down");
        kd.key = "w".into();
        let mut d = base("drag");
        d.x = 0.1;
        d.y = 0.1;
        d.x2 = 0.9;
        d.y2 = 0.9;
        d.duration_ms = 200;
        let res = {
            let mut runner = GestureRunner::new(&mut drv, &abort, MAX_BATCH_MS).with_fast_timing();
            runner.run_batch(&[kd, d])
        };
        assert!(res.is_err());
        // Both Left button AND W key released, zero phantom Right up!
        assert!(drv.events.iter().any(|e| e == "btn:Left:up"));
        assert!(drv.events.iter().any(|e| e.starts_with("key:") && e.ends_with(":up")));
        assert!(!drv.events.iter().any(|e| e.contains("Right")));
    }

    #[test]
    fn abort_flag_and_corner_failsafe_release_immediately() {
        let mut drv = MockDriver {
            fg: 5,
            corner: true,
            ..Default::default()
        };
        let abort = AtomicBool::new(false);
        let mut kh = base("key_hold");
        kh.key = "a".into();
        kh.duration_ms = 500;
        let mut runner = GestureRunner::new(&mut drv, &abort, MAX_BATCH_MS).with_fast_timing();
        assert!(runner.run_one(&kh).is_err());
        drop(runner);

        drv.corner = false;
        abort.store(true, Ordering::Release);
        let mut runner2 = GestureRunner::new(&mut drv, &abort, MAX_BATCH_MS).with_fast_timing();
        assert!(runner2.run_one(&kh).is_err());
        drop(runner2);
    }

    #[test]
    fn batch_exceeding_16s_rejected_before_any_input() {
        let mut drv = MockDriver {
            fg: 1,
            ..Default::default()
        };
        let abort = AtomicBool::new(false);
        let mut h = base("key_hold");
        h.key = "w".into();
        h.duration_ms = 5000;
        let mut runner = GestureRunner::new(&mut drv, &abort, MAX_BATCH_MS).with_fast_timing();
        let res = runner.run_batch(&[h.clone(), h.clone(), h.clone(), h]);
        drop(runner);
        assert!(res.is_err());
        assert!(drv.events.is_empty());
    }
}
