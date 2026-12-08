//! Native Win32 `SendInput` mouse & physical-scancode keyboard injector + cursor shape tracker.
//!
//! - Zero `enigo` dependency on Windows: direct `SendInput` with `KEYEVENTF_SCANCODE` and
//!   `KEYEVENTF_EXTENDEDKEY` so native Korean IME live preedit, `Shift+drag`, `Ctrl+click`,
//!   `Ctrl+/`, `Win` shortcuts, and games work identically to a physical keyboard!
//! - Supports multi-monitor (`MOUSEEVENTF_VIRTUALDESK` mapped to the active captured monitor rect),
//!   high-res smooth scrolling (`wheel_v` / `wheel_h` in exact `WHEEL_DELTA` units), and all 5 buttons.
//! - Tracks every pressed key/button and cleanly releases all on focus loss or disconnect.
//! - Detects UIPI blocking (elevated/UAC windows) so the viewer HUD can alert the user immediately.

use crate::protocol::{KeyEvent, MousePacket, MOUSE_FLAG_ABS, MOUSE_FLAG_REL};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Marker stamped on `KEYBDINPUT.dwExtraInfo` by the Windows Host so a local Windows Viewer's
/// `WH_KEYBOARD_LL` hook ignores our own injected events in loopback sessions while still
/// capturing Accessibility On-Screen Keyboard / Touch Keyboard / remapper events.
pub const CM_SYNTHETIC_EXTRA_INFO: usize = 0x434D_5632; // "CMV2"

pub struct NativeInput {
    simulate: bool,
    buttons: u8,
    last_abs_pos: Option<(i32, i32, Instant)>,
    pressed_keys: HashSet<(u16, u16, bool)>, // (scancode, vk, extended)
    pub monitor_left: i32,
    pub monitor_top: i32,
    pub monitor_width: i32,
    pub monitor_height: i32,
    pub uipi_blocked: bool,
    last_desktop_sync: Instant,
    last_sas: Option<Instant>,
}

/// Resolves modifier keys (Shift / Ctrl / Alt / Win) to their explicit left/right Win32
/// virtual-key code, hardware scan code, and extended flag.
///
/// Injecting modifiers via explicit `wVk` + `wScan` (without `KEYEVENTF_SCANCODE`) guarantees
/// reliable kernel modifier state updates across Windows 11, ARM64, `SYSTEM` service sessions,
/// Electron/Chromium, and TSF/Korean IME (while still populating `wScan` in `lParam` / hooks).
/// Crucially, Right Shift (`0x36`) NEVER sets `KEYEVENTF_EXTENDEDKEY` because `MapVirtualKeyW(0xE036)` is 0.
fn resolve_modifier_key(scancode: u16, vk: u16, extended: bool) -> Option<(u16, u16, bool)> {
    // Korean Hangul/Hanja keys use dedicated VKs (never map Hangul to Right Alt!).
    if vk == VK_HANGUL || vk == VK_HANJA {
        return None;
    }
    if scancode == 0x36 || vk == VK_RSHIFT {
        return Some((VK_RSHIFT, 0x36, false));
    }
    if scancode == 0x2A || vk == VK_LSHIFT || vk == VK_SHIFT {
        return Some((VK_LSHIFT, 0x2A, false));
    }
    if vk == VK_RCONTROL || ((scancode == 0x1D || vk == VK_CONTROL) && extended) {
        return Some((VK_RCONTROL, 0x1D, true));
    }
    if vk == VK_LCONTROL || vk == VK_CONTROL || (scancode == 0x1D && !extended) {
        return Some((VK_LCONTROL, 0x1D, false));
    }
    if vk == VK_RMENU || ((scancode == 0x38 || vk == VK_MENU) && extended) {
        return Some((VK_RMENU, 0x38, true));
    }
    if vk == VK_LMENU || vk == VK_MENU || (scancode == 0x38 && !extended) {
        return Some((VK_LMENU, 0x38, false));
    }
    if vk == VK_LWIN || (scancode == 0x5B && extended) {
        return Some((VK_LWIN, 0x5B, true));
    }
    if vk == VK_RWIN || (scancode == 0x5C && extended) {
        return Some((VK_RWIN, 0x5C, true));
    }
    None
}

fn build_keyboard_input(ev: KeyEvent) -> INPUT {
    let down = ev.is_down();
    let extended = ev.is_extended();

    if ev.is_unicode() {
        let mut flags = KEYEVENTF_UNICODE;
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        return INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0,
                    wScan: ev.scancode,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: CM_SYNTHETIC_EXTRA_INFO,
                },
            },
        };
    }

    if let Some((mod_vk, mod_scan, mod_ext)) = resolve_modifier_key(ev.scancode, ev.vk, extended) {
        let mut flags = 0u32;
        if mod_ext {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        return INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: mod_vk,
                    wScan: mod_scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: CM_SYNTHETIC_EXTRA_INFO,
                },
            },
        };
    }

    if ev.vk == VK_HANGUL || ev.vk == VK_HANJA || ev.scancode == 0 {
        let mut flags = 0u32;
        if extended && ev.vk != VK_HANGUL && ev.vk != VK_HANJA {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        return INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: ev.vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: CM_SYNTHETIC_EXTRA_INFO,
                },
            },
        };
    }

    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: ev.scancode,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: CM_SYNTHETIC_EXTRA_INFO,
            },
        },
    }
}

fn tracked_key_tuple(ev: KeyEvent) -> Option<(u16, u16, bool)> {
    if ev.is_unicode() || ev.vk == VK_HANGUL || ev.vk == VK_HANJA {
        return None;
    }
    if let Some((mod_vk, mod_scan, mod_ext)) =
        resolve_modifier_key(ev.scancode, ev.vk, ev.is_extended())
    {
        return Some((mod_scan, mod_vk, mod_ext));
    }
    if ev.scancode != 0 {
        Some((ev.scancode, 0, ev.is_extended()))
    } else if ev.vk != 0 {
        Some((0, ev.vk, ev.is_extended()))
    } else {
        None
    }
}

impl NativeInput {
    pub fn new(simulate: bool, left: i32, top: i32, width: i32, height: i32) -> Self {
        if !simulate {
            let _ = crate::win_service::sync_thread_to_input_desktop();
        }
        Self {
            simulate,
            buttons: 0,
            last_abs_pos: None,
            pressed_keys: HashSet::new(),
            monitor_left: left,
            monitor_top: top,
            monitor_width: width.max(1),
            monitor_height: height.max(1),
            uipi_blocked: false,
            last_desktop_sync: Instant::now(),
            last_sas: None,
        }
    }

    fn ensure_input_desktop(&mut self, force: bool) -> bool {
        if self.simulate {
            return false;
        }
        if force || self.last_desktop_sync.elapsed() >= Duration::from_millis(200) {
            self.last_desktop_sync = Instant::now();
            return crate::win_service::sync_thread_to_input_desktop();
        }
        false
    }

    fn is_ctrl_alt_held(&self) -> bool {
        let ctrl = self.pressed_keys.contains(&(0x1D, VK_LCONTROL, false))
            || self.pressed_keys.contains(&(0x1D, VK_RCONTROL, true));
        let alt = self.pressed_keys.contains(&(0x38, VK_LMENU, false))
            || self.pressed_keys.contains(&(0x38, VK_RMENU, true));
        ctrl && alt
    }

    pub fn set_monitor_rect(&mut self, left: i32, top: i32, width: i32, height: i32) {
        self.monitor_left = left;
        self.monitor_top = top;
        self.monitor_width = width.max(1);
        self.monitor_height = height.max(1);
        self.last_abs_pos = None;
    }

    fn send_mouse_raw(&mut self, flags: u32, dx: i32, dy: i32, data: i32) -> bool {
        if self.simulate {
            return true;
        }
        let _ = self.ensure_input_desktop(self.uipi_blocked);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: CM_SYNTHETIC_EXTRA_INFO,
                },
            },
        };
        let mut ok = unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) == 1 };
        if !ok && self.ensure_input_desktop(true) {
            ok = unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) == 1 };
        }
        self.uipi_blocked = !ok;
        ok
    }

    /// Maps normalized `(0..=65535)` coordinates on the captured monitor to Windows
    /// virtual-desktop absolute coordinates `(0..=65535)` for `MOUSEEVENTF_VIRTUALDESK`.
    fn map_to_virtual_desktop(&self, x_norm: u16, y_norm: u16) -> (i32, i32) {
        unsafe {
            let vleft = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vtop = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

            let px = self.monitor_left as f64
                + (f64::from(x_norm) / 65535.0) * (self.monitor_width - 1).max(1) as f64;
            let py = self.monitor_top as f64
                + (f64::from(y_norm) / 65535.0) * (self.monitor_height - 1).max(1) as f64;

            // Windows maps 0..=65535 across the virtual desktop with +0.5 pixel center rounding.
            let vx = (((px - vleft as f64 + 0.5) * 65536.0) / vw as f64)
                .round()
                .clamp(0.0, 65535.0) as i32;
            let vy = (((py - vtop as f64 + 0.5) * 65536.0) / vh as f64)
                .round()
                .clamp(0.0, 65535.0) as i32;
            (vx, vy)
        }
    }

    /// Builds the ordered `(dwFlags, dx, dy)` sequence for mouse movement + primary button edges.
    ///
    /// Keeping movement (`MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`)
    /// strictly separate from button edges (`MOUSEEVENTF_LEFTDOWN`/`LEFTUP`/etc.) — and omitting
    /// redundant `MOVE` events when a stationary click arrives at the exact same virtual coordinate —
    /// prevents Windows 11's XAML taskbar (`Shell_TrayWnd`) from consuming the first click as a
    /// synthetic pointer move/hover activation.
    fn plan_mouse_events(
        &mut self,
        pkt: &MousePacket,
        abs_coords: Option<(i32, i32)>,
        now: Instant,
    ) -> ([Option<(u32, i32, i32)>; 2], u8) {
        let mut ops: [Option<(u32, i32, i32)>; 2] = [None, None];
        let mut idx = 0usize;

        if (pkt.flags & MOUSE_FLAG_REL) != 0 {
            if pkt.dx != 0 || pkt.dy != 0 {
                self.last_abs_pos = None;
                ops[idx] = Some((MOUSEEVENTF_MOVE, i32::from(pkt.dx), i32::from(pkt.dy)));
                idx += 1;
            }
        } else if let Some((vx, vy)) = abs_coords {
            let same_recent = self.last_abs_pos.is_some_and(|(lx, ly, ts)| {
                lx == vx && ly == vy && now.saturating_duration_since(ts) < Duration::from_millis(500)
            });
            if !same_recent {
                self.last_abs_pos = Some((vx, vy, now));
                ops[idx] = Some((
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    vx,
                    vy,
                ));
                idx += 1;
            } else {
                self.last_abs_pos = Some((vx, vy, now));
            }
        }

        let mut btn_flags = 0u32;
        for (bit, down, up) in [
            (1u8, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            (2u8, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            (4u8, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        ] {
            if (pkt.buttons ^ self.buttons) & bit != 0 {
                btn_flags |= if pkt.buttons & bit != 0 { down } else { up };
            }
        }
        if btn_flags != 0 {
            ops[idx] = Some((btn_flags, 0, 0));
        }

        let next_primary = (self.buttons & !7) | (pkt.buttons & 7);
        (ops, next_primary)
    }

    pub fn apply_mouse(&mut self, pkt: &MousePacket) -> bool {
        let abs_coords = if (pkt.flags & MOUSE_FLAG_REL) == 0 && (pkt.flags & MOUSE_FLAG_ABS) != 0 {
            Some(self.map_to_virtual_desktop(pkt.x_norm, pkt.y_norm))
        } else {
            None
        };
        let (ops, next_primary) = self.plan_mouse_events(pkt, abs_coords, Instant::now());

        let mut ok = true;
        for (flags, dx, dy) in ops.into_iter().flatten() {
            let sent = self.send_mouse_raw(flags, dx, dy, 0);
            if !sent && (flags & MOUSEEVENTF_MOVE) != 0 {
                self.last_abs_pos = None;
            }
            ok &= sent;
        }
        self.buttons = next_primary;

        for (mask, xbtn) in [(8u8, 1i32), (16u8, 2i32)] {
            if (self.buttons ^ pkt.buttons) & mask != 0 {
                let xflags = if pkt.buttons & mask != 0 {
                    MOUSEEVENTF_XDOWN
                } else {
                    MOUSEEVENTF_XUP
                };
                ok &= self.send_mouse_raw(xflags, 0, 0, xbtn);
                self.buttons ^= mask;
            }
        }

        if pkt.wheel_v != 0 {
            ok &= self.send_mouse_raw(MOUSEEVENTF_WHEEL, 0, 0, i32::from(pkt.wheel_v));
        }
        if pkt.wheel_h != 0 {
            ok &= self.send_mouse_raw(MOUSEEVENTF_HWHEEL, 0, 0, i32::from(pkt.wheel_h));
        }
        ok
    }

    pub fn apply_key(&mut self, ev: KeyEvent) -> bool {
        if self.simulate {
            return true;
        }
        let _ = self.ensure_input_desktop(self.uipi_blocked);
        let down = ev.is_down();
        let extended = ev.is_extended();

        // Standard remote SAS shortcut: Ctrl+Alt+End (or Ctrl+Alt+Del) triggers Windows Secure
        // Attention Sequence (`SendSAS`) when running in `SYSTEM` service mode.
        if down && !ev.is_unicode() && self.is_ctrl_alt_held() {
            let is_del_or_end = (ev.scancode == 0x53 && extended)
                || (ev.scancode == 0x4F && extended)
                || ev.vk == 0x2E
                || ev.vk == 0x23;
            if is_del_or_end {
                let sas_ready = self
                    .last_sas
                    .map(|t| t.elapsed() >= Duration::from_secs(1))
                    .unwrap_or(true);
                if sas_ready {
                    // Release held Ctrl/Alt on the current desktop before SAS switches to Winlogon.
                    self.release_all();
                    if crate::win_service::send_sas_if_available() {
                        self.last_sas = Some(Instant::now());
                        return true;
                    }
                } else {
                    // Suppress auto-repeat while SAS cooldown is active.
                    return true;
                }
            }
        }

        if let Some(key) = tracked_key_tuple(ev) {
            if down {
                self.pressed_keys.insert(key);
            } else {
                self.pressed_keys.remove(&key);
            }
        }
        let input = build_keyboard_input(ev);

        let mut ok = unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) == 1 };
        if !ok && self.ensure_input_desktop(true) {
            ok = unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) == 1 };
        }
        self.uipi_blocked = !ok;
        ok
    }

    pub fn release_all(&mut self) {
        self.last_abs_pos = None;
        if self.buttons != 0 {
            let release = MousePacket {
                seq: 0,
                x_norm: 0,
                y_norm: 0,
                dx: 0,
                dy: 0,
                buttons: 0,
                wheel_v: 0,
                wheel_h: 0,
                flags: 0,
            };
            let _ = self.apply_mouse(&release);
        }
        let held: Vec<(u16, u16, bool)> = self.pressed_keys.drain().collect();
        for (scancode, vk, extended) in held {
            if !self.simulate {
                let mut flags = 0u8;
                if extended {
                    flags |= crate::protocol::KEY_FLAG_EXTENDED;
                }
                let input = build_keyboard_input(KeyEvent {
                    flags,
                    scancode,
                    vk,
                });
                unsafe {
                    let _ = SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
                }
            }
        }
    }
}

impl Drop for NativeInput {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Standard cursor shape IDs shared between Host and Viewer.
pub const CURSOR_IDS: [*const u16; 13] = [
    IDC_ARROW,
    IDC_IBEAM,
    IDC_HAND,
    IDC_SIZEWE,
    IDC_SIZENS,
    IDC_SIZENWSE,
    IDC_SIZENESW,
    IDC_SIZEALL,
    IDC_CROSS,
    IDC_WAIT,
    IDC_APPSTARTING,
    IDC_NO,
    IDC_HELP,
];

pub struct CursorTracker {
    handles: Vec<HCURSOR>,
    last_shape: u8,
    seq: u32,
    last_sample: Instant,
    last_sent: Instant,
}

impl CursorTracker {
    pub fn new() -> Self {
        let handles = CURSOR_IDS
            .into_iter()
            .map(|id| unsafe { LoadCursorW(std::ptr::null_mut(), id) })
            .collect();
        let past = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now);
        Self {
            handles,
            last_shape: 255,
            seq: 0,
            last_sample: past,
            last_sent: past,
        }
    }

    /// Returns `Some((seq, shape_id))` when the host cursor shape changes (or 1s heartbeat).
    pub fn poll(&mut self) -> Option<(u32, u8)> {
        if self.last_sample.elapsed() < Duration::from_millis(12) {
            return None;
        }
        self.last_sample = Instant::now();
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        let shape = if unsafe { GetCursorInfo(&mut info) } != 0 && !info.hCursor.is_null() {
            self.handles
                .iter()
                .position(|&h| h == info.hCursor)
                .unwrap_or(0) as u8
        } else {
            0
        };
        if shape != self.last_shape || self.last_sent.elapsed() >= Duration::from_secs(1) {
            self.last_shape = shape;
            self.seq = self.seq.wrapping_add(1);
            self.last_sent = Instant::now();
            Some((self.seq, shape))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{KEY_FLAG_DOWN, KEY_FLAG_EXTENDED};

    #[test]
    fn shift_modifiers_use_explicit_vk_and_never_extended() {
        let ldown = build_keyboard_input(KeyEvent {
            flags: KEY_FLAG_DOWN,
            scancode: 0x2A,
            vk: VK_SHIFT,
        });
        unsafe {
            assert_eq!(ldown.Anonymous.ki.wVk, VK_LSHIFT);
            assert_eq!(ldown.Anonymous.ki.wScan, 0x2A);
            assert_eq!(ldown.Anonymous.ki.dwFlags, 0);
            assert_eq!(ldown.Anonymous.ki.dwExtraInfo, CM_SYNTHETIC_EXTRA_INFO);
        }

        // Right Shift must NEVER get KEYEVENTF_EXTENDEDKEY even if sender set extended=true!
        let rdown = build_keyboard_input(KeyEvent {
            flags: KEY_FLAG_DOWN | KEY_FLAG_EXTENDED,
            scancode: 0x36,
            vk: VK_SHIFT,
        });
        unsafe {
            assert_eq!(rdown.Anonymous.ki.wVk, VK_RSHIFT);
            assert_eq!(rdown.Anonymous.ki.wScan, 0x36);
            assert_eq!(rdown.Anonymous.ki.dwFlags, 0);
        }

        let rup = build_keyboard_input(KeyEvent {
            flags: 0,
            scancode: 0x36,
            vk: VK_RSHIFT,
        });
        unsafe {
            assert_eq!(rup.Anonymous.ki.wVk, VK_RSHIFT);
            assert_eq!(rup.Anonymous.ki.wScan, 0x36);
            assert_eq!(rup.Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        }
    }

    #[test]
    fn normal_keys_keep_scancode_and_hangul_keeps_vk() {
        let slash = build_keyboard_input(KeyEvent {
            flags: KEY_FLAG_DOWN,
            scancode: 0x35,
            vk: 0xBF,
        });
        unsafe {
            assert_eq!(slash.Anonymous.ki.wVk, 0);
            assert_eq!(slash.Anonymous.ki.wScan, 0x35);
            assert_eq!(slash.Anonymous.ki.dwFlags, KEYEVENTF_SCANCODE);
            assert_eq!(slash.Anonymous.ki.dwExtraInfo, CM_SYNTHETIC_EXTRA_INFO);
        }

        let hangul = build_keyboard_input(KeyEvent {
            flags: KEY_FLAG_DOWN | KEY_FLAG_EXTENDED,
            scancode: 0x38,
            vk: VK_HANGUL,
        });
        unsafe {
            assert_eq!(hangul.Anonymous.ki.wVk, VK_HANGUL);
            assert_eq!(hangul.Anonymous.ki.wScan, 0);
            assert_eq!(hangul.Anonymous.ki.dwFlags, 0);
            assert_eq!(hangul.Anonymous.ki.dwExtraInfo, CM_SYNTHETIC_EXTRA_INFO);
        }

        let uni = build_keyboard_input(KeyEvent {
            flags: KEY_FLAG_DOWN | crate::protocol::KEY_FLAG_UNICODE,
            scancode: '가' as u16,
            vk: 0,
        });
        unsafe {
            assert_eq!(uni.Anonymous.ki.wVk, 0);
            assert_eq!(uni.Anonymous.ki.wScan, '가' as u16);
            assert_eq!(uni.Anonymous.ki.dwFlags, KEYEVENTF_UNICODE);
            assert_eq!(uni.Anonymous.ki.dwExtraInfo, CM_SYNTHETIC_EXTRA_INFO);
        }
    }

    #[test]
    fn ctrl_alt_tracking_sas_and_release_all_stay_consistent() {
        let mut inp = NativeInput::new(true, 0, 0, 1920, 1080);
        let lctrl_down = KeyEvent {
            flags: KEY_FLAG_DOWN,
            scancode: 0x1D,
            vk: VK_CONTROL,
        };
        let ralt_down = KeyEvent {
            flags: KEY_FLAG_DOWN | KEY_FLAG_EXTENDED,
            scancode: 0,
            vk: VK_MENU,
        };
        assert_eq!(tracked_key_tuple(lctrl_down), Some((0x1D, VK_LCONTROL, false)));
        assert_eq!(tracked_key_tuple(ralt_down), Some((0x38, VK_RMENU, true)));
        // Simulate mode returns early in apply_key; exercise tracking + release_all directly.
        if let Some(k) = tracked_key_tuple(lctrl_down) {
            inp.pressed_keys.insert(k);
        }
        assert!(!inp.is_ctrl_alt_held());
        if let Some(k) = tracked_key_tuple(ralt_down) {
            inp.pressed_keys.insert(k);
        }
        assert!(inp.is_ctrl_alt_held());
        inp.release_all();
        assert!(inp.pressed_keys.is_empty());
        assert!(!inp.is_ctrl_alt_held());
    }

    #[test]
    fn mouse_move_and_button_edges_are_separated_and_stationary_clicks_omit_move() {
        let mut inp = NativeInput::new(true, 0, 0, 1920, 1080);
        let t0 = Instant::now();
        let mv = MousePacket {
            seq: 1,
            x_norm: 32768,
            y_norm: 64500,
            dx: 0,
            dy: 0,
            buttons: 0,
            wheel_v: 0,
            wheel_h: 0,
            flags: MOUSE_FLAG_ABS,
        };
        let (ops1, next1) = inp.plan_mouse_events(&mv, Some((32768, 64500)), t0);
        inp.buttons = next1;
        assert_eq!(
            ops1,
            [
                Some((
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    32768,
                    64500
                )),
                None
            ]
        );

        // Stationary left-click right after moving must NOT re-send MOVE!
        let down = MousePacket {
            seq: 2,
            buttons: 1,
            ..mv
        };
        let (ops2, next2) =
            inp.plan_mouse_events(&down, Some((32768, 64500)), t0 + Duration::from_millis(20));
        inp.buttons = next2;
        assert_eq!(ops2, [Some((MOUSEEVENTF_LEFTDOWN, 0, 0)), None]);

        // Release at a slightly shifted pixel splits MOVE first, LEFTUP second (never combined!).
        let up = MousePacket {
            seq: 3,
            buttons: 0,
            ..mv
        };
        let (ops3, next3) =
            inp.plan_mouse_events(&up, Some((32800, 64500)), t0 + Duration::from_millis(40));
        inp.buttons = next3;
        assert_eq!(
            ops3,
            [
                Some((
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    32800,
                    64500
                )),
                Some((MOUSEEVENTF_LEFTUP, 0, 0)),
            ]
        );

        // After >500ms idle (e.g. if local mouse moved), re-syncs MOVE separately before LEFTDOWN.
        let (ops4, _) =
            inp.plan_mouse_events(&down, Some((32800, 64500)), t0 + Duration::from_millis(800));
        assert_eq!(
            ops4,
            [
                Some((
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    32800,
                    64500
                )),
                Some((MOUSEEVENTF_LEFTDOWN, 0, 0)),
            ]
        );
    }
}
