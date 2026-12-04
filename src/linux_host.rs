//! Computer Mirror v2.0 Native Ubuntu/Linux Host (x86_64 & ARM64).
//!
//! - Capture: X11 (`XShmGetImage` + `XRandR`) & Wayland (`xdg-desktop-portal` RemoteDesktop + PipeWire) + `--pattern`
//! - Encode: In-process `libavcodec` (`NVENC` -> `VA-API` -> `V4L2-M2M` -> `libx264`/`libx265` zerolatency)
//! - Audio: Native 48 kHz stereo PulseAudio / PipeWire-Pulse (`@DEFAULT_MONITOR@`) + 1-of-4 XOR FEC
//! - Input: Native `XTest` (X11) / Wayland `RemoteDesktop` portal (`evdev` keycodes)
//! - File Transfer: Authenticated `CMF2` TCP `48762` server + HMAC-SHA256 PSK handshake.

use crate::audio::{AudioPacketizer, AUDIO_FRAME_I16_COUNT};
use crate::auth::ReplayGuard;
use crate::config::{AppConfig, AudioCodecChoice, CodecChoice};
use crate::fec_transport::{packetize_frame, BitrateController};
use crate::file_transfer::{spawn_file_server, FileServerControl};
use crate::protocol::*;
use socket2::SockRef;
use std::ffi::{c_char, c_void, CStr};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

extern "C" {
    fn cm_linux_free(ptr: *mut c_void);
    fn cm_linux_probe_hw();

    fn cm_linux_encoder_create(
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        fps: u32,
        bitrate_bps: u32,
        req_codec: u8,
    ) -> *mut c_void;
    fn cm_linux_encoder_codec(enc: *mut c_void) -> u8;
    fn cm_linux_encoder_name(enc: *mut c_void, out_buf: *mut c_char, cap: usize);
    fn cm_linux_encoder_set_bitrate(enc: *mut c_void, bps: u32);
    fn cm_linux_encoder_encode(
        enc: *mut c_void,
        bgra: *const u8,
        bgra_stride: u32,
        force_idr: u8,
        out_data: *mut *mut u8,
        out_len: *mut usize,
        out_is_keyframe: *mut u8,
        out_encode_us: *mut u16,
    ) -> u8;
    fn cm_linux_encoder_destroy(enc: *mut c_void);

    fn cm_linux_display_open(
        monitor_idx: u8,
        force_pattern: u8,
        force_x11: u8,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> *mut c_void;
    fn cm_linux_display_info(
        d: *mut c_void,
        out_w: *mut u32,
        out_h: *mut u32,
        out_mon_count: *mut u8,
        out_mon_idx: *mut u8,
        out_mode: *mut i32,
    );
    fn cm_linux_display_switch_monitor(d: *mut c_void, idx: u8);
    fn cm_linux_display_capture(
        d: *mut c_void,
        out_w: *mut u32,
        out_h: *mut u32,
        out_stride: *mut u32,
    ) -> *const u8;
    fn cm_linux_input_mouse(
        d: *mut c_void,
        x_norm: u16,
        y_norm: u16,
        buttons: u8,
        wheel_v: i16,
        wheel_h: i16,
    );
    fn cm_linux_input_key(d: *mut c_void, flags: u8, scancode: u16, vk: u16);
    fn cm_linux_input_release_all(d: *mut c_void);
    fn cm_linux_display_close(d: *mut c_void);

    fn cm_linux_audio_capture_open() -> *mut c_void;
    fn cm_linux_audio_capture_read(
        cap: *mut c_void,
        dst: *mut i16,
        samples: usize,
        timeout_ms: u32,
    ) -> i32;
    fn cm_linux_audio_capture_close(cap: *mut c_void);
}

struct SendPtr(*mut c_void);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

fn linux_log(msg: &str) {
    eprintln!("{msg}");
}

fn compute_target_dims(src_w: u32, src_h: u32, req_w: u32, req_h: u32) -> (u32, u32) {
    let mut w = src_w.max(64);
    let mut h = src_h.max(64);
    if req_w >= 640 && req_h >= 360 && (req_w < w || req_h < h) {
        let sx = req_w as f64 / w as f64;
        let sy = req_h as f64 / h as f64;
        let s = sx.min(sy).min(1.0);
        w = ((w as f64 * s).round() as u32).max(64);
        h = ((h as f64 * s).round() as u32).max(64);
    }
    (w & !1, h & !1)
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    for i in 0..args.len() {
        if args[i] == flag {
            return args.get(i + 1).cloned();
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{flag}=")) {
            return Some(rest.to_owned());
        }
    }
    None
}

fn codec_to_req_u8(c: CodecChoice) -> u8 {
    match c {
        CodecChoice::Auto => 0,
        CodecChoice::H264 => 1,
        CodecChoice::Hevc => 2,
        CodecChoice::Av1 => 3,
    }
}

pub fn run() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--probe-hw") {
        unsafe { cm_linux_probe_hw() };
        return Ok(());
    }

    let cfg_path = arg_value(&args, "--config").map(PathBuf::from);
    let mut cfg = AppConfig::load(cfg_path.as_deref());
    let loopback = args.iter().any(|a| a == "--loopback-test");
    let pattern = args.iter().any(|a| a == "--pattern");
    let force_x11 = args.iter().any(|a| a == "--x11");
    let force_no_audio = args.iter().any(|a| a == "--no-audio");

    if let Some(c) = arg_value(&args, "--codec") {
        cfg.codec = CodecChoice::parse(&c);
    }
    if let Some(f) = arg_value(&args, "--fps").and_then(|s| s.parse::<u16>().ok()) {
        cfg.fps = f.clamp(30, 120);
    }
    if let Some(b) = arg_value(&args, "--bitrate").and_then(|s| s.parse::<u16>().ok()) {
        cfg.bitrate_mbps = b.clamp(2, 100);
    }
    if let Some(m) = arg_value(&args, "--monitor").and_then(|s| s.parse::<u8>().ok()) {
        cfg.monitor_index = m;
    }
    if let Some(bind) = arg_value(&args, "--bind").and_then(|s| s.parse::<Ipv4Addr>().ok()) {
        cfg.bind_ip = bind;
    }
    if force_no_audio {
        cfg.audio_enabled = false;
    }
    if let Some(ac) = arg_value(&args, "--audio-codec") {
        cfg.audio_codec = AudioCodecChoice::parse(&ac);
    }
    if let Some(psk) = arg_value(&args, "--psk") {
        cfg.auth_psk = psk;
    }

    let bind_ip = if loopback {
        Ipv4Addr::LOCALHOST
    } else {
        cfg.bind_ip
    };

    let video_sock = UdpSocket::bind((bind_ip, cfg.video_port))?;
    let _ = SockRef::from(&video_sock).set_send_buffer_size(4 * 1024 * 1024);
    let _ = SockRef::from(&video_sock).set_recv_buffer_size(512 * 1024);
    let _ = video_sock.set_read_timeout(Some(Duration::from_millis(50)));

    let ctrl_sock = UdpSocket::bind((bind_ip, cfg.control_port))?;
    let _ = SockRef::from(&ctrl_sock).set_send_buffer_size(1024 * 1024);
    let _ = SockRef::from(&ctrl_sock).set_recv_buffer_size(1024 * 1024);
    ctrl_sock.set_read_timeout(Some(Duration::from_millis(8)))?;

    linux_log(&format!(
        "Computer Mirror v2.0 Ubuntu/Linux Host listening on {bind_ip} (video UDP {}, ctrl UDP {}, file TCP {}, loopback={loopback}, psk={}, audio={} [{}])",
        cfg.video_port,
        cfg.control_port,
        cfg.file_port,
        if cfg.auth_psk.is_empty() { "off" } else { "hmac-sha256" },
        cfg.audio_enabled,
        cfg.audio_codec.as_str()
    ));

    let file_stop = Arc::new(AtomicBool::new(false));
    let file_server = match spawn_file_server(
        bind_ip,
        cfg.file_port,
        cfg.peer_policy(),
        loopback,
        file_stop,
        linux_log,
    ) {
        Ok(fs) => Some(fs),
        Err(e) => {
            linux_log(&format!(
                "[file-server] Warning: failed to bind TCP {bind_ip}:{}: {e}",
                cfg.file_port
            ));
            None
        }
    };

    let replay_guard = Mutex::new(ReplayGuard::new());
    let mut last_auth_reject = Instant::now() - Duration::from_secs(10);
    let mut buf = [0u8; 2048];

    loop {
        let (n, peer) = match ctrl_sock.recv_from(&mut buf) {
            Ok(x) => x,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
            Err(e) => {
                if let Some(ref fs) = file_server {
                    fs.stop();
                }
                return Err(e);
            }
        };
        let SocketAddr::V4(peer_v4) = peer else {
            continue;
        };
        if !loopback && !cfg.is_peer_allowed(*peer_v4.ip()) {
            continue;
        }
        let Some((op, _)) = parse_ctrl_header(&buf[..n]) else {
            continue;
        };
        match op {
            CtrlOp::ProbeReq => {
                let mut reply = Vec::with_capacity(n);
                reply.extend_from_slice(&CTRL_MAGIC);
                reply.push(CtrlOp::ProbeAck as u8);
                if n > 5 {
                    reply.extend_from_slice(&buf[5..n]);
                }
                let _ = ctrl_sock.send_to(&reply, peer);
            }
            CtrlOp::HelloReq => {
                let req = if loopback {
                    let Some(r) = HelloRequest::decode(&buf[..n]) else {
                        continue;
                    };
                    r
                } else {
                    match verify_hello_request(
                        &buf[..n],
                        &cfg.auth_psk,
                        Some(&mut *replay_guard.lock().unwrap()),
                    ) {
                        Ok(r) => r,
                        Err(reason) => {
                            if last_auth_reject.elapsed() >= Duration::from_millis(500) {
                                last_auth_reject = Instant::now();
                                linux_log(&format!("[auth] Rejected HelloReq from {peer}: {reason}"));
                                let rej = encode_auth_rejected(reason);
                                let _ = ctrl_sock.send_to(&rej, peer);
                            }
                            continue;
                        }
                    }
                };
                if let Err(e) = run_session(
                    &cfg,
                    &video_sock,
                    &ctrl_sock,
                    peer,
                    req,
                    loopback,
                    pattern,
                    force_x11,
                    force_no_audio,
                    &replay_guard,
                    file_server.as_ref(),
                ) {
                    linux_log(&format!("[linux-host] Session ended: {e}"));
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    cfg: &AppConfig,
    video_sock: &UdpSocket,
    ctrl_sock: &UdpSocket,
    peer_ctrl: SocketAddr,
    initial_req: HelloRequest,
    loopback: bool,
    pattern: bool,
    force_x11: bool,
    force_no_audio: bool,
    replay_guard: &Mutex<ReplayGuard>,
    file_server: Option<&FileServerControl>,
) -> io::Result<()> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| io::Error::other("CSPRNG failed"))?;
    let session_id = u64::from_be_bytes(nonce[0..8].try_into().unwrap());
    let video_peer = Arc::new(Mutex::new(SocketAddr::new(
        peer_ctrl.ip(),
        initial_req.client_video_port,
    )));

    let mut err_buf = [0 as c_char; 256];
    let disp_raw = unsafe {
        cm_linux_display_open(
            cfg.monitor_index,
            (pattern || loopback) as u8,
            force_x11 as u8,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    let disp_raw = if disp_raw.is_null() && !pattern && !loopback {
        let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        return Err(io::Error::other(msg));
    } else if disp_raw.is_null() {
        unsafe { cm_linux_display_open(0, 1, 0, err_buf.as_mut_ptr(), err_buf.len()) }
    } else {
        disp_raw
    };
    if disp_raw.is_null() {
        return Err(io::Error::other("Failed to initialize Linux display backend"));
    }

    struct DispGuard(Arc<Mutex<SendPtr>>);
    impl Drop for DispGuard {
        fn drop(&mut self) {
            let p = self.0.lock().unwrap().0;
            if !p.is_null() {
                unsafe { cm_linux_display_close(p) };
            }
        }
    }
    let disp = Arc::new(Mutex::new(SendPtr(disp_raw)));
    let _disp_guard = DispGuard(disp.clone());

    let (mut src_w, mut src_h, mut mon_count, mut mon_idx, mut mode) = (0u32, 0u32, 1u8, 0u8, 0i32);
    unsafe {
        cm_linux_display_info(
            disp_raw,
            &mut src_w,
            &mut src_h,
            &mut mon_count,
            &mut mon_idx,
            &mut mode,
        );
    }

    let req_codec = if initial_req.req_codec > 0 {
        initial_req.req_codec
    } else {
        codec_to_req_u8(cfg.codec)
    };
    let fps = if initial_req.req_fps >= 30 {
        initial_req.req_fps.clamp(30, 120)
    } else {
        cfg.fps
    };
    let init_mbps = if initial_req.req_bitrate_kbps >= 2000 {
        ((initial_req.req_bitrate_kbps + 999) / 1000).clamp(2, 100) as u16
    } else {
        cfg.bitrate_mbps
    };
    let fec_pct = initial_req.fec_percent.min(50);

    let (mut enc_w, mut enc_h) = compute_target_dims(
        src_w,
        src_h,
        u32::from(initial_req.req_width),
        u32::from(initial_req.req_height),
    );
    let mut enc_ptr = unsafe {
        cm_linux_encoder_create(
            src_w,
            src_h,
            enc_w,
            enc_h,
            u32::from(fps),
            u32::from(init_mbps) * 1_000_000,
            req_codec,
        )
    };
    if enc_ptr.is_null() {
        return Err(io::Error::other(
            "Failed to open libavcodec video encoder (install libx264/libx265 or VA-API/NVENC)",
        ));
    }

    let mut wire_codec =
        VideoCodec::from_u8(unsafe { cm_linux_encoder_codec(enc_ptr) }).unwrap_or(VideoCodec::H264);
    let mut enc_name_buf = [0 as c_char; 64];
    unsafe { cm_linux_encoder_name(enc_ptr, enc_name_buf.as_mut_ptr(), enc_name_buf.len()) };
    let enc_name = unsafe { CStr::from_ptr(enc_name_buf.as_ptr()) }
        .to_string_lossy()
        .into_owned();

    // Register file-server session BEFORE sending HelloAck so immediate CMF2 uploads never race.
    if let Some(fs) = file_server {
        if let SocketAddr::V4(v4) = peer_ctrl {
            fs.set_session(session_id, nonce, *v4.ip());
        }
    }
    struct FileAuthGuard<'a>(Option<&'a FileServerControl>, u64);
    impl Drop for FileAuthGuard<'_> {
        fn drop(&mut self) {
            if let Some(fs) = self.0 {
                fs.clear_session(self.1);
            }
        }
    }
    let _file_auth_guard = FileAuthGuard(file_server, session_id);

    let ack = HelloAck {
        nonce,
        session_id,
        codec: wire_codec,
        width: enc_w as u16,
        height: enc_h as u16,
        fps,
        monitor_count: mon_count,
        monitor_idx: mon_idx,
        encoder_name: enc_name.clone(),
    };
    let ack_bytes = ack.encode();
    let _ = ctrl_sock.send_to(&ack_bytes, peer_ctrl);

    let mode_str = match mode {
        2 => "Wayland-Portal/PipeWire",
        1 => "X11-XShm",
        _ => "TestPattern",
    };
    linux_log(&format!(
        "[linux-host] Session {session_id:016x} opened for {peer_ctrl} ({mode_str}): {:?} {src_w}x{src_h} -> {enc_w}x{enc_h}@{fps}fps {init_mbps}Mbps [{enc_name}]",
        wire_codec
    ));

    let alive = Arc::new(AtomicBool::new(true));
    let force_idr = Arc::new(AtomicBool::new(true));
    let audio_enabled = Arc::new(AtomicBool::new(
        !loopback && !pattern && !force_no_audio && cfg.audio_enabled,
    ));
    let target_bitrate = Arc::new(AtomicU32::new(u32::from(init_mbps) * 1_000_000));
    let requested_monitor = Arc::new(AtomicU8::new(mon_idx));

    std::thread::scope(|scope| {
        // Thread 0: Authenticated CMVB video-channel NAT-bind listener
        let _bind_handle = if let Ok(bsock) = video_sock.try_clone() {
            let b_alive = alive.clone();
            let b_peer = video_peer.clone();
            let b_idr = force_idr.clone();
            let b_policy = cfg.peer_policy();
            Some(scope.spawn(move || {
                let mut bbuf = [0u8; 64];
                while b_alive.load(Ordering::Acquire) {
                    if let Ok((bn, sender)) = bsock.recv_from(&mut bbuf) {
                        if let SocketAddr::V4(v4) = sender {
                            if (loopback || b_policy.is_allowed(*v4.ip()))
                                && verify_video_bind(&bbuf[..bn], session_id, &nonce)
                            {
                                let mut vp = b_peer.lock().unwrap();
                                if *vp != sender {
                                    linux_log(&format!(
                                        "[linux-nat] Updated video peer {} -> {sender} via CMVB",
                                        *vp
                                    ));
                                    *vp = sender;
                                    b_idr.store(true, Ordering::Release);
                                }
                            }
                        }
                    }
                }
            }))
        } else {
            None
        };

        // Thread 1: PulseAudio / PipeWire-Pulse 48 kHz system loopback audio capture
        let _audio_handle = if !loopback && !pattern && !force_no_audio {
            if let Ok(asock) = video_sock.try_clone() {
                let a_alive = alive.clone();
                let a_en = audio_enabled.clone();
                let a_peer = video_peer.clone();
                let a_codec = cfg.audio_codec.to_wire();
                let a_fec = fec_pct > 0;
                Some(scope.spawn(move || {
                    let pa = unsafe { cm_linux_audio_capture_open() };
                    if pa.is_null() {
                        return;
                    }
                    let mut packetizer = AudioPacketizer::new(session_id, a_codec, a_fec);
                    let mut pcm = vec![0i16; AUDIO_FRAME_I16_COUNT];
                    let mut pkts: Vec<Vec<u8>> = Vec::with_capacity(4);
                    while a_alive.load(Ordering::Acquire) {
                        let rc = unsafe {
                            cm_linux_audio_capture_read(pa, pcm.as_mut_ptr(), pcm.len(), 50)
                        };
                        if rc < 0 {
                            break;
                        }
                        if rc == 0 {
                            continue;
                        }
                        if a_en.load(Ordering::Relaxed) {
                            pkts.clear();
                            packetizer.push_stereo_i16(&pcm[..rc as usize], &mut pkts);
                            let dst = *a_peer.lock().unwrap();
                            for pkt in &pkts {
                                let _ = asock.send_to(pkt, dst);
                            }
                        }
                    }
                    unsafe { cm_linux_audio_capture_close(pa) };
                }))
            } else {
                None
            }
        } else {
            None
        };

        // Thread 2: Dedicated Control & Input Thread
        let ctrl_alive = alive.clone();
        let ctrl_idr = force_idr.clone();
        let ctrl_audio = audio_enabled.clone();
        let ctrl_br = target_bitrate.clone();
        let ctrl_mon = requested_monitor.clone();
        let ctrl_disp = disp.clone();
        let ack_copy = ack_bytes.clone();

        let _ctrl_handle = scope.spawn(move || {
            let mut br_ctrl = BitrateController::new(init_mbps, cfg.max_bitrate_mbps);
            let mut last_seen = Instant::now();
            let mut last_mouse_seq = 0u32;
            let mut last_key_seq = 0u32;
            let mut last_auth_reject = Instant::now() - Duration::from_secs(10);
            let mut buf = [0u8; 2048];
            let start_epoch = Instant::now();

            while ctrl_alive.load(Ordering::Acquire) {
                if last_seen.elapsed() > Duration::from_secs(6) {
                    linux_log("[linux-host] Session timed out (6s without control activity)");
                    ctrl_alive.store(false, Ordering::Release);
                    break;
                }
                let (n, sender) = match ctrl_sock.recv_from(&mut buf) {
                    Ok(x) => x,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => continue,
                };
                let Some((op, body)) = parse_ctrl_header(&buf[..n]) else {
                    continue;
                };
                if op == CtrlOp::ProbeReq {
                    if let SocketAddr::V4(v4) = sender {
                        if loopback || cfg.is_peer_allowed(*v4.ip()) {
                            let mut reply = Vec::with_capacity(n);
                            reply.extend_from_slice(&CTRL_MAGIC);
                            reply.push(CtrlOp::ProbeAck as u8);
                            if n > 5 {
                                reply.extend_from_slice(&buf[5..n]);
                            }
                            let _ = ctrl_sock.send_to(&reply, sender);
                        }
                    }
                    continue;
                }
                if sender != peer_ctrl {
                    if op == CtrlOp::HelloReq {
                        if let SocketAddr::V4(v4) = sender {
                            if loopback || cfg.is_peer_allowed(*v4.ip()) {
                                let auth_ok = if loopback {
                                    HelloRequest::decode(&buf[..n]).is_some()
                                } else {
                                    match verify_hello_request(
                                        &buf[..n],
                                        &cfg.auth_psk,
                                        Some(&mut *replay_guard.lock().unwrap()),
                                    ) {
                                        Ok(_) => true,
                                        Err(reason) => {
                                            if last_auth_reject.elapsed() >= Duration::from_millis(500) {
                                                last_auth_reject = Instant::now();
                                                linux_log(&format!(
                                                    "[auth] Rejected session takeover from {sender}: {reason}"
                                                ));
                                                let rej = encode_auth_rejected(reason);
                                                let _ = ctrl_sock.send_to(&rej, sender);
                                            }
                                            false
                                        }
                                    }
                                };
                                if auth_ok {
                                    linux_log(&format!(
                                        "[linux-host] New viewer {sender} replacing previous session"
                                    ));
                                    ctrl_alive.store(false, Ordering::Release);
                                    break;
                                }
                            }
                        }
                    }
                    continue;
                }

                match op {
                    CtrlOp::HelloReq => {
                        let valid = loopback
                            || verify_hello_request(
                                &buf[..n],
                                &cfg.auth_psk,
                                Some(&mut *replay_guard.lock().unwrap()),
                            )
                            .is_ok();
                        if valid {
                            last_seen = Instant::now();
                            let _ = ctrl_sock.send_to(&ack_copy, peer_ctrl);
                            ctrl_idr.store(true, Ordering::Release);
                        }
                    }
                    CtrlOp::Ping => {
                        if body.len() >= 24 && body[0..16] == nonce {
                            last_seen = Instant::now();
                            let mut extra = [0u8; 16];
                            extra[0..8].copy_from_slice(&body[16..24]);
                            extra[8..16].copy_from_slice(
                                &(start_epoch.elapsed().as_micros() as u64).to_be_bytes(),
                            );
                            let pkt = encode_simple_ctrl(CtrlOp::Pong, &nonce, &extra);
                            let _ = ctrl_sock.send_to(&pkt, peer_ctrl);
                        }
                    }
                    CtrlOp::Mouse => {
                        if let Some(mp) = MousePacket::decode(&buf[..n], &nonce) {
                            last_seen = Instant::now();
                            let diff = mp.seq.wrapping_sub(last_mouse_seq);
                            if diff > 0 && diff < i32::MAX as u32 {
                                last_mouse_seq = mp.seq;
                                let guard = ctrl_disp.lock().unwrap();
                                unsafe {
                                    cm_linux_input_mouse(
                                        guard.0,
                                        mp.x_norm,
                                        mp.y_norm,
                                        mp.buttons,
                                        mp.wheel_v,
                                        mp.wheel_h,
                                    );
                                }
                            }
                        }
                    }
                    CtrlOp::KeyBatch => {
                        if let Some((end_seq, events)) = decode_key_batch(&buf[..n], &nonce) {
                            last_seen = Instant::now();
                            let count = events.len() as u32;
                            let base = end_seq.wrapping_sub(count);
                            {
                                let guard = ctrl_disp.lock().unwrap();
                                for (i, ev) in events.into_iter().enumerate() {
                                    let ev_seq = base.wrapping_add(i as u32 + 1);
                                    let diff = ev_seq.wrapping_sub(last_key_seq);
                                    if diff > 0 && diff < i32::MAX as u32 {
                                        last_key_seq = ev_seq;
                                        unsafe {
                                            cm_linux_input_key(
                                                guard.0,
                                                ev.flags,
                                                ev.scancode,
                                                ev.vk,
                                            );
                                        }
                                    }
                                }
                            }
                            let mut extra = [0u8; 5];
                            extra[0..4].copy_from_slice(&last_key_seq.to_be_bytes());
                            extra[4] = 0;
                            let ack_pkt = encode_simple_ctrl(CtrlOp::InputAck, &nonce, &extra);
                            let _ = ctrl_sock.send_to(&ack_pkt, peer_ctrl);
                        }
                    }
                    CtrlOp::ReleaseAll => {
                        if body.len() >= 16 && body[0..16] == nonce {
                            let guard = ctrl_disp.lock().unwrap();
                            unsafe { cm_linux_input_release_all(guard.0) };
                        }
                    }
                    CtrlOp::PliIdr => {
                        if body.len() >= 16 && body[0..16] == nonce {
                            last_seen = Instant::now();
                            ctrl_idr.store(true, Ordering::Release);
                        }
                    }
                    CtrlOp::BitrateFeedback => {
                        if let Some(fb) = BitrateFeedback::decode(&buf[..n], &nonce) {
                            last_seen = Instant::now();
                            if let Some(new_bps) =
                                br_ctrl.update(fb.loss_permille, fb.fec_recovered, fb.srtt_us)
                            {
                                ctrl_br.store(new_bps, Ordering::Relaxed);
                            }
                        }
                    }
                    CtrlOp::SwitchMonitor => {
                        if body.len() >= 17 && body[0..16] == nonce {
                            ctrl_mon.store(body[16], Ordering::Relaxed);
                        }
                    }
                    CtrlOp::HostPolicy => {
                        if body.len() >= 17 && body[0..16] == nonce {
                            let flags = body[16];
                            let audio = !force_no_audio && ((flags & HOST_POLICY_AUDIO_ENABLED) != 0);
                            ctrl_audio.store(audio, Ordering::Release);
                        }
                    }
                    CtrlOp::Disconnect => {
                        if body.len() >= 16 && body[0..16] == nonce {
                            linux_log("[linux-host] Viewer disconnected gracefully");
                            ctrl_alive.store(false, Ordering::Release);
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });

        // Thread 3 (Current): Capture -> libavcodec Encode -> GF(256) RS FEC UDP Send
        let frame_interval = Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)));
        let stream_epoch = Instant::now();
        let mut frame_id = 0u32;
        let mut last_bps = u32::from(init_mbps) * 1_000_000;
        let mut bgra_buf: Vec<u8> = Vec::new();

        while alive.load(Ordering::Acquire) {
            let t_start = Instant::now();

            let want_mon = requested_monitor.load(Ordering::Relaxed);
            if want_mon != mon_idx {
                let guard = disp.lock().unwrap();
                unsafe { cm_linux_display_switch_monitor(guard.0, want_mon) };
                mon_idx = want_mon;
            }

            let cur_bps = target_bitrate.load(Ordering::Relaxed);
            if cur_bps != last_bps {
                unsafe { cm_linux_encoder_set_bitrate(enc_ptr, cur_bps) };
                last_bps = cur_bps;
            }

            let mut cw = 0u32;
            let mut ch = 0u32;
            let mut stride = 0u32;
            let got_frame = {
                let guard = disp.lock().unwrap();
                let ptr = unsafe { cm_linux_display_capture(guard.0, &mut cw, &mut ch, &mut stride) };
                if ptr.is_null() || cw == 0 || ch == 0 || stride < cw * 4 {
                    false
                } else {
                    let bytes = (stride as usize) * (ch as usize);
                    let slice = unsafe { std::slice::from_raw_parts(ptr, bytes) };
                    bgra_buf.clear();
                    bgra_buf.extend_from_slice(slice);
                    true
                }
            };

            if got_frame {
                if cw != src_w || ch != src_h {
                    src_w = cw;
                    src_h = ch;
                    let (nw, nh) = compute_target_dims(
                        src_w,
                        src_h,
                        u32::from(initial_req.req_width),
                        u32::from(initial_req.req_height),
                    );
                    enc_w = nw;
                    enc_h = nh;
                    unsafe { cm_linux_encoder_destroy(enc_ptr) };
                    enc_ptr = unsafe {
                        cm_linux_encoder_create(
                            src_w,
                            src_h,
                            enc_w,
                            enc_h,
                            u32::from(fps),
                            last_bps,
                            req_codec,
                        )
                    };
                    if enc_ptr.is_null() {
                        linux_log("[linux-host] Failed to reinitialize encoder after resize; ending session");
                        alive.store(false, Ordering::Release);
                        break;
                    }
                    wire_codec = VideoCodec::from_u8(unsafe { cm_linux_encoder_codec(enc_ptr) })
                        .unwrap_or(wire_codec);
                    force_idr.store(true, Ordering::Release);
                }

                let want_idr = force_idr.swap(false, Ordering::AcqRel);
                let mut out_ptr: *mut u8 = std::ptr::null_mut();
                let mut out_len = 0usize;
                let mut is_kf = 0u8;
                let mut enc_us = 0u16;
                let ok = unsafe {
                    cm_linux_encoder_encode(
                        enc_ptr,
                        bgra_buf.as_ptr(),
                        stride,
                        want_idr as u8,
                        &mut out_ptr,
                        &mut out_len,
                        &mut is_kf,
                        &mut enc_us,
                    )
                };
                if ok != 0 && !out_ptr.is_null() && out_len > 0 {
                    let encoded = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
                    frame_id = frame_id.wrapping_add(1);
                    let cap_us = stream_epoch.elapsed().as_micros() as u64;
                    let pkts = packetize_frame(
                        session_id,
                        frame_id,
                        cap_us,
                        enc_us,
                        wire_codec,
                        is_kf != 0,
                        enc_w as u16,
                        enc_h as u16,
                        fec_pct,
                        encoded,
                    );
                    unsafe { cm_linux_free(out_ptr.cast()) };
                    let dst = *video_peer.lock().unwrap();
                    for pkt in &pkts {
                        let _ = video_sock.send_to(pkt, dst);
                    }
                } else if !out_ptr.is_null() {
                    unsafe { cm_linux_free(out_ptr.cast()) };
                }
            }

            let elapsed = t_start.elapsed();
            if elapsed < frame_interval {
                std::thread::sleep(frame_interval - elapsed);
            }
        }
    });

    if !enc_ptr.is_null() {
        unsafe { cm_linux_encoder_destroy(enc_ptr) };
    }
    Ok(())
}
