use computer_mirror::config::{AppConfig, CodecChoice, HostTarget};
use computer_mirror::i18n::{is_korean, set_lang_setting, tr};
use computer_mirror::rescue::{
    format_status_report, probe_rescue_status, send_rescue_with_fallback, RescueOp, RescueStatus,
};
use computer_mirror::win_viewer::probe_host_rtt;
use std::cell::RefCell;
use std::net::Ipv4Addr;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::{
    Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED},
    Input::KeyboardAndMouse::{
        EnableWindow, GetFocus, SetFocus, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_UP,
    },
};
use windows_sys::Win32::{
    Foundation::*, Graphics::Gdi::*, System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::*,
};

const WM_APP_PING_DONE: u32 = WM_APP + 10;
const WM_APP_ACTION: u32 = WM_APP + 11;

const BASE_BTN_ID: u32 = 200;
const RESCUE_BTN_BASE: u32 = 300;
const EDIT_BTN_BASE: u32 = 400;
const DEL_BTN_BASE: u32 = 600;
const BTN_ADD_HOST: u32 = 900;
const BTN_AI_DIVE: u32 = 901;
const BTN_LANG_TOGGLE: u32 = 902;
const MAX_VISIBLE_TARGETS: usize = 8;

const DWMWA_TRANSITIONS_FORCEDISABLED: u32 = 3;

#[link(name = "dwmapi")]
extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: HWND,
        dw_attribute: u32,
        pv_attribute: *const std::ffi::c_void,
        cb_attribute: u32,
    ) -> i32;
}

const CMD_LAUNCHER_RESCUE_STATUS: u32 = 1501;
const CMD_LAUNCHER_RESCUE_RESTART: u32 = 1502;
const CMD_LAUNCHER_RESCUE_REBOOT: u32 = 1503;
const CMD_LAUNCHER_RESCUE_FORCE_REBOOT: u32 = 1504;

// Host editor modal control IDs
const ED_NAME: i32 = 1101;
const ED_OS: i32 = 1102;
const ED_IP: i32 = 1103;
const ED_LAN_IP: i32 = 1104;
const ED_PORT: i32 = 1105;
const ED_FPS: i32 = 1106;
const ED_BITRATE: i32 = 1107;
const ED_PSK: i32 = 1108;
const ED_BTN_SAVE: i32 = 1120;
const ED_BTN_CANCEL: i32 = 1121;

const OS_PRESETS: [&str; 4] = [
    "Windows",
    "Windows ARM64",
    "macOS Apple Silicon",
    "Ubuntu Linux",
];

#[derive(Debug, Clone, Copy)]
enum PendingUiAction {
    Add,
    Edit(usize),
    Delete(usize),
    Rescue(usize),
    LaunchAiDive,
    ToggleLanguage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostBadge {
    Checking,
    Offline,
    Online(u32),
    RescueOnly(u32),
}

struct LauncherState {
    targets: Vec<HostTarget>,
    total_target_count: usize,
    pings: Mutex<Vec<HostBadge>>,
    choice: AtomicI32,
    pending_action: Mutex<Option<PendingUiAction>>,
    closed: AtomicBool,
    hwnd: Mutex<Option<usize>>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn error(s: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(s).as_ptr(),
            wide("Computer Mirror v2").as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn error_owned(parent: HWND, s: &str) {
    unsafe {
        MessageBoxW(
            parent,
            wide(s).as_ptr(),
            wide("Computer Mirror v2").as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn scale(v: i32, dpi: i32) -> i32 {
    (v * dpi + 48) / 96
}

fn rgb(hex: u32) -> u32 {
    hex.swap_bytes() >> 8
}

fn slugify_id(name: &str, existing: &[HostTarget]) -> String {
    let base: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = base.trim_matches('-');
    let root = if trimmed.is_empty() { "host" } else { trimmed };
    let mut candidate = root.to_owned();
    let mut n = 2usize;
    while existing.iter().any(|t| t.id == candidate) {
        candidate = format!("{root}-{n}");
        n += 1;
    }
    candidate
}

unsafe fn monitor_work_area(reference_hwnd: HWND) -> RECT {
    let mon = if !reference_hwnd.is_null() {
        MonitorFromWindow(reference_hwnd, MONITOR_DEFAULTTONEAREST)
    } else {
        let pt = POINT { x: 0, y: 0 };
        MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY)
    };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !mon.is_null() && GetMonitorInfoW(mon, &mut mi) != 0 {
        mi.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        }
    }
}

struct Canvas {
    dc: HDC,
    dpi: i32,
}

impl Canvas {
    unsafe fn new(dc: HDC) -> Self {
        Self {
            dc,
            dpi: GetDeviceCaps(dc, LOGPIXELSX as i32).max(96),
        }
    }
    fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: scale(x, self.dpi),
            top: scale(y, self.dpi),
            right: scale(x + w, self.dpi),
            bottom: scale(y + h, self.dpi),
        }
    }
    unsafe fn panel(&self, bounds: (i32, i32, i32, i32), fill: u32, border: u32, radius: i32) {
        let (x, y, w, h) = bounds;
        let r = self.rect(x, y, w, h);
        let brush = CreateSolidBrush(rgb(fill));
        let pen = CreatePen(PS_SOLID, scale(1, self.dpi), rgb(border));
        let old_brush = SelectObject(self.dc, brush);
        let old_pen = SelectObject(self.dc, pen);
        let curve = scale(radius * 2, self.dpi);
        RoundRect(self.dc, r.left, r.top, r.right, r.bottom, curve, curve);
        SelectObject(self.dc, old_pen);
        SelectObject(self.dc, old_brush);
        DeleteObject(pen);
        DeleteObject(brush);
    }
    unsafe fn label(
        &self,
        text: &str,
        bounds: (i32, i32, i32, i32),
        size: i32,
        weight: i32,
        color: u32,
    ) {
        self.label_aligned(
            text,
            bounds,
            size,
            weight,
            color,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }
    unsafe fn label_aligned(
        &self,
        text: &str,
        bounds: (i32, i32, i32, i32),
        size: i32,
        weight: i32,
        color: u32,
        flags: u32,
    ) {
        let (x, y, w, h) = bounds;
        let font = CreateFontW(
            -scale(size, self.dpi),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            wide("Malgun Gothic").as_ptr(),
        );
        let old = SelectObject(self.dc, font);
        SetBkMode(self.dc, TRANSPARENT as i32);
        SetTextColor(self.dc, rgb(color));
        DrawTextW(
            self.dc,
            wide(text).as_ptr(),
            -1,
            &mut self.rect(x, y, w, h),
            flags,
        );
        SelectObject(self.dc, old);
        DeleteObject(font);
    }
}

unsafe fn draw_owner_button(item: &DRAWITEMSTRUCT, state: &LauncherState) {
    let id = item.CtlID;
    let c = Canvas::new(item.hDC);
    let pressed = item.itemState & ODS_SELECTED != 0;
    let focused = item.itemState & ODS_FOCUS != 0;

    if id == BTN_AI_DIVE {
        c.panel(
            (0, 0, 152, 36),
            if pressed { 0x3730a3 } else { 0x4f46e5 },
            if focused { 0x1e1b4b } else { 0x4338ca },
            10,
        );
        c.label_aligned(
            "✨ AI Dive",
            (0, 0, 152, 36),
            13,
            700,
            0xffffff,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        return;
    }

    if id == BTN_LANG_TOGGLE {
        c.panel(
            (0, 0, 64, 36),
            if pressed { 0xdfe8f8 } else { 0xffffff },
            if focused { 0x365ed4 } else { 0xcbd3dc },
            9,
        );
        c.label_aligned(
            tr("한국어", "EN"),
            (0, 0, 64, 36),
            12,
            700,
            0x275acf,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        return;
    }

    if id == BTN_ADD_HOST {
        c.panel(
            (0, 0, 496, 42),
            if pressed { 0x1e4bb8 } else { 0x275acf },
            if focused { 0x123285 } else { 0x275acf },
            9,
        );
        c.label_aligned(
            tr("+ Add Host", "+ 호스트 추가 (Add Host)"),
            (0, 0, 496, 42),
            14,
            700,
            0xffffff,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        return;
    }

    if id >= RESCUE_BTN_BASE && id < RESCUE_BTN_BASE + MAX_VISIBLE_TARGETS as u32 {
        c.panel(
            (0, 0, 38, 36),
            if pressed { 0xfef3c7 } else { 0xffffff },
            if focused { 0xb45309 } else { 0xe0b26b },
            8,
        );
        c.label_aligned(
            "⚡",
            (0, 0, 38, 36),
            15,
            700,
            0xb45309,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        return;
    }

    if id >= EDIT_BTN_BASE && id < EDIT_BTN_BASE + MAX_VISIBLE_TARGETS as u32 {
        c.panel(
            (0, 0, 38, 36),
            if pressed { 0xdfe8f8 } else { 0xffffff },
            if focused { 0x365ed4 } else { 0xcbd3dc },
            8,
        );
        c.label_aligned(
            "✎",
            (0, 0, 38, 36),
            15,
            400,
            0x275acf,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        return;
    }

    if id >= DEL_BTN_BASE && id < DEL_BTN_BASE + MAX_VISIBLE_TARGETS as u32 {
        c.panel(
            (0, 0, 38, 36),
            if pressed { 0xfde2e2 } else { 0xffffff },
            if focused { 0xc93b3b } else { 0xcbd3dc },
            8,
        );
        c.label_aligned(
            "✕",
            (0, 0, 38, 36),
            14,
            700,
            0xc93b3b,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        return;
    }

    let idx = id.saturating_sub(BASE_BTN_ID) as usize;
    let Some(target) = state.targets.get(idx) else {
        return;
    };
    let badge = state
        .pings
        .lock()
        .unwrap()
        .get(idx)
        .copied()
        .unwrap_or(HostBadge::Offline);
    let os_lower = target.os.to_ascii_lowercase();
    let (accent, tint) = if os_lower.contains("win") {
        (0x275acf, 0xe5eeff)
    } else if os_lower.contains("ubuntu") || os_lower.contains("linux") {
        (0xc84b18, 0xfceae2)
    } else {
        (0x176c63, 0xdbf3ec)
    };

    c.panel(
        (0, 0, 364, 72),
        if pressed { 0xe7eefb } else { 0xffffff },
        if focused { 0x365ed4 } else { 0xcbd3dc },
        10,
    );
    c.panel((12, 12, 48, 48), tint, tint, 10);
    if os_lower.contains("win") {
        c.panel((22, 25, 28, 19), accent, accent, 2);
        c.panel((24, 27, 24, 14), tint, tint, 1);
        c.panel((30, 45, 13, 2), accent, accent, 1);
    } else if os_lower.contains("ubuntu") || os_lower.contains("linux") {
        c.panel((24, 24, 24, 24), accent, accent, 12);
        c.panel((30, 30, 12, 12), tint, tint, 6);
    } else {
        c.panel((22, 28, 28, 16), accent, accent, 4);
        c.panel((42, 38, 3, 2), tint, tint, 1);
    }

    let title_text = if !target.auth_psk.is_empty() {
        format!("{} [PSK]", target.name)
    } else {
        target.name.clone()
    };
    c.label(&title_text, (72, 9, 178, 26), 15, 700, 0x172c45);

    let sub = format!(
        "{} · {} · {}fps {}M",
        target.os, target.ip, target.fps, target.bitrate_mbps
    );
    c.label(&sub, (72, 39, 266, 20), 11, 400, 0x51647a);

    match badge {
        HostBadge::Online(ms) => {
            c.panel((256, 12, 80, 22), 0xe6f7ed, 0xa8e0be, 11);
            c.label_aligned(
                &format!("● {ms} ms"),
                (256, 12, 80, 22),
                11,
                700,
                0x137333,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
        HostBadge::RescueOnly(_ms) => {
            c.panel((252, 12, 86, 22), 0xfff4e0, 0xe8b566, 11);
            c.label_aligned(
                tr("⚡ Rescue", "⚡ 복구가능"),
                (252, 12, 86, 22),
                11,
                700,
                0x9a4d08,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
        HostBadge::Checking => {
            c.panel((256, 12, 80, 22), 0xf1f3f5, 0xd8dee4, 11);
            c.label_aligned(
                tr("Checking", "확인 중"),
                (256, 12, 80, 22),
                11,
                400,
                0x6c7a89,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
        HostBadge::Offline => {
            c.panel((256, 12, 80, 22), 0xf5f5f5, 0xd8dee4, 11);
            c.label_aligned(
                tr("Offline", "오프라인"),
                (256, 12, 80, 22),
                11,
                600,
                0x868e96,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
    }
    c.label("›", (342, 14, 16, 40), 22, 400, 0x536a85);
}

unsafe extern "system" fn events(w: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if m == WM_CREATE {
        let cs = &*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(w, GWLP_USERDATA, cs.lpCreateParams as isize);
        return 0;
    }
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *const LauncherState;
    if m == WM_NCDESTROY {
        SetWindowLongPtrW(w, GWLP_USERDATA, 0);
        return DefWindowProcW(w, m, wp, lp);
    }
    match m {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            let c = Canvas::new(dc);
            let brush = CreateSolidBrush(rgb(0xf4f7fa));
            FillRect(dc, &ps.rcPaint, brush);
            DeleteObject(brush);
            let (visible_count, total_count) = if !ptr.is_null() {
                ((*ptr).targets.len(), (*ptr).total_target_count)
            } else {
                (0, 0)
            };
            c.label(
                "Computer Mirror v2.0 · Zero-Copy Native",
                (24, 14, 340, 22),
                13,
                700,
                0x34569d,
            );
            c.label(tr("My Computers", "내 컴퓨터"), (22, 36, 260, 44), 26, 700, 0x172c45);
            let count_text = if is_korean() {
                if total_count > visible_count {
                    format!("기기 {visible_count}/{total_count}대")
                } else {
                    format!("기기 {total_count}대")
                }
            } else if total_count > visible_count {
                format!("{visible_count}/{total_count} devices")
            } else if total_count == 1 {
                "1 device".to_owned()
            } else {
                format!("{total_count} devices")
            };
            c.label_aligned(
                &count_text,
                (390, 14, 130, 22),
                12,
                400,
                0x51647a,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );

            let add_btn_y = if visible_count == 0 {
                c.panel((24, 92, 496, 114), 0xffffff, 0xd3dce6, 12);
                c.label_aligned(
                    tr("No remote hosts registered", "등록된 원격 호스트가 없습니다"),
                    (40, 112, 464, 28),
                    16,
                    700,
                    0x172c45,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                c.label_aligned(
                    tr(
                        "Run ComputerMirrorHost on your remote PC,\nthen click [+ Add Host] below to enter its IP.",
                        "호스트 PC에서 ComputerMirrorHost를 실행한 뒤\n아래 [+ 호스트 추가] 버튼으로 IP를 등록해 주세요.",
                    ),
                    (40, 144, 464, 44),
                    12,
                    400,
                    0x51647a,
                    DT_CENTER | DT_WORDBREAK | DT_NOPREFIX,
                );
                220
            } else {
                92 + (visible_count as i32) * 80 + 6
            };

            let foot_y = add_btn_y + 52;
            c.label(
                tr(
                    "↑ ↓ Select · Enter Connect · ⚡ Rescue/Reboot · ✎ Edit · ✕ Delete",
                    "↑ ↓ 선택 · Enter 연결 · ⚡ 복구/재부팅 · ✎ 편집 · ✕ 삭제",
                ),
                (24, foot_y, 496, 22),
                11,
                400,
                0x51647a,
            );
            EndPaint(w, &ps);
            0
        }
        WM_APP_PING_DONE => {
            if !ptr.is_null() {
                let visible = (*ptr).targets.len();
                for i in 0..visible {
                    let btn = GetDlgItem(w, (BASE_BTN_ID + i as u32) as i32);
                    if !btn.is_null() {
                        InvalidateRect(btn, null(), 0);
                    }
                }
            }
            0
        }
        WM_DRAWITEM if lp != 0 && !ptr.is_null() => {
            draw_owner_button(&*(lp as *const DRAWITEMSTRUCT), &*ptr);
            1
        }
        WM_COMMAND if !ptr.is_null() => {
            let id = (wp & 0xFFFF) as u32;
            let visible = (*ptr).targets.len() as u32;
            if id >= BASE_BTN_ID && id < BASE_BTN_ID + visible {
                (*ptr)
                    .choice
                    .store((id - BASE_BTN_ID) as i32, Ordering::Relaxed);
                DestroyWindow(w);
                return 0;
            }
            if id == BTN_AI_DIVE {
                *(*ptr).pending_action.lock().unwrap() = Some(PendingUiAction::LaunchAiDive);
                PostMessageW(w, WM_APP_ACTION, 0, 0);
                return 0;
            }
            if id == BTN_LANG_TOGGLE {
                *(*ptr).pending_action.lock().unwrap() = Some(PendingUiAction::ToggleLanguage);
                PostMessageW(w, WM_APP_ACTION, 0, 0);
                return 0;
            }
            if id == BTN_ADD_HOST {
                *(*ptr).pending_action.lock().unwrap() = Some(PendingUiAction::Add);
                PostMessageW(w, WM_APP_ACTION, 0, 0);
                return 0;
            }
            if id >= RESCUE_BTN_BASE && id < RESCUE_BTN_BASE + visible {
                let idx = (id - RESCUE_BTN_BASE) as usize;
                *(*ptr).pending_action.lock().unwrap() = Some(PendingUiAction::Rescue(idx));
                PostMessageW(w, WM_APP_ACTION, 0, 0);
                return 0;
            }
            if id >= EDIT_BTN_BASE && id < EDIT_BTN_BASE + visible {
                let idx = (id - EDIT_BTN_BASE) as usize;
                *(*ptr).pending_action.lock().unwrap() = Some(PendingUiAction::Edit(idx));
                PostMessageW(w, WM_APP_ACTION, 0, 0);
                return 0;
            }
            if id >= DEL_BTN_BASE && id < DEL_BTN_BASE + visible {
                let idx = (id - DEL_BTN_BASE) as usize;
                *(*ptr).pending_action.lock().unwrap() = Some(PendingUiAction::Delete(idx));
                PostMessageW(w, WM_APP_ACTION, 0, 0);
                return 0;
            }
            DefWindowProcW(w, m, wp, lp)
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                (*ptr).closed.store(true, Ordering::Release);
                *(*ptr).hwnd.lock().unwrap() = None;
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(w, m, wp, lp),
    }
}

// -----------------------------------------------------------------------------
// Native Win32 Host Editor Modal (Add / Edit HostTarget) — RefCell-Safe
// -----------------------------------------------------------------------------

struct EditorModalState {
    existing: Option<HostTarget>,
    default_codec: CodecChoice,
    parent: HWND,
    saved: Option<HostTarget>,
    done: bool,
    window_owns_rc: bool,
}

unsafe fn get_ctrl_text_raw(dlg: HWND, id: i32) -> String {
    let h = GetDlgItem(dlg, id);
    if h.is_null() {
        return String::new();
    }
    let len = GetWindowTextLengthW(h);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let copied = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
    String::from_utf16_lossy(&buf[..copied.max(0) as usize])
}

unsafe fn get_ctrl_text_trimmed(dlg: HWND, id: i32) -> String {
    get_ctrl_text_raw(dlg, id).trim().to_owned()
}

unsafe fn editor_try_build_target(
    dlg: HWND,
    existing: Option<&HostTarget>,
    default_codec: CodecChoice,
) -> Option<HostTarget> {
    let name = get_ctrl_text_trimmed(dlg, ED_NAME);
    if name.is_empty() {
        error_owned(dlg, tr("Please enter a host name.", "호스트 이름을 입력해 주세요."));
        if IsWindow(dlg) != 0 {
            SetFocus(GetDlgItem(dlg, ED_NAME));
        }
        return None;
    }

    let os_raw = get_ctrl_text_trimmed(dlg, ED_OS);
    let os = if os_raw.is_empty() {
        "Windows".into()
    } else {
        os_raw
    };

    let ip_text = get_ctrl_text_trimmed(dlg, ED_IP);
    let Ok(ip) = ip_text.parse::<Ipv4Addr>() else {
        error_owned(
            dlg,
            tr(
                "Please enter a valid IPv4 address.\nExample: 100.64.0.10 or 192.168.1.50",
                "올바른 IPv4 주소를 입력해 주세요.\n예: 100.64.0.10 또는 192.168.1.50",
            ),
        );
        if IsWindow(dlg) != 0 {
            SetFocus(GetDlgItem(dlg, ED_IP));
        }
        return None;
    };

    let lan_text = get_ctrl_text_trimmed(dlg, ED_LAN_IP);
    let lan_ip = if lan_text.is_empty() {
        None
    } else {
        match lan_text.parse::<Ipv4Addr>() {
            Ok(v) => Some(v),
            Err(_) => {
                error_owned(
                    dlg,
                    tr(
                        "Invalid direct LAN IP format.\nLeave it blank or enter a valid IPv4 address.",
                        "LAN 직결 IP 형식이 올바르지 않습니다.\n비워두거나 올바른 IPv4 주소를 입력해 주세요.",
                    ),
                );
                if IsWindow(dlg) != 0 {
                    SetFocus(GetDlgItem(dlg, ED_LAN_IP));
                }
                return None;
            }
        }
    };

    let port_text = get_ctrl_text_trimmed(dlg, ED_PORT);
    let port = match port_text.parse::<u16>() {
        Ok(p) if (1024..=65532).contains(&p) => p,
        _ => {
            error_owned(
                dlg,
                tr(
                    "Port must be a number between 1024 and 65532.",
                    "포트는 1024~65532 범위의 숫자로 입력해 주세요.",
                ),
            );
            if IsWindow(dlg) != 0 {
                SetFocus(GetDlgItem(dlg, ED_PORT));
            }
            return None;
        }
    };

    let fps = get_ctrl_text_trimmed(dlg, ED_FPS)
        .parse::<u16>()
        .unwrap_or(60)
        .clamp(30, 120);
    let bitrate_mbps = get_ctrl_text_trimmed(dlg, ED_BITRATE)
        .parse::<u16>()
        .unwrap_or(20)
        .clamp(2, 100);
    // Preserve leading/trailing spaces in PSK passwords!
    let auth_psk = get_ctrl_text_raw(dlg, ED_PSK);

    let (id, codec, match_viewer_resolution) = match existing {
        Some(prev) => (prev.id.clone(), prev.codec, prev.match_viewer_resolution),
        None => (String::new(), default_codec, true),
    };

    Some(HostTarget {
        id,
        name,
        os,
        ip,
        lan_ip,
        port,
        codec,
        fps,
        bitrate_mbps,
        match_viewer_resolution,
        auth_psk,
    })
}

unsafe fn close_editor_modal(hwnd: HWND, rc: &Rc<RefCell<EditorModalState>>) {
    let parent = {
        let mut st = rc.borrow_mut();
        st.done = true;
        st.parent
    };
    // Re-enable owner BEFORE destroying modal so Windows never drops Launcher behind other apps!
    if !parent.is_null() && IsWindow(parent) != 0 {
        EnableWindow(parent, 1);
    }
    if IsWindow(hwnd) != 0 {
        DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn editor_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = &*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        let p = cs.lpCreateParams as *const RefCell<EditorModalState>;
        if !p.is_null() {
            (*p).borrow_mut().window_owns_rc = true;
        }
        return 0;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<EditorModalState>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let rc = Rc::from_raw(ptr);
        rc.borrow_mut().window_owns_rc = false;
        drop(rc);
        return DefWindowProcW(hwnd, msg, wp, lp);
    }

    // Clone an Rc handle so we never hold a Ref/RefMut borrow across any Win32 API call.
    Rc::increment_strong_count(ptr);
    let rc = Rc::from_raw(ptr);

    match msg {
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as i32;
            if id == ED_BTN_SAVE || id == IDOK {
                let (existing, default_codec) = {
                    let st = rc.borrow();
                    (st.existing.clone(), st.default_codec)
                };
                if let Some(target) =
                    editor_try_build_target(hwnd, existing.as_ref(), default_codec)
                {
                    rc.borrow_mut().saved = Some(target);
                    close_editor_modal(hwnd, &rc);
                }
                return 0;
            }
            if id == ED_BTN_CANCEL || id == IDCANCEL {
                close_editor_modal(hwnd, &rc);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_CLOSE => {
            close_editor_modal(hwnd, &rc);
            0
        }
        WM_DESTROY => {
            rc.borrow_mut().done = true;
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn show_host_editor_modal(
    parent: HWND,
    existing: Option<&HostTarget>,
    default_port: u16,
    default_codec: CodecChoice,
) -> Option<HostTarget> {
    let instance = GetModuleHandleW(null());
    let cls = wide("ComputerMirrorHostEditorModal");
    let wc = WNDCLASSW {
        hInstance: instance,
        hIcon: LoadIconW(instance, 1usize as _),
        lpszClassName: cls.as_ptr(),
        lpfnWndProc: Some(editor_wndproc),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_BTNFACE + 1) as _,
        ..Default::default()
    };
    RegisterClassW(&wc);

    let dpi = if !parent.is_null() {
        (GetDpiForWindow(parent) as i32).max(96)
    } else {
        let dc = GetDC(null_mut());
        let d = GetDeviceCaps(dc, LOGPIXELSX as i32).max(96);
        ReleaseDC(null_mut(), dc);
        d
    };

    let font = CreateFontW(
        -scale(13, dpi),
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        wide("Malgun Gothic").as_ptr(),
    );

    let state = Rc::new(RefCell::new(EditorModalState {
        existing: existing.cloned(),
        default_codec,
        parent,
        saved: None,
        done: false,
        window_owns_rc: true,
    }));

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: scale(430, dpi),
        bottom: scale(350, dpi),
    };
    AdjustWindowRectEx(&mut rc, style, 0, WS_EX_DLGMODALFRAME);
    let ww = rc.right - rc.left;
    let wh = rc.bottom - rc.top;

    let work = monitor_work_area(parent);
    let mut prc = RECT::default();
    let (raw_x, raw_y) = if !parent.is_null() && GetWindowRect(parent, &mut prc) != 0 {
        (
            prc.left + ((prc.right - prc.left) - ww) / 2,
            prc.top + ((prc.bottom - prc.top) - wh) / 2,
        )
    } else {
        (
            work.left + ((work.right - work.left) - ww) / 2,
            work.top + ((work.bottom - work.top) - wh) / 2,
        )
    };
    let x = raw_x.clamp(work.left, (work.right - ww).max(work.left));
    let y = raw_y.clamp(work.top, (work.bottom - wh).max(work.top));

    let title = if existing.is_some() {
        tr("Edit Host · Computer Mirror", "호스트 편집 · Computer Mirror")
    } else {
        tr("Add New Host · Computer Mirror", "새 호스트 추가 · Computer Mirror")
    };

    // Pass cloned Rc pointer for WM_CREATE -> owned by window until WM_NCDESTROY.
    let window_state_ptr = Rc::into_raw(Rc::clone(&state));
    let dlg = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        cls.as_ptr(),
        wide(title).as_ptr(),
        style,
        x,
        y,
        ww,
        wh,
        parent,
        null_mut(),
        instance,
        window_state_ptr as *const _,
    );
    if dlg.is_null() {
        if state.borrow().window_owns_rc {
            state.borrow_mut().window_owns_rc = false;
            let _ = Rc::from_raw(window_state_ptr);
        }
        if !font.is_null() {
            DeleteObject(font as _);
        }
        return None;
    }

    let add_label = |text: &str, lx: i32, ly: i32, lw: i32, lh: i32| {
        let h = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE,
            scale(lx, dpi),
            scale(ly, dpi),
            scale(lw, dpi),
            scale(lh, dpi),
            dlg,
            null_mut(),
            instance,
            null(),
        );
        SendMessageW(h, WM_SETFONT, font as WPARAM, 1);
    };

    let add_edit = |id: i32, text: &str, ex: i32, ey: i32, ew: i32, eh: i32, extra_style: u32| {
        let h = CreateWindowExW(
            WS_EX_CLIENTEDGE,
            wide("EDIT").as_ptr(),
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32 | extra_style,
            scale(ex, dpi),
            scale(ey, dpi),
            scale(ew, dpi),
            scale(eh, dpi),
            dlg,
            id as _,
            instance,
            null(),
        );
        SendMessageW(h, WM_SETFONT, font as WPARAM, 1);
        h
    };

    let cur_name = existing.map(|t| t.name.as_str()).unwrap_or("");
    let cur_os = existing.map(|t| t.os.as_str()).unwrap_or("Windows");
    let cur_ip = existing.map(|t| t.ip.to_string()).unwrap_or_default();
    let cur_lan = existing
        .and_then(|t| t.lan_ip)
        .map(|ip| ip.to_string())
        .unwrap_or_default();
    let cur_port = existing.map(|t| t.port).unwrap_or(default_port).to_string();
    let cur_fps = existing.map(|t| t.fps).unwrap_or(60).to_string();
    let cur_br = existing.map(|t| t.bitrate_mbps).unwrap_or(20).to_string();
    let cur_psk = existing.map(|t| t.auth_psk.as_str()).unwrap_or("");

    add_label(tr("Host Name", "호스트 이름 (Name)"), 20, 18, 130, 22);
    let h_name = add_edit(ED_NAME, cur_name, 160, 14, 248, 26, 0);

    add_label(tr("Operating System", "운영체제 (OS)"), 20, 56, 130, 22);
    let h_os = CreateWindowExW(
        0,
        wide("COMBOBOX").as_ptr(),
        null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | CBS_DROPDOWNLIST as u32 | WS_VSCROLL,
        scale(160, dpi),
        scale(52, dpi),
        scale(248, dpi),
        scale(160, dpi),
        dlg,
        ED_OS as _,
        instance,
        null(),
    );
    SendMessageW(h_os, WM_SETFONT, font as WPARAM, 1);
    let mut selected_idx = 0usize;
    let mut has_custom = true;
    for (idx, preset) in OS_PRESETS.iter().enumerate() {
        SendMessageW(h_os, CB_ADDSTRING, 0, wide(preset).as_ptr() as LPARAM);
        if preset.eq_ignore_ascii_case(cur_os) {
            selected_idx = idx;
            has_custom = false;
        }
    }
    if has_custom && !cur_os.is_empty() {
        SendMessageW(h_os, CB_ADDSTRING, 0, wide(cur_os).as_ptr() as LPARAM);
        selected_idx = OS_PRESETS.len();
    }
    SendMessageW(h_os, CB_SETCURSEL, selected_idx, 0);

    add_label(tr("Host IP (Required)", "호스트 IP (필수)"), 20, 96, 130, 22);
    add_edit(ED_IP, &cur_ip, 160, 92, 248, 26, 0);

    add_label(tr("Direct LAN IP (Opt.)", "LAN 직결 IP (선택)"), 20, 134, 130, 22);
    add_edit(ED_LAN_IP, &cur_lan, 160, 130, 248, 26, 0);

    add_label(tr("Port / FPS / Mbps", "포트 / FPS / Mbps"), 20, 174, 130, 22);
    add_edit(ED_PORT, &cur_port, 160, 170, 92, 26, ES_NUMBER as u32);
    add_edit(ED_FPS, &cur_fps, 262, 170, 66, 26, ES_NUMBER as u32);
    add_edit(ED_BITRATE, &cur_br, 338, 170, 70, 26, ES_NUMBER as u32);

    add_label(tr("Password PSK (Opt.)", "비밀번호 PSK (선택)"), 20, 214, 130, 22);
    add_edit(ED_PSK, cur_psk, 160, 210, 248, 26, ES_PASSWORD as u32);

    add_label(
        tr(
            "Enter a password only if auth_psk is configured on the host. (HMAC-SHA256)",
            "호스트에 auth_psk가 설정된 경우에만 비밀번호를 입력해 주세요. (HMAC-SHA256)",
        ),
        20,
        248,
        390,
        34,
    );

    let h_save = CreateWindowExW(
        0,
        wide("BUTTON").as_ptr(),
        wide(tr("Save", "저장")).as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
        scale(214, dpi),
        scale(298, dpi),
        scale(92, dpi),
        scale(32, dpi),
        dlg,
        ED_BTN_SAVE as _,
        instance,
        null(),
    );
    SendMessageW(h_save, WM_SETFONT, font as WPARAM, 1);

    let h_cancel = CreateWindowExW(
        0,
        wide("BUTTON").as_ptr(),
        wide(tr("Cancel", "취소")).as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
        scale(316, dpi),
        scale(298, dpi),
        scale(92, dpi),
        scale(32, dpi),
        dlg,
        ED_BTN_CANCEL as _,
        instance,
        null(),
    );
    SendMessageW(h_cancel, WM_SETFONT, font as WPARAM, 1);

    if !parent.is_null() {
        EnableWindow(parent, 0);
    }
    ShowWindow(dlg, SW_SHOW);
    SetFocus(h_name);

    let mut msg = MSG::default();
    while !state.borrow().done && IsWindow(dlg) != 0 {
        let r = GetMessageW(&mut msg, null_mut(), 0, 0);
        if r <= 0 {
            if r == 0 {
                PostQuitMessage(msg.wParam as i32);
            }
            break;
        }
        if msg.message == WM_KEYDOWN {
            match msg.wParam as u16 {
                VK_ESCAPE => {
                    // Let an open OS combobox dropdown close first before closing the dialog!
                    if SendMessageW(h_os, CB_GETDROPPEDSTATE, 0, 0) != 0 {
                        SendMessageW(h_os, CB_SHOWDROPDOWN, 0, 0);
                    } else {
                        SendMessageW(dlg, WM_CLOSE, 0, 0);
                    }
                    continue;
                }
                VK_RETURN => {
                    if SendMessageW(h_os, CB_GETDROPPEDSTATE, 0, 0) != 0 {
                        SendMessageW(h_os, CB_SHOWDROPDOWN, 0, 0);
                        continue;
                    }
                    if GetFocus() == h_cancel {
                        SendMessageW(dlg, WM_COMMAND, ED_BTN_CANCEL as usize, 0);
                    } else {
                        SendMessageW(dlg, WM_COMMAND, ED_BTN_SAVE as usize, 0);
                    }
                    continue;
                }
                _ => {}
            }
        }
        if IsDialogMessageW(dlg, &msg) == 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if !parent.is_null() && IsWindow(parent) != 0 {
        EnableWindow(parent, 1);
    }
    if IsWindow(dlg) != 0 {
        DestroyWindow(dlg);
    }
    // Delete HFONT strictly AFTER DestroyWindow so no live child control references a freed font.
    if !font.is_null() {
        DeleteObject(font as _);
    }
    if !parent.is_null() && IsWindow(parent) != 0 {
        SetForegroundWindow(parent);
        SetFocus(parent);
    }

    let result = state.borrow_mut().saved.take();
    result
}

pub fn choose(cfg: &mut AppConfig, cfg_path: Option<&Path>) -> Option<usize> {
    loop {
        match run_launcher_once(cfg, cfg_path) {
            LauncherExit::Connect(idx) => return Some(idx),
            LauncherExit::Reload => continue,
            LauncherExit::Closed => return None,
        }
    }
}

enum LauncherExit {
    Connect(usize),
    Reload,
    Closed,
}

fn persist_targets_cleanly(targets: &[HostTarget], cfg_path: Option<&Path>) -> std::io::Result<()> {
    // Load ONLY file-backed settings so COMPUTER_MIRROR_PSK env secrets are never persisted to disk!
    let mut disk_cfg = AppConfig::load_file_only(cfg_path);
    disk_cfg.targets = targets.to_vec();
    disk_cfg.save(cfg_path)?;
    Ok(())
}

fn persist_language_cleanly(lang_code: &str, cfg_path: Option<&Path>) -> std::io::Result<()> {
    let mut disk_cfg = AppConfig::load_file_only(cfg_path);
    disk_cfg.language = lang_code.to_owned();
    disk_cfg.save(cfg_path)?;
    Ok(())
}

unsafe fn show_launcher_rescue_menu(
    hwnd: HWND,
    row_idx: usize,
    target: &HostTarget,
    global_rescue_psk: &str,
) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let items: &[(u32, Option<&str>)] = &[
        (
            CMD_LAUNCHER_RESCUE_STATUS,
            Some(tr(
                "🔍 Host Status Diagnostics (Rescue Ping)",
                "🔍 호스트 상태 진단 (Rescue Ping)",
            )),
        ),
        (0, None),
        (
            CMD_LAUNCHER_RESCUE_RESTART,
            Some(tr(
                "🔄 Restart Host (Quick Recovery · Keep Apps)",
                "🔄 호스트 재시작 (빠른 복구 · 작업 유지)",
            )),
        ),
        (0, None),
        (
            CMD_LAUNCHER_RESCUE_REBOOT,
            Some(tr(
                "⏻ Remote OS Reboot (Graceful)",
                "⏻ 원격 OS 재부팅 (안전 재부팅)",
            )),
        ),
        (
            CMD_LAUNCHER_RESCUE_FORCE_REBOOT,
            Some(tr(
                "⚡ Remote OS Force Reboot (When Frozen)",
                "⚡ 원격 OS 강제 재부팅 (먹통/프리징 시)",
            )),
        ),
    ];
    for &(id, label) in items {
        if let Some(text) = label {
            let w = wide(text);
            AppendMenuW(menu, MF_STRING, id as usize, w.as_ptr());
        } else {
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
        }
    }

    let btn = GetDlgItem(hwnd, (RESCUE_BTN_BASE + row_idx as u32) as i32);
    let mut rc = RECT::default();
    let (px, py) = if !btn.is_null() && GetWindowRect(btn, &mut rc) != 0 {
        (rc.left, rc.bottom + 2)
    } else {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt);
        (pt.x, pt.y)
    };

    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_NONOTIFY,
        px,
        py,
        0,
        hwnd,
        null(),
    ) as u32;
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);

    let op = match cmd {
        CMD_LAUNCHER_RESCUE_STATUS => RescueOp::StatusPing,
        CMD_LAUNCHER_RESCUE_RESTART => RescueOp::RestartHost,
        CMD_LAUNCHER_RESCUE_REBOOT => RescueOp::RebootGraceful,
        CMD_LAUNCHER_RESCUE_FORCE_REBOOT => RescueOp::RebootForce,
        _ => return,
    };

    if op.is_mutating() {
        let (title, prompt, icon) = match op {
            RescueOp::RestartHost => (
                tr("Confirm Host Restart", "호스트 재시작 확인"),
                if is_korean() {
                    format!(
                        "'{}' ({})의 ComputerMirrorHost 워커를 원격 재시작할까요?\n\n열려 있는 OS 프로그램은 유지되며 2~5초 뒤 다시 연결할 수 있습니다.",
                        target.name, target.ip
                    )
                } else {
                    format!(
                        "Remotely restart ComputerMirrorHost on '{}' ({})?\n\nOpen apps will stay running and you can reconnect in 2–5 seconds.",
                        target.name, target.ip
                    )
                },
                MB_ICONQUESTION,
            ),
            RescueOp::RebootGraceful => (
                tr("Confirm Remote OS Reboot", "원격 OS 재부팅 확인"),
                if is_korean() {
                    format!(
                        "'{}' ({}) PC를 원격으로 재부팅할까요?\n\n저장하지 않은 작업은 손실될 수 있으며, 부팅 완료(약 30~90초) 후 다시 접속할 수 있습니다.",
                        target.name, target.ip
                    )
                } else {
                    format!(
                        "Remotely reboot '{}' ({})?\n\nUnsaved work may be lost. You can reconnect once booting finishes (about 30–90 seconds).",
                        target.name, target.ip
                    )
                },
                MB_ICONWARNING,
            ),
            RescueOp::RebootForce => (
                tr("Remote Force Reboot Warning", "원격 OS 강제 재부팅 경고"),
                if is_korean() {
                    format!(
                        "'{}' ({}) PC를 지금 즉시 강제 재부팅할까요?\n\n[주의] 응답 없는 앱/CUDA 작업을 기다리지 않고 즉시 재부팅합니다.\n저장되지 않은 모든 작업이 손실됩니다. 계속하시겠습니까?",
                        target.name, target.ip
                    )
                } else {
                    format!(
                        "Force-reboot '{}' ({}) immediately?\n\n[Warning] Reboots immediately without waiting for unresponsive apps or GPU jobs.\nAll unsaved work will be lost. Continue?",
                        target.name, target.ip
                    )
                },
                MB_ICONWARNING,
            ),
            RescueOp::StatusPing => unreachable!(),
        };
        let ans = MessageBoxW(
            hwnd,
            wide(&prompt).as_ptr(),
            wide(title).as_ptr(),
            MB_YESNO | icon | MB_DEFBUTTON2,
        );
        if ans != IDYES {
            return;
        }
    }

    let psk = target.effective_psk(global_rescue_psk);
    let res = send_rescue_with_fallback(
        target.ip,
        target.lan_ip,
        target.port,
        op,
        psk,
        Duration::from_millis(2200),
    );
    match res {
        Ok((resp, rtt_ms, used_ip)) => {
            if op == RescueOp::StatusPing {
                let body = format_status_report(&target.name, used_ip, rtt_ms, &resp);
                let icon = if resp.status == RescueStatus::Ok {
                    MB_ICONINFORMATION
                } else {
                    MB_ICONWARNING
                };
                MessageBoxW(
                    hwnd,
                    wide(&body).as_ptr(),
                    wide(tr(
                        "Host Status Diagnostics (Out-of-Band Rescue)",
                        "호스트 상태 진단 (Out-of-Band Rescue)",
                    ))
                    .as_ptr(),
                    MB_OK | icon,
                );
            } else if resp.status == RescueStatus::Ok {
                let extra = match op {
                    RescueOp::RestartHost => tr(
                        "\n\nReconnect once the host card turns online in 2–5 seconds.",
                        "\n\n2~5초 뒤 호스트 카드가 온라인으로 바뀌면 다시 연결해 주세요.",
                    ),
                    RescueOp::RebootGraceful | RescueOp::RebootForce => tr(
                        "\n\nThe host card will show online automatically after reboot (30–90 seconds).",
                        "\n\n부팅이 완료되면(약 30~90초) 호스트 카드가 자동으로 온라인 표시됩니다.",
                    ),
                    RescueOp::StatusPing => "",
                };
                let body = if is_korean() {
                    format!(
                        "{} 명령이 '{}' ({})에 정상 전달되었습니다. (RTT {rtt_ms} ms)\n\n응답: {}{extra}",
                        op.label(),
                        target.name,
                        used_ip,
                        resp.message
                    )
                } else {
                    format!(
                        "{} command sent to '{}' ({}). (RTT {rtt_ms} ms)\n\nResponse: {}{extra}",
                        op.label(),
                        target.name,
                        used_ip,
                        resp.message
                    )
                };
                MessageBoxW(
                    hwnd,
                    wide(&body).as_ptr(),
                    wide(tr("Remote Rescue Sent", "원격 복구 명령 전달 완료")).as_ptr(),
                    MB_OK | MB_ICONINFORMATION,
                );
            } else {
                let body = if is_korean() {
                    format!(
                        "'{}' ({})에서 {} 요청이 거부되었습니다.\n\n상태: {:?} ({})\n사유: {}",
                        target.name,
                        used_ip,
                        op.label(),
                        resp.status,
                        resp.status.label(),
                        resp.message
                    )
                } else {
                    format!(
                        "{} request was rejected by '{}' ({}).\n\nStatus: {:?} ({})\nReason: {}",
                        op.label(),
                        target.name,
                        used_ip,
                        resp.status,
                        resp.status.label(),
                        resp.message
                    )
                };
                MessageBoxW(
                    hwnd,
                    wide(&body).as_ptr(),
                    wide(tr("Remote Rescue Rejected", "원격 복구 거부됨")).as_ptr(),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
        Err(e) => {
            let msg = if is_korean() {
                format!("'{}' ({}) {} 실패:\n\n{e}", target.name, target.ip, op.label())
            } else {
                format!("{} failed for '{}' ({}):\n\n{e}", op.label(), target.name, target.ip)
            };
            error_owned(hwnd, &msg);
        }
    }
}

fn run_launcher_once(cfg: &mut AppConfig, cfg_path: Option<&Path>) -> LauncherExit {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(null());
        let class = wide("ComputerMirrorV2Launcher");
        let wc = WNDCLASSW {
            hInstance: instance,
            hIcon: LoadIconW(instance, 1usize as _),
            lpszClassName: class.as_ptr(),
            lpfnWndProc: Some(events),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_WINDOW + 1) as _,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let dc = GetDC(null_mut());
        let dpi = GetDeviceCaps(dc, LOGPIXELSX as i32).max(96);
        ReleaseDC(null_mut(), dc);

        let remote_indices = cfg.remote_target_indices();
        let visible_indices: Vec<usize> = remote_indices
            .iter()
            .copied()
            .take(MAX_VISIBLE_TARGETS)
            .collect();
        let visible_targets: Vec<HostTarget> = visible_indices
            .iter()
            .map(|&i| cfg.targets[i].clone())
            .collect();
        let visible_count = visible_targets.len();

        let state = Arc::new(LauncherState {
            targets: visible_targets.clone(),
            total_target_count: remote_indices.len(),
            pings: Mutex::new(vec![HostBadge::Checking; visible_count]),
            choice: AtomicI32::new(-1),
            pending_action: Mutex::new(None),
            closed: AtomicBool::new(false),
            hwnd: Mutex::new(None),
        });

        let add_btn_y = if visible_count == 0 {
            220
        } else {
            92 + (visible_count as i32) * 80 + 6
        };
        let client_h = add_btn_y + 82;

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let mut bounds = RECT {
            left: 0,
            top: 0,
            right: scale(544, dpi),
            bottom: scale(client_h, dpi),
        };
        AdjustWindowRectEx(&mut bounds, style, 0, 0);
        let ww = bounds.right - bounds.left;
        let wh = bounds.bottom - bounds.top;
        let work = monitor_work_area(null_mut());
        let x = (work.left + ((work.right - work.left) - ww) / 2).max(work.left);
        let y = (work.top + ((work.bottom - work.top) - wh) / 2).max(work.top);

        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("Computer Mirror v2").as_ptr(),
            style,
            x,
            y,
            ww,
            wh,
            null_mut(),
            null_mut(),
            instance,
            Arc::as_ptr(&state) as *const _,
        );
        if hwnd.is_null() {
            return LauncherExit::Closed;
        }
        *state.hwnd.lock().unwrap() = Some(hwnd as usize);

        for (i, t) in visible_targets.iter().enumerate() {
            let y_pos = 92 + (i as i32) * 80;
            CreateWindowExW(
                0,
                wide("BUTTON").as_ptr(),
                wide(&t.name).as_ptr(),
                WS_VISIBLE | WS_CHILD | WS_TABSTOP | BS_OWNERDRAW as u32,
                scale(24, dpi),
                scale(y_pos, dpi),
                scale(364, dpi),
                scale(72, dpi),
                hwnd,
                (BASE_BTN_ID + i as u32) as _,
                instance,
                null(),
            );
            CreateWindowExW(
                0,
                wide("BUTTON").as_ptr(),
                wide(tr("Rescue", "복구")).as_ptr(),
                WS_VISIBLE | WS_CHILD | WS_TABSTOP | BS_OWNERDRAW as u32,
                scale(396, dpi),
                scale(y_pos + 18, dpi),
                scale(38, dpi),
                scale(36, dpi),
                hwnd,
                (RESCUE_BTN_BASE + i as u32) as _,
                instance,
                null(),
            );
            CreateWindowExW(
                0,
                wide("BUTTON").as_ptr(),
                wide(tr("Edit", "편집")).as_ptr(),
                WS_VISIBLE | WS_CHILD | WS_TABSTOP | BS_OWNERDRAW as u32,
                scale(440, dpi),
                scale(y_pos + 18, dpi),
                scale(38, dpi),
                scale(36, dpi),
                hwnd,
                (EDIT_BTN_BASE + i as u32) as _,
                instance,
                null(),
            );
            CreateWindowExW(
                0,
                wide("BUTTON").as_ptr(),
                wide(tr("Delete", "삭제")).as_ptr(),
                WS_VISIBLE | WS_CHILD | WS_TABSTOP | BS_OWNERDRAW as u32,
                scale(484, dpi),
                scale(y_pos + 18, dpi),
                scale(38, dpi),
                scale(36, dpi),
                hwnd,
                (DEL_BTN_BASE + i as u32) as _,
                instance,
                null(),
            );
        }

        CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide(tr("Language", "언어")).as_ptr(),
            WS_VISIBLE | WS_CHILD | WS_TABSTOP | BS_OWNERDRAW as u32,
            scale(296, dpi),
            scale(42, dpi),
            scale(64, dpi),
            scale(36, dpi),
            hwnd,
            BTN_LANG_TOGGLE as _,
            instance,
            null(),
        );

        CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide("AI Dive").as_ptr(),
            WS_VISIBLE | WS_CHILD | WS_TABSTOP | BS_OWNERDRAW as u32,
            scale(368, dpi),
            scale(42, dpi),
            scale(152, dpi),
            scale(36, dpi),
            hwnd,
            BTN_AI_DIVE as _,
            instance,
            null(),
        );

        CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide(tr("+ Add Host", "+ 호스트 추가")).as_ptr(),
            WS_VISIBLE | WS_CHILD | WS_TABSTOP | BS_OWNERDRAW as u32,
            scale(24, dpi),
            scale(add_btn_y, dpi),
            scale(496, dpi),
            scale(42, dpi),
            hwnd,
            BTN_ADD_HOST as _,
            instance,
            null(),
        );

        ShowWindow(hwnd, SW_SHOW);
        if visible_count > 0 {
            SetFocus(GetDlgItem(hwnd, BASE_BTN_ID as i32));
        } else {
            SetFocus(GetDlgItem(hwnd, BTN_ADD_HOST as i32));
        }

        // Background non-blocking parallel probe for online/RTT & Rescue-only badges.
        let global_rescue_psk_for_probe = cfg.effective_rescue_psk().to_owned();
        for (i, target) in visible_targets.iter().cloned().enumerate() {
            let probe_state = state.clone();
            let rescue_psk_owned = target
                .effective_psk(&global_rescue_psk_for_probe)
                .to_owned();
            std::thread::spawn(move || {
                let probe_once = |t: &HostTarget| -> HostBadge {
                    if let Some(ms) = t
                        .lan_ip
                        .and_then(|lan| probe_host_rtt(lan, t.port, Duration::from_millis(120)))
                        .or_else(|| probe_host_rtt(t.ip, t.port, Duration::from_millis(350)))
                    {
                        return HostBadge::Online(ms);
                    }
                    // Host worker did not answer UDP 48761 -> probe Out-of-Band Rescue (UDP 48763)!
                    if let Some((_, rtt, _)) = probe_rescue_status(
                        t.ip,
                        t.lan_ip,
                        t.port,
                        &rescue_psk_owned,
                        Duration::from_millis(450),
                    ) {
                        return HostBadge::RescueOnly(rtt);
                    }
                    HostBadge::Offline
                };
                let publish = |badge: HostBadge| {
                    if let Some(slot) = probe_state.pings.lock().unwrap().get_mut(i) {
                        *slot = badge;
                    }
                    let guard = probe_state.hwnd.lock().unwrap();
                    if let Some(raw_hwnd) = *guard {
                        PostMessageW(raw_hwnd as HWND, WM_APP_PING_DONE, 0, 0);
                    }
                };

                let mut best = probe_once(&target);
                publish(best);
                if let HostBadge::Online(mut best_ms) = best {
                    for _ in 0..2 {
                        for _ in 0..2 {
                            if probe_state.closed.load(Ordering::Acquire) {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(60));
                        }
                        if let HostBadge::Online(ms) = probe_once(&target) {
                            best_ms = best_ms.min(ms);
                            best = HostBadge::Online(best_ms);
                            publish(best);
                        }
                    }
                }

                loop {
                    for _ in 0..30 {
                        if probe_state.closed.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    let badge = probe_once(&target);
                    publish(badge);
                }
            });
        }

        let mut reload_requested = false;
        let mut msg = MSG::default();
        let count = visible_count as u32;

        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.message == WM_APP_ACTION {
                let action = state.pending_action.lock().unwrap().take();
                match action {
                    Some(PendingUiAction::Add) => {
                        if remote_indices.len() >= MAX_VISIBLE_TARGETS {
                            let msg = if is_korean() {
                                format!(
                                    "런처에는 최대 {MAX_VISIBLE_TARGETS}대까지 호스트를 표시할 수 있습니다.\n기존 호스트를 삭제하거나 computer-mirror.toml에서 관리해 주세요."
                                )
                            } else {
                                format!(
                                    "The launcher can display up to {MAX_VISIBLE_TARGETS} hosts.\nDelete an existing host or manage entries in computer-mirror.toml."
                                )
                            };
                            error_owned(hwnd, &msg);
                        } else if let Some(mut new_t) =
                            show_host_editor_modal(hwnd, None, cfg.video_port, cfg.codec)
                        {
                            new_t.id = slugify_id(&new_t.name, &cfg.targets);
                            cfg.targets.push(new_t);
                            if let Err(e) = persist_targets_cleanly(&cfg.targets, cfg_path) {
                                let msg = if is_korean() {
                                    format!("설정 저장 실패:\n{e}")
                                } else {
                                    format!("Failed to save settings:\n{e}")
                                };
                                error_owned(hwnd, &msg);
                            }
                            if IsWindow(hwnd) != 0 {
                                reload_requested = true;
                                DestroyWindow(hwnd);
                            }
                        }
                    }
                    Some(PendingUiAction::Edit(row_idx)) => {
                        if let Some(&idx) = visible_indices.get(row_idx) {
                            if let Some(existing) = cfg.targets.get(idx).cloned() {
                                if let Some(updated) = show_host_editor_modal(
                                    hwnd,
                                    Some(&existing),
                                    cfg.video_port,
                                    cfg.codec,
                                ) {
                                    cfg.targets[idx] = updated;
                                    if let Err(e) = persist_targets_cleanly(&cfg.targets, cfg_path)
                                    {
                                        let msg = if is_korean() {
                                            format!("설정 저장 실패:\n{e}")
                                        } else {
                                            format!("Failed to save settings:\n{e}")
                                        };
                                        error_owned(hwnd, &msg);
                                    }
                                    if IsWindow(hwnd) != 0 {
                                        reload_requested = true;
                                        DestroyWindow(hwnd);
                                    }
                                }
                            }
                        }
                    }
                    Some(PendingUiAction::Delete(row_idx)) => {
                        if let Some(&idx) = visible_indices.get(row_idx) {
                            if let Some(target) = cfg.targets.get(idx) {
                                let prompt = if is_korean() {
                                    format!(
                                        "'{}' ({}) 호스트를 목록에서 삭제할까요?",
                                        target.name, target.ip
                                    )
                                } else {
                                    format!(
                                        "Remove host '{}' ({}) from the list?",
                                        target.name, target.ip
                                    )
                                };
                                let res = MessageBoxW(
                                    hwnd,
                                    wide(&prompt).as_ptr(),
                                    wide(tr("Delete Host", "호스트 삭제")).as_ptr(),
                                    MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                                );
                                if res == IDYES {
                                    cfg.targets.remove(idx);
                                    if let Err(e) = persist_targets_cleanly(&cfg.targets, cfg_path)
                                    {
                                        let msg = if is_korean() {
                                            format!("설정 저장 실패:\n{e}")
                                        } else {
                                            format!("Failed to save settings:\n{e}")
                                        };
                                        error_owned(hwnd, &msg);
                                    }
                                    if IsWindow(hwnd) != 0 {
                                        reload_requested = true;
                                        DestroyWindow(hwnd);
                                    }
                                }
                            }
                        }
                    }
                    Some(PendingUiAction::ToggleLanguage) => {
                        let next_code = if is_korean() { "en" } else { "ko" };
                        set_lang_setting(next_code);
                        cfg.language = next_code.to_owned();
                        let _ = persist_language_cleanly(next_code, cfg_path);
                        if IsWindow(hwnd) != 0 {
                            reload_requested = true;
                            DestroyWindow(hwnd);
                        }
                    }
                    Some(PendingUiAction::Rescue(row_idx)) => {
                        if let Some(&idx) = visible_indices.get(row_idx) {
                            if let Some(target) = cfg.targets.get(idx) {
                                show_launcher_rescue_menu(
                                    hwnd,
                                    row_idx,
                                    target,
                                    cfg.effective_rescue_psk(),
                                );
                            }
                        }
                    }
                    Some(PendingUiAction::LaunchAiDive) => {
                        let mut wr = RECT::default();
                        let src_rect = if GetWindowRect(hwnd, &mut wr) != 0 {
                            Some((
                                wr.left,
                                wr.top,
                                (wr.right - wr.left).max(120),
                                (wr.bottom - wr.top).max(60),
                            ))
                        } else {
                            None
                        };
                        let off: u32 = 1;
                        let on: u32 = 0;
                        let _ = DwmSetWindowAttribute(
                            hwnd,
                            DWMWA_TRANSITIONS_FORCEDISABLED,
                            (&off as *const u32).cast(),
                            std::mem::size_of::<u32>() as u32,
                        );
                        ShowWindow(hwnd, SW_MINIMIZE);
                        let _ = DwmSetWindowAttribute(
                            hwnd,
                            DWMWA_TRANSITIONS_FORCEDISABLED,
                            (&on as *const u32).cast(),
                            std::mem::size_of::<u32>() as u32,
                        );
                        computer_mirror::dive_runtime::activate_embedded_dive(
                            src_rect,
                            Some(hwnd as usize),
                            false,
                        );
                    }
                    None => {}
                }
                continue;
            }

            if msg.message == WM_KEYDOWN {
                let id = GetDlgCtrlID(GetFocus()) as u32;
                match msg.wParam as u16 {
                    VK_ESCAPE => {
                        DestroyWindow(hwnd);
                        continue;
                    }
                    VK_UP if count > 0 => {
                        let cur = if id >= BASE_BTN_ID && id < BASE_BTN_ID + count {
                            id - BASE_BTN_ID
                        } else {
                            0
                        };
                        let prev = if cur == 0 { count - 1 } else { cur - 1 };
                        SetFocus(GetDlgItem(hwnd, (BASE_BTN_ID + prev) as i32));
                        continue;
                    }
                    VK_DOWN if count > 0 => {
                        let cur = if id >= BASE_BTN_ID && id < BASE_BTN_ID + count {
                            id - BASE_BTN_ID
                        } else {
                            count - 1
                        };
                        let next = (cur + 1) % count;
                        SetFocus(GetDlgItem(hwnd, (BASE_BTN_ID + next) as i32));
                        continue;
                    }
                    VK_RETURN
                        if (id >= BASE_BTN_ID && id < BASE_BTN_ID + count)
                            || (id >= RESCUE_BTN_BASE && id < RESCUE_BTN_BASE + count)
                            || (id >= EDIT_BTN_BASE && id < EDIT_BTN_BASE + count)
                            || (id >= DEL_BTN_BASE && id < DEL_BTN_BASE + count)
                            || id == BTN_ADD_HOST
                            || id == BTN_AI_DIVE
                            || id == BTN_LANG_TOGGLE =>
                    {
                        SendMessageW(hwnd, WM_COMMAND, id as usize, 0);
                        continue;
                    }
                    _ => {}
                }
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Always destroy launcher HWND before dropping `state` (prevents GWLP_USERDATA UAF on WM_QUIT).
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
        state.closed.store(true, Ordering::Release);
        *state.hwnd.lock().unwrap() = None;

        if reload_requested {
            return LauncherExit::Reload;
        }
        let picked = state.choice.load(Ordering::Relaxed);
        if picked >= 0 {
            if let Some(&real_idx) = visible_indices.get(picked as usize) {
                return LauncherExit::Connect(real_idx);
            }
        }
        LauncherExit::Closed
    }
}
