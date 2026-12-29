//! Native Windows `Alt+D` Red-Pen Circle-to-Ask + `WDA_EXCLUDEFROMCAPTURE` Stealth Overlay & Callout Cards.
//!
//! Pure Win32 + GDI+ (zero extra Cargo crates).
//! - Overlay/Callout windows set `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//!   and `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` so AI screenshots never see them!
//! - Pressing `Alt+D` (or triggering `POST /api/overlay/draw`) freezes the clean screen, lets you circle
//!   any button with a coral-red pen, composites the ink directly onto BGRA, encodes JPEG, and delivers
//!   `(jpeg_bytes, norm_center_x, norm_center_y)` to `DesktopAppState`.
//! - Non-Windows targets compile cleanly with no-op stubs.

use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct AnnotatedCapture {
    pub jpeg: Vec<u8>,
    pub center_x: f64,
    pub center_y: f64,
}

/// Places a floating Callout card neatly beside `(target_x, target_y)` without ever clipping off-screen.
pub fn compute_callout_rect(
    target_x: i32,
    target_y: i32,
    screen_w: i32,
    screen_h: i32,
    card_w: i32,
    card_h: i32,
) -> (i32, i32) {
    let margin = 16;
    let gap = 28;
    let mut x = target_x + gap;
    if x + card_w > screen_w - margin {
        x = target_x - gap - card_w;
    }
    x = x.clamp(margin, (screen_w - card_w - margin).max(margin));

    let mut y = target_y - card_h / 2;
    y = y.clamp(margin, (screen_h - card_h - margin).max(margin));
    (x, y)
}

/// Draws thick coral-red (`#ff3b30`, BGRA = `[0x30, 0x3b, 0xff, 0xff]`) freehand strokes onto a top-down BGRA buffer.
pub fn composite_red_strokes_bgra(
    bgra: &mut [u8],
    w: u32,
    h: u32,
    strokes: &[Vec<(i32, i32)>],
    radius: i32,
) {
    if w == 0 || h == 0 || radius <= 0 {
        return;
    }
    let wi = w as i32;
    let hi = h as i32;
    let r2 = radius * radius;
    let paint_disc = |buf: &mut [u8], cx: i32, cy: i32| {
        let y0 = (cy - radius).max(0);
        let y1 = (cy + radius).min(hi - 1);
        let x0 = (cx - radius).max(0);
        let x1 = (cx + radius).min(wi - 1);
        for py in y0..=y1 {
            let dy = py - cy;
            for px in x0..=x1 {
                let dx = px - cx;
                if dx * dx + dy * dy <= r2 {
                    let idx = ((py as usize) * (w as usize) + (px as usize)) * 4;
                    if idx + 3 < buf.len() {
                        // Subtle white halo not needed inside core; crisp coral-red stroke
                        buf[idx] = 0x30;
                        buf[idx + 1] = 0x3B;
                        buf[idx + 2] = 0xFF;
                        buf[idx + 3] = 0xFF;
                    }
                }
            }
        }
    };

    for stroke in strokes {
        if stroke.is_empty() {
            continue;
        }
        if stroke.len() == 1 {
            paint_disc(bgra, stroke[0].0, stroke[0].1);
            continue;
        }
        for pair in stroke.windows(2) {
            let (mut x0, mut y0) = pair[0];
            let (x1, y1) = pair[1];
            let dx = (x1 - x0).abs();
            let sx = if x0 < x1 { 1 } else { -1 };
            let dy = -(y1 - y0).abs();
            let sy = if y0 < y1 { 1 } else { -1 };
            let mut err = dx + dy;
            loop {
                paint_disc(bgra, x0, y0);
                if x0 == x1 && y0 == y1 {
                    break;
                }
                let e2 = 2 * err;
                if e2 >= dy {
                    err += dy;
                    x0 += sx;
                }
                if e2 <= dx {
                    err += dx;
                    y0 += sy;
                }
            }
        }
    }
}

pub fn strokes_center_norm(strokes: &[Vec<(i32, i32)>], w: u32, h: u32) -> (f64, f64) {
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    let mut any = false;
    for s in strokes {
        for &(x, y) in s {
            any = true;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if !any || w == 0 || h == 0 {
        return (0.5, 0.5);
    }
    let cx = ((min_x + max_x) as f64 * 0.5) / (w as f64);
    let cy = ((min_y + max_y) as f64 * 0.5) / (h as f64);
    (cx.clamp(0.0, 1.0), cy.clamp(0.0, 1.0))
}

/// Computes the physical top-center Dynamic-Island HUD rectangle inside a monitor work area.
pub fn compute_top_hud_rect(
    wa_left: i32,
    wa_top: i32,
    wa_right: i32,
    wa_bottom: i32,
    dpi: u32,
    text_chars: usize,
) -> (i32, i32, i32, i32) {
    let scale = dpi.max(96) as f64 / 96.0;
    let base_w_dip = (210 + (text_chars as i32) * 9).clamp(240, 460);
    let wa_w = (wa_right - wa_left).max(1);
    let wa_h = (wa_bottom - wa_top).max(1);
    let w = ((base_w_dip as f64 * scale).round() as i32).min((wa_w - 16).max(1));
    let h = ((44.0 * scale).round() as i32).min(wa_h).max(1);
    let x = wa_left + (wa_w - w) / 2;
    let y = wa_top + (10.0 * scale).round() as i32;
    (x, y, w, h)
}

fn hud_state_rgb(state: &str) -> (u8, u8, u8, bool) {
    match state {
        "speech" => (52, 232, 158, true),
        "listening" => (34, 197, 94, true),
        "transcribing" => (56, 189, 248, true),
        "running" => (129, 140, 248, true),
        "steering" => (251, 146, 60, true),
        "speaking" => (245, 158, 11, true),
        "done" => (45, 212, 191, false),
        "error" | "blocked" => (239, 68, 68, true),
        _ => (148, 163, 184, false),
    }
}

fn blend_premul_bgra(buf: &mut [u8], idx: usize, r: u8, g: u8, b: u8, a: f32) {
    let sa = a.clamp(0.0, 1.0);
    if sa <= 0.001 || idx + 3 >= buf.len() {
        return;
    }
    let sr = (r as f32 * sa).min(255.0);
    let sg = (g as f32 * sa).min(255.0);
    let sb = (b as f32 * sa).min(255.0);
    let inv = 1.0 - sa;
    let db = buf[idx] as f32;
    let dg = buf[idx + 1] as f32;
    let dr = buf[idx + 2] as f32;
    let da = buf[idx + 3] as f32 / 255.0;
    buf[idx] = (sb + db * inv).clamp(0.0, 255.0) as u8;
    buf[idx + 1] = (sg + dg * inv).clamp(0.0, 255.0) as u8;
    buf[idx + 2] = (sr + dr * inv).clamp(0.0, 255.0) as u8;
    buf[idx + 3] = ((sa + da * inv) * 255.0).clamp(0.0, 255.0) as u8;
}

/// Critically-damped `bounce = 0` spring progress (`0.0..=1.0`, zero overshoot) per `better-motion`.
pub fn spring_progress_no_bounce(t_ms: f32, duration_ms: f32) -> f32 {
    if duration_ms <= 0.0 || t_ms >= duration_ms {
        return 1.0;
    }
    if t_ms <= 0.0 {
        return 0.0;
    }
    let u = (t_ms / duration_ms).clamp(0.0, 1.0);
    let k = 7.5_f32;
    let denom = 1.0 - (1.0 + k) * (-k).exp();
    let num = 1.0 - (1.0 + k * u) * (-k * u).exp();
    (num / denom).clamp(0.0, 1.0)
}

/// Smoothly interpolates `(x, y, w, h)` from `src` rect to `dst` rect at progress `p` (`0.0..=1.0`).
pub fn compute_morph_frame_rect(
    src: (i32, i32, i32, i32),
    dst: (i32, i32, i32, i32),
    p: f32,
) -> (i32, i32, i32, i32) {
    let t = p.clamp(0.0, 1.0) as f64;
    let lerp = |a: i32, b: i32| -> i32 { (a as f64 + (b - a) as f64 * t).round() as i32 };
    (
        lerp(src.0, dst.0),
        lerp(src.1, dst.1),
        lerp(src.2, dst.2).max(16),
        lerp(src.3, dst.3).max(16),
    )
}

/// Clamps a floating HUD position so it always remains inside the monitor work area with 4px margin.
pub fn clamp_hud_pos_to_work_area(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    wa_left: i32,
    wa_top: i32,
    wa_right: i32,
    wa_bottom: i32,
) -> (i32, i32) {
    let margin = 4;
    let min_x = wa_left + margin;
    let min_y = wa_top + margin;
    let max_x = (wa_right - w - margin).max(min_x);
    let max_y = (wa_bottom - h - margin).max(min_y);
    (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
}

/// Renders an anti-aliased Dynamic-Island status pill + glow dot + 5-bar equalizer
/// into a top-down premultiplied BGRA buffer of size `w * h * 4`.
pub fn render_hud_pill_bgra(
    buf: &mut [u8],
    w: u32,
    h: u32,
    state: &str,
    level: f32,
    scale: f32,
) {
    render_hud_pill_bgra_ex(buf, w, h, state, level, scale, 1.0, 1.0, 1.0);
}

/// Extended renderer supporting morphing corner radius (`0.0..=1.0` -> `14*s`..`h/2`),
/// `press_scale` (`0.96` on mouse-down), and `content_alpha` fade-in.
#[allow(clippy::too_many_arguments)]
pub fn render_hud_pill_bgra_ex(
    buf: &mut [u8],
    w: u32,
    h: u32,
    state: &str,
    level: f32,
    scale: f32,
    corner_radius_ratio: f32,
    press_scale: f32,
    content_alpha: f32,
) {
    let need = (w as usize) * (h as usize) * 4;
    if w == 0 || h == 0 || buf.len() < need {
        return;
    }
    buf[..need].fill(0);

    let s = scale.max(0.75);
    let wf = w as f32;
    let hf = h as f32;
    let ps = press_scale.clamp(0.9, 1.0);
    let pad = (2.0 * s).min(hf * 0.12);
    let base_w = (wf - pad * 2.0).max(2.0);
    let base_h = (hf - pad * 2.0).max(2.0);
    let inner_w = (base_w * ps).max(2.0);
    let inner_h = (base_h * ps).max(2.0);
    let capsule_rad = inner_h * 0.5;
    let card_rad = (14.0 * s).min(capsule_rad);
    let rad_t = corner_radius_ratio.clamp(0.0, 1.0);
    let rad = card_rad + (capsule_rad - card_rad) * rad_t;
    let half_w = inner_w * 0.5;
    let half_h = inner_h * 0.5;
    let cx = wf * 0.5;
    let cy = hf * 0.5;
    let bx = (half_w - rad).max(0.0);
    let by = (half_h - rad).max(0.0);

    let (ar, ag, ab, bright_rim) = hud_state_rgb(state);
    let border_w = 1.5 * s;
    let rim_max_a = if bright_rim {
        if state == "speech" { 0.88 } else { 0.62 }
    } else {
        0.34
    };
    let (rr, rg, rb) = if bright_rim {
        (ar, ag, ab)
    } else {
        (100, 116, 139)
    };
    let ca = content_alpha.clamp(0.0, 1.0);

    // 1. SDF rounded pill body + soft border rim
    for py in 0..h {
        let dy = (py as f32 + 0.5 - cy).abs() - by;
        let qy = dy.max(0.0);
        for px in 0..w {
            let dx = (px as f32 + 0.5 - cx).abs() - bx;
            let qx = dx.max(0.0);
            let outside = (qx * qx + qy * qy).sqrt();
            let inside = dx.max(dy).min(0.0);
            let d = outside + inside - rad; // < 0 inside, > 0 outside
            if d > 1.2 {
                continue;
            }
            let idx = ((py as usize) * (w as usize) + (px as usize)) * 4;
            let fill_cov = (0.5 - d).clamp(0.0, 1.0);
            if fill_cov > 0.0 {
                blend_premul_bgra(buf, idx, 18, 22, 31, fill_cov * 0.92);
            }
            if d > -border_w - 1.0 && d < 1.0 {
                let outer = (0.5 - d).clamp(0.0, 1.0);
                let inner = (0.5 + d + border_w).clamp(0.0, 1.0);
                let rim_cov = (outer * inner).clamp(0.0, 1.0);
                if rim_cov > 0.0 {
                    blend_premul_bgra(buf, idx, rr, rg, rb, rim_cov * rim_max_a);
                }
            }
        }
    }

    if ca <= 0.01 {
        return;
    }

    // 2. Left status dot + soft glow
    let inset_x = (wf - inner_w) * 0.5;
    let dot_cx = inset_x + 18.0 * s * ps;
    let dot_cy = cy;
    let glow_r = if state == "speech" { 11.5 * s * ps } else { 9.5 * s * ps };
    let dot_r = 4.6 * s * ps;
    let gx0 = (dot_cx - glow_r - 1.0).max(0.0) as u32;
    let gx1 = (dot_cx + glow_r + 1.0).min(wf - 1.0) as u32;
    let gy0 = (dot_cy - glow_r - 1.0).max(0.0) as u32;
    let gy1 = (dot_cy + glow_r + 1.0).min(hf - 1.0) as u32;
    let glow_strength = if state == "speech" {
        0.52
    } else if bright_rim {
        0.34
    } else {
        0.16
    } * ca;
    for py in gy0..=gy1 {
        for px in gx0..=gx1 {
            let dx = px as f32 + 0.5 - dot_cx;
            let dy = py as f32 + 0.5 - dot_cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((py as usize) * (w as usize) + (px as usize)) * 4;
            if dist < glow_r {
                let falloff = 1.0 - dist / glow_r;
                blend_premul_bgra(buf, idx, ar, ag, ab, falloff * falloff * glow_strength);
            }
            if dist < dot_r + 1.0 {
                let cov = (dot_r + 0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    blend_premul_bgra(buf, idx, ar, ag, ab, cov * ca);
                }
            }
        }
    }

    // 3. Right 5-bar voice level equalizer
    let bar_w = (2.8 * s * ps).max(2.0);
    let bar_gap = (3.4 * s * ps).max(2.0);
    let total_eq_w = 5.0 * bar_w + 4.0 * bar_gap;
    let eq_start_x = wf - inset_x - 15.0 * s * ps - total_eq_w;
    let weights = [0.48_f32, 0.86, 1.0, 0.74, 0.52];
    let active_audio = state == "listening" || state == "speech";
    let clamped_lv = level.clamp(0.0, 1.0);
    let eff_lv = match state {
        "speech" => clamped_lv.max(0.28),
        "listening" => clamped_lv.max(0.10),
        "speaking" => 0.46,
        _ => 0.0,
    };
    let (br, bg, bb, ba) = if active_audio || state == "speaking" {
        (ar, ag, ab, 0.92_f32 * ca)
    } else {
        (148, 163, 184, 0.45_f32 * ca)
    };
    let max_half_h = (9.5 * s * ps).min(inner_h * 0.32);
    let min_half_h = (2.1 * s * ps).max(1.5);
    let bar_rad = bar_w * 0.5;

    for (i, weight) in weights.iter().enumerate() {
        let bx_center = eq_start_x + i as f32 * (bar_w + bar_gap) + bar_w * 0.5;
        let bh_half = if eff_lv > 0.0 {
            (min_half_h + (max_half_h - min_half_h) * (eff_lv * weight).clamp(0.0, 1.0))
                .min(max_half_h)
        } else {
            min_half_h
        };
        let x0 = (bx_center - bar_w * 0.5 - 1.0).max(0.0) as u32;
        let x1 = (bx_center + bar_w * 0.5 + 1.0).min(wf - 1.0) as u32;
        let y0 = (cy - bh_half - 1.0).max(0.0) as u32;
        let y1 = (cy + bh_half + 1.0).min(hf - 1.0) as u32;
        let cap_y = (bh_half - bar_rad).max(0.0);
        for py in y0..=y1 {
            let dy = ((py as f32 + 0.5 - cy).abs() - cap_y).max(0.0);
            for px in x0..=x1 {
                let dx = (px as f32 + 0.5 - bx_center).abs();
                let dist = (dx * dx + dy * dy).sqrt() - bar_rad;
                if dist < 1.0 {
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    let idx = ((py as usize) * (w as usize) + (px as usize)) * 4;
                    blend_premul_bgra(buf, idx, br, bg, bb, cov * ba);
                }
            }
        }
    }
}

/// Snapshot of editable Computer Mirror Dive settings shown in the native Options window.
#[derive(Debug, Clone)]
pub struct DiveOptionsSnapshot {
    pub llm_url: String,
    pub llm_model: String,
    pub fast_budget: u32,
    pub complex_budget: u32,
    pub always_vision: bool,
    pub set_of_mark: bool,
    pub vision_max_width: u32,
    pub vad_silence_ms: u32,
    pub owner_only: bool,
    pub tts_enabled: bool,
    pub has_launcher: bool,
    pub presets: Vec<crate::desktop_ai::LlmPreset>,
}

/// Returns `true` once pointer movement exceeds a DPI-scaled click-vs-drag deadzone (`7 DIP`).
pub fn is_hud_drag_distance(dx: i32, dy: i32, dpi: u32) -> bool {
    let thresh = ((7.0 * dpi.max(96) as f32 / 96.0).round() as i32).max(7);
    dx * dx + dy * dy >= thresh * thresh
}

/// Computes horizontal scroll offset in pixels for the smooth floating-HUD marquee ticker.
/// Returns `(offset_px, finished)`.
pub fn compute_marquee_offset_px(
    elapsed_ms: f32,
    text_w: i32,
    view_w: i32,
    speed_px_per_sec: f32,
    lead_pause_ms: f32,
    tail_pause_ms: f32,
) -> (i32, bool) {
    if elapsed_ms < 0.0 {
        return (0, false);
    }
    if text_w <= view_w {
        let done = elapsed_ms >= lead_pause_ms + 3600.0 + tail_pause_ms;
        return (0, done);
    }
    let max_scroll = (text_w - view_w + 16).max(0);
    let scroll_ms = (max_scroll as f32 / speed_px_per_sec.max(10.0)) * 1000.0;
    if elapsed_ms <= lead_pause_ms {
        (0, false)
    } else if elapsed_ms < lead_pause_ms + scroll_ms {
        let frac = (elapsed_ms - lead_pause_ms) / scroll_ms;
        (((frac * max_scroll as f32).round() as i32).clamp(0, max_scroll), false)
    } else if elapsed_ms < lead_pause_ms + scroll_ms + tail_pause_ms {
        (max_scroll, false)
    } else {
        (max_scroll, true)
    }
}

/// Events emitted from the native Win32 overlay / tray / command bar / global hotkeys.
#[derive(Debug, Clone)]
pub enum NativeUiEvent {
    Annotated(AnnotatedCapture),
    ToggleMic,
    EmergencyStop,
    HudPrimaryClick,
    MarqueeFinished,
    RequestOpenOptions,
    ApplyOptions(DiveOptionsSnapshot),
    RestoreLauncher,
    ResetHudPosition,
    SubmitCommand(String),
    ToggleHud,
    ToggleTts,
    OpenWebDashboard,
    Quit,
}

/// Computes the physical rectangle for the Spotlight-style 1-line `CMCmdBar` floating directly under `CMTopHud`.
pub fn compute_cmd_bar_rect(
    wa_left: i32,
    wa_top: i32,
    wa_right: i32,
    wa_bottom: i32,
    dpi: u32,
) -> (i32, i32, i32, i32) {
    let scale = dpi.max(96) as f64 / 96.0;
    let wa_w = (wa_right - wa_left).max(1);
    let wa_h = (wa_bottom - wa_top).max(1);
    let w = ((460.0 * scale).round() as i32).min((wa_w - 24).max(1));
    let h = ((44.0 * scale).round() as i32).min(wa_h).max(1);
    let x = wa_left + (wa_w - w) / 2;
    let y = (wa_top + (62.0 * scale).round() as i32).min((wa_bottom - h - 8).max(wa_top));
    (x, y, w, h)
}

#[derive(Clone)]
pub struct OverlayManager {
    #[cfg(windows)]
    tx: Arc<Mutex<Option<windows_impl::OverlayHandle>>>,
    #[cfg(not(windows))]
    _dummy: Arc<Mutex<()>>,
}

impl OverlayManager {
    pub fn start<F>(register_hotkey: bool, on_annotated: F) -> Self
    where
        F: Fn(AnnotatedCapture) + Send + Sync + 'static,
    {
        Self::start_with_events(register_hotkey, move |ev| {
            if let NativeUiEvent::Annotated(cap) = ev {
                on_annotated(cap);
            }
        })
    }

    pub fn start_with_events<F>(register_hotkeys: bool, on_event: F) -> Self
    where
        F: Fn(NativeUiEvent) + Send + Sync + 'static,
    {
        #[cfg(windows)]
        {
            let handle = windows_impl::spawn_overlay_thread(register_hotkeys, Arc::new(on_event));
            Self {
                tx: Arc::new(Mutex::new(Some(handle))),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (register_hotkeys, on_event);
            Self {
                _dummy: Arc::new(Mutex::new(())),
            }
        }
    }

    pub fn show_command_bar(&self, mic_armed: bool, status_hint: &str) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::ShowCmdBar {
                mic_armed,
                status_hint: status_hint.to_owned(),
            });
        }
        #[cfg(not(windows))]
        let _ = (mic_armed, status_hint);
    }

    pub fn hide_command_bar(&self) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::HideCmdBar);
        }
    }

    pub fn set_ui_flags(&self, mic_armed: bool, hud_visible: bool, tts_enabled: bool) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::UiFlags {
                mic_armed,
                hud_visible,
                tts_enabled,
            });
        }
        #[cfg(not(windows))]
        let _ = (mic_armed, hud_visible, tts_enabled);
    }

    pub fn shutdown(&self) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::Shutdown);
        }
    }

    pub fn show_callout(&self, nx: f64, ny: f64, title: &str, text: &str, duration_ms: u32) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::Callout {
                nx: nx.clamp(0.0, 1.0),
                ny: ny.clamp(0.0, 1.0),
                title: title.to_owned(),
                text: text.to_owned(),
                duration_ms: duration_ms.clamp(1200, 30_000),
            });
        }
        #[cfg(not(windows))]
        let _ = (nx, ny, title, text, duration_ms);
    }

    pub fn show_annotate(&self, nx: f64, ny: f64, label: &str, duration_ms: u32) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::Annotate {
                nx: nx.clamp(0.0, 1.0),
                ny: ny.clamp(0.0, 1.0),
                label: label.to_owned(),
                duration_ms: duration_ms.clamp(800, 15_000),
            });
        }
        #[cfg(not(windows))]
        let _ = (nx, ny, label, duration_ms);
    }

    pub fn start_draw_mode(&self) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::StartDraw);
        }
    }

    pub fn clear(&self) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::Clear);
        }
    }

    pub fn update_hud(&self, state: &str, label: &str, detail: &str, level: f32, visible: bool) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::Hud {
                state: state.to_owned(),
                label: label.to_owned(),
                detail: detail.to_owned(),
                level: level.clamp(0.0, 1.0),
                visible,
            });
        }
        #[cfg(not(windows))]
        let _ = (state, label, detail, level, visible);
    }

    pub fn morph_hud_from_rect(
        &self,
        src_x: i32,
        src_y: i32,
        src_w: i32,
        src_h: i32,
        state: &str,
        label: &str,
        detail: &str,
    ) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::MorphHud {
                src: (src_x, src_y, src_w.max(60), src_h.max(36)),
                state: state.to_owned(),
                label: label.to_owned(),
                detail: detail.to_owned(),
            });
        }
        #[cfg(not(windows))]
        let _ = (src_x, src_y, src_w, src_h, state, label, detail);
    }

    pub fn open_options_window(&self, snap: DiveOptionsSnapshot) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::OpenOptions(snap));
        }
        #[cfg(not(windows))]
        let _ = snap;
    }

    pub fn reset_hud_position(&self) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::ResetHudPos);
        }
    }

    pub fn show_hud_marquee(
        &self,
        state: &str,
        label: &str,
        text: &str,
        hold_until_cleared: bool,
    ) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::HudMarquee {
                state: state.to_owned(),
                label: label.to_owned(),
                text: text.to_owned(),
                hold_until_cleared,
            });
        }
        #[cfg(not(windows))]
        let _ = (state, label, text, hold_until_cleared);
    }

    pub fn clear_hud_marquee(&self) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::ClearHudMarquee);
        }
    }

    pub fn bring_hud_to_top(&self) {
        #[cfg(windows)]
        if let Some(ref h) = *self.tx.lock().unwrap() {
            h.send(windows_impl::OverlayCmd::BringHudToTop);
        }
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::{
        blend_premul_bgra, clamp_hud_pos_to_work_area, composite_red_strokes_bgra,
        compute_callout_rect, compute_cmd_bar_rect, compute_marquee_offset_px,
        compute_morph_frame_rect, compute_top_hud_rect, is_hud_drag_distance,
        render_hud_pill_bgra_ex, spring_progress_no_bounce, strokes_center_norm,
        AnnotatedCapture, DiveOptionsSnapshot, NativeUiEvent,
    };
    use crate::desktop_ai::local_win::encode_bgra_to_jpeg;
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen,
        CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, GetDC,
        GetMonitorInfoW, InvalidateRect, LineTo, MonitorFromPoint, MoveToEx, ReleaseDC, RoundRect,
        SelectObject, SetBkColor, SetBkMode, SetTextColor, StretchDIBits, ANTIALIASED_QUALITY,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, DT_CALCRECT, DT_END_ELLIPSIS,
        DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, HDC, MONITORINFO,
        MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, ReleaseCapture, SetCapture, SetFocus, UnregisterHotKey, MOD_ALT,
        MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_ESCAPE, VK_F9, VK_RETURN, VK_SPACE,
    };
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CallWindowProcW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetDlgItem, GetMessageW,
        GetSystemMetrics, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible,
        KillTimer, LoadCursorW, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW,
        SendMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos,
        SetWindowTextW, ShowWindow, SystemParametersInfoW, TrackPopupMenu, TranslateMessage,
        UpdateLayeredWindow, BS_AUTOCHECKBOX, BS_PUSHBUTTON, CBS_DROPDOWNLIST, CB_ADDSTRING,
        CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL,
        ES_NUMBER, GWLP_WNDPROC, HWND_TOPMOST, IDC_ARROW, IDC_CROSS, IDC_HAND, IDI_APPLICATION,
        MF_CHECKED,
        MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNA,
        SW_SHOWNORMAL, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, ULW_ALPHA,
        WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN,
        WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN,
        WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP,
        WM_SETFONT, WM_TIMER, WNDCLASSW, WNDPROC, WS_BORDER, WS_CAPTION, WS_CHILD,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        WS_POPUP, WS_SYSMENU,
        WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
    };

    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    const EM_SETCUEBANNER: u32 = 0x1501;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWCP_ROUND: u32 = 2;
    const MA_NOACTIVATE: LRESULT = 3;
    const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;
    const BM_GETCHECK: u32 = 0x00F0;
    const BM_SETCHECK: u32 = 0x00F1;
    const BST_CHECKED: usize = 1;
    const BST_UNCHECKED: usize = 0;
    const CBN_SELCHANGE: u32 = 1;
    const HOTKEY_ALT_D: i32 = 0x4401;
    const HOTKEY_F9: i32 = 0x4402;
    const HOTKEY_CMDBAR: i32 = 0x4403;
    const HOTKEY_STOP: i32 = 0x4404;
    const WM_APP_CMD: u32 = WM_APP + 77;
    const WM_TRAY: u32 = WM_APP + 78;
    const TRAY_ICON_ID: u32 = 1;
    const TIMER_CLEAR_CALLOUT: usize = 1001;
    const TIMER_HUD_ANIM: usize = 1002;
    const TIMER_HUD_MARQUEE: usize = 1003;
    const AC_SRC_OVER: u8 = 0;
    const AC_SRC_ALPHA: u8 = 1;

    const ID_CMD_EDIT: usize = 200;

    const OPT_PRESET: i32 = 501;
    const OPT_URL: i32 = 502;
    const OPT_MODEL: i32 = 503;
    const OPT_BUDGET: i32 = 504;
    const OPT_RES: i32 = 505;
    const OPT_ALWAYS_VISION: i32 = 506;
    const OPT_SOM: i32 = 507;
    const OPT_OWNER_ONLY: i32 = 508;
    const OPT_TTS: i32 = 509;
    const OPT_VAD_MS: i32 = 510;
    const OPT_BTN_CMD: i32 = 520;
    const OPT_BTN_PEN: i32 = 521;
    const OPT_BTN_LAUNCHER: i32 = 522;
    const OPT_BTN_CENTER: i32 = 523;
    const OPT_BTN_SAVE: i32 = 530;
    const OPT_BTN_CLOSE: i32 = 531;
    const OPT_BTN_QUIT: i32 = 532;

    const BUDGET_CHOICES: &[(u32, u32, &str, &str)] = &[
        (0, 48, "Ultra-fast · Instant (0 / 48 tok)", "초고속 · 즉답 (0 / 48 tok)"),
        (28, 72, "Balanced · Recommended (28 / 72 tok)", "균형 추천 (28 / 72 tok)"),
        (64, 128, "High Precision (64 / 128 tok)", "고정밀 (64 / 128 tok)"),
        (140, 220, "Deep Reasoning (140 / 220 tok)", "심층 (140 / 220 tok)"),
    ];
    const RES_CHOICES: &[(u32, &str, &str)] = &[
        (960, "960px (Fast)", "960px (초고속)"),
        (1280, "1280px (Balanced)", "1280px (균형)"),
        (1440, "1440px (High Detail)", "1440px (고화질)"),
    ];

    const MENU_TOGGLE_MIC: usize = 301;
    const MENU_SHOW_CMD: usize = 302;
    const MENU_DRAW_PEN: usize = 303;
    const MENU_STOP: usize = 304;
    const MENU_OPEN_OPTIONS: usize = 309;
    const MENU_TOGGLE_HUD: usize = 305;
    const MENU_TOGGLE_TTS: usize = 306;
    const MENU_OPEN_WEB: usize = 307;
    const MENU_QUIT: usize = 308;

    #[repr(C)]
    struct BLENDFUNCTION {
        blend_op: u8,
        blend_flags: u8,
        source_constant_alpha: u8,
        alpha_format: u8,
    }

    #[link(name = "user32")]
    extern "system" {
        fn SetWindowDisplayAffinity(hwnd: HWND, dw_affinity: u32) -> i32;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: HWND,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    pub enum OverlayCmd {
        Callout {
            nx: f64,
            ny: f64,
            title: String,
            text: String,
            duration_ms: u32,
        },
        Annotate {
            nx: f64,
            ny: f64,
            label: String,
            duration_ms: u32,
        },
        Hud {
            state: String,
            label: String,
            detail: String,
            level: f32,
            visible: bool,
        },
        HudMarquee {
            state: String,
            label: String,
            text: String,
            hold_until_cleared: bool,
        },
        ClearHudMarquee,
        BringHudToTop,
        MorphHud {
            src: (i32, i32, i32, i32),
            state: String,
            label: String,
            detail: String,
        },
        OpenOptions(DiveOptionsSnapshot),
        ResetHudPos,
        ShowCmdBar {
            mic_armed: bool,
            status_hint: String,
        },
        HideCmdBar,
        UiFlags {
            mic_armed: bool,
            hud_visible: bool,
            tts_enabled: bool,
        },
        StartDraw,
        Clear,
        Shutdown,
    }

    #[derive(Clone)]
    pub struct OverlayHandle {
        ctrl_hwnd: usize,
        queue: Arc<Mutex<Vec<OverlayCmd>>>,
    }

    impl OverlayHandle {
        pub fn send(&self, cmd: OverlayCmd) {
            self.queue.lock().unwrap().push(cmd);
            if self.ctrl_hwnd != 0 {
                unsafe {
                    PostMessageW(self.ctrl_hwnd as HWND, WM_APP_CMD, 0, 0);
                }
            }
        }
    }

    struct DrawState {
        w: i32,
        h: i32,
        clean_bgra: Vec<u8>,
        strokes: Vec<Vec<(i32, i32)>>,
        drawing: bool,
    }

    struct HudAnimState {
        src: (i32, i32, i32, i32),
        dst: (i32, i32, i32, i32),
        start: Instant,
        duration_ms: f32,
        is_morph: bool,
        reduced_motion: bool,
    }

    struct HudMarqueeState {
        state: String,
        label: String,
        text: String,
        start: Instant,
        hold_until_cleared: bool,
        offset_px: i32,
        text_w: i32,
        view_w: i32,
    }

    struct GlobalOverlayState {
        queue: Arc<Mutex<Vec<OverlayCmd>>>,
        on_event: Arc<dyn Fn(NativeUiEvent) + Send + Sync>,
        callout_hwnd: HWND,
        draw_hwnd: HWND,
        hud_hwnd: HWND,
        cmd_hwnd: HWND,
        cmd_edit: HWND,
        opt_hwnd: HWND,
        cmd_bg_brush: *mut c_void,
        cmd_edit_brush: *mut c_void,
        cmd_font: *mut c_void,
        opt_bg_brush: *mut c_void,
        opt_input_brush: *mut c_void,
        opt_font: *mut c_void,
        opt_title_font: *mut c_void,
        mic_armed: bool,
        hud_visible: bool,
        tts_enabled: bool,
        tray_added: bool,
        hotkeys_registered: bool,
        draw_state: Option<DrawState>,
        // Interactive floating pill state
        hud_state: String,
        hud_label: String,
        hud_detail: String,
        hud_level: f32,
        hud_custom_pos: Option<(i32, i32)>,
        hud_last_rect: (i32, i32, i32, i32),
        hud_pressed: bool,
        drag_active: bool,
        drag_moved: bool,
        drag_down_pt: (i32, i32),
        drag_start_win: (i32, i32),
        hud_anim: Option<HudAnimState>,
        hud_marquee: Option<HudMarqueeState>,
        opt_presets: Vec<crate::desktop_ai::LlmPreset>,
        opt_has_launcher: bool,
    }

    static OVERLAY_STATE: OnceLock<Mutex<Option<GlobalOverlayState>>> = OnceLock::new();
    static EDIT_ORIG_WNDPROC: OnceLock<isize> = OnceLock::new();
    // Safety note: `GlobalOverlayState` only holds HWNDs used strictly on the overlay thread.
    unsafe impl Send for GlobalOverlayState {}

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn capture_desktop_bgra() -> Option<(i32, i32, Vec<u8>)> {
        unsafe {
            let w = GetSystemMetrics(SM_CXSCREEN);
            let h = GetSystemMetrics(SM_CYSCREEN);
            if w <= 0 || h <= 0 {
                return None;
            }
            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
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
                return None;
            }
            let old = SelectObject(mem_dc, hbmp);
            let ok = BitBlt(mem_dc, 0, 0, w, h, screen_dc, 0, 0, SRCCOPY);
            let len = (w as usize) * (h as usize) * 4;
            let buf = if ok != 0 {
                std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec()
            } else {
                Vec::new()
            };
            SelectObject(mem_dc, old);
            DeleteObject(hbmp);
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
            if buf.is_empty() {
                None
            } else {
                Some((w, h, buf))
            }
        }
    }

    /// Renders a stealth click-ring + frosted Korean Callout card into a 32-bit premultiplied DIB
    /// and pushes it via `UpdateLayeredWindow` (`WDA_EXCLUDEFROMCAPTURE` hides it from AI vision).
    fn render_callout_layered(
        hwnd: HWND,
        nx: f64,
        ny: f64,
        title: &str,
        text: &str,
        show_card: bool,
        duration_ms: u32,
    ) {
        unsafe {
            let sw = GetSystemMetrics(SM_CXSCREEN).max(640);
            let sh = GetSystemMetrics(SM_CYSCREEN).max(480);
            let tx = (nx.clamp(0.0, 1.0) * sw as f64).round() as i32;
            let ty = (ny.clamp(0.0, 1.0) * sh as f64).round() as i32;

            let card_w = 340i32;
            let line_est = (text.chars().count() as i32 / 22).max(1) + 2;
            let card_h = if show_card {
                (56 + line_est * 20).clamp(88, 300)
            } else {
                0
            };

            let screen_dc = GetDC(null_mut());
            let mem_dc = CreateCompatibleDC(screen_dc);
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = sw;
            bmi.bmiHeader.biHeight = -sh;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut c_void = null_mut();
            let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if hbmp.is_null() || bits.is_null() {
                DeleteDC(mem_dc);
                ReleaseDC(null_mut(), screen_dc);
                return;
            }
            let old = SelectObject(mem_dc, hbmp);
            let buf = std::slice::from_raw_parts_mut(bits.cast::<u8>(), (sw as usize) * (sh as usize) * 4);
            buf.fill(0);

            // 1. Coral-red target ring directly in BGRA (premultiplied alpha=245)
            let ring_r = 26i32;
            for py in (ty - ring_r - 5).max(0)..=(ty + ring_r + 5).min(sh - 1) {
                for px in (tx - ring_r - 5).max(0)..=(tx + ring_r + 5).min(sw - 1) {
                    let dx = px - tx;
                    let dy = py - ty;
                    let d = ((dx * dx + dy * dy) as f32).sqrt();
                    if (d - ring_r as f32).abs() <= 2.6 {
                        let idx = ((py as usize) * (sw as usize) + (px as usize)) * 4;
                        buf[idx] = 0x30;
                        buf[idx + 1] = 0x3B;
                        buf[idx + 2] = 0xF5;
                        buf[idx + 3] = 0xF5;
                    }
                }
            }

            // 2. Frosted dark Callout card + Korean Malgun Gothic text
            if show_card {
                let (cx, cy) = compute_callout_rect(tx, ty, sw, sh, card_w, card_h);
                // Pointer connector line drawn in blue-slate
                let pen = CreatePen(PS_SOLID, 2, 0x00A8_5A2E as COLORREF); // BGR for #2e5aa8
                let old_pen = SelectObject(mem_dc, pen);
                let px_end = if cx > tx { cx } else { cx + card_w };
                let py_end = cy + card_h / 2;
                let px_start = if cx > tx { tx + ring_r } else { tx - ring_r };
                MoveToEx(mem_dc, px_start, ty, null_mut());
                LineTo(mem_dc, px_end, py_end);
                SelectObject(mem_dc, old_pen);
                DeleteObject(pen);

                let bg_brush = CreateSolidBrush(0x0024_1A16 as COLORREF); // BGR dark slate
                let border_pen = CreatePen(PS_SOLID, 2, 0x003B_45BF as COLORREF); // BGR burnt-tangerine
                let old_b = SelectObject(mem_dc, bg_brush);
                let old_p = SelectObject(mem_dc, border_pen);
                RoundRect(mem_dc, cx, cy, cx + card_w, cy + card_h, 14, 14);
                SelectObject(mem_dc, old_p);
                SelectObject(mem_dc, old_b);
                DeleteObject(border_pen);
                DeleteObject(bg_brush);

                // Stamp opaque alpha on card rect pixels (GDI leaves alpha byte = 0!)
                for py in cy.max(0)..(cy + card_h).min(sh) {
                    for px in cx.max(0)..(cx + card_w).min(sw) {
                        let idx = ((py as usize) * (sw as usize) + (px as usize)) * 4;
                        if buf[idx] != 0 || buf[idx + 1] != 0 || buf[idx + 2] != 0 {
                            buf[idx + 3] = 0xEC;
                        }
                    }
                }

                // Draw crisp Korean text via Malgun Gothic
                let font_name = to_wide("Malgun Gothic");
                let hfont_title = CreateFontW(-15, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 0, 0, font_name.as_ptr());
                let hfont_body = CreateFontW(-14, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 0, 0, font_name.as_ptr());
                SetBkMode(mem_dc, TRANSPARENT as i32);

                let mut rc_title = RECT {
                    left: cx + 16,
                    top: cy + 12,
                    right: cx + card_w - 16,
                    bottom: cy + 36,
                };
                SetTextColor(mem_dc, 0x008A_B4FF as COLORREF);
                let old_f = SelectObject(mem_dc, hfont_title);
                let t_w: Vec<u16> = title.encode_utf16().collect();
                DrawTextW(mem_dc, t_w.as_ptr(), t_w.len() as i32, &mut rc_title, DT_LEFT);

                let mut rc_body = RECT {
                    left: cx + 16,
                    top: cy + 38,
                    right: cx + card_w - 16,
                    bottom: cy + card_h - 12,
                };
                SetTextColor(mem_dc, 0x00F5_F5F5 as COLORREF);
                SelectObject(mem_dc, hfont_body);
                let b_w: Vec<u16> = text.encode_utf16().collect();
                DrawTextW(mem_dc, b_w.as_ptr(), b_w.len() as i32, &mut rc_body, DT_LEFT | DT_WORDBREAK);

                SelectObject(mem_dc, old_f);
                DeleteObject(hfont_body);
                DeleteObject(hfont_title);

                // Ensure drawn anti-aliased text pixels inside card keep full alpha
                for py in cy.max(0)..(cy + card_h).min(sh) {
                    for px in cx.max(0)..(cx + card_w).min(sw) {
                        let idx = ((py as usize) * (sw as usize) + (px as usize)) * 4;
                        if buf[idx] != 0 || buf[idx + 1] != 0 || buf[idx + 2] != 0 {
                            buf[idx + 3] = 0xF0;
                        }
                    }
                }
            } else if !title.is_empty() {
                let font_name = to_wide("Malgun Gothic");
                let hfont = CreateFontW(-13, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 0, 0, font_name.as_ptr());
                SetBkMode(mem_dc, TRANSPARENT as i32);
                SetTextColor(mem_dc, 0x00FF_FFFF as COLORREF);
                let lx = (tx + 32).min(sw - 180).max(8);
                let ly = (ty - 12).min(sh - 32).max(8);
                let mut rc = RECT { left: lx, top: ly, right: lx + 170, bottom: ly + 26 };
                let old_f = SelectObject(mem_dc, hfont);
                let lw: Vec<u16> = title.encode_utf16().collect();
                DrawTextW(mem_dc, lw.as_ptr(), lw.len() as i32, &mut rc, DT_LEFT);
                SelectObject(mem_dc, old_f);
                DeleteObject(hfont);
                for py in ly..ly + 26 {
                    for px in lx..(lx + 170).min(sw) {
                        let idx = ((py as usize) * (sw as usize) + (px as usize)) * 4;
                        if buf[idx] != 0 || buf[idx + 1] != 0 || buf[idx + 2] != 0 {
                            buf[idx + 3] = 0xF0;
                        }
                    }
                }
            }

            // Ensure pointer-line pixels outside card also carry visible alpha
            for px_i in 0..(sw as usize * sh as usize) {
                let idx = px_i * 4;
                if buf[idx + 3] == 0 && (buf[idx] != 0 || buf[idx + 1] != 0 || buf[idx + 2] != 0) {
                    buf[idx + 3] = 0xE8;
                }
            }

            let dst_pt = POINT { x: 0, y: 0 };
            let src_pt = POINT { x: 0, y: 0 };
            let sz = SIZE { cx: sw, cy: sh };
            let blend = BLENDFUNCTION {
                blend_op: AC_SRC_OVER,
                blend_flags: 0,
                source_constant_alpha: 255,
                alpha_format: AC_SRC_ALPHA,
            };
            ShowWindow(hwnd, SW_SHOWNA);
            UpdateLayeredWindow(
                hwnd,
                screen_dc,
                &dst_pt,
                &sz,
                mem_dc,
                &src_pt,
                0,
                (&blend as *const BLENDFUNCTION).cast(),
                ULW_ALPHA,
            );
            KillTimer(hwnd, TIMER_CLEAR_CALLOUT);
            SetTimer(hwnd, TIMER_CLEAR_CALLOUT, duration_ms, None);

            SelectObject(mem_dc, old);
            DeleteObject(hbmp);
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
        }
    }

    fn emit_ui_event(ev: NativeUiEvent) {
        let cb = OVERLAY_STATE.get().and_then(|lock| {
            lock.lock().ok().and_then(|g| g.as_ref().map(|st| st.on_event.clone()))
        });
        if let Some(f) = cb {
            f(ev);
        }
    }

    fn show_cmd_bar_on_thread(mic_armed: bool, status_hint: &str) {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let (cmd_hwnd, cmd_edit) = {
            let mut g = lock.lock().unwrap();
            let Some(ref mut st) = *g else { return };
            st.mic_armed = mic_armed;
            (st.cmd_hwnd, st.cmd_edit)
        };
        if cmd_hwnd.is_null() {
            return;
        }
        unsafe {
            let wa = get_primary_work_area_overlay();
            let dpi = GetDpiForSystem().max(96);
            let (wx, wy, w, h) = compute_cmd_bar_rect(wa.left, wa.top, wa.right, wa.bottom, dpi);
            if !cmd_edit.is_null() {
                let cue = if !status_hint.trim().is_empty() {
                    status_hint.trim()
                } else if mic_armed {
                    crate::i18n::tr(
                        "Type a command and press Enter… (Mic ON · Esc to close)",
                        "명령을 입력하고 Enter… (마이크 ON · Esc 닫기)",
                    )
                } else {
                    crate::i18n::tr(
                        "Type a command and press Enter… (F9 Voice · Alt+D Pen · Esc to close)",
                        "명령을 입력하고 Enter… (F9 음성 · Alt+D 펜 · Esc 닫기)",
                    )
                };
                let cue_w = to_wide(cue);
                SendMessageW(cmd_edit, EM_SETCUEBANNER, 1, cue_w.as_ptr() as LPARAM);
            }
            SetWindowPos(cmd_hwnd, null_mut(), wx, wy, w, h, SWP_NOZORDER | SWP_SHOWWINDOW);
            ShowWindow(cmd_hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(cmd_hwnd);
            if !cmd_edit.is_null() {
                SetFocus(cmd_edit);
            }
        }
    }

    fn toggle_cmd_bar_on_thread() {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let (cmd_hwnd, mic_armed) = {
            let g = lock.lock().unwrap();
            let Some(ref st) = *g else { return };
            (st.cmd_hwnd, st.mic_armed)
        };
        if cmd_hwnd.is_null() {
            return;
        }
        unsafe {
            if IsWindowVisible(cmd_hwnd) != 0 {
                ShowWindow(cmd_hwnd, SW_HIDE);
            } else {
                show_cmd_bar_on_thread(mic_armed, "");
            }
        }
    }

    fn submit_cmd_edit_on_thread() {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let (cmd_hwnd, cmd_edit) = {
            let g = lock.lock().unwrap();
            let Some(ref st) = *g else { return };
            (st.cmd_hwnd, st.cmd_edit)
        };
        if cmd_edit.is_null() {
            return;
        }
        let text = unsafe {
            let len = GetWindowTextLengthW(cmd_edit);
            if len <= 0 {
                String::new()
            } else {
                let mut buf = vec![0u16; len as usize + 1];
                let got = GetWindowTextW(cmd_edit, buf.as_mut_ptr(), buf.len() as i32);
                buf.truncate(got.max(0) as usize);
                String::from_utf16_lossy(&buf).trim().to_owned()
            }
        };
        unsafe {
            SetWindowTextW(cmd_edit, to_wide("").as_ptr());
            ShowWindow(cmd_hwnd, SW_HIDE);
        }
        if !text.is_empty() {
            emit_ui_event(NativeUiEvent::SubmitCommand(text));
        }
    }

    fn show_tray_menu_on_thread(owner_hwnd: HWND) {
        let (mic_armed, hud_visible, tts_enabled) = match OVERLAY_STATE.get() {
            Some(lock) => {
                let g = lock.lock().unwrap();
                match *g {
                    Some(ref st) => (st.mic_armed, st.hud_visible, st.tts_enabled),
                    None => (false, true, false),
                }
            }
            None => (false, true, false),
        };
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            let mic_flag = MF_STRING | if mic_armed { MF_CHECKED } else { MF_UNCHECKED };
            let hud_flag = MF_STRING | if hud_visible { MF_CHECKED } else { MF_UNCHECKED };
            let tts_flag = MF_STRING | if tts_enabled { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(menu, mic_flag, MENU_TOGGLE_MIC, to_wide(crate::i18n::tr("Toggle Voice Listening (F9)", "음성 듣기 토글 (F9)")).as_ptr());
            AppendMenuW(menu, MF_STRING, MENU_SHOW_CMD, to_wide(crate::i18n::tr("Open Command Bar (Ctrl+Shift+Space)", "명령창 열기 (Ctrl+Shift+Space)")).as_ptr());
            AppendMenuW(menu, MF_STRING, MENU_DRAW_PEN, to_wide(crate::i18n::tr("Red Pen Annotate (Alt+D)", "빨간 펜 표시 (Alt+D)")).as_ptr());
            AppendMenuW(menu, MF_STRING, MENU_STOP, to_wide(crate::i18n::tr("Emergency Stop (Ctrl+Shift+X)", "즉시 정지 (Ctrl+Shift+X)")).as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, MENU_OPEN_OPTIONS, to_wide(crate::i18n::tr("Settings (Right-click)…", "상세 설정 (우클릭)…")).as_ptr());
            AppendMenuW(menu, hud_flag, MENU_TOGGLE_HUD, to_wide(crate::i18n::tr("Show Top-Center HUD", "상단 중앙 HUD 표시")).as_ptr());
            AppendMenuW(menu, tts_flag, MENU_TOGGLE_TTS, to_wide(crate::i18n::tr("Spoken Voice Reply (Off by default)", "자연음성 보고 (기본 꺼짐)")).as_ptr());
            AppendMenuW(menu, MF_STRING, MENU_OPEN_WEB, to_wide(crate::i18n::tr("Open Web Dashboard", "웹 대시보드 열기")).as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, MENU_QUIT, to_wide(crate::i18n::tr("Quit", "종료")).as_ptr());

            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            SetForegroundWindow(owner_hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
                pt.x,
                pt.y,
                0,
                owner_hwnd,
                null(),
            ) as usize;
            DestroyMenu(menu);

            match cmd {
                MENU_TOGGLE_MIC => emit_ui_event(NativeUiEvent::ToggleMic),
                MENU_SHOW_CMD => toggle_cmd_bar_on_thread(),
                MENU_DRAW_PEN => start_draw_mode_on_thread(),
                MENU_STOP => emit_ui_event(NativeUiEvent::EmergencyStop),
                MENU_OPEN_OPTIONS => emit_ui_event(NativeUiEvent::RequestOpenOptions),
                MENU_TOGGLE_HUD => emit_ui_event(NativeUiEvent::ToggleHud),
                MENU_TOGGLE_TTS => emit_ui_event(NativeUiEvent::ToggleTts),
                MENU_OPEN_WEB => emit_ui_event(NativeUiEvent::OpenWebDashboard),
                MENU_QUIT => emit_ui_event(NativeUiEvent::Quit),
                _ => {}
            }
        }
    }

    unsafe extern "system" fn edit_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_KEYDOWN {
            let vk = wparam as u16;
            if vk == VK_RETURN {
                submit_cmd_edit_on_thread();
                return 0;
            }
            if vk == VK_ESCAPE {
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref st) = *lock.lock().unwrap() {
                        if !st.cmd_hwnd.is_null() {
                            ShowWindow(st.cmd_hwnd, SW_HIDE);
                        }
                    }
                }
                return 0;
            }
        }
        if let Some(&orig) = EDIT_ORIG_WNDPROC.get() {
            let proc: WNDPROC = std::mem::transmute(orig);
            return CallWindowProcW(proc, hwnd, msg, wparam, lparam);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe extern "system" fn cmd_bar_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CLOSE => {
                ShowWindow(hwnd, SW_HIDE);
                0
            }
            WM_ACTIVATE if (wparam & 0xFFFF) == 0 => {
                ShowWindow(hwnd, SW_HIDE);
                0
            }
            WM_KEYDOWN if wparam as u16 == VK_ESCAPE => {
                ShowWindow(hwnd, SW_HIDE);
                0
            }
            WM_CTLCOLORSTATIC => {
                let hdc = wparam as HDC;
                SetBkMode(hdc, TRANSPARENT as i32);
                SetTextColor(hdc, 0x00E1_D5CB as COLORREF);
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref st) = *lock.lock().unwrap() {
                        return st.cmd_bg_brush as LRESULT;
                    }
                }
                0
            }
            WM_CTLCOLOREDIT => {
                let hdc = wparam as HDC;
                SetBkColor(hdc, 0x001F_1612 as COLORREF); // matches #12161F capsule body seamlessly
                SetTextColor(hdc, 0x00FC_FAF8 as COLORREF);
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref st) = *lock.lock().unwrap() {
                        return st.cmd_edit_brush as LRESULT;
                    }
                }
                0
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref st) = *lock.lock().unwrap() {
                        FillRect(hdc, &ps.rcPaint, st.cmd_bg_brush);
                    }
                }
                EndPaint(hwnd, &mut ps);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe extern "system" fn callout_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TIMER if wparam == TIMER_CLEAR_CALLOUT => {
                KillTimer(hwnd, TIMER_CLEAR_CALLOUT);
                ShowWindow(hwnd, SW_HIDE);
                0
            }
            WM_HOTKEY => {
                match wparam as i32 {
                    HOTKEY_ALT_D => start_draw_mode_on_thread(),
                    HOTKEY_F9 => emit_ui_event(NativeUiEvent::ToggleMic),
                    HOTKEY_CMDBAR => toggle_cmd_bar_on_thread(),
                    HOTKEY_STOP => emit_ui_event(NativeUiEvent::EmergencyStop),
                    _ => {}
                }
                0
            }
            WM_TRAY => {
                let ev = (lparam & 0xFFFF) as u32;
                if ev == WM_LBUTTONUP {
                    toggle_cmd_bar_on_thread();
                } else if ev == WM_RBUTTONUP {
                    show_tray_menu_on_thread(hwnd);
                }
                0
            }
            WM_APP_CMD => {
                drain_commands_on_thread();
                0
            }
            WM_DESTROY => {
                let (tray_added, hotkeys_registered, b1, b2, f1, b3, b4, f2, f3) = match OVERLAY_STATE.get() {
                    Some(lock) => {
                        let mut g = lock.lock().unwrap();
                        match g.as_mut() {
                            Some(st) => {
                                let res = (
                                    st.tray_added,
                                    st.hotkeys_registered,
                                    st.cmd_bg_brush,
                                    st.cmd_edit_brush,
                                    st.cmd_font,
                                    st.opt_bg_brush,
                                    st.opt_input_brush,
                                    st.opt_font,
                                    st.opt_title_font,
                                );
                                st.cmd_bg_brush = null_mut();
                                st.cmd_edit_brush = null_mut();
                                st.cmd_font = null_mut();
                                st.opt_bg_brush = null_mut();
                                st.opt_input_brush = null_mut();
                                st.opt_font = null_mut();
                                st.opt_title_font = null_mut();
                                res
                            }
                            None => (false, false, null_mut(), null_mut(), null_mut(), null_mut(), null_mut(), null_mut(), null_mut()),
                        }
                    }
                    None => (false, false, null_mut(), null_mut(), null_mut(), null_mut(), null_mut(), null_mut(), null_mut()),
                };
                for h in [b1, b2, f1, b3, b4, f2, f3] {
                    if !h.is_null() { let _ = DeleteObject(h); }
                }
                if hotkeys_registered {
                    let _ = UnregisterHotKey(hwnd, HOTKEY_ALT_D);
                    let _ = UnregisterHotKey(hwnd, HOTKEY_F9);
                    let _ = UnregisterHotKey(hwnd, HOTKEY_CMDBAR);
                    let _ = UnregisterHotKey(hwnd, HOTKEY_STOP);
                }
                if tray_added {
                    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                    nid.hWnd = hwnd;
                    nid.uID = TRAY_ICON_ID;
                    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                }
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn start_draw_mode_on_thread() {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let Some((w, h, bgra)) = capture_desktop_bgra() else { return };
        let draw_hwnd = {
            let mut g = lock.lock().unwrap();
            let Some(ref mut st) = *g else { return };
            st.draw_state = Some(DrawState {
                w,
                h,
                clean_bgra: bgra,
                strokes: Vec::new(),
                drawing: false,
            });
            st.draw_hwnd
        };
        unsafe {
            ShowWindow(draw_hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(draw_hwnd);
            InvalidateRect(draw_hwnd, null(), 0);
        }
    }

    fn system_animations_enabled() -> bool {
        let mut enabled: i32 = 1;
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&mut enabled as *mut i32).cast(),
                0,
            )
        };
        if ok != 0 { enabled != 0 } else { true }
    }

    fn work_area_for_point(x: i32, y: i32) -> RECT {
        unsafe {
            let mon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !mon.is_null() && GetMonitorInfoW(mon, &mut mi) != 0 {
                return mi.rcWork;
            }
        }
        get_primary_work_area_overlay()
    }

    fn get_ctrl_text(parent: HWND, id: i32) -> String {
        unsafe {
            let h = GetDlgItem(parent, id);
            if h.is_null() {
                return String::new();
            }
            let len = GetWindowTextLengthW(h);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; len as usize + 1];
            let got = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
            buf.truncate(got.max(0) as usize);
            String::from_utf16_lossy(&buf).trim().to_owned()
        }
    }

    fn set_ctrl_text(parent: HWND, id: i32, text: &str) {
        unsafe {
            let h = GetDlgItem(parent, id);
            if !h.is_null() {
                SetWindowTextW(h, to_wide(text).as_ptr());
            }
        }
    }

    fn compute_custom_rect_override(
        custom_pos: Option<(i32, i32)>,
        prev_w: i32,
        label: &str,
        detail: &str,
    ) -> Option<(i32, i32, i32, i32)> {
        custom_pos.map(|(cx, cy)| {
            let wa = work_area_for_point(cx + 80, cy + 20);
            let dpi = unsafe { GetDpiForSystem().max(96) };
            let text_chars = label.trim().chars().count()
                + if detail.trim().is_empty() { 0 } else { detail.trim().chars().count() + 3 };
            let (_, _, w, h) = compute_top_hud_rect(wa.left, wa.top, wa.right, wa.bottom, dpi, text_chars);
            let center_x = cx + prev_w.max(w) / 2;
            let (nx, ny) = clamp_hud_pos_to_work_area(center_x - w / 2, cy, w, h, wa.left, wa.top, wa.right, wa.bottom);
            (nx, ny, w, h)
        })
    }

    fn rerender_current_hud_on_thread() {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let (hwnd, has_marquee, st_s, lbl, det, lv, vis, ps, custom_pos, prev_w) = {
            let g = lock.lock().unwrap();
            let Some(ref st) = *g else { return };
            (
                st.hud_hwnd,
                st.hud_marquee.is_some(),
                st.hud_state.clone(),
                st.hud_label.clone(),
                st.hud_detail.clone(),
                st.hud_level,
                st.hud_visible,
                if st.hud_pressed { 0.96_f32 } else { 1.0_f32 },
                st.hud_custom_pos,
                st.hud_last_rect.2,
            )
        };
        if has_marquee {
            render_marquee_hud_on_thread(hwnd);
            return;
        }
        let rect_override = compute_custom_rect_override(custom_pos, prev_w, &lbl, &det);
        render_top_hud_layered_ex(hwnd, &st_s, &lbl, &det, lv, vis, rect_override, 1.0, ps, 1.0, 255);
    }

    fn start_hud_marquee_on_thread(state: &str, label: &str, raw_text: &str, hold_until_cleared: bool) {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let clean: String = raw_text
            .replace(['\r', '\n', '\t'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if clean.is_empty() {
            return;
        }
        let hud_hwnd = {
            let mut g = lock.lock().unwrap();
            let Some(ref mut st) = *g else { return };
            st.hud_anim = None;
            st.hud_state = state.to_owned();
            st.hud_label = label.to_owned();
            st.hud_detail = clean.clone();
            st.hud_visible = true;
            st.hud_marquee = Some(HudMarqueeState {
                state: state.to_owned(),
                label: label.to_owned(),
                text: clean,
                start: Instant::now(),
                hold_until_cleared,
                offset_px: 0,
                text_w: 0,
                view_w: 1,
            });
            st.hud_hwnd
        };
        if !hud_hwnd.is_null() {
            unsafe {
                KillTimer(hud_hwnd, TIMER_HUD_ANIM);
                SetTimer(hud_hwnd, TIMER_HUD_MARQUEE, 33, None);
            }
            render_marquee_hud_on_thread(hud_hwnd);
        }
    }

    fn clear_hud_marquee_on_thread(hud_hwnd: HWND) {
        if !hud_hwnd.is_null() {
            unsafe {
                KillTimer(hud_hwnd, TIMER_HUD_MARQUEE);
            }
        }
        if let Some(lock) = OVERLAY_STATE.get() {
            if let Some(ref mut st) = *lock.lock().unwrap() {
                st.hud_marquee = None;
            }
        }
    }

    fn render_marquee_hud_on_thread(hwnd: HWND) {
        if hwnd.is_null() {
            return;
        }
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let (st_s, lbl, txt, offset_px, lv, press_scale, custom_pos, prev_w) = {
            let g = lock.lock().unwrap();
            let Some(ref st) = *g else { return };
            let Some(ref mq) = st.hud_marquee else { return };
            (
                mq.state.clone(),
                mq.label.clone(),
                mq.text.clone(),
                mq.offset_px,
                st.hud_level,
                if st.hud_pressed { 0.96_f32 } else { 1.0_f32 },
                st.hud_custom_pos,
                st.hud_last_rect.2,
            )
        };

        unsafe {
            let wa = get_primary_work_area_overlay();
            let dpi = GetDpiForSystem().max(96);
            let scale = dpi as f32 / 96.0;
            let visual_chars = (lbl.trim().chars().count() + txt.chars().count() + 4).min(46);
            let default_rect = compute_top_hud_rect(wa.left, wa.top, wa.right, wa.bottom, dpi, visual_chars);
            let (wx, wy, w, h) = if let Some((cx, cy)) = custom_pos {
                let mw_wa = work_area_for_point(cx + 80, cy + 20);
                let rw = default_rect.2;
                let rh = default_rect.3;
                let center_x = cx + prev_w.max(rw) / 2;
                let (nx, ny) = clamp_hud_pos_to_work_area(center_x - rw / 2, cy, rw, rh, mw_wa.left, mw_wa.top, mw_wa.right, mw_wa.bottom);
                (nx, ny, rw, rh)
            } else {
                default_rect
            };
            if let Some(ref mut st) = *lock.lock().unwrap() {
                st.hud_last_rect = (wx, wy, w, h);
            }

            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            let txt_dc = CreateCompatibleDC(screen_dc);
            let mq_dc = CreateCompatibleDC(screen_dc);

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut c_void = null_mut();
            let mut txt_bits: *mut c_void = null_mut();
            let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            let txt_hbmp = CreateDIBSection(txt_dc, &bmi, DIB_RGB_COLORS, &mut txt_bits, null_mut(), 0);
            if hbmp.is_null() || bits.is_null() || txt_hbmp.is_null() || txt_bits.is_null() {
                if !hbmp.is_null() { DeleteObject(hbmp); }
                if !txt_hbmp.is_null() { DeleteObject(txt_hbmp); }
                DeleteDC(mq_dc);
                DeleteDC(txt_dc);
                DeleteDC(mem_dc);
                ReleaseDC(null_mut(), screen_dc);
                return;
            }
            let old_bmp = SelectObject(mem_dc, hbmp);
            let old_txt = SelectObject(txt_dc, txt_hbmp);
            let len = (w as usize) * (h as usize) * 4;
            let buf = std::slice::from_raw_parts_mut(bits.cast::<u8>(), len);
            let txt_buf = std::slice::from_raw_parts_mut(txt_bits.cast::<u8>(), len);

            render_hud_pill_bgra_ex(buf, w as u32, h as u32, &st_s, lv, scale, 1.0, press_scale, 1.0);

            txt_buf.fill(0);
            let pad = (2.0 * scale).round() as i32;
            let text_left = pad + (34.0 * scale).round() as i32;
            let text_right = (w - pad - (66.0 * scale).round() as i32).max(text_left + 48);
            let font_name = to_wide("Malgun Gothic");
            let lbl_px = -((13.0 * scale).round() as i32).max(12);
            let det_px = -((12.5 * scale).round() as i32).max(11);
            let hfont_lbl = CreateFontW(lbl_px, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, font_name.as_ptr());
            let hfont_det = CreateFontW(det_px, 0, 0, 0, 500, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, font_name.as_ptr());
            SetBkMode(txt_dc, TRANSPARENT as i32);
            SetTextColor(txt_dc, 0x00FF_FFFF as COLORREF);

            let old_f = SelectObject(txt_dc, hfont_lbl);
            let lbl_w: Vec<u16> = lbl.trim().encode_utf16().collect();
            let mut rc_lbl = RECT { left: text_left, top: 0, right: text_right, bottom: h };
            DrawTextW(txt_dc, lbl_w.as_ptr(), lbl_w.len() as i32, &mut rc_lbl, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
            for px_i in 0..(w as usize * h as usize) {
                let idx = px_i * 4;
                let cov = txt_buf[idx + 1];
                if cov > 0 {
                    blend_premul_bgra(buf, idx, 248, 250, 252, cov as f32 / 255.0);
                }
            }
            let mut max_lbl_x = text_left;
            for py in 0..h {
                for px in text_left..text_right {
                    let idx = ((py as usize) * (w as usize) + (px as usize)) * 4;
                    if txt_buf[idx + 1] > 16 && px > max_lbl_x {
                        max_lbl_x = px;
                    }
                }
            }
            let view_left = (max_lbl_x + (12.0 * scale).round() as i32).min(text_right - 16);
            let view_w = (text_right - view_left).max(16);

            // Render full marquee string once into an offscreen wide black DIB and slice with feathered edges
            SetBkMode(mq_dc, TRANSPARENT as i32);
            SetTextColor(mq_dc, 0x00FF_FFFF as COLORREF);
            let old_mf = SelectObject(mq_dc, hfont_det);
            let msg_w16: Vec<u16> = txt.encode_utf16().collect();
            let mut rc_meas = RECT { left: 0, top: 0, right: 0, bottom: h };
            DrawTextW(mq_dc, msg_w16.as_ptr(), msg_w16.len() as i32, &mut rc_meas, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
            let full_w = (rc_meas.right - rc_meas.left).max(1);
            let dib_w = (full_w + 24).clamp(16, 8192);

            let mut mq_bmi = BITMAPINFO::default();
            mq_bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            mq_bmi.bmiHeader.biWidth = dib_w;
            mq_bmi.bmiHeader.biHeight = -h;
            mq_bmi.bmiHeader.biPlanes = 1;
            mq_bmi.bmiHeader.biBitCount = 32;
            mq_bmi.bmiHeader.biCompression = BI_RGB;
            let mut mq_bits: *mut c_void = null_mut();
            let mq_hbmp = CreateDIBSection(mq_dc, &mq_bmi, DIB_RGB_COLORS, &mut mq_bits, null_mut(), 0);
            if !mq_hbmp.is_null() && !mq_bits.is_null() {
                let old_mbmp = SelectObject(mq_dc, mq_hbmp);
                let mq_buf = std::slice::from_raw_parts_mut(mq_bits.cast::<u8>(), (dib_w as usize) * (h as usize) * 4);
                mq_buf.fill(0);
                let mut rc_draw = RECT { left: 0, top: 0, right: dib_w, bottom: h };
                DrawTextW(mq_dc, msg_w16.as_ptr(), msg_w16.len() as i32, &mut rc_draw, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);

                let fade_px = (14.0 * scale).round().max(8.0) as i32;
                let max_off = (full_w - view_w + 16).max(0);
                let off = offset_px.clamp(0, max_off);
                let fade_left = off > 0;
                let fade_right = full_w > view_w && off + view_w < full_w + 4;
                for py in 0..h {
                    for vx in 0..view_w {
                        let sx = off + vx;
                        if sx < 0 || sx >= dib_w {
                            continue;
                        }
                        let s_idx = ((py as usize) * (dib_w as usize) + (sx as usize)) * 4;
                        let cov = mq_buf[s_idx + 1];
                        if cov == 0 {
                            continue;
                        }
                        let mut edge_a = 1.0_f32;
                        if fade_left && vx < fade_px {
                            edge_a = edge_a.min((vx as f32 + 0.5) / fade_px as f32);
                        }
                        if fade_right && view_w - 1 - vx < fade_px {
                            edge_a = edge_a.min(((view_w - 1 - vx) as f32 + 0.5) / fade_px as f32);
                        }
                        let dx = view_left + vx;
                        let d_idx = ((py as usize) * (w as usize) + (dx as usize)) * 4;
                        blend_premul_bgra(buf, d_idx, 226, 232, 240, (cov as f32 / 255.0) * edge_a);
                    }
                }
                SelectObject(mq_dc, old_mbmp);
                DeleteObject(mq_hbmp);
            }

            if let Some(ref mut st) = *lock.lock().unwrap() {
                if let Some(ref mut mq) = st.hud_marquee {
                    mq.text_w = full_w;
                    mq.view_w = view_w;
                }
            }

            SelectObject(mq_dc, old_mf);
            SelectObject(txt_dc, old_f);
            DeleteObject(hfont_det);
            DeleteObject(hfont_lbl);

            let dst_pt = POINT { x: wx, y: wy };
            let src_pt = POINT { x: 0, y: 0 };
            let sz = SIZE { cx: w, cy: h };
            let blend = BLENDFUNCTION {
                blend_op: AC_SRC_OVER,
                blend_flags: 0,
                source_constant_alpha: 255,
                alpha_format: AC_SRC_ALPHA,
            };
            ShowWindow(hwnd, SW_SHOWNA);
            UpdateLayeredWindow(hwnd, screen_dc, &dst_pt, &sz, mem_dc, &src_pt, 0, (&blend as *const BLENDFUNCTION).cast(), ULW_ALPHA);

            SelectObject(txt_dc, old_txt);
            SelectObject(mem_dc, old_bmp);
            DeleteObject(txt_hbmp);
            DeleteObject(hbmp);
            DeleteDC(mq_dc);
            DeleteDC(txt_dc);
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
        }
    }

    fn start_hud_morph_on_thread(src: (i32, i32, i32, i32), state: &str, label: &str, detail: &str) {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let wa = get_primary_work_area_overlay();
        let dpi = unsafe { GetDpiForSystem().max(96) };
        let lbl = label.trim();
        let det = detail.trim();
        let text_chars = lbl.chars().count() + if det.is_empty() { 0 } else { det.chars().count() + 3 };
        let dst = compute_top_hud_rect(wa.left, wa.top, wa.right, wa.bottom, dpi, text_chars);
        let reduced = !system_animations_enabled();
        let hud_hwnd = {
            let mut g = lock.lock().unwrap();
            let Some(ref mut st) = *g else { return };
            st.hud_state = state.to_owned();
            st.hud_label = label.to_owned();
            st.hud_detail = detail.to_owned();
            st.hud_level = 0.0;
            st.hud_visible = true;
            st.hud_custom_pos = None;
            st.hud_pressed = false;
            st.drag_active = false;
            st.drag_moved = false;
            st.hud_anim = Some(HudAnimState {
                src,
                dst,
                start: Instant::now(),
                duration_ms: if reduced { 150.0 } else { 420.0 },
                is_morph: true,
                reduced_motion: reduced,
            });
            st.hud_hwnd
        };
        if !hud_hwnd.is_null() {
            unsafe {
                let first_rect = if reduced { dst } else { src };
                let first_alpha = if reduced { 40 } else { 255 };
                render_top_hud_layered_ex(
                    hud_hwnd,
                    state,
                    label,
                    detail,
                    0.0,
                    true,
                    Some(first_rect),
                    if reduced { 1.0 } else { 0.0 },
                    1.0,
                    if reduced { 1.0 } else { 0.0 },
                    first_alpha,
                );
                SetTimer(hud_hwnd, TIMER_HUD_ANIM, 16, None);
            }
        }
    }

    fn start_hud_reset_glide_on_thread() {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let wa = get_primary_work_area_overlay();
        let dpi = unsafe { GetDpiForSystem().max(96) };
        let reduced = !system_animations_enabled();
        let (hud_hwnd, src, dst, st_s, lbl, det, lv) = {
            let mut g = lock.lock().unwrap();
            let Some(ref mut st) = *g else { return };
            let text_chars = st.hud_label.trim().chars().count()
                + if st.hud_detail.trim().is_empty() { 0 } else { st.hud_detail.trim().chars().count() + 3 };
            let dst = compute_top_hud_rect(wa.left, wa.top, wa.right, wa.bottom, dpi, text_chars);
            let src = st.hud_last_rect;
            st.hud_custom_pos = None;
            st.hud_visible = true;
            if reduced || src.2 <= 0 {
                st.hud_anim = None;
            } else {
                st.hud_anim = Some(HudAnimState {
                    src,
                    dst,
                    start: Instant::now(),
                    duration_ms: 180.0,
                    is_morph: false,
                    reduced_motion: false,
                });
            }
            (st.hud_hwnd, src, dst, st.hud_state.clone(), st.hud_label.clone(), st.hud_detail.clone(), st.hud_level)
        };
        if !hud_hwnd.is_null() {
            if reduced || src.2 <= 0 {
                render_top_hud_layered_ex(hud_hwnd, &st_s, &lbl, &det, lv, true, Some(dst), 1.0, 1.0, 1.0, 255);
            } else {
                unsafe {
                    SetTimer(hud_hwnd, TIMER_HUD_ANIM, 16, None);
                }
            }
        }
    }

    unsafe extern "system" fn hud_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => MA_NOACTIVATE,
            WM_TIMER if wparam == TIMER_HUD_ANIM => {
                let tick = OVERLAY_STATE.get().and_then(|lock| {
                    let mut g = lock.lock().unwrap();
                    let st = g.as_mut()?;
                    let anim = st.hud_anim.as_ref()?;
                    let elapsed_ms = anim.start.elapsed().as_secs_f32() * 1000.0;
                    let done = elapsed_ms >= anim.duration_ms;
                    let out = (
                        anim.src,
                        anim.dst,
                        elapsed_ms,
                        anim.duration_ms,
                        anim.is_morph,
                        anim.reduced_motion,
                        done,
                        st.hud_state.clone(),
                        st.hud_label.clone(),
                        st.hud_detail.clone(),
                        st.hud_level,
                    );
                    if done {
                        st.hud_anim = None;
                    }
                    Some(out)
                });
                if let Some((src, dst, elapsed, dur, is_morph, reduced, done, st_s, lbl, det, lv)) = tick {
                    if done {
                        KillTimer(hwnd, TIMER_HUD_ANIM);
                        render_top_hud_layered_ex(hwnd, &st_s, &lbl, &det, lv, true, Some(dst), 1.0, 1.0, 1.0, 255);
                    } else if reduced {
                        let a = ((elapsed / dur).clamp(0.0, 1.0) * 255.0).round() as u8;
                        render_top_hud_layered_ex(hwnd, &st_s, &lbl, &det, lv, true, Some(dst), 1.0, 1.0, 1.0, a.max(20));
                    } else {
                        let p = spring_progress_no_bounce(elapsed, dur);
                        let rect = compute_morph_frame_rect(src, dst, p);
                        let content_a = if is_morph {
                            ((p - 0.50) / 0.45).clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        let corner_r = if is_morph { p } else { 1.0 };
                        render_top_hud_layered_ex(hwnd, &st_s, &lbl, &det, lv, true, Some(rect), corner_r, 1.0, content_a, 255);
                    }
                } else {
                    KillTimer(hwnd, TIMER_HUD_ANIM);
                }
                0
            }
            WM_TIMER if wparam == TIMER_HUD_MARQUEE => {
                let reduced = !system_animations_enabled();
                let dpi = GetDpiForSystem().max(96);
                let scale = dpi as f32 / 96.0;
                let action = OVERLAY_STATE.get().and_then(|lock| {
                    let mut g = lock.lock().unwrap();
                    let st = g.as_mut()?;
                    let mq = st.hud_marquee.as_mut()?;
                    let elapsed = mq.start.elapsed().as_secs_f32() * 1000.0;
                    let (off, finished) = if reduced {
                        (0, elapsed >= 4500.0)
                    } else {
                        compute_marquee_offset_px(elapsed, mq.text_w, mq.view_w, 72.0 * scale, 700.0, 1400.0)
                    };
                    if finished {
                        if mq.hold_until_cleared {
                            mq.start = Instant::now();
                            mq.offset_px = 0;
                            Some(true)
                        } else {
                            st.hud_marquee = None;
                            Some(false)
                        }
                    } else {
                        mq.offset_px = off;
                        Some(true)
                    }
                });
                match action {
                    Some(true) => render_marquee_hud_on_thread(hwnd),
                    Some(false) => {
                        KillTimer(hwnd, TIMER_HUD_MARQUEE);
                        emit_ui_event(NativeUiEvent::MarqueeFinished);
                    }
                    None => {
                        KillTimer(hwnd, TIMER_HUD_MARQUEE);
                    }
                }
                0
            }
            WM_LBUTTONDOWN => {
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                let _ = GetWindowRect(hwnd, &mut wr);
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref mut st) = *lock.lock().unwrap() {
                        if st.hud_anim.is_some() {
                            st.hud_anim = None;
                            KillTimer(hwnd, TIMER_HUD_ANIM);
                        }
                        st.drag_active = true;
                        st.drag_moved = false;
                        st.hud_pressed = true;
                        st.drag_down_pt = (pt.x, pt.y);
                        st.drag_start_win = (wr.left, wr.top);
                    }
                }
                SetCapture(hwnd);
                rerender_current_hud_on_thread();
                0
            }
            WM_MOUSEMOVE => {
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                let action = OVERLAY_STATE.get().and_then(|lock| {
                    let mut g = lock.lock().unwrap();
                    let st = g.as_mut()?;
                    if !st.drag_active {
                        return None;
                    }
                    let dx = pt.x - st.drag_down_pt.0;
                    let dy = pt.y - st.drag_down_pt.1;
                    let dpi = GetDpiForSystem().max(96);
                    let first_drag = if !st.drag_moved && is_hud_drag_distance(dx, dy, dpi) {
                        st.drag_moved = true;
                        st.hud_pressed = false;
                        true
                    } else {
                        false
                    };
                    if !st.drag_moved {
                        return None;
                    }
                    let wa = work_area_for_point(pt.x, pt.y);
                    let w = st.hud_last_rect.2.max(1);
                    let h = st.hud_last_rect.3.max(1);
                    let (nx, ny) = clamp_hud_pos_to_work_area(
                        st.drag_start_win.0 + dx,
                        st.drag_start_win.1 + dy,
                        w,
                        h,
                        wa.left,
                        wa.top,
                        wa.right,
                        wa.bottom,
                    );
                    st.hud_custom_pos = Some((nx, ny));
                    st.hud_last_rect.0 = nx;
                    st.hud_last_rect.1 = ny;
                    Some((nx, ny, first_drag))
                });
                if let Some((nx, ny, first_drag)) = action {
                    if first_drag {
                        rerender_current_hud_on_thread();
                    }
                    SetWindowPos(hwnd, null_mut(), nx, ny, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                }
                0
            }
            WM_LBUTTONUP => {
                // Capture and clear drag state BEFORE ReleaseCapture(), because ReleaseCapture()
                // synchronously dispatches WM_CAPTURECHANGED which resets drag_active!
                let outcome = OVERLAY_STATE.get().and_then(|lock| {
                    let mut g = lock.lock().unwrap();
                    let st = g.as_mut()?;
                    if !st.drag_active {
                        return None;
                    }
                    let moved = st.drag_moved;
                    let pos = st.hud_custom_pos;
                    let lw = st.hud_last_rect.2;
                    st.drag_active = false;
                    st.drag_moved = false;
                    st.hud_pressed = false;
                    Some((moved, pos, lw))
                });
                let _ = ReleaseCapture();
                rerender_current_hud_on_thread();
                if let Some((moved, pos_opt, lw)) = outcome {
                    if !moved {
                        emit_ui_event(NativeUiEvent::HudPrimaryClick);
                    } else if let Some((px, py)) = pos_opt {
                        let wa = get_primary_work_area_overlay();
                        let dpi = GetDpiForSystem().max(96);
                        let (def_x, def_y, _, _) = compute_top_hud_rect(wa.left, wa.top, wa.right, wa.bottom, dpi, 18);
                        let cur_cx = px + lw / 2;
                        let def_cx = wa.left + (wa.right - wa.left) / 2;
                        let _ = def_x;
                        if (cur_cx - def_cx).abs() <= 22 && (py - def_y).abs() <= 18 {
                            start_hud_reset_glide_on_thread();
                        }
                    }
                }
                0
            }
            WM_RBUTTONDOWN => 0,
            WM_CAPTURECHANGED => {
                let had = OVERLAY_STATE.get().and_then(|lock| {
                    let mut g = lock.lock().unwrap();
                    let st = g.as_mut()?;
                    if st.drag_active || st.hud_pressed {
                        st.drag_active = false;
                        st.drag_moved = false;
                        st.hud_pressed = false;
                        Some(())
                    } else {
                        None
                    }
                });
                if had.is_some() {
                    rerender_current_hud_on_thread();
                }
                0
            }
            WM_RBUTTONUP => {
                emit_ui_event(NativeUiEvent::RequestOpenOptions);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn show_options_window_on_thread(snap: DiveOptionsSnapshot) {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let (opt_hwnd, hud_rect) = {
            let mut g = lock.lock().unwrap();
            let Some(ref mut st) = *g else { return };
            st.opt_presets = snap.presets.clone();
            st.opt_has_launcher = snap.has_launcher;
            (st.opt_hwnd, st.hud_last_rect)
        };
        if opt_hwnd.is_null() {
            return;
        }
        unsafe {
            let h_preset = GetDlgItem(opt_hwnd, OPT_PRESET);
            if !h_preset.is_null() {
                SendMessageW(h_preset, CB_RESETCONTENT, 0, 0);
                let mut matched_idx: isize = -1;
                for (idx, p) in snap.presets.iter().enumerate() {
                    SendMessageW(h_preset, CB_ADDSTRING, 0, to_wide(&p.name).as_ptr() as LPARAM);
                    if p.url.eq_ignore_ascii_case(&snap.llm_url) && p.model.eq_ignore_ascii_case(&snap.llm_model) {
                        matched_idx = idx as isize;
                    }
                }
                SendMessageW(
                    h_preset,
                    CB_ADDSTRING,
                    0,
                    to_wide(crate::i18n::tr("Custom", "직접 입력 (Custom)")).as_ptr() as LPARAM,
                );
                let sel = if matched_idx >= 0 { matched_idx } else { snap.presets.len() as isize };
                SendMessageW(h_preset, CB_SETCURSEL, sel as WPARAM, 0);
            }
            set_ctrl_text(opt_hwnd, OPT_URL, &snap.llm_url);
            set_ctrl_text(opt_hwnd, OPT_MODEL, &snap.llm_model);

            let h_bud = GetDlgItem(opt_hwnd, OPT_BUDGET);
            if !h_bud.is_null() {
                let idx = BUDGET_CHOICES
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, &(fb, _, _, _))| (fb as i32 - snap.fast_budget as i32).abs())
                    .map(|(i, _)| i)
                    .unwrap_or(1);
                SendMessageW(h_bud, CB_SETCURSEL, idx, 0);
            }
            let h_res = GetDlgItem(opt_hwnd, OPT_RES);
            if !h_res.is_null() {
                let idx = RES_CHOICES
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, &(rw, _, _))| (rw as i32 - snap.vision_max_width as i32).abs())
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                SendMessageW(h_res, CB_SETCURSEL, idx, 0);
            }
            for (cid, val) in [
                (OPT_ALWAYS_VISION, snap.always_vision),
                (OPT_SOM, snap.set_of_mark),
                (OPT_OWNER_ONLY, snap.owner_only),
                (OPT_TTS, snap.tts_enabled),
            ] {
                let h = GetDlgItem(opt_hwnd, cid);
                if !h.is_null() {
                    SendMessageW(h, BM_SETCHECK, if val { BST_CHECKED } else { BST_UNCHECKED }, 0);
                }
            }
            set_ctrl_text(opt_hwnd, OPT_VAD_MS, &snap.vad_silence_ms.to_string());

            let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            let _ = GetWindowRect(opt_hwnd, &mut wr);
            let ow = (wr.right - wr.left).max(400);
            let oh = (wr.bottom - wr.top).max(360);
            let wa = work_area_for_point(hud_rect.0 + hud_rect.2 / 2, hud_rect.1 + hud_rect.3 / 2);
            let desired_x = hud_rect.0 + (hud_rect.2 - ow) / 2;
            let desired_y = hud_rect.1 + hud_rect.3 + 10;
            let (ox, oy) = clamp_hud_pos_to_work_area(desired_x, desired_y, ow, oh, wa.left, wa.top, wa.right, wa.bottom);
            SetWindowPos(opt_hwnd, null_mut(), ox, oy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_SHOWWINDOW);
            ShowWindow(opt_hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(opt_hwnd);
        }
    }

    unsafe extern "system" fn options_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CLOSE => {
                ShowWindow(hwnd, SW_HIDE);
                0
            }
            WM_KEYDOWN if wparam as u16 == VK_ESCAPE => {
                ShowWindow(hwnd, SW_HIDE);
                0
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let hdc = wparam as HDC;
                SetBkMode(hdc, TRANSPARENT as i32);
                SetTextColor(hdc, 0x00F2_ECF0 as COLORREF);
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref st) = *lock.lock().unwrap() {
                        return st.opt_bg_brush as LRESULT;
                    }
                }
                0
            }
            WM_CTLCOLOREDIT => {
                let hdc = wparam as HDC;
                SetBkColor(hdc, 0x002B_211B as COLORREF);
                SetTextColor(hdc, 0x00FC_FAF8 as COLORREF);
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref st) = *lock.lock().unwrap() {
                        return st.opt_input_brush as LRESULT;
                    }
                }
                0
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref st) = *lock.lock().unwrap() {
                        FillRect(hdc, &ps.rcPaint, st.opt_bg_brush);
                    }
                }
                EndPaint(hwnd, &ps);
                0
            }
            WM_COMMAND => {
                let id = (wparam & 0xFFFF) as i32;
                let code = ((wparam >> 16) & 0xFFFF) as u32;
                if id == OPT_PRESET && code == CBN_SELCHANGE {
                    let h = GetDlgItem(hwnd, OPT_PRESET);
                    let sel = SendMessageW(h, CB_GETCURSEL, 0, 0) as usize;
                    let picked = OVERLAY_STATE.get().and_then(|lock| {
                        let g = lock.lock().unwrap();
                        g.as_ref()?.opt_presets.get(sel).cloned()
                    });
                    if let Some(p) = picked {
                        set_ctrl_text(hwnd, OPT_URL, &p.url);
                        set_ctrl_text(hwnd, OPT_MODEL, &p.model);
                    }
                    return 0;
                }
                match id {
                    OPT_BTN_CMD => {
                        ShowWindow(hwnd, SW_HIDE);
                        toggle_cmd_bar_on_thread();
                    }
                    OPT_BTN_PEN => {
                        ShowWindow(hwnd, SW_HIDE);
                        start_draw_mode_on_thread();
                    }
                    OPT_BTN_LAUNCHER => {
                        ShowWindow(hwnd, SW_HIDE);
                        emit_ui_event(NativeUiEvent::RestoreLauncher);
                    }
                    OPT_BTN_CENTER => {
                        start_hud_reset_glide_on_thread();
                        emit_ui_event(NativeUiEvent::ResetHudPosition);
                    }
                    OPT_BTN_CLOSE => {
                        ShowWindow(hwnd, SW_HIDE);
                    }
                    OPT_BTN_QUIT => {
                        ShowWindow(hwnd, SW_HIDE);
                        emit_ui_event(NativeUiEvent::Quit);
                    }
                    OPT_BTN_SAVE => {
                        let url = get_ctrl_text(hwnd, OPT_URL);
                        let model = get_ctrl_text(hwnd, OPT_MODEL);
                        let bud_idx = SendMessageW(GetDlgItem(hwnd, OPT_BUDGET), CB_GETCURSEL, 0, 0).max(0) as usize;
                        let (fast_budget, complex_budget, _, _) = BUDGET_CHOICES
                            .get(bud_idx)
                            .copied()
                            .unwrap_or(BUDGET_CHOICES[1]);
                        let res_idx = SendMessageW(GetDlgItem(hwnd, OPT_RES), CB_GETCURSEL, 0, 0).max(0) as usize;
                        let (vision_max_width, _, _) = RES_CHOICES
                            .get(res_idx)
                            .copied()
                            .unwrap_or(RES_CHOICES[0]);
                        let is_chk = |cid: i32| -> bool {
                            SendMessageW(GetDlgItem(hwnd, cid), BM_GETCHECK, 0, 0) as usize == BST_CHECKED
                        };
                        let vad_silence_ms = get_ctrl_text(hwnd, OPT_VAD_MS)
                            .parse::<u32>()
                            .unwrap_or(450)
                            .clamp(220, 2000);
                        let (presets, has_launcher) = OVERLAY_STATE
                            .get()
                            .and_then(|lock| {
                                let g = lock.lock().unwrap();
                                g.as_ref().map(|st| (st.opt_presets.clone(), st.opt_has_launcher))
                            })
                            .unwrap_or_default();
                        let snap = DiveOptionsSnapshot {
                            llm_url: url,
                            llm_model: model,
                            fast_budget,
                            complex_budget,
                            always_vision: is_chk(OPT_ALWAYS_VISION),
                            set_of_mark: is_chk(OPT_SOM),
                            vision_max_width,
                            vad_silence_ms,
                            owner_only: is_chk(OPT_OWNER_ONLY),
                            tts_enabled: is_chk(OPT_TTS),
                            has_launcher,
                            presets,
                        };
                        ShowWindow(hwnd, SW_HIDE);
                        emit_ui_event(NativeUiEvent::ApplyOptions(snap));
                    }
                    _ => {}
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn get_primary_work_area_overlay() -> RECT {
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

    /// Renders the interactive top-center Dynamic-Island HUD via `UpdateLayeredWindow`
    /// with premultiplied SDF shapes, optional morphing corner radius/press scale, and halo-free Korean text.
    fn render_top_hud_layered(
        hwnd: HWND,
        state: &str,
        label: &str,
        detail: &str,
        level: f32,
        visible: bool,
    ) {
        let (press_scale, custom_pos) = OVERLAY_STATE
            .get()
            .and_then(|lock| {
                let mut g = lock.lock().unwrap();
                let st = g.as_mut()?;
                st.hud_state = state.to_owned();
                st.hud_label = label.to_owned();
                st.hud_detail = detail.to_owned();
                st.hud_level = level;
                st.hud_visible = visible;
                if st.hud_anim.is_some() {
                    return None; // Do not fight an active morph/settle animation frame.
                }
                let ps = if st.hud_pressed { 0.96_f32 } else { 1.0_f32 };
                Some((ps, st.hud_custom_pos))
            })
            .unwrap_or((1.0, None));
        let skip_active_anim = OVERLAY_STATE
            .get()
            .and_then(|lock| lock.lock().ok().and_then(|g| g.as_ref().map(|s| s.hud_anim.is_some())))
            .unwrap_or(false);
        if skip_active_anim && visible {
            return;
        }
        let rect_override = custom_pos.map(|(cx, cy)| {
            let wa = work_area_for_point(cx + 80, cy + 20);
            let dpi = unsafe { GetDpiForSystem().max(96) };
            let text_chars = label.trim().chars().count()
                + if detail.trim().is_empty() { 0 } else { detail.trim().chars().count() + 3 };
            let (_, _, w, h) = compute_top_hud_rect(wa.left, wa.top, wa.right, wa.bottom, dpi, text_chars);
            let prev_w = OVERLAY_STATE
                .get()
                .and_then(|lock| lock.lock().ok().and_then(|g| g.as_ref().map(|s| s.hud_last_rect.2)))
                .unwrap_or(w);
            let center_x = cx + prev_w / 2;
            let (nx, ny) = clamp_hud_pos_to_work_area(center_x - w / 2, cy, w, h, wa.left, wa.top, wa.right, wa.bottom);
            (nx, ny, w, h)
        });
        render_top_hud_layered_ex(hwnd, state, label, detail, level, visible, rect_override, 1.0, press_scale, 1.0, 255);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_top_hud_layered_ex(
        hwnd: HWND,
        state: &str,
        label: &str,
        detail: &str,
        level: f32,
        visible: bool,
        rect_override: Option<(i32, i32, i32, i32)>,
        corner_radius_ratio: f32,
        press_scale: f32,
        content_alpha: f32,
        source_alpha: u8,
    ) {
        if hwnd.is_null() {
            return;
        }
        unsafe {
            if !visible {
                ShowWindow(hwnd, SW_HIDE);
                return;
            }
            let wa = get_primary_work_area_overlay();
            let dpi = GetDpiForSystem().max(96);
            let scale = dpi as f32 / 96.0;
            let lbl = label.trim();
            let det = detail.trim();
            let text_chars = lbl.chars().count() + if det.is_empty() { 0 } else { det.chars().count() + 3 };
            let (wx, wy, w, h) = rect_override
                .unwrap_or_else(|| compute_top_hud_rect(wa.left, wa.top, wa.right, wa.bottom, dpi, text_chars));
            if let Some(lock) = OVERLAY_STATE.get() {
                if let Some(ref mut st) = *lock.lock().unwrap() {
                    st.hud_last_rect = (wx, wy, w, h);
                }
            }

            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            let txt_dc = CreateCompatibleDC(screen_dc);

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut c_void = null_mut();
            let mut txt_bits: *mut c_void = null_mut();
            let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            let txt_hbmp = CreateDIBSection(txt_dc, &bmi, DIB_RGB_COLORS, &mut txt_bits, null_mut(), 0);
            if hbmp.is_null() || bits.is_null() || txt_hbmp.is_null() || txt_bits.is_null() {
                if !hbmp.is_null() { DeleteObject(hbmp); }
                if !txt_hbmp.is_null() { DeleteObject(txt_hbmp); }
                DeleteDC(txt_dc);
                DeleteDC(mem_dc);
                ReleaseDC(null_mut(), screen_dc);
                return;
            }

            let old_bmp = SelectObject(mem_dc, hbmp);
            let old_txt = SelectObject(txt_dc, txt_hbmp);
            let len = (w as usize) * (h as usize) * 4;
            let buf = std::slice::from_raw_parts_mut(bits.cast::<u8>(), len);
            let txt_buf = std::slice::from_raw_parts_mut(txt_bits.cast::<u8>(), len);

            render_hud_pill_bgra_ex(buf, w as u32, h as u32, state, level, scale, corner_radius_ratio, press_scale, content_alpha);

            if content_alpha > 0.05 && w > 120 && h >= 28 {
                txt_buf.fill(0);
                let pad = (2.0 * scale).round() as i32;
                let text_left = pad + (34.0 * scale).round() as i32;
                let text_right = (w - pad - (66.0 * scale).round() as i32).max(text_left + 40);
                let font_name = to_wide("Malgun Gothic");
                let lbl_px = -((13.5 * scale).round() as i32).max(12);
                let det_px = -((12.0 * scale).round() as i32).max(11);
                let hfont_lbl = CreateFontW(
                    lbl_px, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, font_name.as_ptr(),
                );
                let hfont_det = CreateFontW(
                    det_px, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, font_name.as_ptr(),
                );
                SetBkMode(txt_dc, TRANSPARENT as i32);
                SetTextColor(txt_dc, 0x00FF_FFFF as COLORREF);

                let composite_text = |target: &mut [u8], mask: &[u8], tr: u8, tg: u8, tb: u8| {
                    for px_i in 0..(w as usize * h as usize) {
                        let idx = px_i * 4;
                        let cov = mask[idx + 1];
                        if cov > 0 {
                            blend_premul_bgra(target, idx, tr, tg, tb, (cov as f32 / 255.0) * content_alpha);
                        }
                    }
                };

                let old_f = SelectObject(txt_dc, hfont_lbl);
                let lbl_w: Vec<u16> = lbl.encode_utf16().collect();
                let mut rc_calc = RECT { left: text_left, top: 0, right: text_right, bottom: h };
                DrawTextW(
                    txt_dc,
                    lbl_w.as_ptr(),
                    lbl_w.len() as i32,
                    &mut rc_calc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                composite_text(buf, txt_buf, 248, 250, 252);

                if !det.is_empty() {
                    let mut max_lbl_x = text_left;
                    for py in 0..h {
                        for px in text_left..text_right {
                            let idx = ((py as usize) * (w as usize) + (px as usize)) * 4;
                            if txt_buf[idx + 1] > 16 && px > max_lbl_x {
                                max_lbl_x = px;
                            }
                        }
                    }
                    let det_left = max_lbl_x + (10.0 * scale).round() as i32;
                    if det_left + 24 < text_right {
                        txt_buf.fill(0);
                        SelectObject(txt_dc, hfont_det);
                        let det_str = format!("· {det}");
                        let det_w: Vec<u16> = det_str.encode_utf16().collect();
                        let mut rc_det = RECT { left: det_left, top: 0, right: text_right, bottom: h };
                        DrawTextW(
                            txt_dc,
                            det_w.as_ptr(),
                            det_w.len() as i32,
                            &mut rc_det,
                            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                        );
                        composite_text(buf, txt_buf, 203, 213, 225);
                    }
                }

                SelectObject(txt_dc, old_f);
                DeleteObject(hfont_det);
                DeleteObject(hfont_lbl);
            }

            let dst_pt = POINT { x: wx, y: wy };
            let src_pt = POINT { x: 0, y: 0 };
            let sz = SIZE { cx: w, cy: h };
            let blend = BLENDFUNCTION {
                blend_op: AC_SRC_OVER,
                blend_flags: 0,
                source_constant_alpha: source_alpha,
                alpha_format: AC_SRC_ALPHA,
            };
            ShowWindow(hwnd, SW_SHOWNA);
            UpdateLayeredWindow(
                hwnd,
                screen_dc,
                &dst_pt,
                &sz,
                mem_dc,
                &src_pt,
                0,
                (&blend as *const BLENDFUNCTION).cast(),
                ULW_ALPHA,
            );

            SelectObject(txt_dc, old_txt);
            SelectObject(mem_dc, old_bmp);
            DeleteObject(txt_hbmp);
            DeleteObject(hbmp);
            DeleteDC(txt_dc);
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
        }
    }

    fn drain_commands_on_thread() {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let (cmds, callout_hwnd, hud_hwnd) = {
            let g = lock.lock().unwrap();
            let Some(ref st) = *g else { return };
            let mut q = st.queue.lock().unwrap();
            let out: Vec<OverlayCmd> = q.drain(..).collect();
            (out, st.callout_hwnd, st.hud_hwnd)
        };
        for cmd in cmds {
            match cmd {
                OverlayCmd::Callout { nx, ny, title, text, duration_ms } => {
                    render_callout_layered(callout_hwnd, nx, ny, &title, &text, true, duration_ms);
                }
                OverlayCmd::Annotate { nx, ny, label, duration_ms } => {
                    render_callout_layered(callout_hwnd, nx, ny, &label, "", false, duration_ms);
                }
                OverlayCmd::Hud { state, label, detail, level, visible } => {
                    let handle_ambient = {
                        let mut g = lock.lock().unwrap();
                        if let Some(ref mut st) = *g {
                            if st.hud_marquee.is_some() && state == "listening" && visible {
                                st.hud_level = level;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if handle_ambient {
                        render_marquee_hud_on_thread(hud_hwnd);
                    } else {
                        clear_hud_marquee_on_thread(hud_hwnd);
                        render_top_hud_layered(hud_hwnd, &state, &label, &detail, level, visible);
                    }
                }
                OverlayCmd::HudMarquee { state, label, text, hold_until_cleared } => {
                    start_hud_marquee_on_thread(&state, &label, &text, hold_until_cleared);
                }
                OverlayCmd::ClearHudMarquee => {
                    clear_hud_marquee_on_thread(hud_hwnd);
                }
                OverlayCmd::BringHudToTop => unsafe {
                    let is_vis = OVERLAY_STATE
                        .get()
                        .and_then(|l| l.lock().ok().and_then(|g| g.as_ref().map(|s| s.hud_visible)))
                        .unwrap_or(false);
                    if is_vis && !hud_hwnd.is_null() {
                        SetWindowPos(
                            hud_hwnd,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                },
                OverlayCmd::MorphHud { src, state, label, detail } => {
                    start_hud_morph_on_thread(src, &state, &label, &detail);
                }
                OverlayCmd::OpenOptions(snap) => {
                    show_options_window_on_thread(snap);
                }
                OverlayCmd::ResetHudPos => {
                    start_hud_reset_glide_on_thread();
                }
                OverlayCmd::ShowCmdBar { mic_armed, status_hint } => {
                    show_cmd_bar_on_thread(mic_armed, &status_hint);
                }
                OverlayCmd::HideCmdBar => unsafe {
                    if let Some(ref st) = *lock.lock().unwrap() {
                        if !st.cmd_hwnd.is_null() {
                            ShowWindow(st.cmd_hwnd, SW_HIDE);
                        }
                    }
                },
                OverlayCmd::UiFlags { mic_armed, hud_visible, tts_enabled } => {
                    let mut g = lock.lock().unwrap();
                    if let Some(ref mut st) = *g {
                        st.mic_armed = mic_armed;
                        st.hud_visible = hud_visible;
                        st.tts_enabled = tts_enabled;
                    }
                }
                OverlayCmd::StartDraw => start_draw_mode_on_thread(),
                OverlayCmd::Clear => unsafe {
                    KillTimer(callout_hwnd, TIMER_CLEAR_CALLOUT);
                    ShowWindow(callout_hwnd, SW_HIDE);
                    if let Some(ref mut st) = *lock.lock().unwrap() {
                        ShowWindow(st.draw_hwnd, SW_HIDE);
                        st.draw_state = None;
                    }
                },
                OverlayCmd::Shutdown => unsafe {
                    DestroyWindow(callout_hwnd);
                },
            }
        }
    }

    unsafe extern "system" fn draw_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_KEYDOWN if wparam as u16 == VK_ESCAPE => {
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref mut st) = *lock.lock().unwrap() {
                        st.draw_state = None;
                    }
                }
                ShowWindow(hwnd, SW_HIDE);
                0
            }
            WM_RBUTTONDOWN => {
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref mut st) = *lock.lock().unwrap() {
                        st.draw_state = None;
                    }
                }
                ShowWindow(hwnd, SW_HIDE);
                0
            }
            WM_TIMER if wparam == TIMER_HUD_MARQUEE => {
                let reduced = !system_animations_enabled();
                let dpi = GetDpiForSystem().max(96);
                let scale = dpi as f32 / 96.0;
                let action = OVERLAY_STATE.get().and_then(|lock| {
                    let mut g = lock.lock().unwrap();
                    let st = g.as_mut()?;
                    let mq = st.hud_marquee.as_mut()?;
                    let elapsed = mq.start.elapsed().as_secs_f32() * 1000.0;
                    let (off, finished) = if reduced {
                        (0, elapsed >= 4500.0)
                    } else {
                        compute_marquee_offset_px(elapsed, mq.text_w, mq.view_w, 72.0 * scale, 700.0, 1400.0)
                    };
                    if finished {
                        if mq.hold_until_cleared {
                            mq.start = Instant::now();
                            mq.offset_px = 0;
                            Some(true)
                        } else {
                            st.hud_marquee = None;
                            Some(false)
                        }
                    } else {
                        mq.offset_px = off;
                        Some(true)
                    }
                });
                match action {
                    Some(true) => render_marquee_hud_on_thread(hwnd),
                    Some(false) => {
                        KillTimer(hwnd, TIMER_HUD_MARQUEE);
                        emit_ui_event(NativeUiEvent::MarqueeFinished);
                    }
                    None => {
                        KillTimer(hwnd, TIMER_HUD_MARQUEE);
                    }
                }
                0
            }
            WM_LBUTTONDOWN => {
                let x = (lparam & 0xFFFF) as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref mut st) = *lock.lock().unwrap() {
                        if let Some(ref mut ds) = st.draw_state {
                            ds.drawing = true;
                            ds.strokes.push(vec![(x, y)]);
                        }
                    }
                }
                InvalidateRect(hwnd, null(), 0);
                0
            }
            WM_MOUSEMOVE => {
                let x = (lparam & 0xFFFF) as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                let mut changed = false;
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref mut st) = *lock.lock().unwrap() {
                        if let Some(ref mut ds) = st.draw_state {
                            if ds.drawing {
                                if let Some(last) = ds.strokes.last_mut() {
                                    last.push((x, y));
                                    changed = true;
                                }
                            }
                        }
                    }
                }
                if changed {
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_LBUTTONUP => {
                ShowWindow(hwnd, SW_HIDE);
                let result = if let Some(lock) = OVERLAY_STATE.get() {
                    let mut g = lock.lock().unwrap();
                    if let Some(ref mut st) = *g {
                        let cb = st.on_event.clone();
                        st.draw_state.take().map(|mut ds| {
                            composite_red_strokes_bgra(
                                &mut ds.clean_bgra,
                                ds.w as u32,
                                ds.h as u32,
                                &ds.strokes,
                                5,
                            );
                            let (cx, cy) = strokes_center_norm(&ds.strokes, ds.w as u32, ds.h as u32);
                            let stride = (ds.w as u32) * 4;
                            let jpg = encode_bgra_to_jpeg(
                                &ds.clean_bgra,
                                ds.w as u32,
                                ds.h as u32,
                                stride,
                                1280,
                                78,
                            );
                            (cb, jpg, cx, cy)
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((cb, Ok(jpeg), cx, cy)) = result {
                    cb(NativeUiEvent::Annotated(AnnotatedCapture { jpeg, center_x: cx, center_y: cy }));
                }
                0
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                if let Some(lock) = OVERLAY_STATE.get() {
                    if let Some(ref st) = *lock.lock().unwrap() {
                        if let Some(ref ds) = st.draw_state {
                            let mut frame = ds.clean_bgra.clone();
                            composite_red_strokes_bgra(&mut frame, ds.w as u32, ds.h as u32, &ds.strokes, 4);
                            let mut bmi = BITMAPINFO::default();
                            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                            bmi.bmiHeader.biWidth = ds.w;
                            bmi.bmiHeader.biHeight = -ds.h;
                            bmi.bmiHeader.biPlanes = 1;
                            bmi.bmiHeader.biBitCount = 32;
                            bmi.bmiHeader.biCompression = BI_RGB;
                            StretchDIBits(
                                hdc, 0, 0, ds.w, ds.h, 0, 0, ds.w, ds.h,
                                frame.as_ptr().cast(), &bmi, DIB_RGB_COLORS, SRCCOPY,
                            );

                            // Top-center subtle Korean hint banner
                            let bw = 540;
                            let bx = (ds.w - bw) / 2;
                            let br = CreateSolidBrush(0x0024_1A16 as COLORREF);
                            let pen = CreatePen(PS_SOLID, 2, 0x003B_45BF as COLORREF);
                            let ob = SelectObject(hdc, br);
                            let op = SelectObject(hdc, pen);
                            RoundRect(hdc, bx, 18, bx + bw, 58, 12, 12);
                            SelectObject(hdc, op);
                            SelectObject(hdc, ob);
                            DeleteObject(pen);
                            DeleteObject(br);

                            let fname = to_wide("Malgun Gothic");
                            let hf = CreateFontW(-15, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 0, 0, fname.as_ptr());
                            SetBkMode(hdc, TRANSPARENT as i32);
                            SetTextColor(hdc, 0x00F5_F5F5 as COLORREF);
                            let of = SelectObject(hdc, hf);
                            let hint = crate::i18n::tr(
                                "Draw around the area you want to ask about · Release mouse when done · Esc to cancel",
                                "빨간 펜으로 궁금한 영역을 그려주세요 · 마우스 떼면 완료 · Esc 취소",
                            );
                            let hw: Vec<u16> = hint.encode_utf16().collect();
                            let mut hrc = RECT { left: bx + 16, top: 28, right: bx + bw - 16, bottom: 54 };
                            DrawTextW(hdc, hw.as_ptr(), hw.len() as i32, &mut hrc, DT_LEFT);
                            SelectObject(hdc, of);
                            DeleteObject(hf);
                        }
                    }
                }
                EndPaint(hwnd, &ps);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn spawn_overlay_thread(
        register_hotkeys: bool,
        on_event: Arc<dyn Fn(NativeUiEvent) + Send + Sync>,
    ) -> OverlayHandle {
        let queue = Arc::new(Mutex::new(Vec::new()));
        let q_clone = queue.clone();
        let (tx_ready, rx_ready) = std::sync::mpsc::channel::<usize>();

        thread::Builder::new()
            .name("cm-overlay-win".into())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(null());
                let callout_cls = to_wide("CMCalloutOverlayWnd");
                let draw_cls = to_wide("CMRedPenDrawWnd");

                let wc1 = WNDCLASSW {
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(callout_wnd_proc),
                    hInstance: hinst,
                    lpszClassName: callout_cls.as_ptr(),
                    ..Default::default()
                };
                RegisterClassW(&wc1);

                let wc2 = WNDCLASSW {
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(draw_wnd_proc),
                    hInstance: hinst,
                    hCursor: LoadCursorW(null_mut(), IDC_CROSS),
                    lpszClassName: draw_cls.as_ptr(),
                    ..Default::default()
                };
                RegisterClassW(&wc2);

                let hud_cls = to_wide("CMTopHud");
                let wc3 = WNDCLASSW {
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(hud_wnd_proc),
                    hInstance: hinst,
                    hCursor: LoadCursorW(null_mut(), IDC_HAND),
                    lpszClassName: hud_cls.as_ptr(),
                    ..Default::default()
                };
                RegisterClassW(&wc3);

                let cmd_cls = to_wide("CMCmdBar");
                let wc4 = WNDCLASSW {
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(cmd_bar_wnd_proc),
                    hInstance: hinst,
                    lpszClassName: cmd_cls.as_ptr(),
                    ..Default::default()
                };
                RegisterClassW(&wc4);

                let opt_cls = to_wide("CMOptionsWnd");
                let wc5 = WNDCLASSW {
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(options_wnd_proc),
                    hInstance: hinst,
                    hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                    lpszClassName: opt_cls.as_ptr(),
                    ..Default::default()
                };
                RegisterClassW(&wc5);

                let sw = GetSystemMetrics(SM_CXSCREEN).max(640);
                let sh = GetSystemMetrics(SM_CYSCREEN).max(480);

                let callout_hwnd = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    callout_cls.as_ptr(),
                    to_wide("CMOverlay").as_ptr(),
                    WS_POPUP,
                    0, 0, sw, sh,
                    null_mut(), null_mut(), hinst, null(),
                );
                let mut hotkeys_registered = false;
                let mut tray_added = false;
                if !callout_hwnd.is_null() {
                    let _ = SetWindowDisplayAffinity(callout_hwnd, WDA_EXCLUDEFROMCAPTURE);
                    if register_hotkeys {
                        let _ = RegisterHotKey(callout_hwnd, HOTKEY_ALT_D, MOD_ALT | MOD_NOREPEAT, 0x44);
                        let _ = RegisterHotKey(callout_hwnd, HOTKEY_F9, MOD_NOREPEAT, VK_F9 as u32);
                        let _ = RegisterHotKey(
                            callout_hwnd,
                            HOTKEY_CMDBAR,
                            MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
                            VK_SPACE as u32,
                        );
                        let _ = RegisterHotKey(
                            callout_hwnd,
                            HOTKEY_STOP,
                            MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
                            0x58, // 'X'
                        );
                        hotkeys_registered = true;

                        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                        nid.hWnd = callout_hwnd;
                        nid.uID = TRAY_ICON_ID;
                        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
                        nid.uCallbackMessage = WM_TRAY;
                        nid.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
                        let tip = crate::i18n::tr(
                            "Computer Mirror AI (F9 Voice / Ctrl+Shift+Space Command Bar)",
                            "Computer Mirror AI (F9 음성 / Ctrl+Shift+Space 명령창)",
                        );
                        for (i, ch) in tip.encode_utf16().take(nid.szTip.len() - 1).enumerate() {
                            nid.szTip[i] = ch;
                        }
                        tray_added = Shell_NotifyIconW(NIM_ADD, &nid) != 0;
                    }
                }

                let draw_hwnd = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                    draw_cls.as_ptr(),
                    to_wide("CMRedPen").as_ptr(),
                    WS_POPUP,
                    0, 0, sw, sh,
                    null_mut(), null_mut(), hinst, null(),
                );
                if !draw_hwnd.is_null() {
                    let _ = SetWindowDisplayAffinity(draw_hwnd, WDA_EXCLUDEFROMCAPTURE);
                }

                // Interactive floating Dynamic-Island pill (NO WS_EX_TRANSPARENT so drag/click/rclick work;
                // WS_EX_NOACTIVATE + WM_MOUSEACTIVATE=MA_NOACTIVATE ensures it never steals focus).
                let hud_hwnd = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    hud_cls.as_ptr(),
                    to_wide("CMTopHud").as_ptr(),
                    WS_POPUP,
                    0, 0, 240, 44,
                    null_mut(), null_mut(), hinst, null(),
                );
                if !hud_hwnd.is_null() {
                    let _ = SetWindowDisplayAffinity(hud_hwnd, WDA_EXCLUDEFROMCAPTURE);
                }

                let wa = get_primary_work_area_overlay();
                let dpi = GetDpiForSystem().max(96);
                let scale = dpi as f32 / 96.0;
                let (cx, cy, cw, ch) = compute_cmd_bar_rect(wa.left, wa.top, wa.right, wa.bottom, dpi);
                let cmd_bg_brush = CreateSolidBrush(0x001F_1612 as COLORREF);
                let cmd_edit_brush = CreateSolidBrush(0x001F_1612 as COLORREF);
                let font_name = to_wide("Malgun Gothic");
                let cmd_font = CreateFontW(
                    -((14.0 * scale).round() as i32).max(13),
                    0, 0, 0, 500, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, font_name.as_ptr(),
                );

                // Spotlight-style borderless 1-line dark rounded capsule — hidden by default!
                let cmd_hwnd = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                    cmd_cls.as_ptr(),
                    to_wide("CMCmdBar").as_ptr(),
                    WS_POPUP,
                    cx, cy, cw, ch,
                    null_mut(), null_mut(), hinst, null(),
                );
                let mut cmd_edit: HWND = null_mut();
                if !cmd_hwnd.is_null() {
                    let _ = SetWindowDisplayAffinity(cmd_hwnd, WDA_EXCLUDEFROMCAPTURE);
                    let dark: u32 = 1;
                    let round_pref: u32 = DWMWCP_ROUND;
                    let border_col: u32 = 0x004A_3B2E;
                    let _ = DwmSetWindowAttribute(
                        cmd_hwnd,
                        DWMWA_USE_IMMERSIVE_DARK_MODE,
                        (&dark as *const u32).cast(),
                        std::mem::size_of::<u32>() as u32,
                    );
                    let _ = DwmSetWindowAttribute(
                        cmd_hwnd,
                        DWMWA_WINDOW_CORNER_PREFERENCE,
                        (&round_pref as *const u32).cast(),
                        std::mem::size_of::<u32>() as u32,
                    );
                    let _ = DwmSetWindowAttribute(
                        cmd_hwnd,
                        DWMWA_BORDER_COLOR,
                        (&border_col as *const u32).cast(),
                        std::mem::size_of::<u32>() as u32,
                    );
                    let pad_x = (16.0 * scale).round() as i32;
                    let edit_h = (24.0 * scale).round() as i32;
                    let edit_y = ((ch - edit_h) / 2).max(2);
                    let edit_w = (cw - pad_x * 2).max(160);

                    cmd_edit = CreateWindowExW(
                        0,
                        to_wide("EDIT").as_ptr(),
                        to_wide("").as_ptr(),
                        WS_CHILD | WS_VISIBLE | WS_TABSTOP | (ES_AUTOHSCROLL as u32),
                        pad_x, edit_y, edit_w, edit_h,
                        cmd_hwnd, ID_CMD_EDIT as _, hinst, null(),
                    );
                    if !cmd_edit.is_null() {
                        SendMessageW(cmd_edit, WM_SETFONT, cmd_font as WPARAM, 1);
                        let cue = to_wide(crate::i18n::tr(
                            "Type a command and press Enter… (F9 Voice · Alt+D Pen · Esc to close)",
                            "명령을 입력하고 Enter… (F9 음성 · Alt+D 펜 · Esc 닫기)",
                        ));
                        SendMessageW(cmd_edit, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
                        let orig = SetWindowLongPtrW(
                            cmd_edit,
                            GWLP_WNDPROC,
                            edit_subclass_proc as *const () as usize as isize,
                        );
                        let _ = EDIT_ORIG_WNDPROC.set(orig);
                    }
                    ShowWindow(cmd_hwnd, SW_HIDE);
                }

                // Native dark-mode Options window (`CMOptionsWnd`, hidden until right-click on pill)
                let opt_bg_brush = CreateSolidBrush(0x0023_1914 as COLORREF); // #141923 BGR
                let opt_input_brush = CreateSolidBrush(0x002B_211B as COLORREF); // #1B212B BGR
                let opt_font = CreateFontW(
                    -((12.5 * scale).round() as i32).max(12),
                    0, 0, 0, 400, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, font_name.as_ptr(),
                );
                let opt_title_font = CreateFontW(
                    -((14.5 * scale).round() as i32).max(14),
                    0, 0, 0, 700, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, font_name.as_ptr(),
                );
                let px = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
                let opt_hwnd = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                    opt_cls.as_ptr(),
                    to_wide(crate::i18n::tr("Computer Mirror Dive Settings", "Computer Mirror Dive 설정")).as_ptr(),
                    WS_POPUP | WS_CAPTION | WS_SYSMENU,
                    px(100), px(100), px(446), px(432),
                    null_mut(), null_mut(), hinst, null(),
                );
                if !opt_hwnd.is_null() {
                    let _ = SetWindowDisplayAffinity(opt_hwnd, WDA_EXCLUDEFROMCAPTURE);
                    let dark: u32 = 1;
                    let round_pref: u32 = DWMWCP_ROUND;
                    let _ = DwmSetWindowAttribute(
                        opt_hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE,
                        (&dark as *const u32).cast(), std::mem::size_of::<u32>() as u32,
                    );
                    let _ = DwmSetWindowAttribute(
                        opt_hwnd, DWMWA_WINDOW_CORNER_PREFERENCE,
                        (&round_pref as *const u32).cast(), std::mem::size_of::<u32>() as u32,
                    );
                    let mk_lbl = |txt: &str, x: i32, y: i32, w: i32, h: i32, title: bool| {
                        let c = CreateWindowExW(
                            0, to_wide("STATIC").as_ptr(), to_wide(txt).as_ptr(),
                            WS_CHILD | WS_VISIBLE, px(x), px(y), px(w), px(h),
                            opt_hwnd, null_mut(), hinst, null(),
                        );
                        SendMessageW(c, WM_SETFONT, (if title { opt_title_font } else { opt_font }) as WPARAM, 1);
                    };
                    let mk_edit = |id: i32, x: i32, y: i32, w: i32, h: i32, extra: u32| {
                        let c = CreateWindowExW(
                            0, to_wide("EDIT").as_ptr(), to_wide("").as_ptr(),
                            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | (ES_AUTOHSCROLL as u32) | extra,
                            px(x), px(y), px(w), px(h),
                            opt_hwnd, id as _, hinst, null(),
                        );
                        SendMessageW(c, WM_SETFONT, opt_font as WPARAM, 1);
                        c
                    };
                    let mk_combo = |id: i32, x: i32, y: i32, w: i32, h: i32| {
                        let c = CreateWindowExW(
                            0, to_wide("COMBOBOX").as_ptr(), null(),
                            WS_CHILD | WS_VISIBLE | WS_TABSTOP | (CBS_DROPDOWNLIST as u32) | WS_VSCROLL,
                            px(x), px(y), px(w), px(h),
                            opt_hwnd, id as _, hinst, null(),
                        );
                        SendMessageW(c, WM_SETFONT, opt_font as WPARAM, 1);
                        c
                    };
                    let mk_chk = |id: i32, txt: &str, x: i32, y: i32, w: i32| {
                        let c = CreateWindowExW(
                            0, to_wide("BUTTON").as_ptr(), to_wide(txt).as_ptr(),
                            WS_CHILD | WS_VISIBLE | WS_TABSTOP | (BS_AUTOCHECKBOX as u32),
                            px(x), px(y), px(w), px(22),
                            opt_hwnd, id as _, hinst, null(),
                        );
                        SendMessageW(c, WM_SETFONT, opt_font as WPARAM, 1);
                    };
                    let mk_btn = |id: i32, txt: &str, x: i32, y: i32, w: i32, h: i32| {
                        let c = CreateWindowExW(
                            0, to_wide("BUTTON").as_ptr(), to_wide(txt).as_ptr(),
                            WS_CHILD | WS_VISIBLE | WS_TABSTOP | (BS_PUSHBUTTON as u32),
                            px(x), px(y), px(w), px(h),
                            opt_hwnd, id as _, hinst, null(),
                        );
                        SendMessageW(c, WM_SETFONT, opt_font as WPARAM, 1);
                    };

                    mk_lbl(crate::i18n::tr("AI Engine Preset", "AI 엔진 프리셋"), 16, 16, 110, 22, false);
                    mk_combo(OPT_PRESET, 132, 12, 286, 140);

                    mk_lbl("LLM API URL", 16, 48, 110, 22, false);
                    mk_edit(OPT_URL, 132, 44, 286, 24, 0);

                    mk_lbl(crate::i18n::tr("Model Name", "모델 이름"), 16, 80, 110, 22, false);
                    mk_edit(OPT_MODEL, 132, 76, 286, 24, 0);

                    mk_lbl(crate::i18n::tr("Thinking Budget", "사고 예산"), 16, 112, 110, 22, false);
                    let h_bud = mk_combo(OPT_BUDGET, 132, 108, 286, 140);
                    for &(_, _, label_en, label_ko) in BUDGET_CHOICES {
                        SendMessageW(h_bud, CB_ADDSTRING, 0, to_wide(crate::i18n::tr(label_en, label_ko)).as_ptr() as LPARAM);
                    }

                    mk_lbl(crate::i18n::tr("Capture Width", "화면 해상도"), 16, 144, 110, 22, false);
                    let h_res = mk_combo(OPT_RES, 132, 140, 160, 120);
                    for &(_, label_en, label_ko) in RES_CHOICES {
                        SendMessageW(h_res, CB_ADDSTRING, 0, to_wide(crate::i18n::tr(label_en, label_ko)).as_ptr() as LPARAM);
                    }
                    mk_lbl("VAD(ms)", 300, 144, 56, 22, false);
                    mk_edit(OPT_VAD_MS, 358, 140, 60, 24, ES_NUMBER as u32);

                    mk_chk(OPT_ALWAYS_VISION, crate::i18n::tr("Always capture screen (Always-Vision)", "항상 화면 보고 판단 (Always-Vision)"), 16, 178, 380);
                    mk_chk(OPT_SOM, crate::i18n::tr("UI number tags overlay (Set-of-Mark)", "UI 번호표 오버레이 (Set-of-Mark)"), 16, 204, 380);
                    mk_chk(OPT_OWNER_ONLY, crate::i18n::tr("Owner voiceprint lock (CAM++)", "내 목소리 화자 잠금 (CAM++)"), 16, 230, 380);
                    mk_chk(OPT_TTS, crate::i18n::tr("Spoken voice reply (TTS · Off by default)", "자연음성 응답 (TTS · 기본 꺼짐)"), 16, 256, 380);

                    mk_lbl(crate::i18n::tr("Quick Actions", "빠른 작업"), 16, 288, 120, 18, true);
                    mk_btn(OPT_BTN_CMD, crate::i18n::tr("Command", "명령 입력"), 16, 310, 96, 28);
                    mk_btn(OPT_BTN_PEN, crate::i18n::tr("Red Pen", "빨간 펜"), 118, 310, 96, 28);
                    mk_btn(OPT_BTN_LAUNCHER, crate::i18n::tr("Computers", "컴퓨터 선택"), 220, 310, 96, 28);
                    mk_btn(OPT_BTN_CENTER, crate::i18n::tr("Center HUD", "중앙 복귀"), 322, 310, 96, 28);

                    mk_btn(OPT_BTN_SAVE, crate::i18n::tr("Apply & Save", "적용 및 저장"), 16, 352, 196, 32);
                    mk_btn(OPT_BTN_CLOSE, crate::i18n::tr("Close", "닫기"), 220, 352, 96, 32);
                    mk_btn(OPT_BTN_QUIT, crate::i18n::tr("Quit", "완전 종료"), 322, 352, 96, 32);

                    ShowWindow(opt_hwnd, SW_HIDE);
                }

                let slot = OVERLAY_STATE.get_or_init(|| Mutex::new(None));
                *slot.lock().unwrap() = Some(GlobalOverlayState {
                    queue: q_clone,
                    on_event,
                    callout_hwnd,
                    draw_hwnd,
                    hud_hwnd,
                    cmd_hwnd,
                    cmd_edit,
                    opt_hwnd,
                    cmd_bg_brush: cmd_bg_brush as _,
                    cmd_edit_brush: cmd_edit_brush as _,
                    cmd_font: cmd_font as _,
                    opt_bg_brush: opt_bg_brush as _,
                    opt_input_brush: opt_input_brush as _,
                    opt_font: opt_font as _,
                    opt_title_font: opt_title_font as _,
                    mic_armed: false,
                    hud_visible: true,
                    tts_enabled: false,
                    tray_added,
                    hotkeys_registered,
                    draw_state: None,
                    hud_state: "idle".into(),
                    hud_label: "Mirror Dive".into(),
                    hud_detail: crate::i18n::tr("Click to start", "클릭해서 시작").into(),
                    hud_level: 0.0,
                    hud_custom_pos: None,
                    hud_last_rect: (0, 0, 240, 44),
                    hud_pressed: false,
                    drag_active: false,
                    drag_moved: false,
                    drag_down_pt: (0, 0),
                    drag_start_win: (0, 0),
                    hud_anim: None,
                    hud_marquee: None,
                    opt_presets: Vec::new(),
                    opt_has_launcher: false,
                });

                let _ = tx_ready.send(callout_hwnd as usize);

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .ok();

        let ctrl_hwnd = rx_ready
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap_or(0);
        OverlayHandle { ctrl_hwnd, queue }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callout_rect_stays_inside_screen_and_flips_left_near_right_edge() {
        let (x_r, y_r) = compute_callout_rect(200, 300, 1920, 1080, 340, 140);
        assert_eq!(x_r, 228);
        assert_eq!(y_r, 230);

        let (x_l, y_l) = compute_callout_rect(1850, 1050, 1920, 1080, 340, 140);
        assert_eq!(x_l, 1850 - 28 - 340);
        assert!(y_l + 140 <= 1080 - 16);
    }

    #[test]
    fn composite_red_strokes_paints_coral_red_pixels() {
        let mut buf = vec![0u8; 64 * 64 * 4];
        composite_red_strokes_bgra(&mut buf, 64, 64, &[vec![(10, 10), (30, 10)]], 2);
        let idx = (10 * 64 + 20) * 4;
        assert_eq!(&buf[idx..idx + 4], &[0x30, 0x3B, 0xFF, 0xFF]);
        let (cx, cy) = strokes_center_norm(&[vec![(16, 32), (48, 32)]], 64, 64);
        assert!((cx - 0.5).abs() < 0.01 && (cy - 0.5).abs() < 0.01);
    }

    #[test]
    fn top_hud_rect_is_horizontally_centered_at_top_across_dpi_scales() {
        for (wa_r, wa_b, dpi, expected_top) in [
            (1920, 1080, 96_u32, 10),
            (3171, 2180, 144_u32, 15),
            (3840, 2160, 192_u32, 20),
        ] {
            let (x, y, w, h) = compute_top_hud_rect(0, 0, wa_r, wa_b, dpi, 18);
            assert_eq!(y, expected_top);
            assert!(x >= 0 && x + w <= wa_r && y + h <= wa_b);
            let center_diff = ((x * 2 + w) - wa_r).abs();
            assert!(center_diff <= 1, "center_diff={center_diff} for dpi={dpi}");
        }
    }

    #[test]
    fn sdf_pill_renderer_draws_opaque_body_and_transparent_corners() {
        let (w, h) = (360_u32, 66_u32);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        render_hud_pill_bgra(&mut buf, w, h, "speech", 0.72, 1.5);
        // Corner pixel outside pill must remain fully transparent
        assert_eq!(buf[3], 0);
        // Center pixel inside pill must have dark translucent alpha
        let mid_idx = (((h / 2) * w + (w / 2)) * 4) as usize;
        assert!(buf[mid_idx + 3] > 200);
        // Status dot area near left edge should carry emerald green luminance
        let dot_idx = (((h / 2) * w + 30) * 4) as usize;
        assert!(buf[dot_idx + 1] > buf[dot_idx + 2]);
    }

    #[test]
    fn cmd_bar_rect_sits_centered_directly_below_top_hud() {
        let (x, y, w, h) = compute_cmd_bar_rect(0, 0, 3171, 2180, 144);
        assert!(x >= 0 && x + w <= 3171 && y + h <= 2180);
        let (_, hud_y, _, hud_h) = compute_top_hud_rect(0, 0, 3171, 2180, 144, 18);
        assert!(y >= hud_y + hud_h, "cmd bar y={y} should be below hud bottom={}", hud_y + hud_h);
        assert!(((x * 2 + w) - 3171).abs() <= 1);
    }

    #[test]
    fn spring_progress_is_monotonic_with_zero_overshoot() {
        assert_eq!(spring_progress_no_bounce(0.0, 420.0), 0.0);
        assert_eq!(spring_progress_no_bounce(420.0, 420.0), 1.0);
        let mut prev = 0.0_f32;
        for step in 1..=20 {
            let p = spring_progress_no_bounce(step as f32 * 21.0, 420.0);
            assert!(p >= prev && p <= 1.0, "non-monotonic or overshoot: {prev} -> {p}");
            prev = p;
        }
        assert!(spring_progress_no_bounce(100.0, 420.0) > 0.4);
    }

    #[test]
    fn morph_rect_and_hud_clamp_stay_within_bounds() {
        let mid = compute_morph_frame_rect((1000, 600, 560, 420), (1300, 15, 360, 66), 0.5);
        assert_eq!(mid, (1150, 308, 460, 243));
        assert_eq!(
            clamp_hud_pos_to_work_area(-50, 2500, 360, 66, 0, 0, 3171, 2180),
            (4, 2180 - 66 - 4)
        );
    }

    #[test]
    fn marquee_offset_pauses_scrolls_linearly_and_finishes() {
        // Short text stays at 0 and finishes after lead + hold + tail
        assert_eq!(compute_marquee_offset_px(500.0, 120, 260, 72.0, 700.0, 1400.0), (0, false));
        assert_eq!(compute_marquee_offset_px(5800.0, 120, 260, 72.0, 700.0, 1400.0), (0, true));

        // Long text: lead pause -> linear scroll -> tail pause -> finished
        assert_eq!(compute_marquee_offset_px(300.0, 400, 200, 100.0, 700.0, 1400.0), (0, false));
        let (mid, done_mid) = compute_marquee_offset_px(1780.0, 400, 200, 100.0, 700.0, 1400.0);
        assert!(!done_mid && (105..=112).contains(&mid), "unexpected mid={mid}");
        assert_eq!(compute_marquee_offset_px(3200.0, 400, 200, 100.0, 700.0, 1400.0), (216, false));
        assert_eq!(compute_marquee_offset_px(4500.0, 400, 200, 100.0, 700.0, 1400.0), (216, true));
    }

    #[test]
    fn click_vs_drag_threshold_scales_with_dpi() {
        // At 100% DPI (96), 7px threshold
        assert!(!is_hud_drag_distance(5, 4, 96));
        assert!(is_hud_drag_distance(7, 0, 96));
        // At 150% DPI (144), ~11px threshold so minor click jitter stays a click
        assert!(!is_hud_drag_distance(6, 5, 144));
        assert!(is_hud_drag_distance(11, 0, 144));
    }
}
