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
        #[cfg(windows)]
        {
            let handle = windows_impl::spawn_overlay_thread(register_hotkey, Arc::new(on_annotated));
            Self {
                tx: Arc::new(Mutex::new(Some(handle))),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (register_hotkey, on_annotated);
            Self {
                _dummy: Arc::new(Mutex::new(())),
            }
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
}

#[cfg(windows)]
mod windows_impl {
    use super::{composite_red_strokes_bgra, compute_callout_rect, strokes_center_norm, AnnotatedCapture};
    use crate::desktop_ai::local_win::encode_bgra_to_jpeg;
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;
    use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen,
        CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, GetDC,
        InvalidateRect, LineTo, MoveToEx, ReleaseDC, RoundRect, SelectObject, SetBkMode,
        SetTextColor, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        DT_LEFT, DT_WORDBREAK, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_NOREPEAT, VK_ESCAPE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetSystemMetrics,
        KillTimer, LoadCursorW, PostMessageW, RegisterClassW, SetForegroundWindow, SetTimer,
        ShowWindow, TranslateMessage, UpdateLayeredWindow, CS_HREDRAW, CS_VREDRAW, IDC_CROSS,
        MSG, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNA, SW_SHOWNORMAL, ULW_ALPHA, WM_APP,
        WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT,
        WM_RBUTTONDOWN, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    const HOTKEY_ALT_D: i32 = 0x4401;
    const WM_APP_CMD: u32 = WM_APP + 77;
    const TIMER_CLEAR_CALLOUT: usize = 1001;
    const AC_SRC_OVER: u8 = 0;
    const AC_SRC_ALPHA: u8 = 1;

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
        StartDraw,
        Clear,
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

    struct GlobalOverlayState {
        queue: Arc<Mutex<Vec<OverlayCmd>>>,
        on_annotated: Arc<dyn Fn(AnnotatedCapture) + Send + Sync>,
        callout_hwnd: HWND,
        draw_hwnd: HWND,
        draw_state: Option<DrawState>,
    }

    static OVERLAY_STATE: OnceLock<Mutex<Option<GlobalOverlayState>>> = OnceLock::new();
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
            WM_HOTKEY if wparam as i32 == HOTKEY_ALT_D => {
                start_draw_mode_on_thread();
                0
            }
            WM_APP_CMD => {
                drain_commands_on_thread();
                0
            }
            WM_DESTROY => {
                let _ = UnregisterHotKey(hwnd, HOTKEY_ALT_D);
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

    fn drain_commands_on_thread() {
        let Some(lock) = OVERLAY_STATE.get() else { return };
        let (cmds, callout_hwnd) = {
            let g = lock.lock().unwrap();
            let Some(ref st) = *g else { return };
            let mut q = st.queue.lock().unwrap();
            let out: Vec<OverlayCmd> = q.drain(..).collect();
            (out, st.callout_hwnd)
        };
        for cmd in cmds {
            match cmd {
                OverlayCmd::Callout { nx, ny, title, text, duration_ms } => {
                    render_callout_layered(callout_hwnd, nx, ny, &title, &text, true, duration_ms);
                }
                OverlayCmd::Annotate { nx, ny, label, duration_ms } => {
                    render_callout_layered(callout_hwnd, nx, ny, &label, "", false, duration_ms);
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
                        let cb = st.on_annotated.clone();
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
                    cb(AnnotatedCapture { jpeg, center_x: cx, center_y: cy });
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
                            let hint = "빨간 펜으로 궁금한 영역을 그려주세요 · 마우스 떼면 완료 · Esc 취소";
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
        register_hotkey: bool,
        on_annotated: Arc<dyn Fn(AnnotatedCapture) + Send + Sync>,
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
                if !callout_hwnd.is_null() {
                    let _ = SetWindowDisplayAffinity(callout_hwnd, WDA_EXCLUDEFROMCAPTURE);
                    if register_hotkey {
                        let _ = RegisterHotKey(callout_hwnd, HOTKEY_ALT_D, MOD_ALT | MOD_NOREPEAT, 0x44);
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

                let slot = OVERLAY_STATE.get_or_init(|| Mutex::new(None));
                *slot.lock().unwrap() = Some(GlobalOverlayState {
                    queue: q_clone,
                    on_annotated,
                    callout_hwnd,
                    draw_hwnd,
                    draw_state: None,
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
}
