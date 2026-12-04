//! Event-driven Windows Clipboard watcher & writer (`WM_CLIPBOARDUPDATE`).
//!
//! - ZERO 250ms polling! Never locks the clipboard unless the user actually copies something,
//!   eliminating clipboard contention errors in Excel, Word, and IDEs.
//! - Supports both UTF-8 Text (`CF_UNICODETEXT`) and Bitmap Images (`CF_DIB`, up to 4 MiB).
//! - Tracks the last hash we wrote so remote updates never echo back in a loop.

use crate::protocol::{fnv1a_64, ClipboardFormat, CLIPBOARD_MAX_BYTES};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CF_UNICODETEXT_U32: u32 = 13;
const CF_DIB_U32: u32 = 8;

#[derive(Debug, Clone)]
pub struct ClipboardPayload {
    pub format: ClipboardFormat,
    pub data: Vec<u8>,
    pub hash64: u64,
}

static LAST_WRITTEN_HASH: AtomicU64 = AtomicU64::new(0);

/// Reads the current OS clipboard (preferring UTF-8 text, then DIB image if within 4 MiB).
pub fn read_clipboard() -> Option<ClipboardPayload> {
    unsafe {
        // Brief retry in case another app holds clipboard for <5ms right at WM_CLIPBOARDUPDATE.
        let mut opened = false;
        for _ in 0..4 {
            if OpenClipboard(null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        if !opened {
            return None;
        }

        let result = (|| {
            if IsClipboardFormatAvailable(CF_UNICODETEXT_U32) != 0 {
                let h = GetClipboardData(CF_UNICODETEXT_U32);
                if !h.is_null() {
                    let size_bytes = GlobalSize(h);
                    let ptr = GlobalLock(h) as *const u16;
                    if !ptr.is_null() && size_bytes >= 2 {
                        let max_units = size_bytes / 2;
                        let slice = std::slice::from_raw_parts(ptr, max_units);
                        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                        let text = String::from_utf16_lossy(&slice[..end]);
                        GlobalUnlock(h);
                        let bytes = text.into_bytes();
                        if !bytes.is_empty() && bytes.len() <= CLIPBOARD_MAX_BYTES {
                            let hash64 = fnv1a_64(&bytes);
                            return Some(ClipboardPayload {
                                format: ClipboardFormat::Utf8Text,
                                data: bytes,
                                hash64,
                            });
                        }
                    } else if !ptr.is_null() {
                        GlobalUnlock(h);
                    }
                }
            }
            if IsClipboardFormatAvailable(CF_DIB_U32) != 0 {
                let h = GetClipboardData(CF_DIB_U32);
                if !h.is_null() {
                    let size_bytes = GlobalSize(h);
                    if size_bytes > 0 && size_bytes <= CLIPBOARD_MAX_BYTES {
                        let ptr = GlobalLock(h) as *const u8;
                        if !ptr.is_null() {
                            let bytes = std::slice::from_raw_parts(ptr, size_bytes).to_vec();
                            GlobalUnlock(h);
                            let hash64 = fnv1a_64(&bytes);
                            return Some(ClipboardPayload {
                                format: ClipboardFormat::DibImage,
                                data: bytes,
                                hash64,
                            });
                        }
                    }
                }
            }
            None
        })();

        CloseClipboard();
        result
    }
}

/// Writes UTF-8 text or a DIB image to the OS clipboard and records its hash to prevent echo.
pub fn write_clipboard(format: ClipboardFormat, data: &[u8]) -> bool {
    if data.is_empty() || data.len() > CLIPBOARD_MAX_BYTES {
        return false;
    }
    let hash = fnv1a_64(data);
    LAST_WRITTEN_HASH.store(hash, Ordering::Relaxed);

    let (cf, raw_bytes): (u32, Vec<u8>) = match format {
        ClipboardFormat::Utf8Text => {
            let Ok(text) = std::str::from_utf8(data) else {
                return false;
            };
            let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
            let mut bytes = Vec::with_capacity(wide.len() * 2);
            for u in wide {
                bytes.extend_from_slice(&u.to_ne_bytes());
            }
            (CF_UNICODETEXT_U32, bytes)
        }
        ClipboardFormat::DibImage => (CF_DIB_U32, data.to_vec()),
    };

    unsafe {
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        if !opened {
            return false;
        }
        EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, raw_bytes.len());
        if hmem.is_null() {
            CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(raw_bytes.as_ptr(), ptr, raw_bytes.len());
        GlobalUnlock(hmem);
        let ok = !SetClipboardData(cf, hmem).is_null();
        CloseClipboard();
        ok
    }
}

struct WatcherCtx {
    tx: mpsc::SyncSender<ClipboardPayload>,
}

unsafe extern "system" fn watcher_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WatcherCtx;
        if !ptr.is_null() {
            if let Some(payload) = read_clipboard() {
                // Skip echo of content we just wrote from the remote peer.
                if payload.hash64 != LAST_WRITTEN_HASH.load(Ordering::Relaxed) {
                    let _ = (*ptr).tx.try_send(payload);
                }
            }
        }
        return 0;
    }
    if msg == WM_DESTROY {
        RemoveClipboardFormatListener(hwnd);
        PostQuitMessage(0);
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Spawns a lightweight background thread with a hidden `HWND_MESSAGE` window listening
/// for `WM_CLIPBOARDUPDATE`. Returns a receiver that yields ONLY when the user copies locally.
pub fn spawn_clipboard_watcher() -> mpsc::Receiver<ClipboardPayload> {
    let (tx, rx) = mpsc::sync_channel(8);
    std::thread::spawn(move || unsafe {
        let instance = GetModuleHandleW(null());
        let class: Vec<u16> = "ComputerMirrorClipWatch\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            lpfnWndProc: Some(watcher_wndproc),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return;
        }
        let ctx = Box::new(WatcherCtx { tx });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(ctx) as isize);
        AddClipboardFormatListener(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WatcherCtx;
        if !ptr.is_null() {
            drop(Box::from_raw(ptr));
        }
    });
    rx
}
