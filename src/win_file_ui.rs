//! Native Win32 Drag-and-Drop + Bidirectional File Transfer Manager UI for Computer Mirror v2.0.
//!
//! Features:
//! - Direct Drag & Drop (`WM_DROPFILES`, including elevated-window `ChangeWindowMessageFilterEx`)
//!   onto BOTH the main remote viewer window AND the File Transfer Manager window.
//! - Modern Windows COM `IFileOpenDialog` pickers for multi-file upload, recursive folder upload,
//!   and local download destination selection (no legacy 260-char MAX_PATH truncation).
//! - Modeless DPI-aware Win32 File Transfer Manager (`SysListView32` + `msctls_progress32`)
//!   with remote folder browsing (Quick Access: 받은 파일 / 바탕 화면 / 다운로드 / 문서 / 홈·드라이브),
//!   double-click navigation & instant download, multi-select batch download, live speed/progress,
//!   and instant cancellation — all running on background threads with zero UI or video stalls.

use crate::file_transfer::{
    default_local_download_dir, format_bytes, DirListing, FileTransferClient, HostDirs,
    RemoteDirEntry, TransferDirection, TransferProgress,
};
use crate::i18n::{is_korean, tr};
use std::ffi::c_void;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND as WinHWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItemArray, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST,
    FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetMonitorInfoW, InvalidateRect, MonitorFromWindow, UpdateWindow,
    COLOR_BTNFACE, HFONT, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_LISTVIEW_CLASSES, ICC_PROGRESS_CLASS, INITCOMMONCONTROLSEX,
    LVCFMT_LEFT, LVCFMT_RIGHT, LVCF_FMT, LVCF_TEXT, LVCF_WIDTH, LVCOLUMNW, LVIF_TEXT, LVITEMW,
    LVM_DELETEALLITEMS, LVM_GETNEXTITEM, LVM_INSERTCOLUMNW, LVM_INSERTITEMW,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETITEMTEXTW, LVNI_SELECTED, LVS_EX_DOUBLEBUFFER,
    LVS_EX_FULLROWSELECT, LVS_REPORT, LVS_SHOWSELALWAYS, NMHDR, NMITEMACTIVATE, NM_DBLCLK,
    PBM_SETPOS, PBM_SETRANGE32,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::Shell::{
    DragAcceptFiles, DragFinish, DragQueryFileW, ShellExecuteW, HDROP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_COPYGLOBALDATA: u32 = 0x0049;
const SS_CENTERIMAGE_STYLE: u32 = 0x0000_0200;
const SS_ENDELLIPSIS_STYLE: u32 = 0x0000_4000;
const SS_PATHELLIPSIS_STYLE: u32 = 0x0000_8000;
const WM_APP_FT_LIST_READY: u32 = WM_APP + 210;
const WM_APP_FT_PROGRESS: u32 = WM_APP + 211;
const WM_APP_FT_DONE: u32 = WM_APP + 212;

// Control IDs inside File Transfer Manager window
const ID_BTN_SEND_FILES: i32 = 4101;
const ID_BTN_SEND_FOLDER: i32 = 4102;
const ID_BTN_DOWNLOAD: i32 = 4103;
const ID_BTN_OPEN_LOCAL: i32 = 4104;
const ID_BTN_REFRESH: i32 = 4105;
const ID_BTN_UP: i32 = 4106;
const ID_BTN_QUICK_RECV: i32 = 4110;
const ID_BTN_QUICK_DESKTOP: i32 = 4111;
const ID_BTN_QUICK_DOWNLOADS: i32 = 4112;
const ID_BTN_QUICK_DOCS: i32 = 4113;
const ID_BTN_QUICK_ROOT: i32 = 4114;
const ID_EDIT_REMOTE_PATH: i32 = 4120;
const ID_LIST_REMOTE: i32 = 4130;
const ID_STATIC_LOCAL_DIR: i32 = 4140;
const ID_BTN_CHANGE_LOCAL: i32 = 4141;
const ID_PROGRESS: i32 = 4150;
const ID_STATIC_STATUS: i32 = 4151;
const ID_BTN_CANCEL: i32 = 4152;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn window_dpi(hwnd: HWND) -> i32 {
    unsafe {
        let d = GetDpiForWindow(hwnd);
        if d > 0 { d as i32 } else { 96 }
    }
}

/// Enables Explorer Drag & Drop (`WM_DROPFILES`) on `hwnd`, even when the viewer runs elevated.
pub unsafe fn enable_drag_drop(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    DragAcceptFiles(hwnd, 1);
    let _ = ChangeWindowMessageFilterEx(hwnd, WM_DROPFILES, MSGFLT_ALLOW, null_mut());
    let _ = ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, null_mut());
    let _ = ChangeWindowMessageFilterEx(hwnd, WM_COPYGLOBALDATA, MSGFLT_ALLOW, null_mut());
}

/// Extracts all file/folder paths from a `WM_DROPFILES` `HDROP` handle and frees it safely.
pub unsafe fn extract_dropped_paths(hdrop: HDROP) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if hdrop.is_null() {
        return out;
    }
    let count = DragQueryFileW(hdrop, u32::MAX, null_mut(), 0);
    for i in 0..count {
        let chars = DragQueryFileW(hdrop, i, null_mut(), 0);
        if chars == 0 {
            continue;
        }
        let mut buf = vec![0u16; (chars as usize) + 1];
        let copied = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
        if copied > 0 {
            let s = String::from_utf16_lossy(&buf[..copied as usize]);
            if !s.is_empty() {
                out.push(PathBuf::from(s));
            }
        }
    }
    DragFinish(hdrop);
    out
}

/// Opens a modern Windows multi-select File or Folder dialog via COM `IFileOpenDialog`.
pub fn pick_local_paths(owner: HWND, pick_folders: bool, multi: bool, title: &str) -> Vec<PathBuf> {
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _com = ComGuard(hr.is_ok());

        let Ok(dlg) = CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) else {
            return Vec::new();
        };

        if let Ok(mut opts) = dlg.GetOptions() {
            opts |= FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
            if pick_folders {
                opts |= FOS_PICKFOLDERS;
            } else {
                opts |= FOS_FILEMUSTEXIST;
            }
            if multi {
                opts |= FOS_ALLOWMULTISELECT;
            }
            let _ = dlg.SetOptions(opts);
        }
        let title_w = wide(title);
        let _ = dlg.SetTitle(windows::core::PCWSTR(title_w.as_ptr()));

        if dlg.Show(Some(WinHWND(owner as *mut c_void))).is_err() {
            return Vec::new();
        }

        let mut out = Vec::new();
        if multi {
            if let Ok(arr) = dlg.GetResults() {
                collect_shell_items(&arr, &mut out);
            }
        } else if let Ok(item) = dlg.GetResult() {
            if let Ok(pwstr) = item.GetDisplayName(SIGDN_FILESYSPATH) {
                if !pwstr.is_null() {
                    if let Ok(s) = pwstr.to_string() {
                        out.push(PathBuf::from(s));
                    }
                    CoTaskMemFree(Some(pwstr.0.cast()));
                }
            }
        }
        out
    }
}

unsafe fn collect_shell_items(arr: &IShellItemArray, out: &mut Vec<PathBuf>) {
    let Ok(count) = arr.GetCount() else {
        return;
    };
    for i in 0..count {
        if let Ok(item) = arr.GetItemAt(i) {
            if let Ok(pwstr) = item.GetDisplayName(SIGDN_FILESYSPATH) {
                if !pwstr.is_null() {
                    if let Ok(s) = pwstr.to_string() {
                        out.push(PathBuf::from(s));
                    }
                    CoTaskMemFree(Some(pwstr.0.cast()));
                }
            }
        }
    }
}

struct FileEndpointSession {
    host_name: String,
    target_ip: Ipv4Addr,
    file_port: u16,
    session: Option<(u64, [u8; 16])>,
}

/// Shared controller coordinating background TCP file transfers, Viewer HUD banner updates,
/// Drag & Drop uploads, and the modeless Win32 File Transfer Manager window.
pub struct FileTransferController {
    endpoint: Mutex<FileEndpointSession>,
    hud_notify_msg: u32,
    bar_notify_msg: u32,
    main_hwnd: AtomicU64,
    ft_hwnd: AtomicU64,
    host_dirs: Mutex<Option<HostDirs>>,
    current_remote_dir: Mutex<String>,
    parent_remote_dir: Mutex<String>,
    entries: Mutex<Vec<RemoteDirEntry>>,
    list_seq: AtomicU64,
    pending_listing: Mutex<Option<(u64, DirListing)>>,
    local_download_dir: Mutex<PathBuf>,
    busy: AtomicBool,
    cancel: Arc<AtomicBool>,
    progress_pct: AtomicU32,
    status_text: Mutex<String>,
    banner_text: Mutex<String>,
    banner_until: Mutex<Option<Instant>>,
}

struct WindowUserState {
    ctrl: Arc<FileTransferController>,
    font: HFONT,
    bold_font: HFONT,
}

impl FileTransferController {
    pub fn new(
        host_name: String,
        target_ip: Ipv4Addr,
        file_port: u16,
        hud_notify_msg: u32,
        bar_notify_msg: u32,
    ) -> Arc<Self> {
        Arc::new(Self {
            endpoint: Mutex::new(FileEndpointSession {
                host_name,
                target_ip,
                file_port,
                session: None,
            }),
            hud_notify_msg,
            bar_notify_msg,
            main_hwnd: AtomicU64::new(0),
            ft_hwnd: AtomicU64::new(0),
            host_dirs: Mutex::new(None),
            current_remote_dir: Mutex::new(String::new()),
            parent_remote_dir: Mutex::new(String::new()),
            entries: Mutex::new(Vec::new()),
            list_seq: AtomicU64::new(0),
            pending_listing: Mutex::new(None),
            local_download_dir: Mutex::new(default_local_download_dir()),
            busy: AtomicBool::new(false),
            cancel: Arc::new(AtomicBool::new(false)),
            progress_pct: AtomicU32::new(0),
            status_text: Mutex::new(
                tr(
                    "Drag & drop files or folders here or onto the remote screen, or use the buttons above.",
                    "파일·폴더를 이 창이나 원격 화면에 드래그앤드랍하여 전송하거나, 위 버튼으로 선택하세요.",
                )
                .into(),
            ),
            banner_text: Mutex::new(String::new()),
            banner_until: Mutex::new(None),
        })
    }

    pub fn set_main_hwnd(&self, hwnd: HWND) {
        self.main_hwnd.store(hwnd as u64, Ordering::Release);
    }

    pub fn set_session(&self, session_id: u64, nonce: [u8; 16]) {
        let was_none = {
            let mut ep = self.endpoint.lock().unwrap();
            let was = ep.session.is_none();
            ep.session = Some((session_id, nonce));
            was
        };
        if was_none && self.ft_hwnd.load(Ordering::Acquire) != 0 {
            self.post_ft_msg(WM_APP_FT_DONE, 0, 0);
        }
    }

    pub fn clear_session(&self) {
        self.endpoint.lock().unwrap().session = None;
    }

    /// Retargets the controller to a newly switched host during in-place KVM switching.
    /// Atomically swaps endpoint + clears session so Host A's nonce can never reach Host B,
    /// cancels any in-flight Host A transfer, and immediately clears/retargets an open window.
    pub fn set_endpoint(&self, host_name: String, target_ip: Ipv4Addr, file_port: u16) {
        self.cancel.store(true, Ordering::Release);
        {
            let mut ep = self.endpoint.lock().unwrap();
            ep.host_name = host_name.clone();
            ep.target_ip = target_ip;
            ep.file_port = file_port;
            ep.session = None;
        }
        *self.host_dirs.lock().unwrap() = None;
        self.current_remote_dir.lock().unwrap().clear();
        self.parent_remote_dir.lock().unwrap().clear();
        self.entries.lock().unwrap().clear();
        *self.pending_listing.lock().unwrap() = None;
        self.list_seq.fetch_add(1, Ordering::AcqRel);
        if self.ft_hwnd.load(Ordering::Acquire) != 0 {
            *self.status_text.lock().unwrap() = if is_korean() {
                format!("{host_name} 호스트에 연결 중입니다. 연결되면 목록을 자동으로 불러옵니다.")
            } else {
                format!("Connecting to {host_name}... Folder listing will load automatically once connected.")
            };
            self.post_ft_msg(WM_APP_FT_LIST_READY, 0, 0);
            self.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);
        }
    }

    fn endpoint_name(&self) -> String {
        self.endpoint.lock().unwrap().host_name.clone()
    }

    /// Atomically snapshots `(target_ip, file_port, session_id, nonce)` under one lock so a
    /// background TCP transfer worker can never pair Host A's session nonce with Host B's IP.
    fn active_connection_snapshot(&self) -> Option<(Ipv4Addr, u16, u64, [u8; 16])> {
        let ep = self.endpoint.lock().unwrap();
        let (sid, nonce) = ep.session?;
        Some((ep.target_ip, ep.file_port, sid, nonce))
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    pub fn window_hwnd(&self) -> HWND {
        self.ft_hwnd.load(Ordering::Acquire) as HWND
    }

    /// Returns short live banner text for the main Viewer HUD (active transfer or 6s completion toast).
    pub fn active_banner(&self) -> Option<String> {
        if self.busy.load(Ordering::Acquire) {
            let s = self.banner_text.lock().unwrap().clone();
            if !s.is_empty() {
                return Some(s);
            }
        }
        let valid = self
            .banner_until
            .lock()
            .unwrap()
            .is_some_and(|until| Instant::now() < until);
        if valid {
            let s = self.banner_text.lock().unwrap().clone();
            if !s.is_empty() {
                return Some(s);
            }
        }
        None
    }

    fn set_banner(&self, text: String, ttl: Option<Duration>) {
        *self.banner_text.lock().unwrap() = text;
        *self.banner_until.lock().unwrap() = ttl.map(|d| Instant::now() + d);
        self.notify_main_ui();
    }

    fn notify_main_ui(&self) {
        let mh = self.main_hwnd.load(Ordering::Acquire) as HWND;
        if !mh.is_null() {
            unsafe {
                PostMessageW(mh, self.hud_notify_msg, 0, 0);
                PostMessageW(mh, self.bar_notify_msg, 0, 0);
            }
        }
    }

    fn post_ft_msg(&self, msg: u32, wp: WPARAM, lp: LPARAM) {
        let fh = self.ft_hwnd.load(Ordering::Acquire) as HWND;
        if !fh.is_null() {
            unsafe {
                PostMessageW(fh, msg, wp, lp);
            }
        }
    }

    pub fn close_window(&self) {
        self.cancel.store(true, Ordering::Release);
        let fh = self.ft_hwnd.load(Ordering::Acquire) as HWND;
        if !fh.is_null() {
            unsafe {
                if IsWindow(fh) != 0 {
                    DestroyWindow(fh);
                }
            }
        }
    }

    /// Opens the modeless File Transfer Manager window (or brings it to foreground if already open).
    pub fn open_or_focus_window(self: &Arc<Self>, owner: HWND) {
        unsafe {
            let existing = self.ft_hwnd.load(Ordering::Acquire) as HWND;
            if !existing.is_null() && IsWindow(existing) != 0 {
                ShowWindow(existing, SW_RESTORE);
                SetForegroundWindow(existing);
                self.request_list_dir(None);
                return;
            }

            let icc = INITCOMMONCONTROLSEX {
                dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_PROGRESS_CLASS,
            };
            InitCommonControlsEx(&icc);

            let instance = GetModuleHandleW(null());
            let cls = wide("ComputerMirrorV2FileTransfer");
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                hInstance: instance,
                hIcon: LoadIconW(instance, 1usize as _),
                lpszClassName: cls.as_ptr(),
                lpfnWndProc: Some(ft_wndproc),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: (COLOR_BTNFACE + 1) as _,
                ..Default::default()
            };
            RegisterClassW(&wc);

            let dpi = if !owner.is_null() { window_dpi(owner) } else { 96 };
            let s = |px: i32| ((px * dpi) + 48) / 96;

            let ww = s(800);
            let wh = s(560);
            let mut x = 120;
            let mut y = 120;
            if !owner.is_null() {
                let mut owr = RECT::default();
                GetWindowRect(owner, &mut owr);
                x = owr.left + ((owr.right - owr.left) - ww) / 2;
                y = owr.top + ((owr.bottom - owr.top) - wh) / 2;
                let mon = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
                if !mon.is_null() {
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if GetMonitorInfoW(mon, &mut mi) != 0 {
                        let max_x = (mi.rcWork.right - ww).max(mi.rcWork.left);
                        let max_y = (mi.rcWork.bottom - wh).max(mi.rcWork.top);
                        x = x.clamp(mi.rcWork.left, max_x);
                        y = y.clamp(mi.rcWork.top, max_y);
                    }
                }
            }

            let font = CreateFontW(
                -s(13), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0,
                wide("Malgun Gothic").as_ptr(),
            );
            let bold_font = CreateFontW(
                -s(13), 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0,
                wide("Malgun Gothic").as_ptr(),
            );

            // Single ownership transfer into WM_NCCREATE via `&mut Option<Box<...>>` prevents any
            // double-free if CreateWindowExW fails after WM_NCCREATE/WM_CREATE already attached state.
            let mut pending_state: Option<Box<WindowUserState>> = Some(Box::new(WindowUserState {
                ctrl: self.clone(),
                font,
                bold_font,
            }));

            let ep_name = self.endpoint_name();
            let title = wide(&if is_korean() {
                format!("Computer Mirror v2 · 파일 전송 ({ep_name})   —   드래그앤드랍 지원")
            } else {
                format!("Computer Mirror v2 · File Transfer ({ep_name})   —   Drag & Drop Supported")
            });
            let hwnd = CreateWindowExW(
                WS_EX_ACCEPTFILES,
                cls.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                x,
                y,
                ww,
                wh,
                owner,
                null_mut(),
                instance,
                (&mut pending_state as *mut Option<Box<WindowUserState>>).cast(),
            );
            if hwnd.is_null() {
                if let Some(st) = pending_state.take() {
                    DeleteObject(st.font as _);
                    DeleteObject(st.bold_font as _);
                }
                return;
            }

            self.ft_hwnd.store(hwnd as u64, Ordering::Release);
            enable_drag_drop(hwnd);

            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
            SetForegroundWindow(hwnd);

            let initial = {
                let cur = self.current_remote_dir.lock().unwrap().clone();
                if cur.is_empty() { None } else { Some(cur) }
            };
            self.request_list_dir(initial);
        }
    }

    /// Requests a remote directory listing asynchronously (defaulting to host's recv folder on first open).
    pub fn request_list_dir(self: &Arc<Self>, target_path: Option<String>) {
        let Some((target_ip, file_port, sid, nonce)) = self.active_connection_snapshot() else {
            *self.status_text.lock().unwrap() = tr(
                "Waiting for remote host connection. Folder listing will load automatically once connected.",
                "원격 호스트 연결 대기 중입니다. 연결되면 자동으로 목록을 불러옵니다.",
            )
            .into();
            self.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);
            return;
        };

        let seq = self.list_seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let me = self.clone();
        std::thread::spawn(move || {
            let mut client = match FileTransferClient::connect(target_ip, file_port, sid, nonce) {
                Ok(c) => c,
                Err(e) => {
                    if me.list_seq.load(Ordering::Acquire) == seq {
                        *me.status_text.lock().unwrap() = if is_korean() {
                            format!("파일 서버 연결 실패 (TCP {file_port}): {e}")
                        } else {
                            format!("Failed to connect to file server (TCP {file_port}): {e}")
                        };
                        me.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);
                    }
                    return;
                }
            };
            let dirs = client.host_dirs.clone();
            if me.list_seq.load(Ordering::Acquire) != seq {
                return;
            }
            *me.host_dirs.lock().unwrap() = Some(dirs.clone());

            let req = match target_path {
                Some(p) => p,
                None => {
                    let cur = me.current_remote_dir.lock().unwrap().clone();
                    if cur.is_empty() {
                        // First open: jump directly to host's Downloads/ComputerMirror (creating via root or fallback)
                        dirs.default_recv_dir.clone()
                    } else {
                        cur
                    }
                }
            };

            let listing = match client.list_dir(&req) {
                Ok(dl) => dl,
                Err(_) if req == dirs.default_recv_dir => {
                    // Folder might not exist yet -> create or list root
                    let _ = client.make_dir(&dirs.downloads_dir, "ComputerMirror");
                    match client.list_dir(&dirs.default_recv_dir) {
                        Ok(dl) => dl,
                        Err(e) => match client.list_dir("") {
                            Ok(root) => root,
                            Err(_) => {
                                if me.list_seq.load(Ordering::Acquire) == seq {
                                    *me.status_text.lock().unwrap() = if is_korean() {
                                        format!("목록 조회 실패: {e}")
                                    } else {
                                        format!("Failed to list directory: {e}")
                                    };
                                    me.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);
                                }
                                return;
                            }
                        },
                    }
                }
                Err(e) => {
                    if me.list_seq.load(Ordering::Acquire) == seq {
                        *me.status_text.lock().unwrap() = if is_korean() {
                            format!("폴더 열기 실패: {e}")
                        } else {
                            format!("Failed to open folder: {e}")
                        };
                        me.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);
                    }
                    return;
                }
            };

            // Discard stale directory response if a newer navigation started while we were waiting.
            if me.list_seq.load(Ordering::Acquire) != seq {
                return;
            }
            // Stage listing for atomic swap on UI thread inside `populate_remote_list` so ListView
            // row indices ALWAYS match `me.entries`!
            *me.pending_listing.lock().unwrap() = Some((seq, listing));
            me.post_ft_msg(WM_APP_FT_LIST_READY, 0, 0);
        });
    }

    /// Uploads local files/folders to the remote host on a background thread.
    /// Used by BOTH Drag & Drop (onto viewer or file manager) and `파일/폴더 보내기` buttons!
    pub fn enqueue_upload(self: &Arc<Self>, paths: Vec<PathBuf>, prefer_current_remote_dir: bool) {
        if paths.is_empty() {
            return;
        }
        let Some((target_ip, file_port, sid, nonce)) = self.active_connection_snapshot() else {
            let msg = tr(
                "Connect to a remote host before transferring files.",
                "원격 호스트와 연결된 후 파일을 전송할 수 있습니다.",
            )
            .to_owned();
            *self.status_text.lock().unwrap() = msg.clone();
            self.set_banner(format!("⚠ {msg}"), Some(Duration::from_secs(4)));
            self.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);
            return;
        };
        if self.busy.swap(true, Ordering::AcqRel) {
            // Do NOT clobber the active progress banner while a transfer is already running!
            return;
        }

        self.cancel.store(false, Ordering::Release);
        self.progress_pct.store(0, Ordering::Release);
        let dest_dir = if prefer_current_remote_dir && self.ft_hwnd.load(Ordering::Acquire) != 0 {
            self.current_remote_dir.lock().unwrap().clone()
        } else {
            String::new() // Host default: Downloads/ComputerMirror
        };

        let label_count = paths.len();
        *self.status_text.lock().unwrap() = if is_korean() {
            format!("📤 {label_count}개 항목 전송 준비 중...")
        } else {
            format!("📤 Preparing upload ({label_count} item(s))...")
        };
        self.set_banner(
            if is_korean() {
                format!("📤 파일 전송 시작 ({label_count}개 항목)...")
            } else {
                format!("📤 Starting upload ({label_count} item(s))...")
            },
            None,
        );
        self.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);

        let me = self.clone();
        std::thread::spawn(move || {
            let res = (|| {
                let mut client =
                    FileTransferClient::connect(target_ip, file_port, sid, nonce)?;
                client.upload_paths(&paths, &dest_dir, &me.cancel, &mut |p: TransferProgress| {
                    let pct = ((p.done_bytes.saturating_mul(100)) / p.total_bytes.max(1)).min(100) as u32;
                    me.progress_pct.store(pct, Ordering::Relaxed);
                    let speed = format!("{}/s", format_bytes(p.bytes_per_sec));
                    let status = format!(
                        "{} [{}/{}] {}% ({} / {} · {}) — {}",
                        tr("📤 Uploading", "📤 보내는 중"),
                        p.file_index,
                        p.total_files,
                        pct,
                        format_bytes(p.done_bytes),
                        format_bytes(p.total_bytes),
                        speed,
                        p.current_name
                    );
                    *me.status_text.lock().unwrap() = status;
                    me.set_banner(
                        format!(
                            "{} {}% ({}) [{}/{}] {}",
                            tr("📤 Uploading", "📤 전송 중"),
                            pct, speed, p.file_index, p.total_files, p.current_name
                        ),
                        None,
                    );
                    me.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);
                })
            })();

            me.busy.store(false, Ordering::Release);
            match res {
                Ok(sum) => {
                    me.progress_pct.store(100, Ordering::Release);
                    let secs = sum.elapsed.as_secs_f64().max(0.01);
                    let avg = format_bytes((sum.total_bytes as f64 / secs) as u64);
                    let msg = if is_korean() {
                        format!(
                            "✅ 전송 완료: {}개 파일 ({}, 평균 {}/s) → {}",
                            sum.files_transferred,
                            format_bytes(sum.total_bytes),
                            avg,
                            sum.last_saved_path
                        )
                    } else {
                        format!(
                            "✅ Upload complete: {} file(s) ({}, avg {}/s) → {}",
                            sum.files_transferred,
                            format_bytes(sum.total_bytes),
                            avg,
                            sum.last_saved_path
                        )
                    };
                    *me.status_text.lock().unwrap() = msg;
                    me.set_banner(
                        if is_korean() {
                            format!(
                                "✅ 원격 전송 완료: {}개 파일 ({})",
                                sum.files_transferred,
                                format_bytes(sum.total_bytes)
                            )
                        } else {
                            format!(
                                "✅ Upload complete: {} file(s) ({})",
                                sum.files_transferred,
                                format_bytes(sum.total_bytes)
                            )
                        },
                        Some(Duration::from_secs(6)),
                    );
                    me.post_ft_msg(WM_APP_FT_DONE, 1, 0);
                }
                Err(e) => {
                    let msg = if is_korean() {
                        format!("❌ 전송 중단/실패: {e}")
                    } else {
                        format!("❌ Upload cancelled/failed: {e}")
                    };
                    *me.status_text.lock().unwrap() = msg.clone();
                    me.set_banner(msg, Some(Duration::from_secs(6)));
                    me.post_ft_msg(WM_APP_FT_DONE, 0, 0);
                }
            }
        });
    }

    /// Downloads one or more remote files/folders into the chosen local destination folder.
    pub fn enqueue_download(self: &Arc<Self>, remote_paths: Vec<String>) {
        if remote_paths.is_empty() {
            return;
        }
        let Some((target_ip, file_port, sid, nonce)) = self.active_connection_snapshot() else {
            *self.status_text.lock().unwrap() = tr(
                "Not connected to the remote host.",
                "원격 호스트와 연결되어 있지 않습니다.",
            )
            .into();
            self.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);
            return;
        };
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }

        self.cancel.store(false, Ordering::Release);
        self.progress_pct.store(0, Ordering::Release);
        let local_dir = self.local_download_dir.lock().unwrap().clone();
        let count = remote_paths.len();
        *self.status_text.lock().unwrap() = if is_korean() {
            format!("📥 {count}개 항목 다운로드 준비 중...")
        } else {
            format!("📥 Preparing download ({count} item(s))...")
        };
        self.set_banner(
            if is_korean() {
                format!("📥 다운로드 시작 ({count}개 항목)...")
            } else {
                format!("📥 Starting download ({count} item(s))...")
            },
            None,
        );
        self.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);

        let me = self.clone();
        std::thread::spawn(move || {
            let res = (|| {
                let mut client =
                    FileTransferClient::connect(target_ip, file_port, sid, nonce)?;
                client.download_paths(&remote_paths, &local_dir, &me.cancel, &mut |p| {
                    let pct = ((p.done_bytes.saturating_mul(100)) / p.total_bytes.max(1)).min(100) as u32;
                    me.progress_pct.store(pct, Ordering::Relaxed);
                    let speed = format!("{}/s", format_bytes(p.bytes_per_sec));
                    let arrow = if p.direction == TransferDirection::Download {
                        tr("📥 Downloading", "📥 받는 중")
                    } else {
                        tr("📤 Uploading", "📤 보내는 중")
                    };
                    *me.status_text.lock().unwrap() = format!(
                        "{arrow} [{}/{}] {}% ({} / {} · {}) — {}",
                        p.file_index,
                        p.total_files,
                        pct,
                        format_bytes(p.done_bytes),
                        format_bytes(p.total_bytes),
                        speed,
                        p.current_name
                    );
                    me.set_banner(
                        format!(
                            "{} {}% ({}) [{}/{}] {}",
                            tr("📥 Downloading", "📥 다운로드"),
                            pct, speed, p.file_index, p.total_files, p.current_name
                        ),
                        None,
                    );
                    me.post_ft_msg(WM_APP_FT_PROGRESS, 0, 0);
                })
            })();

            me.busy.store(false, Ordering::Release);
            match res {
                Ok(sum) => {
                    me.progress_pct.store(100, Ordering::Release);
                    let secs = sum.elapsed.as_secs_f64().max(0.01);
                    let avg = format_bytes((sum.total_bytes as f64 / secs) as u64);
                    *me.status_text.lock().unwrap() = if is_korean() {
                        format!(
                            "✅ 다운로드 완료: {}개 파일 ({}, 평균 {}/s) → {}",
                            sum.files_transferred,
                            format_bytes(sum.total_bytes),
                            avg,
                            local_dir.display()
                        )
                    } else {
                        format!(
                            "✅ Download complete: {} file(s) ({}, avg {}/s) → {}",
                            sum.files_transferred,
                            format_bytes(sum.total_bytes),
                            avg,
                            local_dir.display()
                        )
                    };
                    me.set_banner(
                        if is_korean() {
                            format!(
                                "✅ 다운로드 완료: {}개 파일 ({})",
                                sum.files_transferred,
                                format_bytes(sum.total_bytes)
                            )
                        } else {
                            format!(
                                "✅ Download complete: {} file(s) ({})",
                                sum.files_transferred,
                                format_bytes(sum.total_bytes)
                            )
                        },
                        Some(Duration::from_secs(6)),
                    );
                    me.post_ft_msg(WM_APP_FT_DONE, 0, 0);
                }
                Err(e) => {
                    let msg = if is_korean() {
                        format!("❌ 다운로드 중단/실패: {e}")
                    } else {
                        format!("❌ Download cancelled/failed: {e}")
                    };
                    *me.status_text.lock().unwrap() = msg.clone();
                    me.set_banner(msg, Some(Duration::from_secs(6)));
                    me.post_ft_msg(WM_APP_FT_DONE, 0, 0);
                }
            }
        });
    }
}

// -----------------------------------------------------------------------------
// Win32 File Transfer Manager Window Procedure & Layout
// -----------------------------------------------------------------------------

unsafe fn create_ft_controls(hwnd: HWND, st: &WindowUserState) {
    let instance = GetModuleHandleW(null());
    let font = st.font;
    let bold = st.bold_font;

    let add_btn = |id: i32, text: &str, is_bold: bool| {
        let h = CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            0, 0, 80, 28,
            hwnd,
            id as usize as _,
            instance,
            null(),
        );
        SendMessageW(h, WM_SETFONT, (if is_bold { bold } else { font }) as usize, 1);
    };

    // Row 1: Primary Transfer Action Buttons
    add_btn(ID_BTN_SEND_FILES, tr("📤 Send Files...", "📤 파일 보내기..."), true);
    add_btn(ID_BTN_SEND_FOLDER, tr("📁 Send Folder...", "📁 폴더 보내기..."), false);
    add_btn(ID_BTN_DOWNLOAD, tr("📥 Download", "📥 선택 받기"), true);
    add_btn(ID_BTN_OPEN_LOCAL, tr("📂 Open Folder", "📂 받은 폴더 열기"), false);
    add_btn(ID_BTN_REFRESH, tr("↻ Refresh", "↻ 새로고침"), false);
    add_btn(ID_BTN_UP, tr("⬆ Up", "⬆ 상위"), false);

    // Row 2: Quick Jump Remote Folders + Current Remote Path Display
    add_btn(ID_BTN_QUICK_RECV, tr("Received", "받은 파일"), false);
    add_btn(ID_BTN_QUICK_DESKTOP, tr("Desktop", "바탕 화면"), false);
    add_btn(ID_BTN_QUICK_DOWNLOADS, tr("Downloads", "다운로드"), false);
    add_btn(ID_BTN_QUICK_DOCS, tr("Docs", "문서"), false);
    add_btn(ID_BTN_QUICK_ROOT, tr("Home/Drives", "홈/드라이브"), false);

    let edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        wide("EDIT").as_ptr(),
        wide("").as_ptr(),
        WS_CHILD | WS_VISIBLE | ES_READONLY as u32 | ES_AUTOHSCROLL as u32,
        0, 0, 200, 24,
        hwnd,
        ID_EDIT_REMOTE_PATH as usize as _,
        instance,
        null(),
    );
    SendMessageW(edit, WM_SETFONT, font as usize, 1);

    // Row 3: Remote File Browser ListView (multi-select, report mode; parent hwnd receives WM_DROPFILES!)
    let lv = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        wide("SysListView32").as_ptr(),
        wide("").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | LVS_REPORT | LVS_SHOWSELALWAYS,
        0, 0, 400, 300,
        hwnd,
        ID_LIST_REMOTE as usize as _,
        instance,
        null(),
    );
    SendMessageW(lv, WM_SETFONT, font as usize, 1);
    let ex_style = (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize;
    SendMessageW(lv, LVM_SETEXTENDEDLISTVIEWSTYLE, ex_style as usize, ex_style);

    let dpi = window_dpi(hwnd);
    let s = |px: i32| ((px * dpi) + 48) / 96;
    insert_lv_col(lv, 0, tr("Remote File / Folder", "원격 파일 / 폴더 이름"), s(390), LVCFMT_LEFT);
    insert_lv_col(lv, 1, tr("Type", "종류"), s(76), LVCFMT_LEFT);
    insert_lv_col(lv, 2, tr("Size", "크기"), s(110), LVCFMT_RIGHT);
    insert_lv_col(lv, 3, tr("Modified", "수정 시각"), s(150), LVCFMT_LEFT);

    // Row 4: Local download destination row
    let local_dir = st.ctrl.local_download_dir.lock().unwrap().clone();
    let local_lbl = CreateWindowExW(
        0,
        wide("STATIC").as_ptr(),
        wide(&format!("{}: {}", tr("Local save folder", "로컬 저장 위치"), local_dir.display())).as_ptr(),
        WS_CHILD | WS_VISIBLE | SS_PATHELLIPSIS_STYLE | SS_CENTERIMAGE_STYLE,
        0, 0, 300, 24,
        hwnd,
        ID_STATIC_LOCAL_DIR as usize as _,
        instance,
        null(),
    );
    SendMessageW(local_lbl, WM_SETFONT, font as usize, 1);
    add_btn(ID_BTN_CHANGE_LOCAL, tr("Change...", "위치 변경..."), false);

    // Row 5: Progress bar + Cancel + Status line
    let prog = CreateWindowExW(
        0,
        wide("msctls_progress32").as_ptr(),
        wide("").as_ptr(),
        WS_CHILD | WS_VISIBLE,
        0, 0, 300, 20,
        hwnd,
        ID_PROGRESS as usize as _,
        instance,
        null(),
    );
    SendMessageW(prog, PBM_SETRANGE32, 0, 100);
    SendMessageW(prog, PBM_SETPOS, 0, 0);

    add_btn(ID_BTN_CANCEL, tr("Cancel", "취소"), false);
    EnableWindow(GetDlgItem(hwnd, ID_BTN_CANCEL), 0);

    let status_lbl = CreateWindowExW(
        0,
        wide("STATIC").as_ptr(),
        wide(&st.ctrl.status_text.lock().unwrap()).as_ptr(),
        WS_CHILD | WS_VISIBLE | SS_ENDELLIPSIS_STYLE,
        0, 0, 300, 22,
        hwnd,
        ID_STATIC_STATUS as usize as _,
        instance,
        null(),
    );
    SendMessageW(status_lbl, WM_SETFONT, font as usize, 1);
}

unsafe fn insert_lv_col(lv: HWND, idx: i32, text: &str, width: i32, fmt: i32) {
    let mut w = wide(text);
    let col = LVCOLUMNW {
        mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
        fmt,
        cx: width,
        pszText: w.as_mut_ptr(),
        cchTextMax: w.len() as i32,
        iSubItem: idx,
        iImage: 0,
        iOrder: idx,
        cxMin: 40,
        cxDefault: width,
        cxIdeal: width,
    };
    SendMessageW(lv, LVM_INSERTCOLUMNW, idx as usize, (&col as *const LVCOLUMNW) as isize);
}

unsafe fn layout_ft_controls(hwnd: HWND) {
    let mut cr = RECT::default();
    GetClientRect(hwnd, &mut cr);
    let w = (cr.right - cr.left).max(420);
    let h = (cr.bottom - cr.top).max(320);
    let dpi = window_dpi(hwnd);
    let s = |px: i32| ((px * dpi) + 48) / 96;

    let pad = s(10);
    let gap = s(6);
    let mv = |id: i32, x: i32, y: i32, cw: i32, ch: i32| {
        let ctl = GetDlgItem(hwnd, id);
        if !ctl.is_null() {
            MoveWindow(ctl, x, y, cw.max(10), ch.max(10), 1);
        }
    };

    // Row 1: Action buttons
    let y1 = pad;
    let bh = s(30);
    let mut x = pad;
    for (id, bw) in [
        (ID_BTN_SEND_FILES, s(118)),
        (ID_BTN_SEND_FOLDER, s(118)),
        (ID_BTN_DOWNLOAD, s(104)),
        (ID_BTN_OPEN_LOCAL, s(120)),
        (ID_BTN_REFRESH, s(86)),
        (ID_BTN_UP, s(68)),
    ] {
        mv(id, x, y1, bw, bh);
        x += bw + gap;
    }

    // Row 2: Quick jumps + remote path edit
    let y2 = y1 + bh + s(8);
    let qh = s(26);
    let mut qx = pad;
    for (id, bw) in [
        (ID_BTN_QUICK_RECV, s(74)),
        (ID_BTN_QUICK_DESKTOP, s(72)),
        (ID_BTN_QUICK_DOWNLOADS, s(68)),
        (ID_BTN_QUICK_DOCS, s(48)),
        (ID_BTN_QUICK_ROOT, s(86)),
    ] {
        mv(id, qx, y2, bw, qh);
        qx += bw + s(4);
    }
    mv(ID_EDIT_REMOTE_PATH, qx + s(4), y2 + 1, (w - pad) - (qx + s(4)), qh - 2);

    // Bottom rows (from bottom up)
    let status_h = s(20);
    let y_status = h - pad - status_h;
    mv(ID_STATIC_STATUS, pad, y_status, w - pad * 2, status_h);

    let prog_h = s(22);
    let y_prog = y_status - s(6) - prog_h;
    let cancel_w = s(70);
    mv(ID_PROGRESS, pad, y_prog, w - pad * 2 - cancel_w - gap, prog_h);
    mv(ID_BTN_CANCEL, w - pad - cancel_w, y_prog - 1, cancel_w, prog_h + 2);

    let local_h = s(26);
    let y_local = y_prog - s(8) - local_h;
    let chg_w = s(86);
    mv(ID_STATIC_LOCAL_DIR, pad, y_local, w - pad * 2 - chg_w - gap, local_h);
    mv(ID_BTN_CHANGE_LOCAL, w - pad - chg_w, y_local, chg_w, local_h);

    // Middle: ListView fills remaining space
    let y_lv = y2 + qh + s(8);
    let lv_h = (y_local - s(8) - y_lv).max(s(120));
    mv(ID_LIST_REMOTE, pad, y_lv, w - pad * 2, lv_h);
}

unsafe fn populate_remote_list(hwnd: HWND, ctrl: &FileTransferController) {
    if let Some((seq, listing)) = ctrl.pending_listing.lock().unwrap().take() {
        if seq == ctrl.list_seq.load(Ordering::Acquire) {
            let count = listing.entries.len();
            *ctrl.current_remote_dir.lock().unwrap() = listing.resolved_path;
            *ctrl.parent_remote_dir.lock().unwrap() = listing.parent_path;
            *ctrl.entries.lock().unwrap() = listing.entries;
            if !ctrl.busy.load(Ordering::Acquire) {
                *ctrl.status_text.lock().unwrap() = if is_korean() {
                    format!(
                        "항목 {count}개  ·  여기에 파일/폴더를 드래그앤드랍하면 현재 원격 폴더로 전송됩니다."
                    )
                } else {
                    format!(
                        "{count} item(s)  ·  Drag & drop files or folders here to upload to this remote folder."
                    )
                };
            }
        }
    }

    let cur = ctrl.current_remote_dir.lock().unwrap().clone();
    let ep_name = ctrl.endpoint_name();
    let display_path = if cur.is_empty() {
        format!("{ep_name} · {}", tr("Quick Access / Drives", "빠른 액세스 / 드라이브"))
    } else {
        cur
    };
    SetWindowTextW(
        hwnd,
        wide(&if is_korean() {
            format!("Computer Mirror v2 · 파일 전송 ({ep_name})   —   드래그앤드랍 지원")
        } else {
            format!("Computer Mirror v2 · File Transfer ({ep_name})   —   Drag & Drop Supported")
        })
        .as_ptr(),
    );
    SetWindowTextW(GetDlgItem(hwnd, ID_EDIT_REMOTE_PATH), wide(&display_path).as_ptr());

    let lv = GetDlgItem(hwnd, ID_LIST_REMOTE);
    if lv.is_null() {
        return;
    }
    SendMessageW(lv, WM_SETREDRAW, 0, 0);
    SendMessageW(lv, LVM_DELETEALLITEMS, 0, 0);

    let entries = ctrl.entries.lock().unwrap().clone();
    for (idx, e) in entries.iter().enumerate() {
        let mut name_w = wide(&if e.is_dir && !e.name.starts_with(['📥', '⬇', '🖥', '📄', '🏠', '💾']) {
            format!("📁 {}", e.name)
        } else {
            e.name.clone()
        });
        let item = LVITEMW {
            mask: LVIF_TEXT,
            iItem: idx as i32,
            iSubItem: 0,
            pszText: name_w.as_mut_ptr(),
            ..Default::default()
        };
        let row = SendMessageW(lv, LVM_INSERTITEMW, 0, (&item as *const LVITEMW) as isize) as i32;
        if row >= 0 {
            set_lv_subitem(
                lv,
                row,
                1,
                if e.is_dir {
                    tr("Folder", "폴더")
                } else {
                    tr("File", "파일")
                },
            );
            let size_s = if e.is_dir {
                String::new()
            } else {
                format_bytes(e.size)
            };
            set_lv_subitem(lv, row, 2, &size_s);
            let time_s = format_unix_time(e.modified_unix);
            set_lv_subitem(lv, row, 3, &time_s);
        }
    }

    SendMessageW(lv, WM_SETREDRAW, 1, 0);
    InvalidateRect(lv, null(), 1);
    sync_ft_progress_ui(hwnd, ctrl);
}

unsafe fn set_lv_subitem(lv: HWND, row: i32, col: i32, text: &str) {
    let mut w = wide(text);
    let item = LVITEMW {
        mask: LVIF_TEXT,
        iItem: row,
        iSubItem: col,
        pszText: w.as_mut_ptr(),
        ..Default::default()
    };
    SendMessageW(lv, LVM_SETITEMTEXTW, row as usize, (&item as *const LVITEMW) as isize);
}

fn format_unix_time(secs: u64) -> String {
    if secs == 0 {
        return String::new();
    }
    // Simple UTC+9 (KST) calendar formatting without external chrono crate.
    let kst = (secs.min(i64::MAX as u64) as i64).saturating_add(9 * 3600);
    let days = kst.div_euclid(86400);
    let rem = kst.rem_euclid(86400);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }, m as i64, d as i64)
}

unsafe fn sync_ft_progress_ui(hwnd: HWND, ctrl: &FileTransferController) {
    let pct = ctrl.progress_pct.load(Ordering::Relaxed).min(100);
    SendMessageW(GetDlgItem(hwnd, ID_PROGRESS), PBM_SETPOS, pct as usize, 0);
    let txt = ctrl.status_text.lock().unwrap().clone();
    SetWindowTextW(GetDlgItem(hwnd, ID_STATIC_STATUS), wide(&txt).as_ptr());

    let busy = ctrl.busy.load(Ordering::Acquire);
    EnableWindow(GetDlgItem(hwnd, ID_BTN_CANCEL), if busy { 1 } else { 0 });
    EnableWindow(GetDlgItem(hwnd, ID_BTN_SEND_FILES), if busy { 0 } else { 1 });
    EnableWindow(GetDlgItem(hwnd, ID_BTN_SEND_FOLDER), if busy { 0 } else { 1 });
    EnableWindow(GetDlgItem(hwnd, ID_BTN_DOWNLOAD), if busy { 0 } else { 1 });
}

unsafe fn selected_remote_indices(lv: HWND) -> Vec<usize> {
    let mut out = Vec::new();
    let mut idx = -1i32;
    loop {
        idx = SendMessageW(lv, LVM_GETNEXTITEM, idx as usize, LVNI_SELECTED as isize) as i32;
        if idx < 0 {
            break;
        }
        out.push(idx as usize);
    }
    out
}

unsafe extern "system" fn ft_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lp as *const CREATESTRUCTW);
        if !cs.lpCreateParams.is_null() {
            let slot = &mut *(cs.lpCreateParams as *mut Option<Box<WindowUserState>>);
            if let Some(boxed) = slot.take() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(boxed) as isize);
            }
        }
        return DefWindowProcW(hwnd, msg, wp, lp);
    }

    // Handle WM_NCDESTROY BEFORE borrowing any reference to WindowUserState (zero aliasing UB!).
    if msg == WM_NCDESTROY {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowUserState;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        if !ptr.is_null() {
            let boxed = Box::from_raw(ptr);
            DeleteObject(boxed.font as _);
            DeleteObject(boxed.bold_font as _);
        }
        return DefWindowProcW(hwnd, msg, wp, lp);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowUserState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }

    if msg == WM_CREATE {
        let st = &*ptr;
        create_ft_controls(hwnd, st);
        layout_ft_controls(hwnd);
        return 0;
    }

    // Clone the `Arc<FileTransferController>` immediately and NEVER keep `&WindowUserState`
    // across any re-entrant call (`pick_local_paths`, `ShellExecuteW`, `DestroyWindow`)!
    let ctrl = (*ptr).ctrl.clone();

    match msg {
        WM_SIZE => {
            layout_ft_controls(hwnd);
            0
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lp as *mut MINMAXINFO);
            mmi.ptMinTrackSize.x = 640;
            mmi.ptMinTrackSize.y = 400;
            0
        }
        WM_DROPFILES => {
            let paths = extract_dropped_paths(wp as HDROP);
            if !paths.is_empty() {
                ctrl.enqueue_upload(paths, true);
            }
            0
        }
        WM_APP_FT_LIST_READY => {
            populate_remote_list(hwnd, &ctrl);
            0
        }
        WM_APP_FT_PROGRESS => {
            sync_ft_progress_ui(hwnd, &ctrl);
            0
        }
        WM_APP_FT_DONE => {
            sync_ft_progress_ui(hwnd, &ctrl);
            // Auto-refresh remote folder listing after upload or reconnect!
            if wp != 0 || ctrl.entries.lock().unwrap().is_empty() {
                let cur = ctrl.current_remote_dir.lock().unwrap().clone();
                let next = if cur.is_empty() { None } else { Some(cur) };
                ctrl.request_list_dir(next);
            }
            0
        }
        WM_NOTIFY => {
            let hdr = &*(lp as *const NMHDR);
            if hdr.idFrom == ID_LIST_REMOTE as usize && hdr.code == NM_DBLCLK {
                let nia = &*(lp as *const NMITEMACTIVATE);
                if nia.iItem >= 0 {
                    let item = ctrl.entries.lock().unwrap().get(nia.iItem as usize).cloned();
                    if let Some(entry) = item {
                        if entry.is_dir {
                            ctrl.request_list_dir(Some(entry.full_path));
                        } else {
                            ctrl.enqueue_download(vec![entry.full_path]);
                        }
                    }
                }
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_COMMAND => {
            let notify = ((wp >> 16) & 0xFFFF) as u16;
            // Only handle BN_CLICKED (0) so EDIT focus/change notifications never steal focus from path box!
            if notify != 0 {
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            let id = (wp & 0xFFFF) as i32;
            match id {
                ID_BTN_SEND_FILES => {
                    let paths = pick_local_paths(
                        hwnd,
                        false,
                        true,
                        tr(
                            "Select files to send to the remote PC (multi-select supported)",
                            "원격 PC로 보낼 파일 선택 (다중 선택 가능)",
                        ),
                    );
                    if IsWindow(hwnd) == 0 {
                        return 0;
                    }
                    if !paths.is_empty() {
                        ctrl.enqueue_upload(paths, true);
                    }
                }
                ID_BTN_SEND_FOLDER => {
                    let paths = pick_local_paths(
                        hwnd,
                        true,
                        true,
                        tr("Select folder(s) to send to the remote PC", "원격 PC로 보낼 폴더 선택"),
                    );
                    if IsWindow(hwnd) == 0 {
                        return 0;
                    }
                    if !paths.is_empty() {
                        ctrl.enqueue_upload(paths, true);
                    }
                }
                ID_BTN_DOWNLOAD => {
                    let lv = GetDlgItem(hwnd, ID_LIST_REMOTE);
                    let sel = selected_remote_indices(lv);
                    if sel.is_empty() {
                        *ctrl.status_text.lock().unwrap() = tr(
                            "Select a file or folder from the list first (or double-click a file to download immediately).",
                            "목록에서 받을 파일이나 폴더를 먼저 선택하세요 (더블클릭으로도 바로 받을 수 있습니다).",
                        )
                        .into();
                        sync_ft_progress_ui(hwnd, &ctrl);
                    } else {
                        let entries = ctrl.entries.lock().unwrap();
                        let targets: Vec<String> = sel
                            .into_iter()
                            .filter_map(|i| entries.get(i).map(|e| e.full_path.clone()))
                            .collect();
                        drop(entries);
                        if !targets.is_empty() {
                            ctrl.enqueue_download(targets);
                        }
                    }
                }
                ID_BTN_OPEN_LOCAL => {
                    let dir = ctrl.local_download_dir.lock().unwrap().clone();
                    let _ = std::fs::create_dir_all(&dir);
                    let op = wide("open");
                    let target = wide(&dir.to_string_lossy());
                    ShellExecuteW(null_mut(), op.as_ptr(), target.as_ptr(), null(), null(), SW_SHOWNORMAL);
                    if IsWindow(hwnd) == 0 {
                        return 0;
                    }
                }
                ID_BTN_CHANGE_LOCAL => {
                    let picked = pick_local_paths(
                        hwnd,
                        true,
                        false,
                        tr("Select local folder to save remote files", "원격 파일을 저장할 로컬 폴더 선택"),
                    );
                    if IsWindow(hwnd) == 0 {
                        return 0;
                    }
                    if let Some(dir) = picked.into_iter().next() {
                        *ctrl.local_download_dir.lock().unwrap() = dir.clone();
                        SetWindowTextW(
                            GetDlgItem(hwnd, ID_STATIC_LOCAL_DIR),
                            wide(&format!("{}: {}", tr("Local save folder", "로컬 저장 위치"), dir.display())).as_ptr(),
                        );
                    }
                }
                ID_BTN_REFRESH => {
                    let cur = ctrl.current_remote_dir.lock().unwrap().clone();
                    ctrl.request_list_dir(Some(cur));
                }
                ID_BTN_UP => {
                    let parent = ctrl.parent_remote_dir.lock().unwrap().clone();
                    ctrl.request_list_dir(Some(parent));
                }
                ID_BTN_QUICK_RECV => {
                    let p = ctrl.host_dirs.lock().unwrap().as_ref().map(|d| d.default_recv_dir.clone());
                    ctrl.request_list_dir(p);
                }
                ID_BTN_QUICK_DESKTOP => {
                    let p = ctrl.host_dirs.lock().unwrap().as_ref().map(|d| d.desktop_dir.clone());
                    ctrl.request_list_dir(p);
                }
                ID_BTN_QUICK_DOWNLOADS => {
                    let p = ctrl.host_dirs.lock().unwrap().as_ref().map(|d| d.downloads_dir.clone());
                    ctrl.request_list_dir(p);
                }
                ID_BTN_QUICK_DOCS => {
                    let p = ctrl.host_dirs.lock().unwrap().as_ref().map(|d| d.documents_dir.clone());
                    ctrl.request_list_dir(p);
                }
                ID_BTN_QUICK_ROOT => {
                    ctrl.request_list_dir(Some(String::new()));
                }
                ID_BTN_CANCEL => {
                    ctrl.cancel.store(true, Ordering::Release);
                    *ctrl.status_text.lock().unwrap() =
                        tr("Cancelling transfer...", "전송 취소 요청 중...").into();
                    sync_ft_progress_ui(hwnd, &ctrl);
                }
                _ => return DefWindowProcW(hwnd, msg, wp, lp),
            }
            if IsWindow(hwnd) != 0 {
                let lv = GetDlgItem(hwnd, ID_LIST_REMOTE);
                if !lv.is_null() {
                    SetFocus(lv);
                }
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            ctrl.ft_hwnd.store(0, Ordering::Release);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
