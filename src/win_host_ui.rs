//! Windows System Tray UI, Privacy Curtain (`WDA_EXCLUDEFROMCAPTURE`),
//! Single-Instance Guard, and Auto-Lock (`LockWorkStation`) for Computer Mirror v2.0 Host.
//!
//! - Runs completely headless without a console window, living cleanly in the Windows System Tray.
//! - Black Privacy Curtain covers all physical monitors with pure black while `WDA_EXCLUDEFROMCAPTURE`
//!   tells Windows DWM to exclude the curtain from DXGI Desktop Duplication — so remote viewers
//!   capture the real desktop at full speed while anyone in front of the host sees pure black!
//! - Includes emergency local unblank hotkey (`Ctrl+Alt+Shift+P`), automatic unblank on disconnect/exit,
//!   and optional `LockWorkStation()` on remote disconnect.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM,
    LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{CreateMutexW, OpenMutexW};

const MUTEX_SYNCHRONIZE: u32 = 0x0010_0000;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_APP_TRAY: u32 = WM_APP + 100;
const WM_APP_UPDATE_UI: u32 = WM_APP + 101;
const WM_APP_QUIT: u32 = WM_APP + 102;

const TRAY_ICON_ID: u32 = 1;
const CURTAIN_TIMER_ID: usize = 7;
const EMERGENCY_HOTKEY_ID: i32 = 0x434D; // Ctrl+Alt+Shift+P -> immediately reveals physical screen

const CMD_TRAY_PRIVACY: u32 = 2001;
const CMD_TRAY_LOCK: u32 = 2002;
const CMD_TRAY_AUDIO: u32 = 2005;
const CMD_TRAY_OPEN_RECV: u32 = 2006;
const CMD_TRAY_OPEN_LOG: u32 = 2003;
const CMD_TRAY_EXIT: u32 = 2004;

#[link(name = "kernel32")]
extern "system" {
    fn AttachConsole(dwProcessId: u32) -> i32;
    fn GetStdHandle(nStdHandle: u32) -> HANDLE;
    fn GetFileType(hFile: HANDLE) -> u32;
}

const STD_OUTPUT_HANDLE_ID: u32 = (-11i32) as u32;
const FILE_TYPE_UNKNOWN_VAL: u32 = 0;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Attaches stdout/stderr to parent PowerShell/cmd console for CLI flags (`--probe-hw`, `--loopback-test`)
/// when built with `windows_subsystem = "windows"`. Preserves redirected pipe/file stdout cleanly.
pub fn attach_parent_console_if_needed() {
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE_ID);
        let needs_attach =
            h.is_null() || h == INVALID_HANDLE_VALUE || GetFileType(h) == FILE_TYPE_UNKNOWN_VAL;
        if needs_attach {
            let _ = AttachConsole(u32::MAX); // ATTACH_PARENT_PROCESS = (DWORD)-1
        }
    }
}

/// Locks the Windows workstation immediately (`Win+L` equivalent).
/// Works safely in both standard user mode and `SYSTEM` service mode.
pub fn lock_workstation() -> bool {
    crate::win_service::lock_active_session_workstation()
}

/// Ensures only one `ComputerMirrorHost.exe` instance runs (coordinating between
/// the `SYSTEM` Windows Service worker and interactive user tray launches).
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    pub fn acquire() -> Option<Self> {
        Self::acquire_for_mode(crate::win_service::is_service_or_system_context())
    }

    pub fn acquire_for_mode(service_worker: bool) -> Option<Self> {
        unsafe {
            let global_name = wide("Global\\ComputerMirrorHostV2");
            if service_worker {
                let h = CreateMutexW(null(), 0, global_name.as_ptr());
                if h.is_null() {
                    return None;
                }
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(h);
                    return None;
                }
                return Some(Self { handle: h });
            }

            // In interactive user tray mode, yield cleanly if the SYSTEM service worker is active.
            let existing = OpenMutexW(MUTEX_SYNCHRONIZE, 0, global_name.as_ptr());
            if !existing.is_null() {
                let _ = CloseHandle(existing);
                return None;
            }
            if GetLastError() == 5 {
                // ERROR_ACCESS_DENIED on Global mutex owned by SYSTEM -> service is active!
                return None;
            }

            let local_name = wide("Local\\ComputerMirrorHostV2");
            let h = CreateMutexW(null(), 0, local_name.as_ptr());
            if h.is_null() {
                return None;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(h);
                return None;
            }
            Some(Self { handle: h })
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Returns `%ProgramData%\ComputerMirror\host.log` in service/SYSTEM mode,
/// or `%LOCALAPPDATA%\ComputerMirror\host.log` in standard user mode.
pub fn host_log_path() -> PathBuf {
    if crate::win_service::is_service_or_system_context() {
        return crate::win_service::program_data_dir().join("host.log");
    }
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join("ComputerMirror");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("host.log")
}

/// Appends one line to `%LOCALAPPDATA%\ComputerMirror\host.log` AND writes to stderr.
pub fn host_log(msg: &str) {
    eprintln!("{msg}");
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(host_log_path())
    {
        let _ = writeln!(f, "{msg}");
    }
}

pub struct HostUiController {
    pub shutdown: AtomicBool,
    pub privacy_curtain: AtomicBool,
    pub lock_on_disconnect: AtomicBool,
    pub audio_enabled: Arc<AtomicBool>,
    session_active: AtomicBool,
    grace_hold: AtomicBool,
    curtain_supported: AtomicBool,
    service_worker: bool,
    tray_hwnd: AtomicU64,
    curtain_hwnd: AtomicU64,
    taskbar_created_msg: u32,
    bind_label: String,
    status_text: Mutex<String>,
}

impl HostUiController {
    pub fn spawn(
        bind_label: String,
        privacy_curtain: bool,
        lock_on_disconnect: bool,
        audio_enabled: bool,
        service_worker: bool,
    ) -> Arc<Self> {
        let taskbar_msg = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
        let ctrl = Arc::new(Self {
            shutdown: AtomicBool::new(false),
            privacy_curtain: AtomicBool::new(privacy_curtain),
            lock_on_disconnect: AtomicBool::new(lock_on_disconnect),
            audio_enabled: Arc::new(AtomicBool::new(audio_enabled)),
            session_active: AtomicBool::new(false),
            grace_hold: AtomicBool::new(false),
            curtain_supported: AtomicBool::new(false),
            service_worker,
            tray_hwnd: AtomicU64::new(0),
            curtain_hwnd: AtomicU64::new(0),
            taskbar_created_msg: taskbar_msg,
            bind_label: bind_label.clone(),
            status_text: Mutex::new(format!(
                "{} ({bind_label})",
                crate::i18n::tr("Idle", "대기 중")
            )),
        });

        let ui_ctrl = ctrl.clone();
        std::thread::spawn(move || unsafe {
            run_tray_thread(ui_ctrl);
        });
        ctrl
    }

    pub fn set_session_state(&self, active: bool, status: String) {
        self.session_active.store(active, Ordering::Release);
        if active {
            self.grace_hold.store(false, Ordering::Release);
        }
        *self.status_text.lock().unwrap() = status;
        self.notify_ui();
    }

    /// Keeps the black privacy curtain raised during a disconnect-lock grace window
    /// while waiting for an interrupted viewer to reconnect.
    pub fn set_grace_hold(&self, holding: bool, status: String) {
        self.grace_hold.store(holding, Ordering::Release);
        *self.status_text.lock().unwrap() = status;
        self.notify_ui();
    }

    pub fn set_policy(&self, privacy_curtain: bool, lock_on_disconnect: bool, audio_enabled: bool) {
        self.privacy_curtain.store(privacy_curtain, Ordering::Release);
        self.lock_on_disconnect.store(lock_on_disconnect, Ordering::Release);
        self.audio_enabled.store(audio_enabled, Ordering::Release);
        self.notify_ui();
    }

    pub fn notify_ui(&self) {
        let hwnd = self.tray_hwnd.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            unsafe {
                PostMessageW(hwnd, WM_APP_UPDATE_UI, 0, 0);
            }
        }
    }

    pub fn request_quit(&self) {
        self.shutdown.store(true, Ordering::Release);
        let hwnd = self.tray_hwnd.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            unsafe {
                PostMessageW(hwnd, WM_APP_QUIT, 0, 0);
            }
        }
    }

    fn should_show_curtain(&self) -> bool {
        (self.session_active.load(Ordering::Acquire) || self.grace_hold.load(Ordering::Acquire))
            && self.privacy_curtain.load(Ordering::Acquire)
            && !self.shutdown.load(Ordering::Acquire)
    }

    fn tooltip_text(&self) -> String {
        let st = self.status_text.lock().unwrap().clone();
        format!("Computer Mirror v2.0 · {st}")
    }
}

unsafe fn add_or_update_tray_icon(hwnd: HWND, ctrl: &HostUiController, add: bool) {
    if ctrl.service_worker {
        return;
    }
    let instance = GetModuleHandleW(null());
    let icon = {
        let app_ico = LoadIconW(instance, 1usize as _);
        if !app_ico.is_null() {
            app_ico
        } else {
            LoadIconW(null_mut(), IDI_APPLICATION)
        }
    };
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_APP_TRAY;
    nid.hIcon = icon;

    let tip_utf16: Vec<u16> = ctrl.tooltip_text().encode_utf16().take(127).collect();
    for (i, &ch) in tip_utf16.iter().enumerate() {
        nid.szTip[i] = ch;
    }
    Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid);
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

unsafe fn sync_curtain_visibility(tray_hwnd: HWND, ctrl: &HostUiController) {
    let curtain = ctrl.curtain_hwnd.load(Ordering::Acquire) as HWND;
    if curtain.is_null() {
        return;
    }
    if ctrl.should_show_curtain() {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(640);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(480);
        // Verify WDA_EXCLUDEFROMCAPTURE before showing so DXGI NEVER captures black!
        // Avoids unnecessary 2s DWM/Z-order pokes when affinity, visibility, and rect are already
        // up to date (repeated SetWindowPos(HWND_TOPMOST, SWP_SHOWWINDOW) every 2s can interfere
        // with Windows 11's XAML taskbar hit-testing and cause two-click symptoms).
        let mut cur_affinity: u32 = 0;
        let affinity_ok = (GetWindowDisplayAffinity(curtain, &mut cur_affinity) != 0
            && cur_affinity == WDA_EXCLUDEFROMCAPTURE)
            || SetWindowDisplayAffinity(curtain, WDA_EXCLUDEFROMCAPTURE) != 0;
        if affinity_ok {
            ctrl.curtain_supported.store(true, Ordering::Release);
            let mut cur_rect = RECT::default();
            let already_positioned = IsWindowVisible(curtain) != 0
                && GetWindowRect(curtain, &mut cur_rect) != 0
                && cur_rect.left == vx
                && cur_rect.top == vy
                && (cur_rect.right - cur_rect.left) == vw
                && (cur_rect.bottom - cur_rect.top) == vh;
            if !already_positioned {
                SetWindowPos(
                    curtain,
                    HWND_TOPMOST,
                    vx,
                    vy,
                    vw,
                    vh,
                    SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
                );
            }
            SetTimer(tray_hwnd, CURTAIN_TIMER_ID, 2000, None);
        } else {
            // Keep retry timer armed while session/grace curtain is desired (e.g. while on
            // Winlogon lock desktop before user unlocks and returns to Default desktop).
            host_log("[privacy] Transient WDA_EXCLUDEFROMCAPTURE failure; keeping curtain hidden and retrying");
            ShowWindow(curtain, SW_HIDE);
            SetTimer(tray_hwnd, CURTAIN_TIMER_ID, 2000, None);
        }
    } else {
        ShowWindow(curtain, SW_HIDE);
        KillTimer(tray_hwnd, CURTAIN_TIMER_ID);
    }
}

unsafe fn show_tray_context_menu(hwnd: HWND, ctrl: &HostUiController) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let header = wide(&format!(
        "Computer Mirror v2.0 ({}) · {}",
        ctrl.bind_label,
        ctrl.status_text.lock().unwrap()
    ));
    AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, header.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());

    let p_flags = MF_STRING
        | if ctrl.privacy_curtain.load(Ordering::Relaxed) {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    let p_label = wide(crate::i18n::tr(
        "Black out host screen during remote session (Emergency dismiss: Ctrl+Alt+Shift+P)",
        "원격 중 화면 검게 가리기 (긴급 해제: Ctrl+Alt+Shift+P)",
    ));
    AppendMenuW(menu, p_flags, CMD_TRAY_PRIVACY as usize, p_label.as_ptr());

    let l_flags = MF_STRING
        | if ctrl.lock_on_disconnect.load(Ordering::Relaxed) {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    let l_label = wide(crate::i18n::tr(
        "Auto-lock Windows on remote disconnect",
        "원격 종료 시 Windows 자동 잠금",
    ));
    AppendMenuW(menu, l_flags, CMD_TRAY_LOCK as usize, l_label.as_ptr());

    let a_flags = MF_STRING
        | if ctrl.audio_enabled.load(Ordering::Relaxed) {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    let a_label = wide(crate::i18n::tr(
        "Remote audio streaming (48 kHz stereo)",
        "원격 오디오 스트리밍 (48kHz 스테레오)",
    ));
    AppendMenuW(menu, a_flags, CMD_TRAY_AUDIO as usize, a_label.as_ptr());

    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    let recv_label = wide(crate::i18n::tr("Open received files folder", "받은 파일 폴더 열기"));
    AppendMenuW(menu, MF_STRING, CMD_TRAY_OPEN_RECV as usize, recv_label.as_ptr());
    let log_label = wide(crate::i18n::tr("Open host log", "호스트 로그 열기"));
    AppendMenuW(menu, MF_STRING, CMD_TRAY_OPEN_LOG as usize, log_label.as_ptr());
    let exit_label = wide(crate::i18n::tr("Quit Computer Mirror Host", "Computer Mirror 호스트 종료"));
    AppendMenuW(menu, MF_STRING, CMD_TRAY_EXIT as usize, exit_label.as_ptr());

    let mut pt = POINT::default();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        null(),
    ) as u32;
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);

    match cmd {
        CMD_TRAY_PRIVACY => {
            let next = !ctrl.privacy_curtain.load(Ordering::Relaxed);
            ctrl.privacy_curtain.store(next, Ordering::Release);
            sync_curtain_visibility(hwnd, ctrl);
            host_log(&format!("[tray] privacy_curtain={next}"));
        }
        CMD_TRAY_LOCK => {
            let next = !ctrl.lock_on_disconnect.load(Ordering::Relaxed);
            ctrl.lock_on_disconnect.store(next, Ordering::Release);
            host_log(&format!("[tray] lock_on_disconnect={next}"));
        }
        CMD_TRAY_AUDIO => {
            let next = !ctrl.audio_enabled.load(Ordering::Relaxed);
            ctrl.audio_enabled.store(next, Ordering::Release);
            host_log(&format!("[tray] audio_enabled={next}"));
        }
        CMD_TRAY_OPEN_RECV => {
            let dir = crate::file_transfer::default_local_download_dir();
            let _ = std::fs::create_dir_all(&dir);
            let op = wide("open");
            let target = wide(&dir.to_string_lossy());
            ShellExecuteW(null_mut(), op.as_ptr(), target.as_ptr(), null(), null(), SW_SHOWNORMAL);
        }
        CMD_TRAY_OPEN_LOG => {
            let log_p = host_log_path();
            let op = wide("open");
            let target = wide(&log_p.to_string_lossy());
            ShellExecuteW(null_mut(), op.as_ptr(), target.as_ptr(), null(), null(), SW_SHOWNORMAL);
        }
        CMD_TRAY_EXIT => {
            ctrl.shutdown.store(true, Ordering::Release);
            sync_curtain_visibility(hwnd, ctrl);
            remove_tray_icon(hwnd);
            DestroyWindow(hwnd);
        }
        _ => {}
    }
}

unsafe extern "system" fn curtain_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        WM_NCHITTEST => HTTRANSPARENT as isize,
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = &*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return 0;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const HostUiController;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let ctrl = &*ptr;

    if ctrl.taskbar_created_msg != 0 && msg == ctrl.taskbar_created_msg {
        add_or_update_tray_icon(hwnd, ctrl, true);
        return 0;
    }

    match msg {
        WM_APP_TRAY => {
            let ev = (lp & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU || ev == WM_LBUTTONUP {
                show_tray_context_menu(hwnd, ctrl);
            }
            0
        }
        WM_APP_UPDATE_UI => {
            add_or_update_tray_icon(hwnd, ctrl, false);
            sync_curtain_visibility(hwnd, ctrl);
            0
        }
        WM_DISPLAYCHANGE => {
            sync_curtain_visibility(hwnd, ctrl);
            0
        }
        WM_TIMER if wp == CURTAIN_TIMER_ID => {
            sync_curtain_visibility(hwnd, ctrl);
            0
        }
        WM_HOTKEY if wp as i32 == EMERGENCY_HOTKEY_ID => {
            // Local physical emergency escape hatch: reveal screen immediately!
            ctrl.privacy_curtain.store(false, Ordering::Release);
            sync_curtain_visibility(hwnd, ctrl);
            host_log("[privacy] Emergency unblank hotkey (Ctrl+Alt+Shift+P) triggered");
            0
        }
        WM_APP_QUIT | WM_CLOSE => {
            ctrl.shutdown.store(true, Ordering::Release);
            sync_curtain_visibility(hwnd, ctrl);
            remove_tray_icon(hwnd);
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            ctrl.tray_hwnd.store(0, Ordering::Release);
            let _ = UnregisterHotKey(hwnd, EMERGENCY_HOTKEY_ID);
            let curtain = ctrl.curtain_hwnd.swap(0, Ordering::AcqRel) as HWND;
            if !curtain.is_null() {
                DestroyWindow(curtain);
            }
            remove_tray_icon(hwnd);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn run_tray_thread(ctrl: Arc<HostUiController>) {
    let instance = GetModuleHandleW(null());

    // 1. Register & create hidden tray message window (must be top-level, not HWND_MESSAGE,
    //    so it receives TaskbarCreated, WM_DISPLAYCHANGE, and WM_HOTKEY!).
    let tray_class = wide("ComputerMirrorV2HostTray");
    let twc = WNDCLASSW {
        hInstance: instance,
        lpszClassName: tray_class.as_ptr(),
        lpfnWndProc: Some(tray_wndproc),
        ..Default::default()
    };
    RegisterClassW(&twc);

    let tray_hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        tray_class.as_ptr(),
        wide("Computer Mirror v2.0 Host").as_ptr(),
        WS_POPUP,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        instance,
        Arc::as_ptr(&ctrl) as *const _,
    );
    if tray_hwnd.is_null() {
        return;
    }
    ctrl.tray_hwnd.store(tray_hwnd as u64, Ordering::Release);
    if ctrl.shutdown.load(Ordering::Acquire) {
        DestroyWindow(tray_hwnd);
        return;
    }

    // Register local emergency unblank hotkey: Ctrl+Alt+Shift+P (also kept active in service
    // worker mode so a physical user at the machine always has an immediate unblank escape hatch).
    if RegisterHotKey(
        tray_hwnd,
        EMERGENCY_HOTKEY_ID,
        MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
        b'P' as u32,
    ) == 0
    {
        host_log("[privacy] Warning: could not register emergency unblank hotkey (Ctrl+Alt+Shift+P)");
    }

    // 2. Create pure-black Privacy Curtain window excluded from DXGI capture via WDA_EXCLUDEFROMCAPTURE!
    let curtain_class = wide("ComputerMirrorV2PrivacyCurtain");
    let cwc = WNDCLASSW {
        hInstance: instance,
        lpszClassName: curtain_class.as_ptr(),
        lpfnWndProc: Some(curtain_wndproc),
        hbrBackground: GetStockObject(BLACK_BRUSH) as _,
        ..Default::default()
    };
    RegisterClassW(&cwc);

    let curtain_hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        curtain_class.as_ptr(),
        wide("ComputerMirrorPrivacy").as_ptr(),
        WS_POPUP,
        0,
        0,
        64,
        64,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if !curtain_hwnd.is_null() {
        SetLayeredWindowAttributes(curtain_hwnd, 0, 255, LWA_ALPHA);
        ctrl.curtain_hwnd.store(curtain_hwnd as u64, Ordering::Release);
        if SetWindowDisplayAffinity(curtain_hwnd, WDA_EXCLUDEFROMCAPTURE) != 0 {
            ctrl.curtain_supported.store(true, Ordering::Release);
        } else {
            // Do NOT destroy `curtain_hwnd`: at boot or on Winlogon secure desktop this call can
            // transiently fail until the Default desktop becomes active. `sync_curtain_visibility`
            // re-verifies `WDA_EXCLUDEFROMCAPTURE` before ever showing the window.
            host_log("[privacy] Initial WDA_EXCLUDEFROMCAPTURE deferred (e.g. lock/boot desktop); will retry on active session");
        }
    }

    add_or_update_tray_icon(tray_hwnd, &ctrl, true);
    sync_curtain_visibility(tray_hwnd, &ctrl);

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    ctrl.shutdown.store(true, Ordering::Release);
    // Keep `ctrl` alive for entire message loop lifetime!
    drop(ctrl);
}
