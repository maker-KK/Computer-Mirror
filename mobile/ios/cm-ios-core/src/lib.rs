//! C-ABI static library bridge exposing Computer Mirror's pure-Rust v2.0 networking,
//! Reed-Solomon FEC, HMAC-SHA256 PSK auth, audio jitter buffer, and CMF2 file transfer
//! engine to the native iOS SwiftUI + VideoToolbox + Metal application.

use computer_mirror::agent_ipc::{key_name_to_events, unicode_text_to_events};
use computer_mirror::audio::{AudioJitterBuffer, AUDIO_FRAME_I16_COUNT};
use computer_mirror::config::{CodecChoice, DEFAULT_VIDEO_PORT};
use computer_mirror::file_transfer::format_bytes;
use computer_mirror::i18n::{is_korean, set_lang_setting, tr};
use computer_mirror::protocol::{ClipboardFormat, KeyEvent, VideoCodec};
use computer_mirror::viewer_core::{
    probe_host_rtt, CoreViewerOptions, ViewerCoreSession, ViewerCoreState,
};
use std::ffi::{c_char, c_void, CStr};
use std::net::Ipv4Addr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CmIosConfig {
    pub host_name: *const c_char,
    pub host_ip: *const c_char,
    pub lan_ip: *const c_char,
    pub video_port: u16,
    pub codec: u8,
    pub fps: u16,
    pub bitrate_mbps: u16,
    pub fec_percent: u8,
    pub req_width: u16,
    pub req_height: u16,
    pub audio_enabled: u8,
    pub auth_psk: *const c_char,
}

pub type CmIosVideoFrameFn = Option<
    extern "C" fn(
        ctx: *mut c_void,
        codec: u8,
        is_keyframe: u8,
        width: u16,
        height: u16,
        capture_us: u64,
        encode_us: u16,
        data: *const u8,
        len: usize,
    ),
>;

pub type CmIosAudioPcmFn =
    Option<extern "C" fn(ctx: *mut c_void, samples_i16: *const i16, sample_count: usize)>;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CmIosCallbacks {
    pub ctx: *mut c_void,
    pub on_video_frame: CmIosVideoFrameFn,
    pub on_audio_pcm: CmIosAudioPcmFn,
}

unsafe impl Send for CmIosCallbacks {}
unsafe impl Sync for CmIosCallbacks {}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CmIosTelemetry {
    pub connected: u8,
    pub reconnecting: u8,
    pub uipi_blocked: u8,
    pub codec: u8,
    pub stream_w: u32,
    pub stream_h: u32,
    pub rx_fps_x10: u32,
    pub encode_us: u32,
    pub decode_us: u32,
    pub srtt_us: u32,
    pub jitter_us: u32,
    pub bitrate_kbps: u32,
    pub loss_permille: u32,
    pub fec_recovered_total: u64,
    pub frames_rendered: u64,
    pub monitor_idx: u8,
    pub monitor_count: u8,
    pub audio_buf_ms: u32,
    pub is_macos_host: u8,
    pub encoder_name: [c_char; 64],
    pub status_line: [c_char; 128],
}

impl Default for CmIosTelemetry {
    fn default() -> Self {
        Self {
            connected: 0,
            reconnecting: 0,
            uipi_blocked: 0,
            codec: 0,
            stream_w: 0,
            stream_h: 0,
            rx_fps_x10: 0,
            encode_us: 0,
            decode_us: 0,
            srtt_us: 0,
            jitter_us: 0,
            bitrate_kbps: 0,
            loss_permille: 0,
            fec_recovered_total: 0,
            frames_rendered: 0,
            monitor_idx: 0,
            monitor_count: 0,
            audio_buf_ms: 0,
            is_macos_host: 0,
            encoder_name: [0; 64],
            status_line: [0; 128],
        }
    }
}

pub struct CmIosSession {
    core: Option<ViewerCoreSession>,
    state: Arc<ViewerCoreState>,
    pump_alive: Arc<AtomicBool>,
    video_pump: Option<JoinHandle<()>>,
    audio_pump: Option<JoinHandle<()>>,
}

unsafe fn cstr_to_string(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    CStr::from_ptr(ptr).to_str().ok().map(str::to_owned)
}

fn write_c_buf_utf8(dst: &mut [c_char], text: &str) {
    if dst.is_empty() {
        return;
    }
    let max_bytes = dst.len() - 1;
    let mut end = text.len().min(max_bytes);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let bytes = &text.as_bytes()[..end];
    for (i, &b) in bytes.iter().enumerate() {
        dst[i] = b as c_char;
    }
    dst[end] = 0;
}

unsafe fn write_err(err_buf: *mut c_char, err_cap: usize, msg: &str) {
    if err_buf.is_null() || err_cap == 0 {
        return;
    }
    let slice = std::slice::from_raw_parts_mut(err_buf, err_cap);
    write_c_buf_utf8(slice, msg);
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_set_lang(lang_code: *const c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let code = cstr_to_string(lang_code).unwrap_or_default();
        set_lang_setting(&code);
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_probe_rtt(
    ip: *const c_char,
    video_port: u16,
    timeout_ms: u32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(ip_str) = cstr_to_string(ip) else {
            return -1;
        };
        let Ok(addr) = ip_str.trim().parse::<Ipv4Addr>() else {
            return -1;
        };
        let port = if video_port == 0 {
            DEFAULT_VIDEO_PORT
        } else {
            video_port
        };
        let timeout = Duration::from_millis(u64::from(timeout_ms.clamp(50, 5000)));
        probe_host_rtt(addr, port, timeout)
            .map(|ms| ms as i32)
            .unwrap_or(-1)
    }))
    .unwrap_or(-1)
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_session_start(
    cfg: *const CmIosConfig,
    cbs: CmIosCallbacks,
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut CmIosSession {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if cfg.is_null() {
            write_err(err_buf, err_cap, tr("Configuration is empty.", "설정이 비어 있습니다."));
            return std::ptr::null_mut();
        }
        let c = &*cfg;
        let host_ip_str = cstr_to_string(c.host_ip).unwrap_or_default();
        let Ok(host_ip) = host_ip_str.trim().parse::<Ipv4Addr>() else {
            write_err(err_buf, err_cap, tr("Invalid IPv4 address.", "올바르지 않은 IPv4 주소입니다."));
            return std::ptr::null_mut();
        };
        let lan_ip = cstr_to_string(c.lan_ip)
            .and_then(|s| s.trim().parse::<Ipv4Addr>().ok());
        let host_name = cstr_to_string(c.host_name)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| host_ip.to_string());
        let auth_psk = cstr_to_string(c.auth_psk).unwrap_or_default();
        let video_port = if c.video_port == 0 {
            DEFAULT_VIDEO_PORT
        } else {
            c.video_port
        };
        let codec = match c.codec {
            1 => CodecChoice::H264,
            2 => CodecChoice::Hevc,
            _ => CodecChoice::Auto,
        };
        let preferred_auto_codec = VideoCodec::Hevc;
        let fps = c.fps.clamp(15, 120);
        let bitrate_mbps = c.bitrate_mbps.clamp(2, 60);
        let fec_percent = c.fec_percent.min(50);

        let opts = CoreViewerOptions {
            host_name,
            host_ip,
            lan_ip,
            video_port,
            codec,
            preferred_auto_codec,
            fps,
            bitrate_mbps,
            fec_percent,
            req_width: c.req_width,
            req_height: c.req_height,
            // CRITICAL INVARIANT: Mobile disconnect must NEVER lock or blank the user's desktop.
            privacy_curtain: false,
            lock_on_disconnect: false,
            audio_enabled: c.audio_enabled != 0,
            auth_psk,
            headless_bench_secs: None,
            targets: Vec::new(),
            current_target_idx: None,
            previous_target_idx: None,
            window_state: None,
            push_clipboard_on_connect: false,
            bridged_clipboard_text: None,
        };

        let mut core = match ViewerCoreSession::start(opts) {
            Ok(s) => s,
            Err(e) => {
                write_err(
                    err_buf,
                    err_cap,
                    &format!("{}: {e}", tr("Failed to start session", "세션 시작 실패")),
                );
                return std::ptr::null_mut();
            }
        };

        let state = core.state.clone();
        let (frame_rx, audio_rx) = core.take_receivers();
        let pump_alive = Arc::new(AtomicBool::new(true));

        let ctx_addr = cbs.ctx as usize;
        let on_video = cbs.on_video_frame;
        let on_audio = cbs.on_audio_pcm;

        let vid_alive = pump_alive.clone();
        let vid_state = state.clone();
        let video_pump = std::thread::Builder::new()
            .name("cm-ios-video-rx".into())
            .spawn(move || {
                while vid_alive.load(Ordering::Acquire) && vid_state.running.load(Ordering::Acquire)
                {
                    match frame_rx.recv_timeout(Duration::from_millis(25)) {
                        Ok(frame) => {
                            if let Some(cb) = on_video {
                                cb(
                                    ctx_addr as *mut c_void,
                                    frame.codec as u8,
                                    if frame.is_keyframe { 1 } else { 0 },
                                    frame.width,
                                    frame.height,
                                    frame.capture_us,
                                    frame.encode_us,
                                    frame.data.as_ptr(),
                                    frame.data.len(),
                                );
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .ok();

        let aud_alive = pump_alive.clone();
        let aud_state = state.clone();
        let audio_pump = std::thread::Builder::new()
            .name("cm-ios-audio-rx".into())
            .spawn(move || {
                let mut jb = AudioJitterBuffer::new(0);
                let mut cur_sess_id = 0u64;
                let mut pcm = vec![0i16; AUDIO_FRAME_I16_COUNT];
                let mut next_tick = Instant::now();

                while aud_alive.load(Ordering::Acquire)
                    && aud_state.running.load(Ordering::Acquire)
                {
                    let sess_id = aud_state
                        .active_session()
                        .map(|s| s.session_id)
                        .unwrap_or(0);
                    if sess_id != cur_sess_id {
                        cur_sess_id = sess_id;
                        jb.reset(sess_id);
                    }

                    loop {
                        let now = Instant::now();
                        if now >= next_tick {
                            break;
                        }
                        let wait = (next_tick - now).min(Duration::from_millis(5));
                        match audio_rx.recv_timeout(wait) {
                            Ok(raw) => {
                                if aud_state.audio_enabled.load(Ordering::Relaxed) {
                                    jb.push_packet(&raw);
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => break,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    while let Ok(raw) = audio_rx.try_recv() {
                        if aud_state.audio_enabled.load(Ordering::Relaxed) {
                            jb.push_packet(&raw);
                        }
                    }

                    jb.update_network_jitter_us(
                        aud_state.telemetry.jitter_us.load(Ordering::Relaxed),
                    );
                    if aud_state.audio_enabled.load(Ordering::Relaxed) {
                        jb.pull_frames(&mut pcm);
                        if !jb.is_priming() {
                            if let Some(cb) = on_audio {
                                cb(ctx_addr as *mut c_void, pcm.as_ptr(), pcm.len());
                            }
                        }
                    }
                    aud_state
                        .telemetry
                        .audio_buf_ms
                        .store(jb.buffered_ms(), Ordering::Relaxed);
                    aud_state
                        .telemetry
                        .audio_fec_recovered
                        .store(jb.stats.fec_recovered, Ordering::Relaxed);

                    next_tick += Duration::from_millis(5);
                    let now = Instant::now();
                    if next_tick + Duration::from_millis(20) < now {
                        next_tick = now;
                    }
                }
            })
            .ok();

        Box::into_raw(Box::new(CmIosSession {
            core: Some(core),
            state,
            pump_alive,
            video_pump,
            audio_pump,
        }))
    }));

    match res {
        Ok(ptr) => ptr,
        Err(_) => {
            write_err(
                err_buf,
                err_cap,
                tr(
                    "Exception while initializing Rust core.",
                    "Rust 코어 초기화 중 예외가 발생했습니다.",
                ),
            );
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_session_stop(s: *mut CmIosSession) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if s.is_null() {
            return;
        }
        let mut session = Box::from_raw(s);
        session.pump_alive.store(false, Ordering::Release);
        session.state.stop();
        // Always disconnect via shutdown_for_switch() so the remote desktop never locks.
        if let Some(core) = session.core.take() {
            let _ = core.shutdown_for_switch();
        }
        if let Some(h) = session.video_pump.take() {
            let _ = h.join();
        }
        if let Some(h) = session.audio_pump.take() {
            let _ = h.join();
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_session_telemetry(s: *const CmIosSession, out: *mut CmIosTelemetry) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if s.is_null() || out.is_null() {
            return;
        }
        let session = &*s;
        let t = &session.state.telemetry;
        let mut snap = CmIosTelemetry {
            connected: u8::from(t.connected.load(Ordering::Relaxed)),
            reconnecting: u8::from(t.reconnecting.load(Ordering::Relaxed)),
            uipi_blocked: u8::from(t.uipi_blocked.load(Ordering::Relaxed)),
            codec: t.codec.load(Ordering::Relaxed),
            stream_w: t.stream_w.load(Ordering::Relaxed),
            stream_h: t.stream_h.load(Ordering::Relaxed),
            rx_fps_x10: t.rx_fps_x10.load(Ordering::Relaxed),
            encode_us: t.encode_us.load(Ordering::Relaxed),
            decode_us: t.decode_us.load(Ordering::Relaxed),
            srtt_us: t.srtt_us.load(Ordering::Relaxed),
            jitter_us: t.jitter_us.load(Ordering::Relaxed),
            bitrate_kbps: t.bitrate_kbps.load(Ordering::Relaxed),
            loss_permille: t.loss_permille.load(Ordering::Relaxed),
            fec_recovered_total: t.fec_recovered_total.load(Ordering::Relaxed),
            frames_rendered: t.frames_rendered.load(Ordering::Relaxed),
            monitor_idx: t.monitor_idx.load(Ordering::Relaxed),
            monitor_count: t.monitor_count.load(Ordering::Relaxed),
            audio_buf_ms: t.audio_buf_ms.load(Ordering::Relaxed),
            is_macos_host: u8::from(session.state.is_macos_host()),
            encoder_name: [0; 64],
            status_line: [0; 128],
        };
        if let Ok(enc) = t.encoder_name.lock() {
            write_c_buf_utf8(&mut snap.encoder_name, &enc);
        }
        if let Ok(status) = t.status_line.lock() {
            write_c_buf_utf8(&mut snap.status_line, &status);
        }
        *out = snap;
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_session_report_decode_us(s: *const CmIosSession, decode_us: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if s.is_null() {
            return;
        }
        let session = &*s;
        let t = &session.state.telemetry;
        t.decode_us.store(decode_us, Ordering::Relaxed);
        t.frames_rendered.fetch_add(1, Ordering::Relaxed);
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_send_mouse(
    s: *const CmIosSession,
    x_norm: u16,
    y_norm: u16,
    buttons: u8,
    wheel_v: i16,
    wheel_h: i16,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if s.is_null() {
            return;
        }
        (*s).state
            .send_mouse(x_norm, y_norm, buttons, wheel_v, wheel_h);
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_send_key(
    s: *const CmIosSession,
    flags: u8,
    scancode: u16,
    vk: u16,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if s.is_null() {
            return;
        }
        (*s).state.send_key(KeyEvent {
            flags,
            scancode,
            vk,
        });
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_send_unicode_text(
    s: *const CmIosSession,
    utf8_text: *const c_char,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if s.is_null() {
            return;
        }
        let Some(text) = cstr_to_string(utf8_text) else {
            return;
        };
        let events = unicode_text_to_events(&text);
        let state = &(*s).state;
        for ev in events {
            state.send_key(ev);
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_send_key_chord(
    s: *const CmIosSession,
    chord_utf8: *const c_char,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if s.is_null() {
            return 0;
        }
        let Some(spec) = cstr_to_string(chord_utf8) else {
            return 0;
        };
        let Some(events) = key_name_to_events(&spec) else {
            return 0;
        };
        let state = &(*s).state;
        for ev in events {
            state.send_key(ev);
        }
        1
    }))
    .unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_release_all(s: *const CmIosSession) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !s.is_null() {
            (*s).state.release_all();
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_request_idr(s: *const CmIosSession) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !s.is_null() {
            (*s).state.request_idr();
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_switch_monitor(s: *const CmIosSession) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !s.is_null() {
            (*s).state.switch_monitor();
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_set_control_enabled(s: *const CmIosSession, enabled: u8) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !s.is_null() {
            let session = &*s;
            let en = enabled != 0;
            session.state.control_enabled.store(en, Ordering::Relaxed);
            if !en {
                session.state.release_all();
            }
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_set_audio_enabled(s: *const CmIosSession, enabled: u8) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !s.is_null() {
            let session = &*s;
            session
                .state
                .audio_enabled
                .store(enabled != 0, Ordering::Relaxed);
            session.state.send_host_policy();
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_send_clipboard_text(
    s: *const CmIosSession,
    utf8_text: *const c_char,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if s.is_null() {
            return;
        }
        if let Some(text) = cstr_to_string(utf8_text) {
            (*s).state
                .send_clipboard(ClipboardFormat::Utf8Text, text.as_bytes());
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_poll_clipboard_text(
    s: *const CmIosSession,
    out_buf: *mut c_char,
    out_cap: usize,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if s.is_null() || out_buf.is_null() || out_cap == 0 {
            return -1;
        }
        let Some((fmt, data)) = (*s).state.take_incoming_clipboard() else {
            return 0;
        };
        if fmt != ClipboardFormat::Utf8Text {
            return 0;
        }
        if data.len() >= out_cap {
            return -1;
        }
        let slice = std::slice::from_raw_parts_mut(out_buf, out_cap);
        for (i, &b) in data.iter().enumerate() {
            slice[i] = b as c_char;
        }
        slice[data.len()] = 0;
        data.len() as i32
    }))
    .unwrap_or(-1)
}

#[no_mangle]
pub unsafe extern "C" fn cm_ios_upload_file(
    s: *const CmIosSession,
    local_path: *const c_char,
    out_msg: *mut c_char,
    out_cap: usize,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if s.is_null() {
            write_err(out_msg, out_cap, tr("No active session.", "활성 세션이 없습니다."));
            return 0;
        }
        let Some(path_str) = cstr_to_string(local_path) else {
            write_err(out_msg, out_cap, tr("Invalid file path.", "잘못된 파일 경로입니다."));
            return 0;
        };
        let path = PathBuf::from(path_str);
        if !path.exists() {
            write_err(out_msg, out_cap, tr("File not found.", "파일을 찾을 수 없습니다."));
            return 0;
        }
        let mut client = match (*s).state.connect_file_client() {
            Ok(c) => c,
            Err(e) => {
                write_err(
                    out_msg,
                    out_cap,
                    &format!("{}: {e}", tr("Failed to connect file channel", "파일 채널 연결 실패")),
                );
                return 0;
            }
        };
        let dest = client.host_dirs.default_recv_dir.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        match client.upload_paths(&[path], &dest, &cancel, &mut |_| {}) {
            Ok(summary) => {
                let msg = if is_korean() {
                    format!(
                        "전송 완료 ({}개, {}) → {}",
                        summary.files_transferred,
                        format_bytes(summary.total_bytes),
                        dest
                    )
                } else {
                    format!(
                        "Transfer complete ({} files, {}) → {}",
                        summary.files_transferred,
                        format_bytes(summary.total_bytes),
                        dest
                    )
                };
                write_err(out_msg, out_cap, &msg);
                1
            }
            Err(e) => {
                write_err(
                    out_msg,
                    out_cap,
                    &format!("{}: {e}", tr("Transfer failed", "전송 실패")),
                );
                0
            }
        }
    }))
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn write_c_buf_utf8_truncates_on_char_boundary() {
        let mut buf = [0 as c_char; 6];
        // "가나다" = 9 bytes (3 bytes each) -> fits only "가" (3 bytes + NUL)
        write_c_buf_utf8(&mut buf, "가나다");
        let parsed = unsafe { CStr::from_ptr(buf.as_ptr()).to_str().unwrap() };
        assert_eq!(parsed, "가");
    }

    #[test]
    fn null_safety_and_invalid_ip_fail_cleanly() {
        unsafe {
            assert_eq!(cm_ios_probe_rtt(std::ptr::null(), 48760, 100), -1);
            let bad = CString::new("not-an-ip").unwrap();
            assert_eq!(cm_ios_probe_rtt(bad.as_ptr(), 48760, 100), -1);

            let mut err = [0 as c_char; 128];
            let cfg = CmIosConfig {
                host_name: std::ptr::null(),
                host_ip: bad.as_ptr(),
                lan_ip: std::ptr::null(),
                video_port: 48760,
                codec: 0,
                fps: 60,
                bitrate_mbps: 15,
                fec_percent: 15,
                req_width: 0,
                req_height: 0,
                audio_enabled: 0,
                auth_psk: std::ptr::null(),
            };
            let cbs = CmIosCallbacks {
                ctx: std::ptr::null_mut(),
                on_video_frame: None,
                on_audio_pcm: None,
            };
            let ptr = cm_ios_session_start(&cfg, cbs, err.as_mut_ptr(), err.len());
            assert!(ptr.is_null());
            let msg = CStr::from_ptr(err.as_ptr()).to_str().unwrap();
            assert!(msg.contains("IPv4"), "unexpected msg: {msg}");

            cm_ios_session_stop(std::ptr::null_mut());
            cm_ios_release_all(std::ptr::null());
            assert_eq!(cm_ios_send_key_chord(std::ptr::null(), std::ptr::null()), 0);
        }
    }

    #[test]
    fn telemetry_default_layout_and_zeroed() {
        let t = CmIosTelemetry::default();
        assert_eq!(t.connected, 0);
        assert_eq!(t.encoder_name.len(), 64);
        assert_eq!(t.status_line.len(), 128);
    }

    #[test]
    fn unicode_and_chord_helpers_work() {
        assert!(!unicode_text_to_events("안녕").is_empty());
        assert!(key_name_to_events("ctrl+c").is_some());
        assert!(key_name_to_events("alt+tab").is_some());
        assert!(key_name_to_events("win+d").is_some());
    }
}
