#![cfg_attr(windows, windows_subsystem = "windows")]
//! Computer Mirror v2.0 Host.
//!
//! - Windows (ARM64 & x64): 100% Native Zero-Copy D3D11 DXGI Desktop Duplication ->
//!   GPU VideoProcessor (BGRA->NV12 + optional scale) -> Hardware MFT Encoder
//!   (NVIDIA NVENC MFT / AMD VCN MFT / Intel QSV MFT) -> Dual-Socket UDP + Reed-Solomon FEC
//!   + 0ms Dynamic Bitrate + 0ms Instant PLI/IDR + Direct Win32 ScanCode `SendInput`
//!   + Event Clipboard (`WM_CLIPBOARDUPDATE`). ZERO `ffmpeg.exe` dependency!
//! - macOS (Apple Silicon): 100% Native Zero-Copy ScreenCaptureKit (`SCStream` NV12
//!   IOSurface) -> VideoToolbox Hardware HEVC/H.264 -> Dual-Socket UDP + Reed-Solomon FEC + 0ms
//!   Dynamic Bitrate + 0ms Instant PLI/IDR + Native `CGEvent` Input + `NSPasteboard` Clipboard.
//!   ZERO `ffmpeg` dependency!

#[cfg(windows)]
mod win_host {
    use computer_mirror::agent_ipc::{
        spawn_agent_ipc_server, unicode_text_to_events, AgentInputCommand, HostAgentBridge,
    };
    use computer_mirror::auth::ReplayGuard;
    use computer_mirror::config::{AppConfig, AudioCodecChoice, CodecChoice};
    use computer_mirror::fec_transport::{packetize_frame, BitrateController};
    use computer_mirror::file_transfer::{spawn_file_server, FileServerControl};
    use computer_mirror::protocol::*;
    use computer_mirror::win_audio::{probe_default_audio_endpoint, run_wasapi_loopback_capture};
    use computer_mirror::win_capture::{CaptureStatus, DesktopCapture};
    use computer_mirror::win_clipboard::{
        spawn_clipboard_watcher, write_clipboard, ClipboardPayload,
    };
    use computer_mirror::win_d3d::{compute_encode_dimensions, D3dContext, HighResTimer, MfGuard};
    use computer_mirror::win_decoder::probe_hardware_decoders;
    use computer_mirror::win_encoder::{probe_hardware_encoders, HwEncoder};
    use computer_mirror::win_host_ui::{
        attach_parent_console_if_needed, host_log, lock_workstation, HostUiController,
        SingleInstanceGuard,
    };
    use computer_mirror::win_input::{CursorTracker, NativeInput};
    use computer_mirror::win_service::{
        run_windows_rescue_daemon, run_windows_service, set_service_mode,
        spawn_windows_user_rescue_fallback, sync_thread_to_input_desktop,
        wait_for_pid_exit_if_requested, wake_display_for_remote_session, RemoteDisplayWakeGuard,
        WorkerStopMonitor,
    };
    use socket2::SockRef;
    use std::io;
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    struct ActiveClient {
        ctrl_addr: SocketAddr,
        video_addr: SocketAddr,
        last_seen: Instant,
    }

    enum SessionOutcome {
        /// Authenticated remote session ended cleanly (locked if enabled, or lock disabled).
        AuthenticatedDone,
        /// Session never authenticated (or was loopback) — must NOT clear any pending grace lock.
        Unauthenticated,
        /// Authenticated remote session interrupted (timeout or unconfirmed handover) — hold
        /// privacy curtain and lock after the returned grace duration unless viewer authenticates.
        GraceLock(Duration),
    }

    fn bind_udp_with_retry(
        addr: (Ipv4Addr, u16),
        retry_for_service: bool,
        stop_monitor: Option<&Arc<WorkerStopMonitor>>,
    ) -> io::Result<UdpSocket> {
        let mut attempts = 0u32;
        loop {
            match UdpSocket::bind(addr) {
                Ok(s) => return Ok(s),
                Err(e) if retry_for_service => {
                    if stop_monitor.is_some_and(|m| m.should_stop()) {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "Service stop requested while waiting for network interface",
                        ));
                    }
                    attempts = attempts.saturating_add(1);
                    if attempts == 1 || attempts % 10 == 0 {
                        host_log(&format!(
                            "[service] Waiting for {}:{} to become available ({e}); retrying...",
                            addr.0, addr.1
                        ));
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn run() -> io::Result<()> {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|a| a == "--service") {
            return run_windows_service();
        }
        if args.iter().any(|a| a == "--rescue-daemon") {
            return run_windows_rescue_daemon(&args);
        }
        wait_for_pid_exit_if_requested(&args);
        let service_worker = args.iter().any(|a| a == "--session-worker");
        if service_worker {
            set_service_mode(true);
        }
        let parent_pid = arg_value(&args, "--parent-pid").and_then(|s| s.parse::<u32>().ok());
        let stop_monitor = if service_worker {
            Some(Arc::new(WorkerStopMonitor::open(parent_pid)))
        } else {
            None
        };

        let probe_hw = args.iter().any(|a| a == "--probe-hw");
        let loopback = args.iter().any(|a| a == "--loopback-test");
        let pattern = args.iter().any(|a| a == "--pattern");
        if probe_hw || loopback {
            attach_parent_console_if_needed();
        }
        // Mandatory on Windows 11 mixed-DPI multi-monitor setups; without Per-Monitor DPI V2,
        // IDXGIOutput1::DuplicateOutput returns E_ACCESSDENIED (0x80070005)!
        unsafe {
            let _ = windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
        }
        let _timer = HighResTimer::enable();
        let _mf = MfGuard::init()?;

        if probe_hw {
            let d3d = D3dContext::new()?;
            println!("GPU Adapter: {}", d3d.adapter_name);
            let mons = DesktopCapture::list_monitors(&d3d)?;
            println!("Monitors ({}):", mons.len());
            for m in &mons {
                println!(
                    "  [{}] {}x{} at ({}, {})",
                    m.index, m.width, m.height, m.left, m.top
                );
            }
            println!("Hardware Video Encoders (MFT):");
            for e in probe_hardware_encoders() {
                println!("  {:?}: {} (async={})", e.codec, e.name, e.is_async);
            }
            println!("Hardware Video Decoders (MFT):");
            for (codec, name, is_async) in probe_hardware_decoders() {
                println!("  {:?}: {} (async={})", codec, name, is_async);
            }
            println!(
                "Audio Loopback Endpoint (WASAPI): {}",
                probe_default_audio_endpoint().unwrap_or_else(|| "None".into())
            );
            return Ok(());
        }

        // Prevent duplicate host instances (and let user tray launches yield cleanly when the
        // SYSTEM Windows service worker is already active).
        let _single = if !loopback {
            match SingleInstanceGuard::acquire_for_mode(service_worker) {
                Some(g) => Some(g),
                None => {
                    if service_worker {
                        host_log("Computer Mirror v2.0 Host service worker is already active.");
                    } else {
                        host_log("Computer Mirror v2.0 Host is already running (tray or SYSTEM service).");
                    }
                    return Ok(());
                }
            }
        } else {
            None
        };

        let cfg_path = arg_value(&args, "--config").map(PathBuf::from);
        let mut cfg = AppConfig::load(cfg_path.as_deref());

        if let Some(p) = arg_value(&args, "--port").and_then(|s| s.parse::<u16>().ok()) {
            if p >= 1024 {
                cfg.video_port = p;
                cfg.control_port = p.saturating_add(1);
                cfg.file_port = p.saturating_add(2);
                cfg.rescue_port = p.saturating_add(3);
            }
        }
        if let Some(ap) = arg_value(&args, "--agent-port").and_then(|s| s.parse::<u16>().ok()) {
            if ap >= 1024 {
                cfg.agent_port = ap;
                cfg.enable_agent_ipc = true;
            }
        }
        if let Some(at) = arg_value(&args, "--agent-token") {
            if !at.trim().is_empty() {
                cfg.agent_token = at.trim().to_owned();
                cfg.enable_agent_ipc = true;
            }
        }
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
        let cli_bind = arg_value(&args, "--bind").and_then(|s| s.parse::<Ipv4Addr>().ok());
        if let Some(bind) = cli_bind {
            cfg.bind_ip = bind;
        }
        let force_no_audio = args.iter().any(|a| a == "--no-audio");
        if force_no_audio {
            cfg.audio_enabled = false;
        }
        if let Some(ac) = arg_value(&args, "--audio-codec") {
            cfg.audio_codec = AudioCodecChoice::parse(&ac);
        }
        if let Some(g) = arg_value(&args, "--lock-grace-secs").and_then(|s| s.parse::<u16>().ok()) {
            cfg.disconnect_lock_grace_secs = g.min(600);
        }
        let cli_psk = arg_value(&args, "--psk");
        if let Some(ref psk) = cli_psk {
            cfg.auth_psk = psk.clone();
        }

        let bind_ip = if loopback {
            Ipv4Addr::LOCALHOST
        } else {
            cfg.bind_ip
        };
        let video_port = cfg.video_port;
        let ctrl_port = cfg.control_port;

        // Dual UDP sockets with 4MB video send buffer so high-bitrate IDR bursts NEVER drop in OS!
        let video_sock = bind_udp_with_retry(
            (bind_ip, video_port),
            service_worker && !loopback,
            stop_monitor.as_ref(),
        )?;
        let _ = SockRef::from(&video_sock).set_send_buffer_size(4 * 1024 * 1024);
        let _ = SockRef::from(&video_sock).set_recv_buffer_size(512 * 1024);
        let _ = video_sock.set_read_timeout(Some(Duration::from_millis(50)));

        let ctrl_sock = bind_udp_with_retry(
            (bind_ip, ctrl_port),
            service_worker && !loopback,
            stop_monitor.as_ref(),
        )?;
        let _ = SockRef::from(&ctrl_sock).set_send_buffer_size(1024 * 1024);
        let _ = SockRef::from(&ctrl_sock).set_recv_buffer_size(1024 * 1024);
        ctrl_sock.set_read_timeout(Some(Duration::from_millis(8)))?;

        host_log(&format!(
            "Computer Mirror v2.0 Host listening on {bind_ip} (video UDP {video_port}, ctrl UDP {ctrl_port}, file TCP {}, rescue UDP {}, mode={}, loopback={loopback}, psk={}, privacy={}, lock_on_disc={}, grace={}s, audio={} [{}])",
            cfg.file_port,
            cfg.rescue_port,
            if service_worker { "SYSTEM-service" } else { "user-tray" },
            if cfg.auth_psk.is_empty() { "off" } else { "hmac-sha256" },
            cfg.privacy_curtain,
            cfg.lock_on_disconnect,
            cfg.disconnect_lock_grace_secs,
            cfg.audio_enabled,
            cfg.audio_codec.as_str()
        ));

        let _user_rescue_fallback = if !service_worker {
            spawn_windows_user_rescue_fallback(&cfg, cfg_path.as_deref(), cli_bind, cli_psk, loopback)
        } else {
            None
        };

        let file_server_stop = Arc::new(AtomicBool::new(false));
        let file_server = match spawn_file_server(
            bind_ip,
            cfg.file_port,
            cfg.peer_policy(),
            loopback,
            file_server_stop.clone(),
            host_log,
        ) {
            Ok(fs) => Some(fs),
            Err(e) => {
                host_log(&format!(
                    "[file-server] Warning: failed to bind TCP {bind_ip}:{}: {e} (continuing without file transfer)",
                    cfg.file_port
                ));
                None
            }
        };

        let _ = sync_thread_to_input_desktop();
        let d3d = D3dContext::new()?;
        host_log(&format!("Active GPU: {}", d3d.adapter_name));

        let ui = if loopback {
            None
        } else {
            Some(HostUiController::spawn(
                bind_ip.to_string(),
                cfg.privacy_curtain,
                cfg.lock_on_disconnect,
                cfg.audio_enabled,
                service_worker,
            ))
        };

        let clip_rx = Mutex::new(if loopback {
            let (_tx, rx) = std::sync::mpsc::sync_channel(1);
            rx
        } else {
            spawn_clipboard_watcher()
        });

        let agent_ipc_stop = Arc::new(AtomicBool::new(false));
        let (agent_bridge, _agent_ipc_handle) = if cfg.enable_agent_ipc {
            let tok = if !cfg.agent_token.trim().is_empty() {
                cfg.agent_token.trim().to_owned()
            } else {
                let mut raw = [0u8; 24];
                let _ = getrandom::fill(&mut raw);
                raw.iter().map(|b| format!("{b:02x}")).collect::<String>()
            };
            let bridge = Arc::new(HostAgentBridge::new());
            match spawn_agent_ipc_server(
                cfg.agent_port,
                tok,
                bridge.clone(),
                agent_ipc_stop.clone(),
            ) {
                Ok(h) => {
                    host_log(&format!(
                        "[agent-ipc] Native AI IPC listening on 127.0.0.1:{} (Bearer auth enabled)",
                        cfg.agent_port
                    ));
                    (Some(bridge), Some(h))
                }
                Err(e) => {
                    host_log(&format!(
                        "[agent-ipc] Warning: failed to bind 127.0.0.1:{}: {e}",
                        cfg.agent_port
                    ));
                    (None, None)
                }
            }
        } else {
            (None, None)
        };

        let replay_guard = Mutex::new(ReplayGuard::new());
        let mut last_auth_reject = Instant::now() - Duration::from_secs(10);
        let mut pending_lock_deadline: Option<Instant> = None;
        let mut buf = [0u8; 2048];
        loop {
            if let Some(m) = stop_monitor.as_ref() {
                m.pulse_heartbeat();
                if m.should_stop() {
                    host_log("Computer Mirror v2.0 Host worker stopping on service request.");
                    break;
                }
            }
            if ui
                .as_ref()
                .is_some_and(|u| u.shutdown.load(Ordering::Acquire))
            {
                host_log("Computer Mirror v2.0 Host shutting down from system tray.");
                break;
            }

            // Handle deferred auto-lock after an unexpected network timeout grace window.
            if let Some(deadline) = pending_lock_deadline {
                let lock_still_enabled = ui
                    .as_ref()
                    .is_some_and(|u| u.lock_on_disconnect.load(Ordering::Acquire));
                if !lock_still_enabled {
                    pending_lock_deadline = None;
                    if let Some(ref u) = ui {
                        u.set_grace_hold(
                            false,
                            format!("{} ({bind_ip})", computer_mirror::i18n::tr("Idle", "대기 중")),
                        );
                    }
                    host_log("[security] Cancelled pending grace lock (lock_on_disconnect disabled)");
                } else if Instant::now() >= deadline {
                    pending_lock_deadline = None;
                    host_log(
                        "[security] Reconnect grace period expired without viewer return — locking Windows workstation...",
                    );
                    if !lock_workstation() {
                        host_log("[security] WARNING: lock_workstation() returned false on grace expiration!");
                    }
                    std::thread::sleep(Duration::from_millis(200));
                    if let Some(ref u) = ui {
                        u.set_grace_hold(
                            false,
                            format!("{} ({bind_ip})", computer_mirror::i18n::tr("Idle", "대기 중")),
                        );
                    }
                }
            }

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
                Err(e) => return Err(e),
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
                                    host_log(&format!("[auth] Rejected HelloReq from {peer}: {reason}"));
                                    let rej = encode_auth_rejected(reason);
                                    let _ = ctrl_sock.send_to(&rej, peer);
                                }
                                continue;
                            }
                        }
                    };
                    let saved_deadline = pending_lock_deadline.take();
                    match run_session(
                        &d3d,
                        &cfg,
                        &video_sock,
                        &ctrl_sock,
                        peer,
                        req,
                        loopback,
                        pattern,
                        force_no_audio,
                        saved_deadline.is_some(),
                        &clip_rx,
                        &replay_guard,
                        ui.as_ref(),
                        stop_monitor.as_ref(),
                        file_server.as_ref(),
                        agent_bridge.as_ref(),
                    ) {
                        Ok(SessionOutcome::GraceLock(grace)) => {
                            if saved_deadline.is_some() {
                                host_log("[security] Authenticated viewer reconnected and disconnected again — resetting grace lock timer");
                            }
                            pending_lock_deadline = Some(Instant::now() + grace);
                        }
                        Ok(SessionOutcome::AuthenticatedDone) => {
                            if saved_deadline.is_some() {
                                host_log("[security] Authenticated viewer completed session — cleared previous grace lock");
                            }
                            if let Some(ref u) = ui {
                                let idle = format!("{} ({bind_ip})", computer_mirror::i18n::tr("Idle", "대기 중"));
                                u.set_grace_hold(false, idle.clone());
                                u.set_session_state(false, idle);
                            }
                        }
                        Ok(SessionOutcome::Unauthenticated) => {
                            // Never let an unauthenticated/loopback HelloReq cancel a pending lock!
                            if let Some(dl) = saved_deadline {
                                pending_lock_deadline = Some(dl);
                            } else if let Some(ref u) = ui {
                                u.set_session_state(
                                    false,
                                    format!("{} ({bind_ip})", computer_mirror::i18n::tr("Idle", "대기 중")),
                                );
                            }
                        }
                        Err(e) => {
                            host_log(&format!("Session ended: {e}"));
                            if let Some(dl) = saved_deadline {
                                pending_lock_deadline = Some(dl);
                            } else if let Some(ref u) = ui {
                                u.set_session_state(
                                    false,
                                    format!("{} ({bind_ip})", computer_mirror::i18n::tr("Idle", "대기 중")),
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        agent_ipc_stop.store(true, Ordering::Release);
        if let Some(ref fs) = file_server {
            fs.stop();
        }
        if let Some(ref u) = ui {
            u.set_grace_hold(
                false,
                format!("{} ({bind_ip})", computer_mirror::i18n::tr("Shutting down", "종료 중")),
            );
            u.request_quit();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_session(
        d3d: &D3dContext,
        cfg: &AppConfig,
        video_sock: &UdpSocket,
        ctrl_sock: &UdpSocket,
        initial_ctrl_peer: SocketAddr,
        initial_req: HelloRequest,
        loopback: bool,
        pattern: bool,
        force_no_audio: bool,
        in_grace_window: bool,
        clip_rx: &Mutex<std::sync::mpsc::Receiver<ClipboardPayload>>,
        replay_guard: &Mutex<ReplayGuard>,
        ui: Option<&Arc<HostUiController>>,
        stop_monitor: Option<&Arc<WorkerStopMonitor>>,
        file_server: Option<&FileServerControl>,
        agent_bridge: Option<&Arc<HostAgentBridge>>,
    ) -> io::Result<SessionOutcome> {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| io::Error::other("CSPRNG failed"))?;
        let session_id = u64::from_be_bytes(nonce[0..8].try_into().unwrap());

        // Wake powered-off displays (e.g. post-reboot Winlogon 60s VIDEOCONLOCK display-off)
        // BEFORE creating DXGI Desktop Duplication, and keep display awake for the session.
        let _display_wake_guard = RemoteDisplayWakeGuard::acquire(!loopback && !pattern);

        let video_peer = SocketAddr::new(initial_ctrl_peer.ip(), initial_req.client_video_port);
        let mut capture = if pattern {
            DesktopCapture::new_pattern(d3d.clone(), 1920, 1200)?
        } else {
            let mut last_err = None;
            let mut opened = None;
            const MAX_CAPTURE_ATTEMPTS: usize = 12;
            for attempt in 0..MAX_CAPTURE_ATTEMPTS {
                if let Some(m) = stop_monitor {
                    m.pulse_heartbeat();
                    if m.should_stop() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "Service stop requested",
                        ));
                    }
                }
                if !loopback && (attempt == 3 || attempt == 7) {
                    wake_display_for_remote_session();
                }
                match DesktopCapture::new(d3d.clone(), cfg.monitor_index) {
                    Ok(c) => {
                        opened = Some(c);
                        break;
                    }
                    Err(e) if loopback => {
                        eprintln!("[capture] DXGI unavailable in headless loopback ({e}); using GPU test pattern");
                        opened = Some(DesktopCapture::new_pattern(d3d.clone(), 1920, 1200)?);
                        break;
                    }
                    Err(e) => {
                        if attempt == 0 {
                            host_log(&format!(
                                "[capture] Initial DXGI open failed ({e}); waking display and retrying..."
                            ));
                        }
                        last_err = Some(e);
                        if attempt + 1 < MAX_CAPTURE_ATTEMPTS {
                            std::thread::sleep(Duration::from_millis(150));
                        }
                    }
                }
            }
            match opened {
                Some(c) => c,
                None => {
                    let err = last_err.unwrap_or_else(|| io::Error::other("DXGI init failed"));
                    host_log(&format!(
                        "[capture] Failed to open DXGI after {MAX_CAPTURE_ATTEMPTS} attempts: {err}"
                    ));
                    return Err(err);
                }
            }
        };

        let choice = match initial_req.req_codec {
            1 => CodecChoice::H264,
            2 => CodecChoice::Hevc,
            3 => CodecChoice::Av1,
            _ => cfg.codec,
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

        let (enc_w, enc_h) = compute_encode_dimensions(
            capture.width,
            capture.height,
            u32::from(initial_req.req_width),
            u32::from(initial_req.req_height),
        );

        let initial_encoder = HwEncoder::new(
            capture.d3d().clone(),
            capture.width,
            capture.height,
            enc_w,
            enc_h,
            u32::from(fps),
            u32::from(init_mbps) * 1_000_000,
            choice,
        )?;
        let init_codec = initial_encoder.codec;
        let init_enc_name = initial_encoder.name.clone();
        let mut current_bps = initial_encoder.bitrate_bps;
        let mut encoder: Option<HwEncoder> = Some(initial_encoder);
        let mut encoder_fail_streak = 0u32;

        host_log(&format!(
            "Session {session_id:016x} opened for {initial_ctrl_peer} (video -> {video_peer}): {} {}x{} -> {}x{}@{}fps {}Mbps [{}]",
            init_codec.name(),
            capture.width,
            capture.height,
            enc_w,
            enc_h,
            fps,
            init_mbps,
            init_enc_name
        ));

        if let Some(u) = ui {
            u.set_session_state(
                true,
                format!(
                    "{} ({} {}x{}@{}fps)",
                    computer_mirror::i18n::tr("Connected", "원격 연결 중"),
                    init_codec.name(),
                    enc_w,
                    enc_h,
                    fps
                ),
            );
        }

        let ack = HelloAck {
            nonce,
            session_id,
            codec: init_codec,
            width: enc_w as u16,
            height: enc_h as u16,
            fps,
            monitor_count: capture.monitor_count,
            monitor_idx: capture.monitor_index(),
            encoder_name: init_enc_name,
        };
        // Authorize authenticated TCP file transfers BEFORE sending HelloAck so rapid
        // viewer reconnects never race TCP auth; cleared immediately when the session loop exits.
        struct FileAuthGuard<'a>(Option<&'a FileServerControl>, u64);
        impl Drop for FileAuthGuard<'_> {
            fn drop(&mut self) {
                if let Some(fs) = self.0 {
                    fs.clear_session(self.1);
                }
            }
        }
        if let (Some(fs), SocketAddr::V4(v4)) = (file_server, initial_ctrl_peer) {
            fs.set_session(session_id, nonce, *v4.ip());
        }
        let file_auth_guard = FileAuthGuard(file_server, session_id);

        let ack_bytes = ack.encode();
        let _ = ctrl_sock.send_to(&ack_bytes, initial_ctrl_peer);

        // Shared atomic signals between Control thread, Audio thread, and Video Capture+Encode thread.
        let alive = Arc::new(AtomicBool::new(true));
        let replaced_by_new = Arc::new(AtomicBool::new(false));
        let graceful_disconnect = Arc::new(AtomicBool::new(false));
        let viewer_authenticated = Arc::new(AtomicBool::new(false));
        let audio_enabled = if let Some(u) = ui {
            u.audio_enabled.clone()
        } else {
            Arc::new(AtomicBool::new(!loopback && !pattern && cfg.audio_enabled))
        };
        let force_idr = Arc::new(AtomicBool::new(true));
        let target_bitrate = Arc::new(AtomicU32::new(u32::from(init_mbps) * 1_000_000));
        let requested_monitor = Arc::new(AtomicU8::new(capture.monitor_index()));
        let monitor_rect = Arc::new(Mutex::new((
            capture.left,
            capture.top,
            capture.width as i32,
            capture.height as i32,
        )));

        let client = Arc::new(Mutex::new(ActiveClient {
            ctrl_addr: initial_ctrl_peer,
            video_addr: video_peer,
            last_seen: Instant::now(),
        }));

        std::thread::scope(|scope| {
            // Thread C: Dedicated WASAPI Loopback Audio Capture -> 5ms CMA2 UDP + 1-of-4 XOR FEC!
            let audio_handle = if !loopback && !pattern && !force_no_audio {
                if let Ok(asock) = video_sock.try_clone() {
                    let audio_alive = alive.clone();
                    let audio_flag = audio_enabled.clone();
                    let audio_codec = cfg.audio_codec.to_wire();
                    let audio_fec = fec_pct > 0;
                    Some(scope.spawn(move || {
                        run_wasapi_loopback_capture(
                            audio_alive,
                            audio_flag,
                            asock,
                            video_peer,
                            session_id,
                            audio_codec,
                            audio_fec,
                        );
                    }))
                } else {
                    None
                }
            } else {
                None
            };

            // Thread D: Authenticated CMVB video-channel NAT-bind listener (discovers NAT-remapped video port).
            let bind_handle = if let Ok(bsock) = video_sock.try_clone() {
                let b_alive = alive.clone();
                let b_client = client.clone();
                let b_idr = force_idr.clone();
                let b_policy = cfg.peer_policy();
                Some(scope.spawn(move || {
                    let mut bbuf = [0u8; 64];
                    while b_alive.load(Ordering::Relaxed) {
                        if let Ok((bn, sender)) = bsock.recv_from(&mut bbuf) {
                            if let SocketAddr::V4(v4) = sender {
                                if (loopback || b_policy.is_allowed(*v4.ip()))
                                    && verify_video_bind(&bbuf[..bn], session_id, &nonce)
                                {
                                    let mut c = b_client.lock().unwrap();
                                    if c.video_addr != sender {
                                        host_log(&format!(
                                            "[nat] Updated video peer {} -> {sender} via CMVB",
                                            c.video_addr
                                        ));
                                        c.video_addr = sender;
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

            // Thread A: Dedicated Control & Input Thread (0ms interference from video encoding!)
            let ctrl_alive = alive.clone();
            let ctrl_replaced = replaced_by_new.clone();
            let ctrl_graceful = graceful_disconnect.clone();
            let ctrl_authed = viewer_authenticated.clone();
            let ctrl_audio = audio_enabled.clone();
            let ctrl_idr = force_idr.clone();
            let ctrl_bitrate = target_bitrate.clone();
            let ctrl_mon = requested_monitor.clone();
            let ctrl_rect = monitor_rect.clone();
            let ctrl_client = client.clone();
            let ctrl_sock_ref = ctrl_sock;
            let ack_copy = ack_bytes.clone();
            let ctrl_ui = ui.cloned();
            let ctrl_stop = stop_monitor.cloned();
            let ctrl_agent = agent_bridge.cloned();

            let ctrl_handle = scope.spawn(move || {
                let (ml, mt, mw, mh) = *ctrl_rect.lock().unwrap();
                let mut input = NativeInput::new(loopback, ml, mt, mw, mh);
                let agent_rx = ctrl_agent.as_ref().map(|ab| {
                    let (tx, rx) = std::sync::mpsc::sync_channel::<AgentInputCommand>(64);
                    ab.attach_input_channel(tx);
                    rx
                });
                let mut cursor = CursorTracker::new();
                let mut br_ctrl = BitrateController::new(init_mbps, cfg.max_bitrate_mbps);
                let mut last_mouse_seq = 0u32;
                let mut last_key_seq = 0u32;
                let mut clip_tx_id = 1000u32;
                let mut incoming_clip: Option<(ClipboardMeta, Vec<Option<Vec<u8>>>, usize)> = None;
                let mut buf = [0u8; 2048];
                let start_epoch = Instant::now();
                let mut last_auth_reject = Instant::now() - Duration::from_secs(10);

                while ctrl_alive.load(Ordering::Relaxed) {
                    if ctrl_stop.as_ref().is_some_and(|m| m.should_stop()) {
                        ctrl_alive.store(false, Ordering::Relaxed);
                        break;
                    }
                    if ctrl_ui
                        .as_ref()
                        .is_some_and(|u| u.shutdown.load(Ordering::Acquire))
                    {
                        ctrl_alive.store(false, Ordering::Relaxed);
                        break;
                    }
                    let (peer_ctrl, last_seen) = {
                        let c = ctrl_client.lock().unwrap();
                        (c.ctrl_addr, c.last_seen)
                    };
                    if last_seen.elapsed() > Duration::from_secs(6) {
                        host_log("Session timed out (6s without control activity)");
                        ctrl_alive.store(false, Ordering::Relaxed);
                        break;
                    }

                    // Keep monitor rect synced for multi-monitor absolute SendInput.
                    let (ml, mt, mw, mh) = *ctrl_rect.lock().unwrap();
                    if ml != input.monitor_left
                        || mt != input.monitor_top
                        || mw != input.monitor_width
                        || mh != input.monitor_height
                    {
                        input.set_monitor_rect(ml, mt, mw, mh);
                    }

                    // Push host cursor shape changes immediately.
                    if let Some((seq, shape)) = cursor.poll() {
                        let mut extra = [0u8; 5];
                        extra[0..4].copy_from_slice(&seq.to_be_bytes());
                        extra[4] = shape;
                        let pkt = encode_simple_ctrl(CtrlOp::CursorShape, &nonce, &extra);
                        let _ = ctrl_sock_ref.send_to(&pkt, peer_ctrl);
                    }

                    // Push host clipboard changes immediately (event-driven WM_CLIPBOARDUPDATE).
                    if let Ok(payload) = clip_rx.lock().unwrap().try_recv() {
                        clip_tx_id = clip_tx_id.wrapping_add(1);
                        let meta = ClipboardMeta {
                            transfer_id: clip_tx_id,
                            format: payload.format,
                            total_len: payload.data.len() as u32,
                            hash64: payload.hash64,
                        };
                        let mp = meta.encode(&nonce);
                        let _ = ctrl_sock_ref.send_to(&mp, peer_ctrl);
                        for (idx, chunk) in payload.data.chunks(CLIPBOARD_CHUNK_SIZE).enumerate() {
                            let mut extra = Vec::with_capacity(8 + chunk.len());
                            extra.extend_from_slice(&clip_tx_id.to_be_bytes());
                            extra.extend_from_slice(&(idx as u32).to_be_bytes());
                            extra.extend_from_slice(chunk);
                            let pkt = encode_simple_ctrl(CtrlOp::ClipboardChunk, &nonce, &extra);
                            let _ = ctrl_sock_ref.send_to(&pkt, peer_ctrl);
                        }
                    }

                    if let Some(ref rx) = agent_rx {
                        let mut agent_mouse_seq = 0x8000_0000u32;
                        while let Ok(cmd) = rx.try_recv() {
                            match cmd {
                                AgentInputCommand::ReleaseAll => {
                                    input.release_all();
                                }
                                AgentInputCommand::MouseMove { x_norm, y_norm } => {
                                    agent_mouse_seq = agent_mouse_seq.wrapping_add(1);
                                    let pkt = MousePacket {
                                        seq: agent_mouse_seq,
                                        x_norm,
                                        y_norm,
                                        dx: 0,
                                        dy: 0,
                                        buttons: 0,
                                        wheel_v: 0,
                                        wheel_h: 0,
                                        flags: MOUSE_FLAG_ABS,
                                    };
                                    let _ = input.apply_mouse(&pkt);
                                }
                                AgentInputCommand::MouseClick {
                                    x_norm,
                                    y_norm,
                                    button,
                                    count,
                                } => {
                                    for _ in 0..count.max(1).min(3) {
                                        agent_mouse_seq = agent_mouse_seq.wrapping_add(1);
                                        let down = MousePacket {
                                            seq: agent_mouse_seq,
                                            x_norm,
                                            y_norm,
                                            dx: 0,
                                            dy: 0,
                                            buttons: button,
                                            wheel_v: 0,
                                            wheel_h: 0,
                                            flags: MOUSE_FLAG_ABS | MOUSE_FLAG_EDGE,
                                        };
                                        let _ = input.apply_mouse(&down);
                                        std::thread::sleep(Duration::from_millis(25));
                                        agent_mouse_seq = agent_mouse_seq.wrapping_add(1);
                                        let up = MousePacket {
                                            seq: agent_mouse_seq,
                                            x_norm,
                                            y_norm,
                                            dx: 0,
                                            dy: 0,
                                            buttons: 0,
                                            wheel_v: 0,
                                            wheel_h: 0,
                                            flags: MOUSE_FLAG_ABS | MOUSE_FLAG_EDGE,
                                        };
                                        let _ = input.apply_mouse(&up);
                                        if count > 1 {
                                            std::thread::sleep(Duration::from_millis(45));
                                        }
                                    }
                                }
                                AgentInputCommand::Scroll {
                                    x_norm,
                                    y_norm,
                                    wheel_v,
                                } => {
                                    agent_mouse_seq = agent_mouse_seq.wrapping_add(1);
                                    let pkt = MousePacket {
                                        seq: agent_mouse_seq,
                                        x_norm,
                                        y_norm,
                                        dx: 0,
                                        dy: 0,
                                        buttons: 0,
                                        wheel_v,
                                        wheel_h: 0,
                                        flags: MOUSE_FLAG_ABS | MOUSE_FLAG_EDGE,
                                    };
                                    let _ = input.apply_mouse(&pkt);
                                }
                                AgentInputCommand::KeyChord { keys } => {
                                    for ev in keys {
                                        let _ = input.apply_key(ev);
                                        std::thread::sleep(Duration::from_millis(8));
                                    }
                                }
                                AgentInputCommand::TypeUnicode { text } => {
                                    for ev in unicode_text_to_events(&text) {
                                        let _ = input.apply_key(ev);
                                    }
                                }
                            }
                        }
                    }

                    let (n, sender) = match ctrl_sock_ref.recv_from(&mut buf) {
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
                                let _ = ctrl_sock_ref.send_to(&reply, sender);
                            }
                        }
                        continue;
                    }

                    if sender != peer_ctrl {
                        // Allow a fresh viewer from an authorized peer to seamlessly take over!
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
                                                if last_auth_reject.elapsed()
                                                    >= Duration::from_millis(500)
                                                {
                                                    last_auth_reject = Instant::now();
                                                    host_log(&format!(
                                                        "[auth] Rejected session takeover from {sender}: {reason}"
                                                    ));
                                                    let rej = encode_auth_rejected(reason);
                                                    let _ = ctrl_sock_ref.send_to(&rej, sender);
                                                }
                                                false
                                            }
                                        }
                                    };
                                    if auth_ok {
                                        host_log(&format!("New viewer {sender} replacing previous session"));
                                        // Notify displaced viewer so it stops auto-reconnecting (prevents 4s ping-pong loop).
                                        let displaced_pkt =
                                            encode_simple_ctrl(CtrlOp::Disconnect, &nonce, &[1]);
                                        for _ in 0..3 {
                                            let _ = ctrl_sock_ref.send_to(&displaced_pkt, peer_ctrl);
                                        }
                                        ctrl_replaced.store(true, Ordering::Release);
                                        ctrl_alive.store(false, Ordering::Relaxed);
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
                                ctrl_client.lock().unwrap().last_seen = Instant::now();
                                let _ = ctrl_sock_ref.send_to(&ack_copy, peer_ctrl);
                                ctrl_idr.store(true, Ordering::Release);
                            }
                        }
                        CtrlOp::Ping => {
                            if body.len() >= 24 && body[0..16] == nonce {
                                ctrl_authed.store(true, Ordering::Release);
                                ctrl_client.lock().unwrap().last_seen = Instant::now();
                                let mut extra = [0u8; 16];
                                extra[0..8].copy_from_slice(&body[16..24]);
                                extra[8..16].copy_from_slice(
                                    &(start_epoch.elapsed().as_micros() as u64).to_be_bytes(),
                                );
                                let pkt = encode_simple_ctrl(CtrlOp::Pong, &nonce, &extra);
                                let _ = ctrl_sock_ref.send_to(&pkt, peer_ctrl);
                            }
                        }
                        CtrlOp::Mouse => {
                            if let Some(mp) = MousePacket::decode(&buf[..n], &nonce) {
                                ctrl_authed.store(true, Ordering::Release);
                                ctrl_client.lock().unwrap().last_seen = Instant::now();
                                let diff = mp.seq.wrapping_sub(last_mouse_seq);
                                if diff > 0 && diff < i32::MAX as u32 {
                                    last_mouse_seq = mp.seq;
                                    input.apply_mouse(&mp);
                                }
                            }
                        }
                        CtrlOp::KeyBatch => {
                            if let Some((end_seq, events)) = decode_key_batch(&buf[..n], &nonce) {
                                ctrl_authed.store(true, Ordering::Release);
                                ctrl_client.lock().unwrap().last_seen = Instant::now();
                                let count = events.len() as u32;
                                let base = end_seq.wrapping_sub(count);
                                for (i, ev) in events.into_iter().enumerate() {
                                    let ev_seq = base.wrapping_add(i as u32 + 1);
                                    let diff = ev_seq.wrapping_sub(last_key_seq);
                                    if diff > 0 && diff < i32::MAX as u32 {
                                        last_key_seq = ev_seq;
                                        input.apply_key(ev);
                                    }
                                }
                                let mut extra = [0u8; 5];
                                extra[0..4].copy_from_slice(&last_key_seq.to_be_bytes());
                                extra[4] = input.uipi_blocked as u8;
                                let ack_pkt =
                                    encode_simple_ctrl(CtrlOp::InputAck, &nonce, &extra);
                                let _ = ctrl_sock_ref.send_to(&ack_pkt, peer_ctrl);
                            }
                        }
                        CtrlOp::ReleaseAll => {
                            if body.len() >= 16 && body[0..16] == nonce {
                                input.release_all();
                            }
                        }
                        CtrlOp::PliIdr => {
                            if body.len() >= 16 && body[0..16] == nonce {
                                ctrl_client.lock().unwrap().last_seen = Instant::now();
                                ctrl_idr.store(true, Ordering::Release);
                            }
                        }
                        CtrlOp::BitrateFeedback => {
                            if let Some(fb) = BitrateFeedback::decode(&buf[..n], &nonce) {
                                ctrl_client.lock().unwrap().last_seen = Instant::now();
                                if let Some(new_bps) =
                                    br_ctrl.update(fb.loss_permille, fb.fec_recovered, fb.srtt_us)
                                {
                                    ctrl_bitrate.store(new_bps, Ordering::Relaxed);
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
                                ctrl_authed.store(true, Ordering::Release);
                                let flags = body[16];
                                let privacy = (flags & HOST_POLICY_PRIVACY_CURTAIN) != 0;
                                let lock = (flags & HOST_POLICY_LOCK_ON_DISCONNECT) != 0;
                                let audio = !force_no_audio && ((flags & HOST_POLICY_AUDIO_ENABLED) != 0);
                                ctrl_audio.store(audio, Ordering::Release);
                                if let Some(ref u) = ctrl_ui {
                                    u.set_policy(privacy, lock, audio);
                                }
                                host_log(&format!(
                                    "[policy] viewer updated privacy_curtain={privacy}, lock_on_disconnect={lock}, audio={audio}"
                                ));
                            }
                        }
                        CtrlOp::ClipboardMeta => {
                            if let Some(meta) = ClipboardMeta::decode(body, &nonce) {
                                if (meta.total_len as usize) <= CLIPBOARD_MAX_BYTES
                                    && meta.total_len > 0
                                {
                                    let chunks = ((meta.total_len as usize)
                                        + CLIPBOARD_CHUNK_SIZE
                                        - 1)
                                        / CLIPBOARD_CHUNK_SIZE;
                                    incoming_clip = Some((meta, vec![None; chunks], 0));
                                }
                            }
                        }
                        CtrlOp::ClipboardChunk => {
                            if body.len() > 24 && body[0..16] == nonce {
                                let tid = u32::from_be_bytes(body[16..20].try_into().unwrap());
                                let idx =
                                    u32::from_be_bytes(body[20..24].try_into().unwrap()) as usize;
                                if let Some((meta, ref mut slots, ref mut filled)) = incoming_clip {
                                    if meta.transfer_id == tid
                                        && idx < slots.len()
                                        && slots[idx].is_none()
                                    {
                                        slots[idx] = Some(body[24..].to_vec());
                                        *filled += 1;
                                        if *filled == slots.len() {
                                            let mut full =
                                                Vec::with_capacity(meta.total_len as usize);
                                            for s in slots.iter() {
                                                if let Some(b) = s {
                                                    full.extend_from_slice(b);
                                                }
                                            }
                                            full.truncate(meta.total_len as usize);
                                            if !loopback && fnv1a_64(&full) == meta.hash64 {
                                                write_clipboard(meta.format, &full);
                                            }
                                            incoming_clip = None;
                                        }
                                    }
                                }
                            }
                        }
                        CtrlOp::Disconnect => {
                            if body.len() >= 16 && body[0..16] == nonce {
                                ctrl_authed.store(true, Ordering::Release);
                                ctrl_graceful.store(true, Ordering::Release);
                                host_log("Viewer disconnected gracefully");
                                input.release_all();
                                ctrl_alive.store(false, Ordering::Relaxed);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                input.release_all();
                if let Some(ref ab) = ctrl_agent {
                    ab.detach_input_channel();
                }
            });

            // Thread B (Current): Zero-Copy D3D11 Capture -> Hardware MFT Encode -> FEC UDP Send!
            let frame_interval = Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)));
            let stream_epoch = Instant::now();
            let mut frame_id = 0u32;
            let mut last_send = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now);
            let mut last_wake_pulse = Instant::now();

            let rebuild_encoder = |enc_slot: &mut Option<HwEncoder>,
                                   cap: &DesktopCapture,
                                   bps: u32,
                                   force_recreate: bool,
                                   fail_streak: &mut u32|
             -> bool {
                let (new_ew, new_eh) = compute_encode_dimensions(
                    cap.width,
                    cap.height,
                    u32::from(initial_req.req_width),
                    u32::from(initial_req.req_height),
                );
                let needs_new = force_recreate
                    || match enc_slot.as_ref() {
                        None => true,
                        Some(e) => {
                            e.src_width != cap.width
                                || e.src_height != cap.height
                                || e.width != new_ew
                                || e.height != new_eh
                        }
                    };
                if !needs_new {
                    return true;
                }
                // Drop stale encoder BEFORE creating a new one so mismatched D3D11 devices
                // can NEVER be passed into VideoProcessorBlt.
                *enc_slot = None;
                match HwEncoder::new(
                    cap.d3d().clone(),
                    cap.width,
                    cap.height,
                    new_ew,
                    new_eh,
                    u32::from(fps),
                    bps,
                    choice,
                ) {
                    Ok(new_enc) => {
                        *enc_slot = Some(new_enc);
                        *fail_streak = 0;
                        force_idr.store(true, Ordering::Release);
                        true
                    }
                    Err(e) => {
                        *fail_streak = fail_streak.saturating_add(1);
                        host_log(&format!(
                            "[encoder] Failed to rebuild HW encoder ({}x{} -> {}x{}, streak={}): {e}",
                            cap.width, cap.height, new_ew, new_eh, *fail_streak
                        ));
                        false
                    }
                }
            };

            while alive.load(Ordering::Relaxed) {
                if let Some(m) = stop_monitor {
                    m.pulse_heartbeat();
                    if m.should_stop() {
                        alive.store(false, Ordering::Relaxed);
                        break;
                    }
                }
                if ui
                    .as_ref()
                    .is_some_and(|u| u.shutdown.load(Ordering::Acquire))
                {
                    alive.store(false, Ordering::Relaxed);
                    break;
                }
                let loop_start = Instant::now();

                // 1. Live monitor switching without tearing down session!
                let want_mon = requested_monitor.load(Ordering::Relaxed);
                if want_mon != capture.monitor_index() {
                    if let Ok((nw, nh, d3d_recreated)) = capture.switch_monitor(want_mon) {
                        *monitor_rect.lock().unwrap() =
                            (capture.left, capture.top, nw as i32, nh as i32);
                        let _ = rebuild_encoder(
                            &mut encoder,
                            &capture,
                            current_bps,
                            d3d_recreated,
                            &mut encoder_fail_streak,
                        );
                        force_idr.store(true, Ordering::Release);
                    }
                }

                // 2. 0ms Dynamic In-Place Bitrate Reconfiguration (NO encoder restart!).
                let want_bps = target_bitrate.load(Ordering::Relaxed);
                if want_bps != current_bps {
                    current_bps = want_bps;
                    if let Some(ref mut enc) = encoder {
                        enc.set_bitrate(want_bps);
                    }
                    eprintln!(
                        "Dynamic bitrate adjusted in-place to {:.1} Mbps (0ms freeze)",
                        want_bps as f64 / 1_000_000.0
                    );
                }

                // 3. Event-driven DXGI capture (auto-recovers ACCESS_LOST on UAC/lock/resolution change!).
                let status = match capture.acquire(16) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("[capture] transient error: {e} — retrying");
                        std::thread::sleep(Duration::from_millis(50));
                        if let Ok((nw, nh, d3d_recreated)) = capture.recreate() {
                            *monitor_rect.lock().unwrap() =
                                (capture.left, capture.top, nw as i32, nh as i32);
                            let _ = rebuild_encoder(
                                &mut encoder,
                                &capture,
                                current_bps,
                                d3d_recreated,
                                &mut encoder_fail_streak,
                            );
                            force_idr.store(true, Ordering::Release);
                        }
                        continue;
                    }
                };

                let mut should_encode = false;
                let mut need_idr = force_idr.swap(false, Ordering::AcqRel);
                match status {
                    CaptureStatus::Frame { .. } => {
                        should_encode = true;
                    }
                    CaptureStatus::Reset {
                        width,
                        height,
                        d3d_recreated,
                    } => {
                        *monitor_rect.lock().unwrap() =
                            (capture.left, capture.top, width as i32, height as i32);
                        let _ = rebuild_encoder(
                            &mut encoder,
                            &capture,
                            current_bps,
                            d3d_recreated,
                            &mut encoder_fail_streak,
                        );
                        // Persist IDR requirement across the next frame since `recreate()` clears `has_frame`.
                        force_idr.store(true, Ordering::Release);
                        need_idr = true;
                        should_encode = capture.has_frame();
                    }
                    CaptureStatus::NoChange => {
                        // On static screens, send keepalive/IDR if requested or in loopback/first second.
                        if capture.has_frame() {
                            if need_idr
                                || loopback
                                || last_send.elapsed() >= Duration::from_millis(200)
                            {
                                should_encode = true;
                            }
                        } else if !loopback
                            && !pattern
                            && last_wake_pulse.elapsed() >= Duration::from_millis(800)
                        {
                            // Display may still be waking from lock-screen power-off; nudge DWM once per 800ms until first frame arrives.
                            wake_display_for_remote_session();
                            last_wake_pulse = Instant::now();
                        }
                    }
                }

                if should_encode && capture.has_frame() {
                    if encoder.is_none()
                        && !rebuild_encoder(
                            &mut encoder,
                            &capture,
                            current_bps,
                            true,
                            &mut encoder_fail_streak,
                        )
                    {
                        if encoder_fail_streak >= 20 {
                            host_log("[encoder] Exceeded 20 consecutive encoder rebuild failures; ending session");
                            alive.store(false, Ordering::Relaxed);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    if let Some(ref mut enc) = encoder {
                        let cap_us = stream_epoch.elapsed().as_micros() as u64;
                        match enc.encode(capture.surface(), need_idr) {
                            Ok(Some(encoded)) => {
                                frame_id = frame_id.wrapping_add(1);
                                let pkts = packetize_frame(
                                    session_id,
                                    frame_id,
                                    cap_us,
                                    encoded.encode_us,
                                    enc.codec,
                                    encoded.is_keyframe,
                                    enc.width as u16,
                                    enc.height as u16,
                                    fec_pct,
                                    &encoded.data,
                                );
                                let vpeer = client.lock().unwrap().video_addr;
                                for pkt in &pkts {
                                    let _ = video_sock.send_to(pkt, vpeer);
                                }
                                if let Some(ab) = agent_bridge {
                                    ab.update_frame(
                                        frame_id as u64,
                                        enc.width,
                                        enc.height,
                                        enc.codec as u8,
                                        encoded.is_keyframe,
                                        &encoded.data,
                                    );
                                }
                                last_send = Instant::now();
                            }
                            Ok(None) => {}
                            Err(e) => {
                                eprintln!("[encoder] encode error: {e}");
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                    }
                }

                // Frame pacing to target FPS (high-resolution 1ms timer).
                let elapsed = loop_start.elapsed();
                if elapsed < frame_interval {
                    let rem = frame_interval - elapsed;
                    if rem > Duration::from_millis(2) {
                        std::thread::sleep(rem - Duration::from_millis(1));
                    }
                }
            }

            let _ = ctrl_handle.join();
            if let Some(bh) = bind_handle {
                let _ = bh.join();
            }
            if let Some(ah) = audio_handle {
                let _ = ah.join();
            }
        });

        // Revoke TCP file-transfer session auth immediately on session end (before locking / grace).
        drop(file_auth_guard);

        // Auto-lock policy on disconnect:
        // - Unauthenticated / loopback sessions NEVER cancel an existing pending grace lock.
        // - Explicit viewer close (`CtrlOp::Disconnect`) -> lock immediately (0s delay).
        // - Handover (`replaced_by_new`) from an authenticated session -> hold curtain for a short
        //   10s grace window so a stray unauthenticated HelloReq cannot unblank/unlock the host.
        // - Unexpected network timeout -> hold the black privacy curtain for `disconnect_lock_grace_secs`
        //   so brief Wi-Fi/Tailscale blips reconnect seamlessly without locking out, and lock automatically
        //   if the viewer does not return before the grace deadline!
        let service_stopping = stop_monitor.is_some_and(|m| m.should_stop());
        let authed_remote = !loopback
            && !pattern
            && !initial_ctrl_peer.ip().is_loopback()
            && viewer_authenticated.load(Ordering::Acquire);

        if !authed_remote {
            if let Some(u) = ui {
                if in_grace_window {
                    // Preserve grace curtain without flashing off!
                    let grace_msg = computer_mirror::i18n::tr(
                        "Waiting to reconnect (auto-lock grace)",
                        "재연결 대기 중 (자동 잠금 유예)",
                    )
                    .to_owned();
                    u.set_grace_hold(true, grace_msg.clone());
                    u.set_session_state(false, grace_msg);
                } else {
                    u.set_session_state(
                        false,
                        format!("{} ({})", computer_mirror::i18n::tr("Idle", "대기 중"), cfg.bind_ip),
                    );
                }
            }
            return Ok(SessionOutcome::Unauthenticated);
        }

        let lock_policy_on = !service_stopping
            && ui.is_some_and(|u| {
                !u.shutdown.load(Ordering::Acquire)
                    && u.lock_on_disconnect.load(Ordering::Acquire)
            });

        if lock_policy_on {
            let was_replaced = replaced_by_new.load(Ordering::Acquire);
            let was_graceful = graceful_disconnect.load(Ordering::Acquire);
            if was_replaced {
                let handover_grace = Duration::from_secs(
                    u64::from(cfg.disconnect_lock_grace_secs).clamp(10, 30),
                );
                host_log(&format!(
                    "[security] Session handover requested — holding privacy curtain for {}s until replacement viewer authenticates",
                    handover_grace.as_secs()
                ));
                if let Some(u) = ui {
                    let secs = handover_grace.as_secs();
                    let msg = if computer_mirror::i18n::is_korean() {
                        format!("새 뷰어 전환 대기 중 ({secs}초 후 자동 잠금)")
                    } else {
                        format!("Waiting for viewer handover (auto-lock in {secs}s)")
                    };
                    u.set_grace_hold(true, msg.clone());
                    u.set_session_state(false, msg);
                }
                return Ok(SessionOutcome::GraceLock(handover_grace));
            } else if was_graceful || cfg.disconnect_lock_grace_secs == 0 {
                host_log("[security] Locking Windows workstation on remote disconnect...");
                if !lock_workstation() {
                    host_log("[security] WARNING: lock_workstation() returned false on graceful disconnect!");
                }
                // Brief wait so winlogon switches to the secure lock desktop before the black
                // privacy curtain hides, avoiding any brief flash of the unlocked desktop.
                std::thread::sleep(Duration::from_millis(200));
            } else {
                let grace = Duration::from_secs(u64::from(cfg.disconnect_lock_grace_secs));
                host_log(&format!(
                    "[security] Unexpected disconnect (timeout) — keeping privacy curtain active for {}s grace window before locking",
                    cfg.disconnect_lock_grace_secs
                ));
                if let Some(u) = ui {
                    let secs = cfg.disconnect_lock_grace_secs;
                    let msg = if computer_mirror::i18n::is_korean() {
                        format!("재연결 대기 중 ({secs}초 후 자동 잠금)")
                    } else {
                        format!("Waiting to reconnect (auto-lock in {secs}s)")
                    };
                    // Enable grace_hold BEFORE clearing session_active so the curtain never flashes off!
                    u.set_grace_hold(true, msg.clone());
                    u.set_session_state(false, msg);
                }
                return Ok(SessionOutcome::GraceLock(grace));
            }
        }
        if let Some(u) = ui {
            u.set_session_state(
                false,
                format!("{} ({})", computer_mirror::i18n::tr("Idle", "대기 중"), cfg.bind_ip),
            );
        }

        Ok(SessionOutcome::AuthenticatedDone)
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
}

fn main() -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if let Err(e) = win_host::run() {
            computer_mirror::win_host_ui::host_log(&format!(
                "[fatal] Windows host failed: {e}"
            ));
            return Err(e);
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    return computer_mirror::mac_host_v2::run();
    #[cfg(target_os = "linux")]
    return computer_mirror::linux_host::run();
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    Err(std::io::Error::other("Unsupported platform"))
}
