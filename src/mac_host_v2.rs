//! Computer Mirror v2.0 Native Apple Silicon Host (macOS 13.0+).
//!
//! 100% Native Zero-Copy Pipeline (ZERO `ffmpeg` dependency!):
//!   ScreenCaptureKit (`SCStream`, NV12 IOSurface)
//!   -> VideoToolbox (`VTCompressionSession` HW HEVC / H.264, 0 B-frames, RealTime)
//!   -> Annex-B NAL stream (with VPS/SPS/PPS headers)
//!   -> Dual-Socket UDP (`48760` video / `48761` ctrl) + GF(256) Reed-Solomon FEC
//!   -> 0ms In-Place Dynamic Bitrate + 0ms Instant PLI/IDR
//!   -> Native CoreGraphics `CGEvent` Mouse/Keyboard + `NSCursor` + `NSPasteboard` Clipboard.

use crate::audio::{AudioPacketizer, StereoResampler, AUDIO_SAMPLE_RATE};
use crate::auth::ReplayGuard;
use crate::config::{AppConfig, AudioCodecChoice, CodecChoice};
use crate::fec_transport::{packetize_frame, BitrateController};
use crate::file_transfer::{spawn_file_server, FileServerControl};
use crate::protocol::*;
use crate::rescue::{
    run_rescue_server_blocking, spawn_rescue_server, RescueBackend, RescueConfigOverrides,
    RescueOsKind, RescueServerHandle, WorkerHealthSnapshot,
};
use socket2::SockRef;
use std::ffi::{c_char, c_void, CStr, CString};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CmMacDisplayInfo {
    display_id: u32,
    pixel_width: u32,
    pixel_height: u32,
    logical_left: i32,
    logical_top: i32,
    logical_width: i32,
    logical_height: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CmMacPipelineInfo {
    codec: u8,
    monitor_idx: u8,
    monitor_count: u8,
    is_hardware: u8,
    src_width: u32,
    src_height: u32,
    enc_width: u32,
    enc_height: u32,
    logical_left: i32,
    logical_top: i32,
    logical_width: i32,
    logical_height: i32,
    encoder_name: [c_char; 64],
}

impl Default for CmMacPipelineInfo {
    fn default() -> Self {
        Self {
            codec: 0,
            monitor_idx: 0,
            monitor_count: 1,
            is_hardware: 0,
            src_width: 0,
            src_height: 0,
            enc_width: 0,
            enc_height: 0,
            logical_left: 0,
            logical_top: 0,
            logical_width: 0,
            logical_height: 0,
            encoder_name: [0; 64],
        }
    }
}

impl CmMacPipelineInfo {
    fn encoder_name_str(&self) -> String {
        unsafe {
            CStr::from_ptr(self.encoder_name.as_ptr())
                .to_string_lossy()
                .into_owned()
        }
    }
}

type CmMacFrameCallback = extern "C" fn(
    user_ctx: *mut c_void,
    data: *const u8,
    len: usize,
    is_keyframe: u8,
    encode_us: u16,
    width: u16,
    height: u16,
);

type CmMacAudioCallback = extern "C" fn(
    user_ctx: *mut c_void,
    stereo_f32: *const f32,
    stereo_frames: usize,
    sample_rate: u32,
);

extern "C" {
    fn cm_mac_run_app_loop();
    fn cm_mac_stop_app_loop();
    fn cm_mac_should_shutdown() -> u8;
    fn cm_mac_get_lock_on_disconnect() -> u8;
    fn cm_mac_set_lock_on_disconnect(enabled: u8);
    fn cm_mac_get_audio_enabled() -> u8;
    fn cm_mac_set_audio_enabled(enabled: u8);
    fn cm_mac_set_status_text(utf8: *const c_char);
    fn cm_mac_lock_screen();
    fn cm_mac_screen_allowed() -> u8;
    fn cm_mac_request_screen() -> u8;
    fn cm_mac_accessibility_allowed() -> u8;
    fn cm_mac_gpu_name(buf: *mut c_char, buf_len: usize);
    fn cm_mac_list_displays(out_list: *mut CmMacDisplayInfo, max_count: u32) -> u32;
    fn cm_mac_probe_hw_encoder(codec: u8) -> u8;

    fn cm_mac_pipeline_start(
        monitor_idx: u8,
        req_codec: u8,
        req_width: u32,
        req_height: u32,
        fps: u32,
        bitrate_bps: u32,
        pattern_mode: u8,
        audio_enabled: u8,
        frame_cb: CmMacFrameCallback,
        audio_cb: Option<CmMacAudioCallback>,
        user_ctx: *mut c_void,
        out_info: *mut CmMacPipelineInfo,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut c_void;
    fn cm_mac_pipeline_set_bitrate(pipe: *mut c_void, bitrate_bps: u32);
    fn cm_mac_pipeline_force_idr(pipe: *mut c_void);
    fn cm_mac_pipeline_keepalive(pipe: *mut c_void, idle_ms: u32);
    fn cm_mac_pipeline_set_audio_enabled(pipe: *mut c_void, enabled: u8);
    fn cm_mac_pipeline_stop(pipe: *mut c_void);

    fn cm_mac_input_new(
        simulate: u8,
        left: i32,
        top: i32,
        width: i32,
        height: i32,
    ) -> *mut c_void;
    fn cm_mac_input_set_rect(
        inp: *mut c_void,
        left: i32,
        top: i32,
        width: i32,
        height: i32,
    );
    fn cm_mac_input_blocked(inp: *mut c_void) -> u8;
    fn cm_mac_input_apply_mouse(
        inp: *mut c_void,
        x_norm: u16,
        y_norm: u16,
        dx: i16,
        dy: i16,
        buttons: u8,
        wheel_v: i16,
        wheel_h: i16,
        flags: u8,
    ) -> u8;
    fn cm_mac_input_apply_key(inp: *mut c_void, flags: u8, scancode: u16, vk: u16) -> u8;
    fn cm_mac_input_release_all(inp: *mut c_void);
    fn cm_mac_input_destroy(inp: *mut c_void);

    fn cm_mac_cursor_shape() -> u8;
    fn cm_mac_clipboard_change_count() -> i64;
    fn cm_mac_clipboard_read(
        out_format: *mut u8,
        out_ptr: *mut *mut u8,
        out_len: *mut usize,
    ) -> u8;
    fn cm_mac_clipboard_write(format: u8, data: *const u8, len: usize) -> u8;
    fn cm_mac_free(ptr: *mut c_void);
}

fn codec_choice_to_id(c: CodecChoice) -> u8 {
    match c {
        // Viewers requesting AV1 often lack an HEVC decoder (e.g. Windows 11 with AV1VideoExtension
        // but no Win32-exposed HEVC MFT). macOS VideoToolbox has no AV1 HW encoder, so fall back
        // to universal H.264 rather than HEVC!
        CodecChoice::H264 | CodecChoice::Av1 => VideoCodec::H264 as u8,
        CodecChoice::Auto | CodecChoice::Hevc => VideoCodec::Hevc as u8,
    }
}

struct MacInput {
    raw: *mut c_void,
}

impl MacInput {
    fn new(simulate: bool, left: i32, top: i32, width: i32, height: i32) -> Self {
        let raw = unsafe { cm_mac_input_new(simulate as u8, left, top, width, height) };
        Self { raw }
    }

    fn set_rect(&mut self, left: i32, top: i32, width: i32, height: i32) {
        unsafe { cm_mac_input_set_rect(self.raw, left, top, width, height) };
    }

    fn blocked(&self) -> bool {
        unsafe { cm_mac_input_blocked(self.raw) != 0 }
    }

    fn apply_mouse(&mut self, mp: &MousePacket) {
        unsafe {
            let _ = cm_mac_input_apply_mouse(
                self.raw,
                mp.x_norm,
                mp.y_norm,
                mp.dx,
                mp.dy,
                mp.buttons,
                mp.wheel_v,
                mp.wheel_h,
                mp.flags,
            );
        }
    }

    fn apply_key(&mut self, ev: KeyEvent) {
        unsafe {
            let _ = cm_mac_input_apply_key(self.raw, ev.flags, ev.scancode, ev.vk);
        }
    }

    fn release_all(&mut self) {
        unsafe { cm_mac_input_release_all(self.raw) };
    }
}

impl Drop for MacInput {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { cm_mac_input_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

struct MacCursorTracker {
    last_shape: u8,
    seq: u32,
    last_sample: Instant,
    last_sent: Instant,
}

impl MacCursorTracker {
    fn new() -> Self {
        let past = Instant::now() - Duration::from_secs(2);
        Self {
            last_shape: 255,
            seq: 0,
            last_sample: past,
            last_sent: past,
        }
    }

    fn poll(&mut self) -> Option<(u32, u8)> {
        if self.last_sample.elapsed() < Duration::from_millis(16) {
            return None;
        }
        self.last_sample = Instant::now();
        let shape = unsafe { cm_mac_cursor_shape() };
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

struct MacClipboard {
    last_change_count: i64,
    last_written_hash: u64,
    last_poll: Instant,
}

impl MacClipboard {
    fn new() -> Self {
        Self {
            last_change_count: unsafe { cm_mac_clipboard_change_count() },
            last_written_hash: 0,
            last_poll: Instant::now(),
        }
    }

    fn poll(&mut self) -> Option<(ClipboardFormat, Vec<u8>, u64)> {
        if self.last_poll.elapsed() < Duration::from_millis(60) {
            return None;
        }
        self.last_poll = Instant::now();
        let cc = unsafe { cm_mac_clipboard_change_count() };
        if cc == self.last_change_count {
            return None;
        }
        self.last_change_count = cc;

        let mut fmt_raw = 0u8;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: usize = 0;
        let ok = unsafe { cm_mac_clipboard_read(&mut fmt_raw, &mut ptr, &mut len) };
        if ok == 0 || ptr.is_null() || len == 0 {
            return None;
        }
        let data = unsafe { std::slice::from_raw_parts(ptr, len).to_vec() };
        unsafe { cm_mac_free(ptr.cast()) };
        let format = ClipboardFormat::from_u8(fmt_raw)?;
        let hash64 = fnv1a_64(&data);
        if hash64 == self.last_written_hash {
            return None;
        }
        Some((format, data, hash64))
    }

    fn write(&mut self, format: ClipboardFormat, data: &[u8]) {
        if data.is_empty() || data.len() > CLIPBOARD_MAX_BYTES {
            return;
        }
        self.last_written_hash = fnv1a_64(data);
        let ok = unsafe { cm_mac_clipboard_write(format as u8, data.as_ptr(), data.len()) };
        if ok != 0 {
            self.last_change_count = unsafe { cm_mac_clipboard_change_count() };
        }
    }
}

struct MacAudioState {
    resampler: StereoResampler,
    packetizer: AudioPacketizer,
    pcm_i16: Vec<i16>,
    pkts: Vec<Vec<u8>>,
}

struct FrameSenderCtx {
    video_sock: UdpSocket,
    video_peer: Arc<Mutex<SocketAddr>>,
    session_id: u64,
    codec: AtomicU8,
    fec_pct: u8,
    stream_epoch: Instant,
    frame_id: AtomicU32,
    audio: Mutex<MacAudioState>,
}

extern "C" fn on_audio_samples_udp(
    user_ctx: *mut c_void,
    stereo_f32: *const f32,
    stereo_frames: usize,
    sample_rate: u32,
) {
    if user_ctx.is_null() || stereo_f32.is_null() || stereo_frames == 0 {
        return;
    }
    let ctx = unsafe { &*(user_ctx as *const FrameSenderCtx) };
    let samples = unsafe { std::slice::from_raw_parts(stereo_f32, stereo_frames * 2) };
    if let Ok(mut st) = ctx.audio.lock() {
        st.resampler.set_rates(sample_rate, AUDIO_SAMPLE_RATE);
        let MacAudioState {
            ref mut resampler,
            ref mut packetizer,
            ref mut pcm_i16,
            ref mut pkts,
        } = *st;
        pcm_i16.clear();
        resampler.push_f32_to_i16(samples, pcm_i16);
        pkts.clear();
        packetizer.push_stereo_i16(pcm_i16, pkts);
        let vpeer = *ctx.video_peer.lock().unwrap();
        for pkt in pkts.iter() {
            let _ = ctx.video_sock.send_to(pkt, vpeer);
        }
    }
}

extern "C" fn on_encoded_frame_udp(
    user_ctx: *mut c_void,
    data: *const u8,
    len: usize,
    is_keyframe: u8,
    encode_us: u16,
    width: u16,
    height: u16,
) {
    if user_ctx.is_null() || data.is_null() || len == 0 {
        return;
    }
    let ctx = unsafe { &*(user_ctx as *const FrameSenderCtx) };
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let fid = ctx.frame_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let cap_us = ctx.stream_epoch.elapsed().as_micros() as u64;

    let pkts = packetize_frame(
        ctx.session_id,
        fid,
        cap_us,
        encode_us,
        VideoCodec::from_u8(ctx.codec.load(Ordering::Acquire)).unwrap_or(VideoCodec::H264),
        is_keyframe != 0,
        width,
        height,
        ctx.fec_pct,
        bytes,
    );
    let vpeer = *ctx.video_peer.lock().unwrap();
    for pkt in &pkts {
        let _ = ctx.video_sock.send_to(pkt, vpeer);
    }
}

struct ActivePipeline {
    raw: *mut c_void,
    _ctx: Box<FrameSenderCtx>,
    info: CmMacPipelineInfo,
    codec: VideoCodec,
}

impl ActivePipeline {
    #[allow(clippy::too_many_arguments)]
    fn start(
        monitor_idx: u8,
        choice: CodecChoice,
        req_width: u32,
        req_height: u32,
        fps: u32,
        bitrate_bps: u32,
        pattern: bool,
        loopback: bool,
        audio_enabled: bool,
        audio_codec: AudioCodec,
        initial_audio_seq: u32,
        video_sock: UdpSocket,
        video_peer: Arc<Mutex<SocketAddr>>,
        session_id: u64,
        fec_pct: u8,
    ) -> io::Result<Self> {
        // Pre-allocate sender context; codec is filled after VideoToolbox selects actual codec.
        let mut packetizer = AudioPacketizer::new(session_id, audio_codec, fec_pct > 0);
        if initial_audio_seq != 0 {
            packetizer.set_seq(initial_audio_seq);
        }
        let mut ctx = Box::new(FrameSenderCtx {
            video_sock,
            video_peer,
            session_id,
            codec: AtomicU8::new(VideoCodec::Hevc as u8),
            fec_pct,
            stream_epoch: Instant::now(),
            frame_id: AtomicU32::new(0),
            audio: Mutex::new(MacAudioState {
                resampler: StereoResampler::new(AUDIO_SAMPLE_RATE, AUDIO_SAMPLE_RATE),
                packetizer,
                pcm_i16: Vec::with_capacity(4096),
                pkts: Vec::with_capacity(8),
            }),
        });
        let req_codec = codec_choice_to_id(choice);
        // Set tentative codec before start; after start we immediately sync the actual VideoToolbox codec.
        let negotiated = if req_codec == VideoCodec::Hevc as u8
            && unsafe { cm_mac_probe_hw_encoder(VideoCodec::Hevc as u8) } != 0
        {
            VideoCodec::Hevc
        } else {
            VideoCodec::H264
        };
        ctx.codec.store(negotiated as u8, Ordering::Release);

        let ctx_ptr: *mut c_void = (&mut *ctx as *mut FrameSenderCtx).cast();
        let mut info = CmMacPipelineInfo::default();
        let mut err_buf = [0 as c_char; 256];

        let audio_cb = if pattern || loopback {
            None
        } else {
            Some(on_audio_samples_udp as CmMacAudioCallback)
        };

        let raw = unsafe {
            cm_mac_pipeline_start(
                monitor_idx,
                negotiated as u8,
                req_width,
                req_height,
                fps,
                bitrate_bps,
                pattern as u8,
                audio_enabled as u8,
                on_encoded_frame_udp,
                audio_cb,
                ctx_ptr,
                &mut info,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if raw.is_null() {
            let msg = unsafe {
                CStr::from_ptr(err_buf.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            };
            return Err(io::Error::other(if msg.is_empty() {
                "Failed to start macOS ScreenCaptureKit + VideoToolbox pipeline".into()
            } else {
                msg
            }));
        }
        let codec = VideoCodec::from_u8(info.codec).unwrap_or(negotiated);
        ctx.codec.store(codec as u8, Ordering::Release);
        Ok(Self {
            raw,
            _ctx: ctx,
            info,
            codec,
        })
    }

    fn set_bitrate(&self, bitrate_bps: u32) {
        unsafe { cm_mac_pipeline_set_bitrate(self.raw, bitrate_bps) };
    }

    fn force_idr(&self) {
        unsafe { cm_mac_pipeline_force_idr(self.raw) };
    }

    fn keepalive(&self, idle_ms: u32) {
        unsafe { cm_mac_pipeline_keepalive(self.raw, idle_ms) };
    }

    fn set_audio_enabled(&self, enabled: bool) {
        unsafe { cm_mac_pipeline_set_audio_enabled(self.raw, enabled as u8) };
        if !enabled {
            if let Ok(mut st) = self._ctx.audio.lock() {
                st.packetizer.reset_stream_pause();
            }
        }
    }

    fn audio_next_seq(&self) -> u32 {
        self._ctx
            .audio
            .lock()
            .map(|st| st.packetizer.next_seq())
            .unwrap_or(0)
    }
}

impl Drop for ActivePipeline {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // Synchronously drains SCStream + VTCompressionSession BEFORE `_ctx` is dropped!
            unsafe { cm_mac_pipeline_stop(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

fn run_probe_hw() {
    let mut gpu_buf = [0 as c_char; 128];
    unsafe { cm_mac_gpu_name(gpu_buf.as_mut_ptr(), gpu_buf.len()) };
    let gpu = unsafe { CStr::from_ptr(gpu_buf.as_ptr()).to_string_lossy() };
    println!("GPU Adapter: {gpu}");

    let mut displays = [CmMacDisplayInfo::default(); 16];
    let count = unsafe { cm_mac_list_displays(displays.as_mut_ptr(), 16) } as usize;
    println!("Monitors ({count}):");
    for (idx, d) in displays.iter().take(count).enumerate() {
        println!(
            "  [{idx}] {}x{} px (logical {}x{} at ({}, {})) id={}",
            d.pixel_width,
            d.pixel_height,
            d.logical_width,
            d.logical_height,
            d.logical_left,
            d.logical_top,
            d.display_id
        );
    }

    println!("Hardware Video Encoders (VideoToolbox):");
    if unsafe { cm_mac_probe_hw_encoder(VideoCodec::Hevc as u8) } != 0 {
        println!("  Hevc: Apple VideoToolbox HEVC (HW)");
    }
    if unsafe { cm_mac_probe_hw_encoder(VideoCodec::H264 as u8) } != 0 {
        println!("  H264: Apple VideoToolbox H.264 (HW)");
    }

    println!(
        "macOS Permissions: ScreenRecording={}, Accessibility={}",
        unsafe { cm_mac_screen_allowed() != 0 },
        unsafe { cm_mac_accessibility_allowed() != 0 }
    );
}

struct BenchStats {
    frames: AtomicU64,
    keyframes: AtomicU64,
    bytes: AtomicU64,
    enc_us_samples: Mutex<Vec<u16>>,
    has_annexb_headers: AtomicU64,
}

extern "C" fn on_encoded_frame_bench(
    user_ctx: *mut c_void,
    data: *const u8,
    len: usize,
    is_keyframe: u8,
    encode_us: u16,
    _width: u16,
    _height: u16,
) {
    if user_ctx.is_null() || data.is_null() || len == 0 {
        return;
    }
    let st = unsafe { &*(user_ctx as *const BenchStats) };
    let slice = unsafe { std::slice::from_raw_parts(data, len) };
    st.frames.fetch_add(1, Ordering::Relaxed);
    st.bytes.fetch_add(len as u64, Ordering::Relaxed);
    if is_keyframe != 0 {
        st.keyframes.fetch_add(1, Ordering::Relaxed);
        if slice.len() >= 4 && slice[0..4] == [0, 0, 0, 1] {
            st.has_annexb_headers.fetch_add(1, Ordering::Relaxed);
        }
    }
    if let Ok(mut v) = st.enc_us_samples.lock() {
        v.push(encode_us);
    }
}

fn run_bench_encode(args: &[String]) -> io::Result<()> {
    let codec_str = arg_value(args, "--codec").unwrap_or_else(|| "hevc".into());
    let choice = CodecChoice::parse(&codec_str);
    let secs = arg_value(args, "--seconds")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(5)
        .clamp(1, 30);
    let fps = arg_value(args, "--fps")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(60)
        .clamp(30, 120);
    let mbps = arg_value(args, "--bitrate")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(20)
        .clamp(2, 100);
    let live = args.iter().any(|a| a == "--live");

    let stats = Arc::new(BenchStats {
        frames: AtomicU64::new(0),
        keyframes: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        enc_us_samples: Mutex::new(Vec::with_capacity((secs as usize) * (fps as usize) + 32)),
        has_annexb_headers: AtomicU64::new(0),
    });

    let mut info = CmMacPipelineInfo::default();
    let mut err_buf = [0 as c_char; 256];
    let raw = unsafe {
        cm_mac_pipeline_start(
            0,
            codec_choice_to_id(choice),
            1920,
            1200,
            fps,
            mbps * 1_000_000,
            (!live) as u8,
            0,
            on_encoded_frame_bench,
            None,
            Arc::as_ptr(&stats) as *mut c_void,
            &mut info,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    if raw.is_null() {
        let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()).to_string_lossy() };
        return Err(io::Error::other(format!("bench start failed: {msg}")));
    }

    let t0 = Instant::now();
    // Test 0ms dynamic bitrate + 0ms PLI IDR mid-benchmark!
    std::thread::sleep(Duration::from_secs(secs / 2));
    unsafe {
        cm_mac_pipeline_set_bitrate(raw, (mbps.saturating_sub(4).max(4)) * 1_000_000);
        cm_mac_pipeline_force_idr(raw);
    }
    let rem = Duration::from_secs(secs).saturating_sub(t0.elapsed());
    if !rem.is_zero() {
        std::thread::sleep(rem);
    }
    let elapsed = t0.elapsed().as_secs_f64().max(0.1);
    unsafe { cm_mac_pipeline_stop(raw) };

    let frames = stats.frames.load(Ordering::Relaxed);
    let keyframes = stats.keyframes.load(Ordering::Relaxed);
    let bytes = stats.bytes.load(Ordering::Relaxed);
    let annexb_kf = stats.has_annexb_headers.load(Ordering::Relaxed);
    let mut samples = stats.enc_us_samples.lock().unwrap().clone();
    samples.sort_unstable();
    let avg_ms = if !samples.is_empty() {
        samples.iter().map(|&x| f64::from(x)).sum::<f64>() / (samples.len() as f64) / 1000.0
    } else {
        0.0
    };
    let p50_ms = samples
        .get(samples.len() / 2)
        .copied()
        .map(|x| f64::from(x) / 1000.0)
        .unwrap_or(0.0);
    let p95_ms = samples
        .get((samples.len() * 95) / 100)
        .copied()
        .map(|x| f64::from(x) / 1000.0)
        .unwrap_or(0.0);
    let actual_fps = (frames as f64) / elapsed;
    let kbps = ((bytes as f64) * 8.0) / (elapsed * 1000.0);

    println!(
        "BENCH_ENCODE mode={} frames={} fps={:.1} avg_enc_ms={:.2} p50_enc_ms={:.2} p95_enc_ms={:.2} kbps={:.0} keyframes={} annexb_kf={} res={}x{} encoder=\"{}\"",
        if live { "sck-live" } else { "iosurface-pattern" },
        frames,
        actual_fps,
        avg_ms,
        p50_ms,
        p95_ms,
        kbps,
        keyframes,
        annexb_kf,
        info.enc_width,
        info.enc_height,
        info.encoder_name_str()
    );
    if frames == 0 || annexb_kf == 0 {
        return Err(io::Error::other("Zero valid Annex-B keyframes encoded"));
    }
    Ok(())
}

fn mac_log_path() -> PathBuf {
    let base = std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join("Library").join("Logs");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("ComputerMirrorHost.log")
}

fn mac_log(msg: &str) {
    eprintln!("{msg}");
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(mac_log_path())
    {
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

fn set_mac_status(text: &str) {
    if let Ok(c) = CString::new(text) {
        unsafe { cm_mac_set_status_text(c.as_ptr()) };
    }
}

extern "C" {
    fn geteuid() -> u32;
    fn kill(pid: i32, sig: i32) -> i32;
}

fn mac_is_root() -> bool {
    unsafe { geteuid() == 0 }
}

fn strip_wait_pid_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--wait-pid" {
            i += 2;
            continue;
        }
        if args[i].starts_with("--wait-pid=") {
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn wait_for_pid_exit_if_requested(args: &[String]) {
    let Some(pid) = arg_value(args, "--wait-pid").and_then(|s| s.parse::<i32>().ok()) else {
        return;
    };
    if pid <= 1 || pid == std::process::id() as i32 {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if unsafe { kill(pid, 0) } != 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    std::thread::sleep(Duration::from_millis(120));
}

fn is_mac_worker_cmdline(cmdline: &str) -> bool {
    let trimmed = cmdline.trim();
    if trimmed.is_empty()
        || trimmed.contains("--rescue-daemon")
        || trimmed.contains("--probe-hw")
    {
        return false;
    }
    // Extract the executable path before the first CLI flag (` --...` or ` -...`),
    // preserving spaces inside macOS `.app` bundle paths like
    // `/Users/alice/Applications/Computer Mirror.app/Contents/MacOS/ComputerMirrorHost`.
    let exe_part = trimmed
        .find(" -")
        .map(|idx| trimmed[..idx].trim())
        .unwrap_or(trimmed);
    let base = Path::new(exe_part)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    base == "ComputerMirrorHost" || base == "mirror-host"
}

/// Finds running macOS `ComputerMirrorHost` / `mirror-host` streaming worker PIDs,
/// strictly excluding our own PID and any `--rescue-daemon` process.
fn find_mac_worker_pids() -> Vec<i32> {
    let self_pid = std::process::id() as i32;
    let Ok(out) = Command::new("/bin/ps")
        .args(["-ax", "-o", "pid=,args="])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pids = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some((pid_str, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.trim().parse::<i32>() else {
            continue;
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        if is_mac_worker_cmdline(rest) {
            pids.push(pid);
        }
    }
    pids
}

fn mac_console_user() -> Option<String> {
    let out = Command::new("/usr/bin/stat")
        .args(["-f", "%Su", "/dev/console"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let user = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if user.is_empty() || user == "root" || user == "loginwindow" {
        None
    } else {
        Some(user)
    }
}

fn mac_user_uid(user: &str) -> Option<String> {
    let out = Command::new("/usr/bin/id")
        .args(["-u", user])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let uid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !uid.is_empty() && uid.chars().all(|c| c.is_ascii_digit()) {
        Some(uid)
    } else {
        None
    }
}

fn resolve_mac_host_bundle(exe: &Path, user: Option<&str>) -> Option<PathBuf> {
    if let Some(bundle) = find_mac_app_bundle(exe) {
        return Some(bundle);
    }
    if let Some(u) = user {
        let user_app = PathBuf::from(format!("/Users/{u}/Applications/Computer Mirror.app"));
        if user_app.is_dir() {
            return Some(user_app);
        }
    }
    let sys_app = PathBuf::from("/Applications/Computer Mirror.app");
    if sys_app.is_dir() {
        return Some(sys_app);
    }
    None
}

fn mac_cmd_ok(prog: &str, args: &[&str]) -> bool {
    Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn find_mac_app_bundle(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    if app_dir.extension()?.to_str()?.eq_ignore_ascii_case("app") {
        Some(app_dir.to_path_buf())
    } else {
        None
    }
}

struct MacRescueBackend {
    is_supervisor: bool,
}

impl RescueBackend for MacRescueBackend {
    fn os_kind(&self) -> RescueOsKind {
        RescueOsKind::MacOs
    }

    fn health_snapshot(&self) -> WorkerHealthSnapshot {
        let alive = if self.is_supervisor {
            !find_mac_worker_pids().is_empty()
        } else {
            true
        };
        WorkerHealthSnapshot {
            worker_alive: alive,
            worker_healthy: alive,
            privileged: mac_is_root(),
            is_supervisor: self.is_supervisor,
        }
    }

    fn can_reboot(&self) -> bool {
        true
    }

    fn restart_host(&self, cfg: &AppConfig) -> Result<String, String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        if self.is_supervisor {
            for pid in find_mac_worker_pids() {
                unsafe {
                    let _ = kill(pid, 15);
                }
            }
            std::thread::sleep(Duration::from_millis(800));
            for pid in find_mac_worker_pids() {
                unsafe {
                    let _ = kill(pid, 9);
                }
            }
            let target_user = if !cfg.rescue_host_user.trim().is_empty() {
                Some(cfg.rescue_host_user.trim().to_owned())
            } else {
                mac_console_user()
            };
            if let Some(bundle) = resolve_mac_host_bundle(&exe, target_user.as_deref()) {
                let mut cmd = if mac_is_root() {
                    if let Some(ref user) = target_user {
                        if let Some(uid) = mac_user_uid(user) {
                            let mut c = Command::new("/bin/launchctl");
                            c.args(["asuser", &uid, "/usr/bin/sudo", "-u", user, "/usr/bin/open"]);
                            c.arg(&bundle);
                            c
                        } else {
                            let mut c = Command::new("/usr/bin/sudo");
                            c.args(["-u", user, "/usr/bin/open"]);
                            c.arg(&bundle);
                            c
                        }
                    } else {
                        let mut c = Command::new("/usr/bin/open");
                        c.arg(&bundle);
                        c
                    }
                } else {
                    let mut c = Command::new("/usr/bin/open");
                    c.arg(&bundle);
                    c
                };
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("Failed to relaunch {}: {e}", bundle.display()))?;
                return Ok(format!("Relaunched {}", bundle.display()));
            }
            return Err("Stopped worker; Computer Mirror.app not found to relaunch".into());
        }

        let orig_args: Vec<String> = std::env::args().skip(1).collect();
        let mut new_args = strip_wait_pid_args(&orig_args);
        new_args.push("--wait-pid".into());
        new_args.push(std::process::id().to_string());
        if let Some(bundle) = find_mac_app_bundle(&exe) {
            Command::new("/usr/bin/open")
                .arg("-n")
                .arg(&bundle)
                .arg("--args")
                .args(&new_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed to relaunch app bundle: {e}"))?;
        } else {
            Command::new(&exe)
                .args(&new_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed to respawn host: {e}"))?;
        }
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(120));
            unsafe { cm_mac_stop_app_loop() };
            std::thread::sleep(Duration::from_millis(120));
            std::process::exit(0);
        });
        Ok("Relaunched macOS Computer Mirror Host with --wait-pid handoff".into())
    }

    fn reboot_os(&self, force: bool, _cfg: &AppConfig) -> Result<String, String> {
        if mac_is_root() {
            if force && mac_cmd_ok("/sbin/reboot", &[]) {
                return Ok("Dispatched forced macOS reboot (/sbin/reboot)".into());
            }
            if mac_cmd_ok("/sbin/shutdown", &["-r", "now"]) {
                return Ok("Dispatched macOS reboot (/sbin/shutdown -r now)".into());
            }
            return Err("root macOS reboot command failed".into());
        }
        if force && mac_cmd_ok("/usr/bin/sudo", &["-n", "/sbin/reboot"]) {
            return Ok("Dispatched forced macOS reboot via sudo".into());
        }
        if mac_cmd_ok("/usr/bin/sudo", &["-n", "/sbin/shutdown", "-r", "now"]) {
            return Ok("Dispatched macOS reboot via sudo".into());
        }
        if mac_cmd_ok(
            "/usr/bin/osascript",
            &["-e", "tell application \"System Events\" to restart"],
        ) {
            return Ok("Dispatched macOS restart via System Events".into());
        }
        Err("macOS reboot requires root LaunchDaemon, NOPASSWD sudoers rule, or Automation permission".into())
    }

    fn log(&self, msg: &str) {
        mac_log(msg);
    }
}

fn run_mac_rescue_daemon(args: &[String]) -> io::Result<()> {
    let cfg_path = arg_value(args, "--config").map(PathBuf::from);
    let cfg = AppConfig::load(cfg_path.as_deref());
    let overrides = RescueConfigOverrides {
        config_path: cfg_path,
        bind_ip: arg_value(args, "--bind").and_then(|s| s.parse::<Ipv4Addr>().ok()),
        rescue_port: arg_value(args, "--rescue-port").and_then(|s| s.parse::<u16>().ok()),
        auth_psk: arg_value(args, "--psk"),
        rescue_psk: arg_value(args, "--rescue-psk"),
        allow_remote_rescue: None,
        allow_remote_reboot: if args.iter().any(|a| a == "--allow-reboot") {
            Some(true)
        } else {
            None
        },
        loopback_only: args.iter().any(|a| a == "--loopback-test"),
    };
    let backend = Arc::new(MacRescueBackend {
        is_supervisor: true,
    });
    let stop = Arc::new(AtomicBool::new(false));
    run_rescue_server_blocking(cfg, overrides, backend, stop)
}

fn spawn_mac_rescue_fallback(
    cfg: &AppConfig,
    cfg_path: Option<&Path>,
    cli_bind_ip: Option<Ipv4Addr>,
    cli_psk: Option<String>,
    loopback: bool,
) -> Option<RescueServerHandle> {
    let overrides = RescueConfigOverrides {
        config_path: cfg_path.map(PathBuf::from),
        bind_ip: cli_bind_ip,
        auth_psk: cli_psk,
        loopback_only: loopback,
        ..Default::default()
    };
    let backend = Arc::new(MacRescueBackend {
        is_supervisor: false,
    });
    match spawn_rescue_server(cfg.clone(), overrides, backend, None) {
        Ok(h) => Some(h),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            mac_log(&format!(
                "[rescue] UDP {} already served by standalone macOS rescue daemon; yielding.",
                cfg.rescue_port
            ));
            None
        }
        Err(e) => {
            mac_log(&format!(
                "[rescue] Warning: failed to bind fallback Rescue UDP {}: {e}",
                cfg.rescue_port
            ));
            None
        }
    }
}

pub fn run() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--rescue-daemon") {
        return run_mac_rescue_daemon(&args);
    }
    if args.iter().any(|a| a == "--probe-hw") {
        run_probe_hw();
        return Ok(());
    }
    if args.iter().any(|a| a == "--bench-encode") {
        return run_bench_encode(&args);
    }
    wait_for_pid_exit_if_requested(&args);

    let cfg_path = arg_value(&args, "--config").map(PathBuf::from);
    let mut cfg = AppConfig::load(cfg_path.as_deref());
    let loopback = args.iter().any(|a| a == "--loopback-test");
    let pattern = args.iter().any(|a| a == "--pattern");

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
    let cli_psk = arg_value(&args, "--psk");
    if let Some(ref psk) = cli_psk {
        cfg.auth_psk = psk.clone();
    }

    let screen_ok = unsafe { cm_mac_screen_allowed() != 0 };
    let access_ok = unsafe { cm_mac_accessibility_allowed() != 0 };
    if !pattern && !loopback && !screen_ok {
        if unsafe { cm_mac_request_screen() == 0 } {
            mac_log("[mac-host] Warning: Screen Recording permission not yet granted. Allow Computer Mirror in System Settings -> Privacy & Security -> Screen Recording.");
        }
    }

    let bind_ip = if loopback {
        Ipv4Addr::LOCALHOST
    } else {
        cfg.bind_ip
    };
    let video_port = cfg.video_port;
    let ctrl_port = cfg.control_port;

    let video_sock = UdpSocket::bind((bind_ip, video_port))?;
    let _ = SockRef::from(&video_sock).set_send_buffer_size(4 * 1024 * 1024);
    let _ = SockRef::from(&video_sock).set_recv_buffer_size(512 * 1024);
    let _ = video_sock.set_read_timeout(Some(Duration::from_millis(2)));

    let ctrl_sock = UdpSocket::bind((bind_ip, ctrl_port))?;
    let _ = SockRef::from(&ctrl_sock).set_send_buffer_size(1024 * 1024);
    let _ = SockRef::from(&ctrl_sock).set_recv_buffer_size(1024 * 1024);
    ctrl_sock.set_read_timeout(Some(Duration::from_millis(8)))?;

    unsafe {
        cm_mac_set_lock_on_disconnect(cfg.lock_on_disconnect as u8);
        cm_mac_set_audio_enabled(cfg.audio_enabled as u8);
    };
    set_mac_status(&format!(
        "{} ({bind_ip})",
        crate::i18n::tr("Idle", "대기 중")
    ));

    let mut gpu_buf = [0 as c_char; 128];
    unsafe { cm_mac_gpu_name(gpu_buf.as_mut_ptr(), gpu_buf.len()) };
    let gpu = unsafe { CStr::from_ptr(gpu_buf.as_ptr()).to_string_lossy() };
    mac_log(&format!(
        "Computer Mirror v{} macOS Native Host listening on {bind_ip} (video UDP {video_port}, ctrl UDP {ctrl_port}, file TCP {}, rescue UDP {}, GPU={gpu}, loopback={loopback}, psk={}, screen_ok={screen_ok}, access_ok={access_ok}, lock_on_disc={}, audio={} [{}])",
        env!("CARGO_PKG_VERSION"),
        cfg.file_port,
        cfg.rescue_port,
        if cfg.auth_psk.is_empty() { "off" } else { "hmac-sha256" },
        cfg.lock_on_disconnect,
        cfg.audio_enabled,
        cfg.audio_codec.as_str()
    ));

    let _mac_rescue = spawn_mac_rescue_fallback(&cfg, cfg_path.as_deref(), cli_bind, cli_psk, loopback);

    let file_stop = Arc::new(AtomicBool::new(false));
    let file_server = match spawn_file_server(
        bind_ip,
        cfg.file_port,
        cfg.peer_policy(),
        loopback,
        file_stop,
        mac_log,
    ) {
        Ok(fs) => Some(fs),
        Err(e) => {
            mac_log(&format!(
                "[file-server] Warning: failed to bind TCP {bind_ip}:{}: {e}",
                cfg.file_port
            ));
            None
        }
    };

    if loopback {
        let res = run_udp_host_loop(
            cfg,
            bind_ip,
            video_sock,
            ctrl_sock,
            loopback,
            pattern,
            force_no_audio,
            file_server.as_ref(),
        );
        if let Some(ref fs) = file_server {
            fs.stop();
        }
        return res;
    }

    // Run UDP host on a background worker thread so the main thread runs NSApplication's
    // native event loop — prevents macOS LaunchServices -1712 AppleEvent timeout when
    // opening or reopening Computer Mirror.app from Finder/Spotlight/open!
    let worker_err: Arc<Mutex<Option<io::Error>>> = Arc::new(Mutex::new(None));
    let err_slot = worker_err.clone();
    let fs_worker = file_server.clone();
    let handle = std::thread::spawn(move || {
        if let Err(e) = run_udp_host_loop(
            cfg,
            bind_ip,
            video_sock,
            ctrl_sock,
            loopback,
            pattern,
            force_no_audio,
            fs_worker.as_ref(),
        ) {
            mac_log(&format!("[mac-host] Worker loop error: {e}"));
            *err_slot.lock().unwrap() = Some(e);
        }
        if let Some(ref fs) = fs_worker {
            fs.stop();
        }
        unsafe { cm_mac_stop_app_loop() };
    });

    unsafe { cm_mac_run_app_loop() };
    if let Some(ref fs) = file_server {
        fs.stop();
    }
    let _ = handle.join();
    if let Some(e) = worker_err.lock().unwrap().take() {
        return Err(e);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_udp_host_loop(
    cfg: AppConfig,
    bind_ip: Ipv4Addr,
    video_sock: UdpSocket,
    ctrl_sock: UdpSocket,
    loopback: bool,
    pattern: bool,
    force_no_audio: bool,
    file_server: Option<&FileServerControl>,
) -> io::Result<()> {
    let mut replay_guard = ReplayGuard::new();
    let mut last_auth_reject = Instant::now() - Duration::from_secs(10);
    let mut buf = [0u8; 2048];
    loop {
        if unsafe { cm_mac_should_shutdown() != 0 } {
            mac_log("[mac-host] Shutting down cleanly from menu bar.");
            break;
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
                    match verify_hello_request(&buf[..n], &cfg.auth_psk, Some(&mut replay_guard)) {
                        Ok(r) => r,
                        Err(reason) => {
                            if last_auth_reject.elapsed() >= Duration::from_millis(500) {
                                last_auth_reject = Instant::now();
                                mac_log(&format!("[auth] Rejected HelloReq from {peer}: {reason}"));
                                let rej = encode_auth_rejected(reason);
                                let _ = ctrl_sock.send_to(&rej, peer);
                            }
                            continue;
                        }
                    }
                };
                if let Err(e) = run_session(
                    &cfg,
                    bind_ip,
                    &video_sock,
                    &ctrl_sock,
                    peer,
                    req,
                    loopback,
                    pattern,
                    force_no_audio,
                    &mut replay_guard,
                    file_server,
                ) {
                    mac_log(&format!("[mac-host] Session ended with error: {e}"));
                    set_mac_status(&format!(
        "{} ({bind_ip})",
        crate::i18n::tr("Idle", "대기 중")
    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    cfg: &AppConfig,
    bind_ip: Ipv4Addr,
    video_sock: &UdpSocket,
    ctrl_sock: &UdpSocket,
    peer_ctrl: SocketAddr,
    initial_req: HelloRequest,
    loopback: bool,
    pattern: bool,
    force_no_audio: bool,
    replay_guard: &mut ReplayGuard,
    file_server: Option<&FileServerControl>,
) -> io::Result<()> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| io::Error::other("CSPRNG failed"))?;
    let session_id = u64::from_be_bytes(nonce[0..8].try_into().unwrap());
    let video_peer = Arc::new(Mutex::new(SocketAddr::new(
        peer_ctrl.ip(),
        initial_req.client_video_port,
    )));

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

    let use_pattern = pattern || (loopback && unsafe { cm_mac_screen_allowed() == 0 });
    let mut session_audio_enabled =
        !loopback && !use_pattern && !force_no_audio && unsafe { cm_mac_get_audio_enabled() != 0 };
    let audio_wire_codec = cfg.audio_codec.to_wire();

    let mut pipeline = match ActivePipeline::start(
        cfg.monitor_index,
        choice,
        u32::from(initial_req.req_width),
        u32::from(initial_req.req_height),
        u32::from(fps),
        u32::from(init_mbps) * 1_000_000,
        use_pattern,
        loopback,
        session_audio_enabled,
        audio_wire_codec,
        0,
        video_sock.try_clone()?,
        video_peer.clone(),
        session_id,
        fec_pct,
    ) {
        Ok(p) => p,
        Err(e) if loopback && !use_pattern => {
            eprintln!("[mac-capture] SCK unavailable in loopback ({e}); using IOSurface test pattern");
            ActivePipeline::start(
                0,
                choice,
                u32::from(initial_req.req_width),
                u32::from(initial_req.req_height),
                u32::from(fps),
                u32::from(init_mbps) * 1_000_000,
                true,
                loopback,
                false,
                audio_wire_codec,
                0,
                video_sock.try_clone()?,
                video_peer.clone(),
                session_id,
                fec_pct,
            )?
        }
        Err(e) => return Err(e),
    };

    let enc_name = pipeline.info.encoder_name_str();
    let init_vpeer = *video_peer.lock().unwrap();
    mac_log(&format!(
        "Session {session_id:016x} opened for {peer_ctrl} (video -> {init_vpeer}): {} {}x{} -> {}x{}@{}fps {}Mbps [{}]",
        pipeline.codec.name(),
        pipeline.info.src_width,
        pipeline.info.src_height,
        pipeline.info.enc_width,
        pipeline.info.enc_height,
        fps,
        init_mbps,
        enc_name
    ));
    set_mac_status(&format!(
        "{} ({})",
        crate::i18n::tr("Connected", "원격 연결 중"),
        peer_ctrl.ip()
    ));

    let ack = HelloAck {
        nonce,
        session_id,
        codec: pipeline.codec,
        width: pipeline.info.enc_width as u16,
        height: pipeline.info.enc_height as u16,
        fps,
        monitor_count: pipeline.info.monitor_count,
        monitor_idx: pipeline.info.monitor_idx,
        encoder_name: enc_name,
    };
    struct FileAuthGuard<'a>(Option<&'a FileServerControl>, u64);
    impl Drop for FileAuthGuard<'_> {
        fn drop(&mut self) {
            if let Some(fs) = self.0 {
                fs.clear_session(self.1);
            }
        }
    }
    if let (Some(fs), SocketAddr::V4(v4)) = (file_server, peer_ctrl) {
        fs.set_session(session_id, nonce, *v4.ip());
    }
    let file_auth_guard = FileAuthGuard(file_server, session_id);

    let ack_bytes = ack.encode();
    let _ = ctrl_sock.send_to(&ack_bytes, peer_ctrl);

    let mut input = MacInput::new(
        loopback,
        pipeline.info.logical_left,
        pipeline.info.logical_top,
        pipeline.info.logical_width,
        pipeline.info.logical_height,
    );
    let mut cursor = MacCursorTracker::new();
    let mut clipboard = MacClipboard::new();
    let mut br_ctrl = BitrateController::new(init_mbps, cfg.max_bitrate_mbps);
    let mut current_bps = u32::from(init_mbps) * 1_000_000;
    let mut last_seen = Instant::now();
    let mut last_keepalive_check = Instant::now();
    let mut last_mouse_seq = 0u32;
    let mut last_key_seq = 0u32;
    let mut clip_tx_id = 1000u32;
    let mut incoming_clip: Option<(ClipboardMeta, Vec<Option<Vec<u8>>>, usize)> = None;
    let mut buf = [0u8; 2048];
    let start_epoch = Instant::now();
    let mut last_auth_reject = Instant::now() - Duration::from_secs(10);
    let mut replaced_by_new = false;
    let mut viewer_authenticated = false;

    loop {
        if unsafe { cm_mac_should_shutdown() != 0 } {
            mac_log("[mac-host] Shutdown requested from menu bar; closing session");
            break;
        }
        if last_seen.elapsed() > Duration::from_secs(6) {
            mac_log("[mac-host] Session timed out (6s without control activity)");
            break;
        }

        // Keep static macOS desktops alive every 200ms without wasting GPU when idle,
        // and drain any authenticated CMVB video-channel NAT-bind packets.
        if last_keepalive_check.elapsed() >= Duration::from_millis(50) {
            let mut bbuf = [0u8; 64];
            for _ in 0..8 {
                let Ok((bn, sender)) = video_sock.recv_from(&mut bbuf) else {
                    break;
                };
                if let SocketAddr::V4(v4) = sender {
                    if (loopback || cfg.is_peer_allowed(*v4.ip()))
                        && verify_video_bind(&bbuf[..bn], session_id, &nonce)
                    {
                        let mut vp = video_peer.lock().unwrap();
                        if *vp != sender {
                            mac_log(&format!(
                                "[mac-nat] Updated video peer {} -> {sender} via CMVB",
                                *vp
                            ));
                            *vp = sender;
                            pipeline.force_idr();
                        }
                    }
                }
            }
            pipeline.keepalive(200);
            // Sync live macOS menu bar audio toggle into active SCStream pipeline.
            if !loopback && !pattern && !force_no_audio {
                let want_audio = unsafe { cm_mac_get_audio_enabled() != 0 };
                if want_audio != session_audio_enabled {
                    session_audio_enabled = want_audio;
                    pipeline.set_audio_enabled(session_audio_enabled);
                }
            }
            last_keepalive_check = Instant::now();
        }

        // Push macOS cursor shape updates immediately.
        if let Some((seq, shape)) = cursor.poll() {
            let mut extra = [0u8; 5];
            extra[0..4].copy_from_slice(&seq.to_be_bytes());
            extra[4] = shape;
            let pkt = encode_simple_ctrl(CtrlOp::CursorShape, &nonce, &extra);
            let _ = ctrl_sock.send_to(&pkt, peer_ctrl);
        }

        // Push macOS clipboard changes (O(1) changeCount check; text + image).
        if !loopback {
            if let Some((format, data, hash64)) = clipboard.poll() {
                clip_tx_id = clip_tx_id.wrapping_add(1);
                let meta = ClipboardMeta {
                    transfer_id: clip_tx_id,
                    format,
                    total_len: data.len() as u32,
                    hash64,
                };
                let mp = meta.encode(&nonce);
                let _ = ctrl_sock.send_to(&mp, peer_ctrl);
                for (idx, chunk) in data.chunks(CLIPBOARD_CHUNK_SIZE).enumerate() {
                    let mut extra = Vec::with_capacity(8 + chunk.len());
                    extra.extend_from_slice(&clip_tx_id.to_be_bytes());
                    extra.extend_from_slice(&(idx as u32).to_be_bytes());
                    extra.extend_from_slice(chunk);
                    let pkt = encode_simple_ctrl(CtrlOp::ClipboardChunk, &nonce, &extra);
                    let _ = ctrl_sock.send_to(&pkt, peer_ctrl);
                }
            }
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
                                Some(replay_guard),
                            ) {
                                Ok(_) => true,
                                Err(reason) => {
                                    if last_auth_reject.elapsed() >= Duration::from_millis(500) {
                                        last_auth_reject = Instant::now();
                                        mac_log(&format!(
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
                            mac_log(&format!("New viewer {sender} replacing previous session"));
                            let displaced_pkt =
                                encode_simple_ctrl(CtrlOp::Disconnect, &nonce, &[1]);
                            for _ in 0..3 {
                                let _ = ctrl_sock.send_to(&displaced_pkt, peer_ctrl);
                            }
                            replaced_by_new = true;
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
                    || verify_hello_request(&buf[..n], &cfg.auth_psk, Some(replay_guard)).is_ok();
                if valid {
                    last_seen = Instant::now();
                    let _ = ctrl_sock.send_to(&ack_bytes, peer_ctrl);
                    pipeline.force_idr();
                }
            }
            CtrlOp::Ping => {
                if body.len() >= 24 && body[0..16] == nonce {
                    viewer_authenticated = true;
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
                    viewer_authenticated = true;
                    last_seen = Instant::now();
                    let diff = mp.seq.wrapping_sub(last_mouse_seq);
                    if diff > 0 && diff < i32::MAX as u32 {
                        last_mouse_seq = mp.seq;
                        input.apply_mouse(&mp);
                    }
                }
            }
            CtrlOp::KeyBatch => {
                if let Some((end_seq, events)) = decode_key_batch(&buf[..n], &nonce) {
                    viewer_authenticated = true;
                    last_seen = Instant::now();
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
                    extra[4] = input.blocked() as u8;
                    let ack_pkt = encode_simple_ctrl(CtrlOp::InputAck, &nonce, &extra);
                    let _ = ctrl_sock.send_to(&ack_pkt, peer_ctrl);
                }
            }
            CtrlOp::ReleaseAll => {
                if body.len() >= 16 && body[0..16] == nonce {
                    input.release_all();
                }
            }
            CtrlOp::PliIdr => {
                if body.len() >= 16 && body[0..16] == nonce {
                    last_seen = Instant::now();
                    pipeline.force_idr();
                }
            }
            CtrlOp::BitrateFeedback => {
                if let Some(fb) = BitrateFeedback::decode(&buf[..n], &nonce) {
                    last_seen = Instant::now();
                    if let Some(new_bps) =
                        br_ctrl.update(fb.loss_permille, fb.fec_recovered, fb.srtt_us)
                    {
                        if new_bps != current_bps {
                            pipeline.set_bitrate(new_bps);
                            current_bps = new_bps;
                            eprintln!(
                                "Dynamic bitrate adjusted in-place to {:.1} Mbps (0ms freeze)",
                                new_bps as f64 / 1_000_000.0
                            );
                        }
                    }
                }
            }
            CtrlOp::SwitchMonitor => {
                if body.len() >= 17 && body[0..16] == nonce {
                    let want_mon = body[16];
                    if want_mon != pipeline.info.monitor_idx && !pattern {
                        if let Ok(sock_clone) = video_sock.try_clone() {
                            // Pause old pipeline audio and carry monotonic sequence number across SwitchMonitor!
                            let was_audio = session_audio_enabled;
                            pipeline.set_audio_enabled(false);
                            let carry_seq = pipeline.audio_next_seq();
                            if let Ok(new_pipe) = ActivePipeline::start(
                                want_mon,
                                choice,
                                u32::from(initial_req.req_width),
                                u32::from(initial_req.req_height),
                                u32::from(fps),
                                current_bps,
                                false,
                                loopback,
                                was_audio,
                                audio_wire_codec,
                                carry_seq,
                                sock_clone,
                                video_peer.clone(),
                                session_id,
                                fec_pct,
                            ) {
                                input.set_rect(
                                    new_pipe.info.logical_left,
                                    new_pipe.info.logical_top,
                                    new_pipe.info.logical_width,
                                    new_pipe.info.logical_height,
                                );
                                pipeline = new_pipe;
                                pipeline.force_idr();
                            } else {
                                pipeline.set_audio_enabled(was_audio);
                            }
                        }
                    }
                }
            }
            CtrlOp::ClipboardMeta => {
                if let Some(meta) = ClipboardMeta::decode(body, &nonce) {
                    if (meta.total_len as usize) <= CLIPBOARD_MAX_BYTES && meta.total_len > 0 {
                        let chunks = ((meta.total_len as usize) + CLIPBOARD_CHUNK_SIZE - 1)
                            / CLIPBOARD_CHUNK_SIZE;
                        incoming_clip = Some((meta, vec![None; chunks], 0));
                    }
                }
            }
            CtrlOp::ClipboardChunk => {
                if body.len() > 24 && body[0..16] == nonce {
                    let tid = u32::from_be_bytes(body[16..20].try_into().unwrap());
                    let idx = u32::from_be_bytes(body[20..24].try_into().unwrap()) as usize;
                    if let Some((meta, ref mut slots, ref mut filled)) = incoming_clip {
                        if meta.transfer_id == tid
                            && idx < slots.len()
                            && slots[idx].is_none()
                        {
                            slots[idx] = Some(body[24..].to_vec());
                            *filled += 1;
                            if *filled == slots.len() {
                                let mut full = Vec::with_capacity(meta.total_len as usize);
                                for s in slots.iter() {
                                    if let Some(b) = s {
                                        full.extend_from_slice(b);
                                    }
                                }
                                full.truncate(meta.total_len as usize);
                                if !loopback && fnv1a_64(&full) == meta.hash64 {
                                    clipboard.write(meta.format, &full);
                                }
                                incoming_clip = None;
                            }
                        }
                    }
                }
            }
            CtrlOp::HostPolicy => {
                if body.len() >= 17 && body[0..16] == nonce {
                    viewer_authenticated = true;
                    last_seen = Instant::now();
                    let flags = body[16];
                    let lock_on_disc = (flags & HOST_POLICY_LOCK_ON_DISCONNECT) != 0;
                    let audio = !force_no_audio && ((flags & HOST_POLICY_AUDIO_ENABLED) != 0);
                    session_audio_enabled = !loopback && !pattern && audio;
                    unsafe {
                        cm_mac_set_lock_on_disconnect(lock_on_disc as u8);
                        cm_mac_set_audio_enabled(audio as u8);
                    };
                    pipeline.set_audio_enabled(session_audio_enabled);
                    mac_log(&format!(
                        "[mac-host] HostPolicy updated by viewer: lock_on_disconnect={lock_on_disc}, audio={audio}"
                    ));
                }
            }
            CtrlOp::Disconnect => {
                if body.len() >= 16 && body[0..16] == nonce {
                    viewer_authenticated = true;
                    mac_log("[mac-host] Viewer disconnected gracefully");
                    input.release_all();
                    break;
                }
            }
            _ => {}
        }
    }

    drop(file_auth_guard);
    input.release_all();
    drop(pipeline);
    set_mac_status(&format!(
        "{} ({bind_ip})",
        crate::i18n::tr("Idle", "대기 중")
    ));

    let shutting_down = unsafe { cm_mac_should_shutdown() != 0 };
    let lock_enabled = unsafe { cm_mac_get_lock_on_disconnect() != 0 };
    if !loopback
        && !pattern
        && !peer_ctrl.ip().is_loopback()
        && viewer_authenticated
        && !replaced_by_new
        && !shutting_down
        && lock_enabled
    {
        mac_log("[mac-host] Remote session ended -> locking macOS screen");
        unsafe { cm_mac_lock_screen() };
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn av1_request_falls_back_to_h264_not_hevc() {
        assert_eq!(codec_choice_to_id(CodecChoice::Av1), VideoCodec::H264 as u8);
        assert_eq!(codec_choice_to_id(CodecChoice::H264), VideoCodec::H264 as u8);
        assert_eq!(codec_choice_to_id(CodecChoice::Hevc), VideoCodec::Hevc as u8);
        assert_eq!(codec_choice_to_id(CodecChoice::Auto), VideoCodec::Hevc as u8);
    }

    #[test]
    fn detects_mac_worker_cmdline_with_spaces_in_app_bundle_path() {
        assert!(is_mac_worker_cmdline(
            "/Users/alice/Applications/Computer Mirror.app/Contents/MacOS/ComputerMirrorHost"
        ));
        assert!(is_mac_worker_cmdline(
            "/Applications/Computer Mirror.app/Contents/MacOS/ComputerMirrorHost --fps 60"
        ));
        assert!(is_mac_worker_cmdline("/usr/local/bin/mirror-host --bind 0.0.0.0"));
        assert!(!is_mac_worker_cmdline(
            "/usr/local/bin/ComputerMirrorHost --rescue-daemon --config /etc/computer-mirror/computer-mirror.toml"
        ));
        assert!(!is_mac_worker_cmdline(
            "/Users/alice/Applications/Computer Mirror.app/Contents/MacOS/ComputerMirrorHost --probe-hw"
        ));
        assert!(!is_mac_worker_cmdline(
            "/Users/alice/Applications/Computer Mirror Viewer.app/Contents/MacOS/ComputerMirror"
        ));
    }
}
