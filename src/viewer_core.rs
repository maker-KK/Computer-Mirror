//! Cross-platform Computer Mirror v2.0 Viewer Engine (macOS & Linux / Ubuntu).
//!
//! Encapsulates 100% of the OS-independent wire protocol so every platform viewer
//! shares identical networking, GF(256) Reed-Solomon FEC, HMAC-SHA256 PSK handshake,
//! 48 kHz audio jitter/FEC decoding, non-blocking sliding-window input, clipboard
//! transfer, and `CMF2` authenticated bidirectional file transfer.

use crate::config::{CodecChoice, HostTarget};
use crate::fec_transport::{AssembledFrame, FrameReassembler};
use crate::file_transfer::FileTransferClient;
use crate::protocol::*;
use socket2::SockRef;
use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Host switch action triggered via KVM hotkey or toolbar dropdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostSwitchAction {
    /// Switch directly to configured target index `0..targets.len()` (`Ctrl+Alt+1..9` or menu).
    Index(usize),
    /// Instant ping-pong toggle with the previously visited host (`Ctrl+Alt+\``), or next host on first use.
    TogglePrevious,
    /// Cycle to the next configured host (`Ctrl+Alt+]`).
    Next,
    /// Cycle to the previous configured host (`Ctrl+Alt+[`).
    Prev,
}

/// Preserved viewer window geometry and toggle state carried seamlessly across host switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewerWindowState {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub fullscreen: bool,
    pub hud_visible: bool,
    pub audio_enabled: bool,
    pub control_enabled: bool,
}

/// Outcome returned when a platform viewer session ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerExit {
    /// User closed the viewer window normally.
    Closed,
    /// User explicitly requested returning to the interactive host launcher.
    OpenLauncher,
    /// User triggered a KVM instant host switch to `target_idx`.
    SwitchHost {
        target_idx: usize,
        window_state: Option<ViewerWindowState>,
        /// Clipboard text captured before closing the old window (crucial on Linux/Wayland where
        /// `SDL_Quit()` revokes clipboard selection ownership before the next session starts).
        bridged_clipboard_text: Option<String>,
    },
}

/// Pure resolver for Software-KVM host switching across `targets`.
pub fn resolve_host_switch(
    action: HostSwitchAction,
    target_count: usize,
    current_idx: Option<usize>,
    previous_idx: Option<usize>,
) -> Option<usize> {
    if target_count == 0 || (target_count == 1 && current_idx == Some(0)) {
        return None;
    }
    let next = match action {
        HostSwitchAction::Index(idx) => {
            if idx < target_count {
                idx
            } else {
                return None;
            }
        }
        HostSwitchAction::TogglePrevious => match (current_idx, previous_idx) {
            (Some(cur), Some(prev)) if prev < target_count && prev != cur => prev,
            (Some(cur), _) => (cur + 1) % target_count,
            (None, Some(prev)) if prev < target_count => prev,
            (None, _) => 0,
        },
        HostSwitchAction::Next => match current_idx {
            Some(cur) => (cur + 1) % target_count,
            None => 0,
        },
        HostSwitchAction::Prev => match current_idx {
            Some(cur) => (cur + target_count - 1) % target_count,
            None => target_count - 1,
        },
    };
    if Some(next) == current_idx {
        None
    } else {
        Some(next)
    }
}

#[derive(Debug, Clone)]
pub struct CoreViewerOptions {
    pub host_name: String,
    pub host_ip: Ipv4Addr,
    pub lan_ip: Option<Ipv4Addr>,
    pub video_port: u16,
    pub codec: CodecChoice,
    pub preferred_auto_codec: VideoCodec,
    pub fps: u16,
    pub bitrate_mbps: u16,
    pub fec_percent: u8,
    pub req_width: u16,
    pub req_height: u16,
    pub privacy_curtain: bool,
    pub lock_on_disconnect: bool,
    pub audio_enabled: bool,
    pub auth_psk: String,
    pub headless_bench_secs: Option<u64>,
    pub targets: Vec<HostTarget>,
    pub current_target_idx: Option<usize>,
    pub previous_target_idx: Option<usize>,
    pub window_state: Option<ViewerWindowState>,
    pub push_clipboard_on_connect: bool,
    pub bridged_clipboard_text: Option<String>,
}

fn probe_host_rtt_once(
    sock: &UdpSocket,
    target: (Ipv4Addr, u16),
    stamp: u64,
    timeout: Duration,
) -> Option<u32> {
    sock.set_read_timeout(Some(timeout)).ok()?;
    let mut pkt = [0u8; 13];
    pkt[0..4].copy_from_slice(&CTRL_MAGIC);
    pkt[4] = CtrlOp::ProbeReq as u8;
    let stamp_bytes = stamp.to_be_bytes();
    pkt[5..13].copy_from_slice(&stamp_bytes);
    let t0 = Instant::now();
    sock.send_to(&pkt, target).ok()?;
    let mut buf = [0u8; 64];
    loop {
        let elapsed = t0.elapsed();
        if elapsed >= timeout {
            return None;
        }
        let _ = sock.set_read_timeout(Some(timeout.saturating_sub(elapsed)));
        let (n, _) = sock.recv_from(&mut buf).ok()?;
        if n >= 13
            && buf[0..4] == CTRL_MAGIC
            && buf[4] == CtrlOp::ProbeAck as u8
            && buf[5..13] == stamp_bytes
        {
            return Some(t0.elapsed().as_millis().max(1) as u32);
        }
    }
}

/// Probes host reachability and steady-state round-trip latency via `CtrlOp::ProbeReq`.
///
/// Cold VPN / WireGuard tunnels (e.g., Tailscale peer wake-up or initial DERP relay) often
/// inflate the very first UDP packet by 150–250 ms. When the initial probe succeeds, up to
/// two brief follow-up probes are sent and the minimum observed RTT is returned.
pub fn probe_host_rtt(ip: Ipv4Addr, video_port: u16, timeout: Duration) -> Option<u32> {
    let ctrl_port = video_port.saturating_add(1);
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    let target = (ip, ctrl_port);
    let base_stamp = 0x5052_4F42_4532_3030u64;

    let first_ms = probe_host_rtt_once(&sock, target, base_stamp, timeout)?;
    let mut best_ms = first_ms;

    // Follow-up samples filter out one-shot cellular DRX jitter and cold VPN handshake spikes.
    let extra_probes: u64 = if first_ms > 60 { 2 } else { 1 };
    let follow_timeout = timeout.min(Duration::from_millis(240));
    for idx in 1..=extra_probes {
        std::thread::sleep(Duration::from_millis(12));
        if let Some(ms) = probe_host_rtt_once(&sock, target, base_stamp + idx, follow_timeout) {
            best_ms = best_ms.min(ms);
        }
    }
    Some(best_ms)
}

/// Prefers direct LAN IP if reachable within 120 ms, otherwise uses primary host IP.
pub fn pick_best_host_ip(host_ip: Ipv4Addr, lan_ip: Option<Ipv4Addr>, video_port: u16) -> Ipv4Addr {
    if let Some(lan) = lan_ip {
        if probe_host_rtt(lan, video_port, Duration::from_millis(120)).is_some() {
            return lan;
        }
    }
    host_ip
}

#[derive(Default)]
pub struct ViewerTelemetry {
    pub connected: AtomicBool,
    pub reconnecting: AtomicBool,
    pub uipi_blocked: AtomicBool,
    pub codec: AtomicU8,
    pub stream_w: AtomicU32,
    pub stream_h: AtomicU32,
    pub rx_fps_x10: AtomicU32,
    pub encode_us: AtomicU32,
    pub decode_us: AtomicU32,
    pub render_us: AtomicU32,
    pub srtt_us: AtomicU32,
    pub jitter_us: AtomicU32,
    pub bitrate_kbps: AtomicU32,
    pub loss_permille: AtomicU32,
    pub fec_recovered_total: AtomicU64,
    pub frames_rendered: AtomicU64,
    pub monitor_idx: AtomicU8,
    pub monitor_count: AtomicU8,
    pub audio_buf_ms: AtomicU32,
    pub audio_fec_recovered: AtomicU64,
    pub encoder_name: Mutex<String>,
    pub decoder_name: Mutex<String>,
    pub status_line: Mutex<String>,
}

impl ViewerTelemetry {
    pub fn hud_summary(&self) -> String {
        if !self.connected.load(Ordering::Relaxed) {
            return self.status_line.lock().unwrap().clone();
        }
        let codec = VideoCodec::from_u8(self.codec.load(Ordering::Relaxed))
            .map(VideoCodec::name)
            .unwrap_or("?");
        let w = self.stream_w.load(Ordering::Relaxed);
        let h = self.stream_h.load(Ordering::Relaxed);
        let fps = self.rx_fps_x10.load(Ordering::Relaxed) as f64 / 10.0;
        let enc_ms = self.encode_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let net_ms = self.srtt_us.load(Ordering::Relaxed) as f64 / 2000.0;
        let dec_ms = self.decode_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let rnd_ms = self.render_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let e2e = enc_ms + net_ms + dec_ms + rnd_ms;
        let mbps = self.bitrate_kbps.load(Ordering::Relaxed) as f64 / 1000.0;
        let fec = self.fec_recovered_total.load(Ordering::Relaxed);
        format!(
            "{codec} {w}x{h} {fps:.1}fps {mbps:.1}Mbps | Enc {enc_ms:.1}ms Net {net_ms:.1}ms Dec {dec_ms:.1}ms E2E {e2e:.1}ms | FEC {fec}"
        )
    }
}

#[derive(Clone, Copy)]
pub struct ActiveSession {
    pub session_id: u64,
    pub nonce: [u8; 16],
}

/// Non-blocking sliding-window keyboard sender shared across Windows, macOS, and Linux viewers.
pub(crate) struct KeyWindow {
    pub(crate) seq: u32,
    pub(crate) pending: VecDeque<(u32, KeyEvent)>,
    last_tx: Instant,
}

impl KeyWindow {
    pub(crate) fn new() -> Self {
        Self {
            seq: 0,
            pending: VecDeque::with_capacity(32),
            last_tx: Instant::now(),
        }
    }

    pub(crate) fn push(&mut self, ev: KeyEvent, nonce: &[u8; 16], sock: &UdpSocket) {
        self.seq = self.seq.wrapping_add(1);
        if self.pending.len() >= 32 {
            self.pending.pop_front();
        }
        self.pending.push_back((self.seq, ev));
        self.flush(nonce, sock);
    }

    /// Processes `InputAck(ack_seq)` and self-heals if the host's `last_key_seq` is ever ahead of
    /// our local `seq` (e.g. after reconnecting to a still-alive host session), re-sequencing any
    /// unapplied pending events above `ack_seq` and flushing them immediately.
    pub(crate) fn ack_and_resync(&mut self, ack_seq: u32, nonce: &[u8; 16], sock: &UdpSocket) {
        let ahead = ack_seq.wrapping_sub(self.seq);
        if ahead > 0 && ahead < i32::MAX as u32 {
            self.seq = ack_seq;
            for entry in self.pending.iter_mut() {
                self.seq = self.seq.wrapping_add(1);
                entry.0 = self.seq;
            }
            self.flush(nonce, sock);
            return;
        }
        while let Some(&(s, _)) = self.pending.front() {
            let diff = ack_seq.wrapping_sub(s);
            if diff < i32::MAX as u32 {
                self.pending.pop_front();
            } else {
                break;
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }

    pub(crate) fn reset(&mut self) {
        self.seq = 0;
        self.pending.clear();
    }

    pub(crate) fn retransmit_if_due(&mut self, nonce: &[u8; 16], sock: &UdpSocket) {
        if !self.pending.is_empty() && self.last_tx.elapsed() >= Duration::from_millis(20) {
            self.flush(nonce, sock);
        }
    }

    fn flush(&mut self, nonce: &[u8; 16], sock: &UdpSocket) {
        if self.pending.is_empty() {
            return;
        }
        let end_seq = self.pending.back().unwrap().0;
        let events: Vec<KeyEvent> = self.pending.iter().map(|&(_, e)| e).collect();
        let pkt = encode_key_batch(nonce, end_seq, &events);
        let _ = sock.send(&pkt);
        self.last_tx = Instant::now();
    }
}

/// Shared state accessible from UI, audio, and network threads.
pub struct ViewerCoreState {
    pub running: AtomicBool,
    pub control_enabled: AtomicBool,
    pub audio_enabled: AtomicBool,
    pub privacy_curtain: AtomicBool,
    pub lock_on_disconnect: AtomicBool,
    pub target_ip: Ipv4Addr,
    pub file_port: u16,
    pub host_name: String,
    pub cursor_shape: AtomicU8,
    pub mouse_seq: AtomicU32,
    pub ctrl_sock: UdpSocket,
    pub session: Mutex<Option<ActiveSession>>,
    pub telemetry: ViewerTelemetry,
    pub fatal_error: Mutex<Option<String>>,
    keys: Mutex<KeyWindow>,
    incoming_clipboard: Mutex<Option<(ClipboardFormat, Vec<u8>)>>,
    clip_tx_id: AtomicU32,
}

impl ViewerCoreState {
    pub fn active_session(&self) -> Option<ActiveSession> {
        *self.session.lock().unwrap()
    }

    pub fn is_macos_host(&self) -> bool {
        self.telemetry
            .encoder_name
            .lock()
            .unwrap()
            .to_ascii_lowercase()
            .contains("videotoolbox")
    }

    pub fn send_mouse(&self, x_norm: u16, y_norm: u16, buttons: u8, wheel_v: i16, wheel_h: i16) {
        if !self.control_enabled.load(Ordering::Relaxed) {
            return;
        }
        let Some(sess) = self.active_session() else {
            return;
        };
        let seq = self.mouse_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let pkt = MousePacket {
            seq,
            x_norm,
            y_norm,
            dx: 0,
            dy: 0,
            buttons,
            wheel_v,
            wheel_h,
            flags: MOUSE_FLAG_ABS | MOUSE_FLAG_EDGE,
        };
        let mut wire = [0u8; MousePacket::WIRE_LEN];
        pkt.encode_into(&sess.nonce, &mut wire);
        let _ = self.ctrl_sock.send(&wire);
    }

    pub fn send_key(&self, ev: KeyEvent) {
        if !self.control_enabled.load(Ordering::Relaxed) {
            return;
        }
        let Some(sess) = self.active_session() else {
            return;
        };
        self.keys
            .lock()
            .unwrap()
            .push(ev, &sess.nonce, &self.ctrl_sock);
    }

    pub fn release_all(&self) {
        let Some(sess) = self.active_session() else {
            return;
        };
        self.keys.lock().unwrap().clear();
        let pkt = encode_simple_ctrl(CtrlOp::ReleaseAll, &sess.nonce, &[]);
        let _ = self.ctrl_sock.send(&pkt);
    }

    pub fn request_idr(&self) {
        let Some(sess) = self.active_session() else {
            return;
        };
        let pkt = encode_simple_ctrl(CtrlOp::PliIdr, &sess.nonce, &0u32.to_be_bytes());
        let _ = self.ctrl_sock.send(&pkt);
    }

    pub fn switch_monitor(&self) {
        let Some(sess) = self.active_session() else {
            return;
        };
        let count = self.telemetry.monitor_count.load(Ordering::Relaxed).max(1);
        let cur = self.telemetry.monitor_idx.load(Ordering::Relaxed);
        let next = (cur + 1) % count;
        self.telemetry.monitor_idx.store(next, Ordering::Relaxed);
        let pkt = encode_simple_ctrl(CtrlOp::SwitchMonitor, &sess.nonce, &[next]);
        let _ = self.ctrl_sock.send(&pkt);
    }

    pub fn send_host_policy(&self) {
        let Some(sess) = self.active_session() else {
            return;
        };
        let mut flags = 0u8;
        if self.privacy_curtain.load(Ordering::Relaxed) {
            flags |= HOST_POLICY_PRIVACY_CURTAIN;
        }
        if self.lock_on_disconnect.load(Ordering::Relaxed) {
            flags |= HOST_POLICY_LOCK_ON_DISCONNECT;
        }
        if self.audio_enabled.load(Ordering::Relaxed) {
            flags |= HOST_POLICY_AUDIO_ENABLED;
        }
        let pkt = encode_simple_ctrl(CtrlOp::HostPolicy, &sess.nonce, &[flags]);
        let _ = self.ctrl_sock.send(&pkt);
    }

    pub fn send_clipboard(&self, format: ClipboardFormat, data: &[u8]) {
        if !self.control_enabled.load(Ordering::Relaxed)
            || data.is_empty()
            || data.len() > CLIPBOARD_MAX_BYTES
        {
            return;
        }
        let Some(sess) = self.active_session() else {
            return;
        };
        let tid = self.clip_tx_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let meta = ClipboardMeta {
            transfer_id: tid,
            format,
            total_len: data.len() as u32,
            hash64: fnv1a_64(data),
        };
        let mp = meta.encode(&sess.nonce);
        let _ = self.ctrl_sock.send(&mp);
        let _ = self.ctrl_sock.send(&mp);
        for (idx, chunk) in data.chunks(CLIPBOARD_CHUNK_SIZE).enumerate() {
            if !self.running.load(Ordering::Acquire) {
                break;
            }
            let mut extra = Vec::with_capacity(8 + chunk.len());
            extra.extend_from_slice(&tid.to_be_bytes());
            extra.extend_from_slice(&(idx as u32).to_be_bytes());
            extra.extend_from_slice(chunk);
            let pkt = encode_simple_ctrl(CtrlOp::ClipboardChunk, &sess.nonce, &extra);
            let _ = self.ctrl_sock.send(&pkt);
            if idx % 16 == 15 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    pub fn take_incoming_clipboard(&self) -> Option<(ClipboardFormat, Vec<u8>)> {
        self.incoming_clipboard.lock().unwrap().take()
    }

    pub fn connect_file_client(&self) -> io::Result<FileTransferClient> {
        let Some(sess) = self.active_session() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                crate::i18n::tr(
                    "Not yet connected to the remote host.",
                    "원격 호스트에 아직 연결되지 않았습니다.",
                ),
            ));
        };
        FileTransferClient::connect(
            self.target_ip,
            self.file_port,
            sess.session_id,
            sess.nonce,
        )
    }

    pub fn send_disconnect(&self) {
        if let Some(sess) = self.active_session() {
            let pkt = encode_simple_ctrl(CtrlOp::Disconnect, &sess.nonce, &[]);
            let _ = self.ctrl_sock.send(&pkt);
        }
    }

    /// Gracefully disconnects during a KVM host switch WITHOUT locking the previous host's screen.
    pub fn disconnect_without_lock(&self) {
        if let Some(sess) = self.active_session() {
            self.release_all();
            let mut flags = 0u8;
            if self.privacy_curtain.load(Ordering::Relaxed) {
                flags |= HOST_POLICY_PRIVACY_CURTAIN;
            }
            if self.audio_enabled.load(Ordering::Relaxed) {
                flags |= HOST_POLICY_AUDIO_ENABLED;
            }
            let policy = encode_simple_ctrl(CtrlOp::HostPolicy, &sess.nonce, &[flags]);
            let _ = self.ctrl_sock.send(&policy);
            let _ = self.ctrl_sock.send(&policy);
            std::thread::sleep(Duration::from_millis(15));
            let disc = encode_simple_ctrl(CtrlOp::Disconnect, &sess.nonce, &[]);
            let _ = self.ctrl_sock.send(&disc);
            let _ = self.ctrl_sock.send(&disc);
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
    }

    pub fn take_fatal_error(&self) -> Option<String> {
        self.fatal_error.lock().unwrap().take()
    }
}

/// Running viewer session owning the background Control & Video/Audio RX threads.
pub struct ViewerCoreSession {
    pub state: Arc<ViewerCoreState>,
    frame_rx: Option<mpsc::Receiver<AssembledFrame>>,
    audio_pkt_rx: Option<mpsc::Receiver<Vec<u8>>>,
    ctrl_thread: Option<std::thread::JoinHandle<()>>,
    vid_thread: Option<std::thread::JoinHandle<()>>,
    disconnected: bool,
}

impl ViewerCoreSession {
    pub fn take_receivers(
        &mut self,
    ) -> (mpsc::Receiver<AssembledFrame>, mpsc::Receiver<Vec<u8>>) {
        (
            self.frame_rx.take().expect("frame_rx already taken"),
            self.audio_pkt_rx
                .take()
                .expect("audio_pkt_rx already taken"),
        )
    }

    pub fn start(opts: CoreViewerOptions) -> io::Result<Self> {
        let target_ip = pick_best_host_ip(opts.host_ip, opts.lan_ip, opts.video_port);
        let ctrl_port = opts.video_port.saturating_add(1);
        let file_port = opts.video_port.saturating_add(2);

        let video_sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        let _ = SockRef::from(&video_sock).set_recv_buffer_size(4 * 1024 * 1024);
        let _ = SockRef::from(&video_sock).set_send_buffer_size(512 * 1024);
        video_sock.connect((target_ip, opts.video_port))?;
        let _ = video_sock.send(b"CMV2PUNCH");
        video_sock.set_read_timeout(Some(Duration::from_millis(8)))?;
        let local_video_port = video_sock.local_addr()?.port();

        let ctrl_sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        let _ = SockRef::from(&ctrl_sock).set_recv_buffer_size(1024 * 1024);
        let _ = SockRef::from(&ctrl_sock).set_send_buffer_size(1024 * 1024);
        ctrl_sock.connect((target_ip, ctrl_port))?;
        ctrl_sock.set_read_timeout(Some(Duration::from_millis(15)))?;

        let initial_control = opts
            .window_state
            .map(|ws| ws.control_enabled)
            .unwrap_or(true);
        let state = Arc::new(ViewerCoreState {
            running: AtomicBool::new(true),
            control_enabled: AtomicBool::new(initial_control),
            audio_enabled: AtomicBool::new(opts.audio_enabled),
            privacy_curtain: AtomicBool::new(opts.privacy_curtain),
            lock_on_disconnect: AtomicBool::new(opts.lock_on_disconnect),
            target_ip,
            file_port,
            host_name: opts.host_name.clone(),
            cursor_shape: AtomicU8::new(0),
            mouse_seq: AtomicU32::new(0),
            ctrl_sock: ctrl_sock.try_clone()?,
            session: Mutex::new(None),
            telemetry: ViewerTelemetry::default(),
            fatal_error: Mutex::new(None),
            keys: Mutex::new(KeyWindow::new()),
            incoming_clipboard: Mutex::new(None),
            clip_tx_id: AtomicU32::new(0),
        });
        *state.telemetry.status_line.lock().unwrap() = format!("Connecting to {target_ip}...");

        let (frame_tx, frame_rx) = mpsc::sync_channel::<AssembledFrame>(16);
        let (audio_pkt_tx, audio_pkt_rx) = mpsc::sync_channel::<Vec<u8>>(128);

        let ctrl_state = state.clone();
        let ctrl_opts = opts.clone();
        let ctrl_thread = std::thread::spawn(move || {
            run_control_loop(ctrl_sock, ctrl_state, ctrl_opts, local_video_port);
        });

        let vid_state = state.clone();
        let vid_thread = std::thread::spawn(move || {
            run_video_audio_loop(video_sock, vid_state, frame_tx, audio_pkt_tx);
        });

        Ok(Self {
            state,
            frame_rx: Some(frame_rx),
            audio_pkt_rx: Some(audio_pkt_rx),
            ctrl_thread: Some(ctrl_thread),
            vid_thread: Some(vid_thread),
            disconnected: false,
        })
    }

    pub fn shutdown(mut self) -> Option<String> {
        self.stop_inner(false);
        self.state.take_fatal_error()
    }

    /// Shuts down the current session for a KVM host switch without locking the host's screen.
    pub fn shutdown_for_switch(mut self) -> Option<String> {
        self.stop_inner(true);
        self.state.take_fatal_error()
    }

    fn stop_inner(&mut self, suppress_lock: bool) {
        if self.disconnected {
            return;
        }
        self.disconnected = true;
        self.state.stop();
        // Join worker threads FIRST so `ctrl_thread` cannot concurrently process a `HelloAck`
        // and send `HostPolicy(lock_on_disconnect=true)` AFTER `disconnect_without_lock()`!
        if let Some(h) = self.ctrl_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.vid_thread.take() {
            let _ = h.join();
        }
        if suppress_lock {
            self.state.disconnect_without_lock();
        } else {
            self.state.send_disconnect();
        }
        *self.state.session.lock().unwrap() = None;
    }
}

impl Drop for ViewerCoreSession {
    fn drop(&mut self) {
        self.stop_inner(false);
    }
}

fn run_control_loop(
    sock: UdpSocket,
    state: Arc<ViewerCoreState>,
    opts: CoreViewerOptions,
    local_video_port: u16,
) {
    let req_codec = match opts.codec {
        CodecChoice::Auto => opts.preferred_auto_codec as u8,
        CodecChoice::H264 => 1,
        CodecChoice::Hevc => 2,
        CodecChoice::Av1 => 3,
    };
    let hello = HelloRequest {
        req_codec,
        req_width: opts.req_width,
        req_height: opts.req_height,
        req_fps: opts.fps,
        req_bitrate_kbps: u32::from(opts.bitrate_mbps) * 1000,
        client_video_port: local_video_port,
        fec_percent: opts.fec_percent,
    };

    let start_epoch = Instant::now();
    let mut last_hello = Instant::now() - Duration::from_secs(5);
    let mut last_ping = Instant::now() - Duration::from_secs(1);
    let mut last_feedback = Instant::now();
    let mut last_host_activity = Instant::now();
    let mut feedback_seq = 0u32;
    let mut srtt_us = 10_000.0f64;
    let mut jitter_us = 1_000.0f64;
    let mut last_cursor_seq = 0u32;
    let mut last_established_session_id: Option<u64> = None;
    let mut incoming_clip = ClipboardReassembler::new();
    let mut buf = [0u8; 2048];

    while state.running.load(Ordering::Acquire) {
        let connected = state.telemetry.connected.load(Ordering::Relaxed);
        if !connected && last_hello.elapsed() >= Duration::from_millis(250) {
            if let Ok(hello_bytes) = hello.encode_with_psk(&opts.auth_psk) {
                let _ = sock.send(&hello_bytes);
            }
            last_hello = Instant::now();
        }

        let current_nonce = state.active_session().map(|s| s.nonce);
        if let Some(nonce) = current_nonce {
            state.keys.lock().unwrap().retransmit_if_due(&nonce, &sock);

            if last_ping.elapsed() >= Duration::from_millis(250) {
                let now_us = start_epoch.elapsed().as_micros() as u64;
                let pkt = encode_simple_ctrl(CtrlOp::Ping, &nonce, &now_us.to_be_bytes());
                let _ = sock.send(&pkt);
                last_ping = Instant::now();
            }

            if last_feedback.elapsed() >= Duration::from_secs(1) {
                feedback_seq = feedback_seq.wrapping_add(1);
                let fb = BitrateFeedback {
                    seq: feedback_seq,
                    srtt_us: state.telemetry.srtt_us.load(Ordering::Relaxed),
                    loss_permille: state.telemetry.loss_permille.load(Ordering::Relaxed) as u16,
                    fec_recovered: (state.telemetry.fec_recovered_total.load(Ordering::Relaxed)
                        & 0xFFFF) as u16,
                    rx_fps_x10: state.telemetry.rx_fps_x10.load(Ordering::Relaxed) as u16,
                    decode_us: state.telemetry.decode_us.load(Ordering::Relaxed) as u16,
                };
                let _ = sock.send(&fb.encode(&nonce));
                last_feedback = Instant::now();
            }

            if last_host_activity.elapsed() > Duration::from_secs(4) {
                state.telemetry.connected.store(false, Ordering::Relaxed);
                state.telemetry.reconnecting.store(true, Ordering::Relaxed);
                *state.telemetry.status_line.lock().unwrap() =
                    "Signal lost — reconnecting...".into();
                *state.session.lock().unwrap() = None;
                // Clear stale unacked buffer ONLY; keep `KeyWindow.seq` intact in case the host
                // session (6s timeout) is still alive when `HelloAck` returns!
                state.keys.lock().unwrap().clear();
            }
        }

        let n = match sock.recv(&mut buf) {
            Ok(n) => n,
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

        match op {
            CtrlOp::AuthRejected => {
                if current_nonce.is_none() {
                    let reason = decode_auth_rejected(&buf[..n])
                        .unwrap_or_else(|| "Host PSK authentication failed.".into());
                    if opts.headless_bench_secs.is_some() || opts.targets.len() < 2 {
                        *state.fatal_error.lock().unwrap() = Some(reason.clone());
                        *state.telemetry.status_line.lock().unwrap() =
                            format!("Auth failed: {reason}");
                        state.running.store(false, Ordering::Release);
                    } else {
                        *state.telemetry.status_line.lock().unwrap() = format!(
                            "Auth failed: {reason} (Press Ctrl+Alt+` / Ctrl+Opt+` to switch back)"
                        );
                    }
                    break;
                }
            }
            CtrlOp::HelloAck => {
                if let Some(ack) = HelloAck::decode(&buf[..n]) {
                    let was_disconnected =
                        state.active_session().map(|s| s.session_id) != Some(ack.session_id);
                    let is_brand_new_host_session =
                        Some(ack.session_id) != last_established_session_id;
                    if was_disconnected {
                        if is_brand_new_host_session {
                            last_established_session_id = Some(ack.session_id);
                            state.keys.lock().unwrap().reset();
                            state.mouse_seq.store(0, Ordering::Relaxed);
                            last_cursor_seq = 0;
                        } else {
                            state.keys.lock().unwrap().clear();
                        }
                        *state.session.lock().unwrap() = Some(ActiveSession {
                            session_id: ack.session_id,
                            nonce: ack.nonce,
                        });
                    }
                    state.telemetry.codec.store(ack.codec as u8, Ordering::Relaxed);
                    state
                        .telemetry
                        .stream_w
                        .store(u32::from(ack.width), Ordering::Relaxed);
                    state
                        .telemetry
                        .stream_h
                        .store(u32::from(ack.height), Ordering::Relaxed);
                    state
                        .telemetry
                        .monitor_count
                        .store(ack.monitor_count, Ordering::Relaxed);
                    state
                        .telemetry
                        .monitor_idx
                        .store(ack.monitor_idx, Ordering::Relaxed);
                    *state.telemetry.encoder_name.lock().unwrap() = ack.encoder_name;
                    state.telemetry.connected.store(true, Ordering::Relaxed);
                    state.telemetry.reconnecting.store(false, Ordering::Relaxed);
                    last_host_activity = Instant::now();
                    state.send_host_policy();
                }
            }
            CtrlOp::Pong => {
                if let Some(nonce) = current_nonce {
                    if body.len() >= 24 && body[0..16] == nonce {
                        let sent_us = u64::from_be_bytes(body[16..24].try_into().unwrap());
                        let now_us = start_epoch.elapsed().as_micros() as u64;
                        let sample = now_us.saturating_sub(sent_us) as f64;
                        let diff = (sample - srtt_us).abs();
                        jitter_us = jitter_us * 0.75 + diff * 0.25;
                        srtt_us = srtt_us * 0.8 + sample * 0.2;
                        state
                            .telemetry
                            .srtt_us
                            .store(srtt_us.round() as u32, Ordering::Relaxed);
                        state
                            .telemetry
                            .jitter_us
                            .store(jitter_us.round() as u32, Ordering::Relaxed);
                        last_host_activity = Instant::now();
                    }
                }
            }
            CtrlOp::InputAck => {
                if let Some(nonce) = current_nonce {
                    if body.len() >= 21 && body[0..16] == nonce {
                        let ack_seq = u32::from_be_bytes(body[16..20].try_into().unwrap());
                        let uipi = body[20] != 0;
                        state
                            .keys
                            .lock()
                            .unwrap()
                            .ack_and_resync(ack_seq, &nonce, &sock);
                        state.telemetry.uipi_blocked.store(uipi, Ordering::Relaxed);
                        last_host_activity = Instant::now();
                    }
                }
            }
            CtrlOp::CursorShape => {
                if let Some(nonce) = current_nonce {
                    if body.len() >= 21 && body[0..16] == nonce {
                        let seq = u32::from_be_bytes(body[16..20].try_into().unwrap());
                        let shape = body[20];
                        if seq.wrapping_sub(last_cursor_seq) < i32::MAX as u32 {
                            last_cursor_seq = seq;
                            state.cursor_shape.store(shape, Ordering::Relaxed);
                        }
                        last_host_activity = Instant::now();
                    }
                }
            }
            CtrlOp::ClipboardMeta => {
                if let Some(nonce) = current_nonce {
                    if incoming_clip.on_meta(body, &nonce) {
                        last_host_activity = Instant::now();
                    }
                }
            }
            CtrlOp::ClipboardChunk => {
                if let Some(nonce) = current_nonce {
                    let (valid_nonce, completed) = incoming_clip.on_chunk(body, &nonce);
                    if valid_nonce {
                        if let Some((format, full)) = completed {
                            if state.control_enabled.load(Ordering::Relaxed) {
                                *state.incoming_clipboard.lock().unwrap() = Some((format, full));
                            }
                        }
                        last_host_activity = Instant::now();
                    }
                }
            }
            CtrlOp::Disconnect => {
                if let Some(nonce) = current_nonce {
                    if body.len() >= 16 && body[0..16] == nonce {
                        let replaced = body.get(16).copied() == Some(1);
                        let msg = if replaced {
                            crate::i18n::tr(
                                "Session taken over by another device.",
                                "다른 기기에서 연결되어 세션이 전환되었습니다.",
                            )
                            .to_owned()
                        } else {
                            crate::i18n::tr(
                                "Connection closed by host.",
                                "호스트에서 연결이 종료되었습니다.",
                            )
                            .to_owned()
                        };
                        state.telemetry.connected.store(false, Ordering::Relaxed);
                        state.telemetry.reconnecting.store(false, Ordering::Relaxed);
                        *state.session.lock().unwrap() = None;
                        *state.telemetry.status_line.lock().unwrap() = msg;
                        state.running.store(false, Ordering::Release);
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

fn run_video_audio_loop(
    sock: UdpSocket,
    state: Arc<ViewerCoreState>,
    frame_tx: mpsc::SyncSender<AssembledFrame>,
    audio_pkt_tx: mpsc::SyncSender<Vec<u8>>,
) {
    let mut reassembler = FrameReassembler::new(0);
    let mut active_session = 0u64;
    let mut buf = [0u8; 2048];
    let mut bytes_window = 0u64;
    let mut frames_window = 0u32;
    let mut drops_window = 0u64;
    let mut win_start = Instant::now();
    let mut last_pli = Instant::now() - Duration::from_secs(1);
    let mut last_stale_check = Instant::now();
    let mut last_punch = Instant::now();

    while state.running.load(Ordering::Acquire) {
        let cur_session = state.active_session();
        if let Some(s) = cur_session {
            if s.session_id != active_session {
                active_session = s.session_id;
                reassembler.reset(active_session);
                let bind_pkt = encode_video_bind(s.session_id, &s.nonce);
                let _ = sock.send(&bind_pkt);
                let _ = sock.send(&bind_pkt);
                last_punch = Instant::now();
            } else if last_punch.elapsed() >= Duration::from_secs(3) {
                let bind_pkt = encode_video_bind(s.session_id, &s.nonce);
                let _ = sock.send(&bind_pkt);
                last_punch = Instant::now();
            }
        } else if last_punch.elapsed() >= Duration::from_secs(2) {
            let _ = sock.send(b"CMV2PUNCH");
            last_punch = Instant::now();
        }

        let srtt_ms = (state.telemetry.srtt_us.load(Ordering::Relaxed) / 1000).max(8);
        let max_wait = Duration::from_millis((srtt_ms * 3 / 2).clamp(16, 70) as u64);

        match sock.recv(&mut buf) {
            Ok(n) if active_session != 0 => {
                if n >= AUDIO_HEADER_LEN && buf[0..4] == AUDIO_MAGIC {
                    if state.audio_enabled.load(Ordering::Relaxed) {
                        let _ = audio_pkt_tx.try_send(buf[..n].to_vec());
                    }
                    if last_stale_check.elapsed() >= max_wait {
                        reassembler.expire_stale(max_wait);
                        last_stale_check = Instant::now();
                    }
                } else {
                    bytes_window += n as u64;
                    let prev_dropped = reassembler.stats.frames_dropped;
                    let ready = reassembler.push(&buf[..n], max_wait);
                    drops_window += reassembler.stats.frames_dropped - prev_dropped;
                    last_stale_check = Instant::now();

                    for frame in ready {
                        frames_window += 1;
                        state
                            .telemetry
                            .encode_us
                            .store(u32::from(frame.encode_us), Ordering::Relaxed);
                        state
                            .telemetry
                            .fec_recovered_total
                            .store(reassembler.stats.fec_recovered, Ordering::Relaxed);
                        state
                            .telemetry
                            .stream_w
                            .store(u32::from(frame.width), Ordering::Relaxed);
                        state
                            .telemetry
                            .stream_h
                            .store(u32::from(frame.height), Ordering::Relaxed);
                        if frame_tx.try_send(frame).is_err() {
                            reassembler.stats.need_idr = true;
                            reassembler.stats.frames_dropped += 1;
                        }
                    }
                }

                if reassembler.stats.need_idr && last_pli.elapsed() >= Duration::from_millis(120) {
                    if let Some(s) = cur_session {
                        let pkt = encode_simple_ctrl(CtrlOp::PliIdr, &s.nonce, &0u32.to_be_bytes());
                        let _ = state.ctrl_sock.send(&pkt);
                        last_pli = Instant::now();
                    }
                }
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                if active_session != 0 {
                    reassembler.expire_stale(max_wait);
                    last_stale_check = Instant::now();
                    if reassembler.stats.need_idr
                        && last_pli.elapsed() >= Duration::from_millis(120)
                    {
                        if let Some(s) = cur_session {
                            let pkt =
                                encode_simple_ctrl(CtrlOp::PliIdr, &s.nonce, &0u32.to_be_bytes());
                            let _ = state.ctrl_sock.send(&pkt);
                            last_pli = Instant::now();
                        }
                    }
                }
            }
            Err(_) => {}
        }

        if win_start.elapsed() >= Duration::from_secs(1) {
            let secs = win_start.elapsed().as_secs_f64().max(0.1);
            let kbps = ((bytes_window as f64 * 8.0) / (secs * 1000.0)) as u32;
            let fps_x10 = ((frames_window as f64 / secs) * 10.0) as u32;
            let total_f = u64::from(frames_window) + drops_window;
            let loss_pm = if total_f > 0 {
                ((drops_window * 1000) / total_f).min(1000) as u32
            } else {
                0
            };
            state.telemetry.bitrate_kbps.store(kbps, Ordering::Relaxed);
            state.telemetry.rx_fps_x10.store(fps_x10, Ordering::Relaxed);
            state
                .telemetry
                .loss_permille
                .store(loss_pm, Ordering::Relaxed);
            bytes_window = 0;
            frames_window = 0;
            drops_window = 0;
            win_start = Instant::now();
        }
    }
}

/// Computes exact aspect-ratio-preserving destination rect `(x, y, w, h)` inside `dst_w x dst_h`.
pub fn aspect_fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (i32, i32, i32, i32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, dst_w as i32, dst_h as i32);
    }
    let src_ratio = src_w as f64 / src_h as f64;
    let dst_ratio = dst_w as f64 / dst_h as f64;
    if dst_ratio > src_ratio {
        let h = dst_h as i32;
        let w = ((dst_h as f64 * src_ratio).round() as i32).clamp(1, dst_w as i32);
        let x = ((dst_w as i32) - w) / 2;
        (x, 0, w, h)
    } else {
        let w = dst_w as i32;
        let h = ((dst_w as f64 / src_ratio).round() as i32).clamp(1, dst_h as i32);
        let y = ((dst_h as i32) - h) / 2;
        (0, y, w, h)
    }
}

/// Maps a window pixel `(px, py)` against an aspect-fitted video rect `(vx, vy, vw, vh)`
/// into normalized `0..=65535` remote coordinates.
pub fn map_pixel_to_norm(
    px: f64,
    py: f64,
    rect: (i32, i32, i32, i32),
) -> Option<(u16, u16)> {
    let (vx, vy, vw, vh) = rect;
    if vw <= 1 || vh <= 1 {
        return None;
    }
    let nx = ((px - vx as f64) / vw as f64).clamp(0.0, 1.0);
    let ny = ((py - vy as f64) / vh as f64).clamp(0.0, 1.0);
    Some(((nx * 65535.0).round() as u16, (ny * 65535.0).round() as u16))
}

/// Splits an Annex-B byte stream (`00 00 01` or `00 00 00 01` start codes) into raw NAL units
/// without start-code prefixes.
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            starts.push((i, i + 4));
            i += 4;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let payload_start = starts[idx].1;
        let payload_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if payload_start < payload_end {
            nals.push(&data[payload_start..payload_end]);
        }
    }
    nals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_annex_b_3byte_and_4byte_start_codes() {
        let stream = [
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0xAA, // VPS
            0x00, 0x00, 0x01, 0x42, 0x01, 0xBB, 0xCC, // SPS
            0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xDD, // IDR
        ];
        let nals = split_annex_b_nals(&stream);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x40, 0x01, 0xAA]);
        assert_eq!(nals[1], &[0x42, 0x01, 0xBB, 0xCC]);
        assert_eq!(nals[2], &[0x26, 0x01, 0xDD]);
    }

    #[test]
    fn aspect_fit_and_norm_mapping_stay_centered() {
        let r = aspect_fit_rect(1920, 1080, 1920, 1200);
        assert_eq!(r, (0, 60, 1920, 1080));
        assert_eq!(map_pixel_to_norm(960.0, 600.0, r), Some((32768, 32768)));
        assert_eq!(map_pixel_to_norm(0.0, 60.0, r), Some((0, 0)));
        assert_eq!(map_pixel_to_norm(1920.0, 1140.0, r), Some((65535, 65535)));
    }

    #[test]
    fn resolve_host_switch_supports_ping_pong_direct_index_and_cycling() {
        // Fewer than 2 targets -> never switches.
        assert_eq!(
            resolve_host_switch(HostSwitchAction::TogglePrevious, 1, Some(0), None),
            None
        );
        assert_eq!(
            resolve_host_switch(HostSwitchAction::Index(0), 1, Some(0), None),
            None
        );

        // Two hosts (0 = Surface, 1 = Mac Mini): first TogglePrevious jumps 0 -> 1.
        assert_eq!(
            resolve_host_switch(HostSwitchAction::TogglePrevious, 2, Some(0), None),
            Some(1)
        );
        // Ping-pong back 1 -> 0 using previous_idx = Some(0).
        assert_eq!(
            resolve_host_switch(HostSwitchAction::TogglePrevious, 2, Some(1), Some(0)),
            Some(0)
        );

        // Three hosts: direct jump 0 -> 2, then TogglePrevious returns to 0 (not 1!).
        assert_eq!(
            resolve_host_switch(HostSwitchAction::Index(2), 3, Some(0), None),
            Some(2)
        );
        assert_eq!(
            resolve_host_switch(HostSwitchAction::TogglePrevious, 3, Some(2), Some(0)),
            Some(0)
        );
        // Selecting current host or out-of-bounds index is a no-op.
        assert_eq!(
            resolve_host_switch(HostSwitchAction::Index(1), 3, Some(1), Some(0)),
            None
        );
        assert_eq!(
            resolve_host_switch(HostSwitchAction::Index(5), 3, Some(1), Some(0)),
            None
        );

        // Next & Prev wrap cleanly.
        assert_eq!(
            resolve_host_switch(HostSwitchAction::Next, 3, Some(2), None),
            Some(0)
        );
        assert_eq!(
            resolve_host_switch(HostSwitchAction::Prev, 3, Some(0), None),
            Some(2)
        );

        // Edge cases: out-of-range previous_idx, ad-hoc `--host` (current_idx == None), 1 configured target.
        assert_eq!(
            resolve_host_switch(HostSwitchAction::TogglePrevious, 3, Some(1), Some(99)),
            Some(2)
        );
        assert_eq!(
            resolve_host_switch(HostSwitchAction::TogglePrevious, 2, None, Some(1)),
            Some(1)
        );
        assert_eq!(
            resolve_host_switch(HostSwitchAction::TogglePrevious, 2, None, Some(99)),
            Some(0)
        );
        assert_eq!(
            resolve_host_switch(HostSwitchAction::Index(0), 1, None, None),
            Some(0)
        );
        assert_eq!(
            resolve_host_switch(HostSwitchAction::TogglePrevious, 0, None, None),
            None
        );
    }

    #[test]
    fn key_window_preserves_seq_on_clear_and_self_heals_when_host_ack_is_ahead() {
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let rx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let nonce = [0x42u8; 16];

        let mut kw = KeyWindow::new();
        let ev_down = KeyEvent {
            flags: KEY_FLAG_DOWN,
            scancode: 0x1E,
            vk: 0x41,
        };
        let ev_up = KeyEvent {
            flags: 0,
            scancode: 0x1E,
            vk: 0x41,
        };

        // Initial typing advances sequence to 2; normal InputAck(2) drains pending.
        kw.push(ev_down, &nonce, &tx);
        kw.push(ev_up, &nonce, &tx);
        let mut drain = [0u8; 256];
        let _ = rx.recv(&mut drain);
        let _ = rx.recv(&mut drain);
        kw.ack_and_resync(2, &nonce, &tx);
        assert_eq!(kw.seq, 2);
        assert!(kw.pending.is_empty());

        // Same-session 4s reconnect calls `clear()`, NOT `reset()`, keeping monotonic `seq == 2`.
        kw.clear();
        assert_eq!(kw.seq, 2);
        kw.push(ev_down, &nonce, &tx);
        let n = rx.recv(&mut drain).unwrap();
        let (end_seq, batch) = decode_key_batch(&drain[..n], &nonce).unwrap();
        assert_eq!(end_seq, 3);
        assert_eq!(batch.len(), 1);
        kw.ack_and_resync(3, &nonce, &tx);
        assert!(kw.pending.is_empty());

        // Simulate desync where viewer seq reset to 0 while host still has `last_key_seq == 500`:
        // viewer pushes (1, ev_down) & (2, ev_up), host rejects both and replies `InputAck(500)`.
        kw.reset();
        kw.push(ev_down, &nonce, &tx);
        kw.push(ev_up, &nonce, &tx);
        let _ = rx.recv(&mut drain);
        let _ = rx.recv(&mut drain);
        assert_eq!(kw.seq, 2);
        assert_eq!(kw.pending.len(), 2);

        // `ack_and_resync(500)` must NOT discard the unapplied events; it must fast-forward `seq`
        // to 501..=502 and immediately re-flush `KeyBatch(end_seq = 502)`!
        kw.ack_and_resync(500, &nonce, &tx);
        assert_eq!(kw.seq, 502);
        assert_eq!(kw.pending.len(), 2);
        assert_eq!(kw.pending[0].0, 501);
        assert_eq!(kw.pending[1].0, 502);
        let n = rx.recv(&mut drain).unwrap();
        let (end_seq, batch) = decode_key_batch(&drain[..n], &nonce).unwrap();
        assert_eq!(end_seq, 502);
        assert_eq!(batch, vec![ev_down, ev_up]);

        // Duplicate stale `InputAck(500)` arriving right after resync must be ignored cleanly.
        kw.ack_and_resync(500, &nonce, &tx);
        assert_eq!(kw.pending.len(), 2);

        // Host now applies 501..=502 and replies `InputAck(502)`, draining `pending`.
        kw.ack_and_resync(502, &nonce, &tx);
        assert!(kw.pending.is_empty());
        assert_eq!(kw.seq, 502);
    }

    #[test]
    fn probe_host_rtt_filters_cold_first_packet_spike() {
        let ctrl = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        ctrl.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let ctrl_port = ctrl.local_addr().unwrap().port();
        let video_port = ctrl_port - 1;

        let responder = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            for idx in 0..3 {
                let Ok((n, peer)) = ctrl.recv_from(&mut buf) else {
                    break;
                };
                if idx == 0 {
                    // Simulate cold WireGuard / DERP handshake spike on first packet.
                    std::thread::sleep(Duration::from_millis(160));
                }
                if n >= 13 && buf[0..4] == CTRL_MAGIC && buf[4] == CtrlOp::ProbeReq as u8 {
                    let mut reply = buf[..n].to_vec();
                    reply[4] = CtrlOp::ProbeAck as u8;
                    let _ = ctrl.send_to(&reply, peer);
                }
            }
        });

        let rtt = probe_host_rtt(Ipv4Addr::LOCALHOST, video_port, Duration::from_millis(500))
            .expect("probe should succeed");
        let _ = responder.join();
        assert!(
            rtt < 120,
            "expected steady-state follow-up RTT (<120ms vs 160ms first-packet spike), got {rtt}ms"
        );
    }

    #[test]
    fn host_disconnect_replaced_stops_viewer_without_ping_pong_reconnect() {
        let ctrl = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        ctrl.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let ctrl_port = ctrl.local_addr().unwrap().port();
        let video_port = ctrl_port - 1;
        let nonce = [0x42u8; 16];

        let host_mock = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut hello_count = 0u32;
            let deadline = Instant::now() + Duration::from_millis(900);
            while Instant::now() < deadline {
                let _ = ctrl.set_read_timeout(Some(Duration::from_millis(80)));
                let Ok((n, peer)) = ctrl.recv_from(&mut buf) else {
                    continue;
                };
                if let Some((CtrlOp::HelloReq, _)) = parse_ctrl_header(&buf[..n]) {
                    hello_count += 1;
                    if hello_count == 1 {
                        let ack = HelloAck {
                            session_id: 777,
                            codec: VideoCodec::H264,
                            width: 1920,
                            height: 1080,
                            fps: 30,
                            monitor_count: 1,
                            monitor_idx: 0,
                            nonce,
                            encoder_name: "mock".into(),
                        };
                        let _ = ctrl.send_to(&ack.encode(), peer);
                        std::thread::sleep(Duration::from_millis(40));
                        // Host notifies displaced viewer that another device took over.
                        let disc = encode_simple_ctrl(CtrlOp::Disconnect, &nonce, &[1]);
                        let _ = ctrl.send_to(&disc, peer);
                    }
                }
            }
            hello_count
        });

        let opts = CoreViewerOptions {
            host_name: "mock".into(),
            host_ip: Ipv4Addr::LOCALHOST,
            lan_ip: None,
            video_port,
            codec: CodecChoice::H264,
            preferred_auto_codec: VideoCodec::H264,
            fps: 30,
            bitrate_mbps: 5,
            fec_percent: 0,
            req_width: 0,
            req_height: 0,
            privacy_curtain: false,
            lock_on_disconnect: false,
            audio_enabled: false,
            auth_psk: String::new(),
            headless_bench_secs: None,
            targets: Vec::new(),
            current_target_idx: None,
            previous_target_idx: None,
            window_state: None,
            push_clipboard_on_connect: false,
            bridged_clipboard_text: None,
        };
        let sess = ViewerCoreSession::start(opts).unwrap();
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while sess.state.running.load(Ordering::Acquire) && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !sess.state.running.load(Ordering::Acquire),
            "viewer must stop auto-reconnecting once host signals replacement"
        );
        let status = sess.state.telemetry.status_line.lock().unwrap().clone();
        assert!(
            status.contains("다른 기기") || status.contains("another device"),
            "expected replacement message, got: {status}"
        );
        let hello_count = host_mock.join().unwrap();
        assert_eq!(hello_count, 1, "displaced viewer must never re-send HelloReq");
        let _ = sess.shutdown_for_switch();
    }
}
