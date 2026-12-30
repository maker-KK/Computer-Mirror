//! Native Windows WASAPI Loopback Capture (Windows Host) & Event-Driven Render (Windows Viewer).
//!
//! - Zero external audio libraries or virtual audio drivers!
//! - Host captures Windows desktop audio via `AUDCLNT_STREAMFLAGS_LOOPBACK` using the device's
//!   native mix format, downmixes/resamples to 48 kHz stereo, packetizes into 5 ms `CMA2` UDP
//!   packets with 1-of-4 0-RTT XOR FEC, flushes trailing silence cleanly when loopback goes idle,
//!   and automatically switches when the default Windows audio output device changes.
//! - Viewer renders received `CMA2` audio via shared-mode event-driven `IAudioRenderClient` with
//!   adaptive jitter buffering, 0-RTT XOR FEC recovery, click-free 2 ms mute/unmute ramp,
//!   and seamless recovery on default output device hot-swap.

use crate::audio::{
    f32_to_i16, i16_to_f32, mix_interleaved_f32_to_stereo, AudioJitterBuffer, AudioPacketizer,
    StereoResampler, AUDIO_FRAME_I16_COUNT, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE,
};
use crate::protocol::AudioCodec;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use windows::core::{Interface, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, S_FALSE, S_OK};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
    IAudioSessionControl, IAudioSessionControl2, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::{
    KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::Media::Multimedia::{
    KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, SetThreadPriority, WaitForSingleObject,
    THREAD_PRIORITY_ABOVE_NORMAL,
};

const WAVE_FORMAT_PCM_TAG: u16 = 1;

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr == S_OK || hr == S_FALSE,
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct MixFormatGuard(*mut WAVEFORMATEX);

impl Drop for MixFormatGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 as *const c_void)) };
        }
    }
}

struct PwstrGuard(PWSTR);

impl Drop for PwstrGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.as_ptr() as *const c_void)) };
        }
    }
}

struct WinEventGuard(HANDLE);

impl Drop for WinEventGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Owns a WASAPI render client and its event handle with strict drop order:
/// `render` -> `client` (`IAudioClient::Release`) -> `ev_guard` (`CloseHandle`).
/// Guarantees `CloseHandle` NEVER runs while `IAudioClient` still holds the event!
struct WasapiRenderSession {
    render: IAudioRenderClient,
    client: IAudioClient,
    ev_guard: WinEventGuard,
    enumerator: IMMDeviceEnumerator,
    device_id: Option<String>,
    buffer_frames: u32,
    info: MixFormatInfo,
}

impl Drop for WasapiRenderSession {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleFmt {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

#[derive(Debug, Clone, Copy)]
struct MixFormatInfo {
    sample_rate: u32,
    channels: usize,
    bits_per_sample: u16,
    fmt: SampleFmt,
}

unsafe fn read_device_id(device: &IMMDevice) -> Option<String> {
    let raw = device.GetId().ok()?;
    let guard = PwstrGuard(raw);
    guard.0.to_string().ok()
}

unsafe fn default_render_device_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
    let dev = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .ok()?;
    read_device_id(&dev)
}

unsafe fn default_capture_device_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
    let dev = enumerator
        .GetDefaultAudioEndpoint(eCapture, eConsole)
        .ok()?;
    read_device_id(&dev)
}

unsafe fn parse_wave_format(ptr: *const WAVEFORMATEX) -> Option<MixFormatInfo> {
    if ptr.is_null() {
        return None;
    }
    let wf = ptr.read_unaligned();
    let tag = wf.wFormatTag;
    let channels = wf.nChannels as usize;
    let sample_rate = wf.nSamplesPerSec;
    let bits = wf.wBitsPerSample;
    if channels == 0 || sample_rate == 0 || bits == 0 || (bits % 8) != 0 {
        return None;
    }
    let expected_block_align = channels.checked_mul(usize::from(bits / 8))?;
    if usize::from(wf.nBlockAlign) != expected_block_align {
        return None;
    }

    let fmt = if u32::from(tag) == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        SampleFmt::Float32
    } else if tag == WAVE_FORMAT_PCM_TAG {
        match bits {
            16 => SampleFmt::Pcm16,
            24 => SampleFmt::Pcm24,
            32 => SampleFmt::Pcm32,
            _ => return None,
        }
    } else if u32::from(tag) == WAVE_FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
        let ext = ptr as *const WAVEFORMATEXTENSIBLE;
        let sub = std::ptr::addr_of!((*ext).SubFormat).read_unaligned();
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            SampleFmt::Float32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            match bits {
                16 => SampleFmt::Pcm16,
                24 => SampleFmt::Pcm24,
                32 => SampleFmt::Pcm32,
                _ => return None,
            }
        } else {
            return None;
        }
    } else {
        return None;
    };

    Some(MixFormatInfo {
        sample_rate,
        channels,
        bits_per_sample: bits,
        fmt,
    })
}

/// Alignment-safe conversion from raw interleaved WASAPI capture bytes into normalized `f32` samples.
unsafe fn decode_wasapi_capture_to_f32(
    data_ptr: *const u8,
    num_frames: usize,
    info: MixFormatInfo,
    out_f32: &mut Vec<f32>,
) {
    out_f32.clear();
    let total_samples = num_frames.saturating_mul(info.channels);
    out_f32.reserve(total_samples);
    match info.fmt {
        SampleFmt::Float32 => {
            let bytes = std::slice::from_raw_parts(data_ptr, total_samples * 4);
            for b in bytes.chunks_exact(4) {
                out_f32.push(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            }
        }
        SampleFmt::Pcm16 => {
            let bytes = std::slice::from_raw_parts(data_ptr, total_samples * 2);
            for b in bytes.chunks_exact(2) {
                out_f32.push(i16_to_f32(i16::from_le_bytes([b[0], b[1]])));
            }
        }
        SampleFmt::Pcm24 => {
            let bytes = std::slice::from_raw_parts(data_ptr, total_samples * 3);
            for b in bytes.chunks_exact(3) {
                let raw = (i32::from(b[0]) | (i32::from(b[1]) << 8) | (i32::from(b[2]) << 16)) << 8;
                out_f32.push((raw as f32) / 2_147_483_648.0);
            }
        }
        SampleFmt::Pcm32 => {
            let bytes = std::slice::from_raw_parts(data_ptr, total_samples * 4);
            for b in bytes.chunks_exact(4) {
                let s = i32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                out_f32.push((s as f32) / 2_147_483_648.0);
            }
        }
    }
}

/// Alignment-safe write of interleaved stereo `f32` frames (`num_frames * 2` values) into a WASAPI
/// render buffer, adapting channel count (`1`, `2`, `4`, `6`, `8`) and sample format.
unsafe fn encode_stereo_f32_to_wasapi(
    stereo_f32: &[f32],
    num_frames: usize,
    info: MixFormatInfo,
    dst_ptr: *mut u8,
) {
    let ch = info.channels;
    let sample_at = |frame: usize, c: usize| -> f32 {
        let l = stereo_f32[frame * 2];
        let r = stereo_f32[frame * 2 + 1];
        if ch == 1 {
            ((l + r) * 0.5).clamp(-1.0, 1.0)
        } else if c == 0 {
            l.clamp(-1.0, 1.0)
        } else if c == 1 {
            r.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    };

    match info.fmt {
        SampleFmt::Float32 => {
            let dst = std::slice::from_raw_parts_mut(dst_ptr, num_frames * ch * 4);
            for f in 0..num_frames {
                for c in 0..ch {
                    let b = sample_at(f, c).to_le_bytes();
                    let off = (f * ch + c) * 4;
                    dst[off..off + 4].copy_from_slice(&b);
                }
            }
        }
        SampleFmt::Pcm16 => {
            let dst = std::slice::from_raw_parts_mut(dst_ptr, num_frames * ch * 2);
            for f in 0..num_frames {
                for c in 0..ch {
                    let b = f32_to_i16(sample_at(f, c)).to_le_bytes();
                    let off = (f * ch + c) * 2;
                    dst[off..off + 2].copy_from_slice(&b);
                }
            }
        }
        SampleFmt::Pcm24 => {
            let dst = std::slice::from_raw_parts_mut(dst_ptr, num_frames * ch * 3);
            for f in 0..num_frames {
                for c in 0..ch {
                    let v = (sample_at(f, c) * 8_388_607.0).round() as i32;
                    let off = (f * ch + c) * 3;
                    dst[off] = (v & 0xFF) as u8;
                    dst[off + 1] = ((v >> 8) & 0xFF) as u8;
                    dst[off + 2] = ((v >> 16) & 0xFF) as u8;
                }
            }
        }
        SampleFmt::Pcm32 => {
            let dst = std::slice::from_raw_parts_mut(dst_ptr, num_frames * ch * 4);
            for f in 0..num_frames {
                for c in 0..ch {
                    let b = ((sample_at(f, c) * 2_147_483_647.0).round() as i32).to_le_bytes();
                    let off = (f * ch + c) * 4;
                    dst[off..off + 4].copy_from_slice(&b);
                }
            }
        }
    }
}

/// Probes the default Windows render audio endpoint mix format for `--probe-hw`.
pub fn probe_default_audio_endpoint() -> Option<String> {
    let _com = ComGuard::init_mta();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .ok()?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
        let mix_ptr = client.GetMixFormat().ok()?;
        let _guard = MixFormatGuard(mix_ptr);
        let info = parse_wave_format(mix_ptr)?;
        Some(format!(
            "{} Hz, {} ch, {}-bit ({:?})",
            info.sample_rate, info.channels, info.bits_per_sample, info.fmt
        ))
    }
}

/// Runs WASAPI loopback capture on the host until `alive` becomes `false`, sending 5 ms `CMA2`
/// packets (with 1-of-4 XOR FEC) over `video_sock` to `video_peer`.
/// Automatically recovers on device invalidation AND default Windows audio output switches.
pub fn run_wasapi_loopback_capture(
    alive: Arc<AtomicBool>,
    audio_enabled: Arc<AtomicBool>,
    video_sock: UdpSocket,
    video_peer: SocketAddr,
    session_id: u64,
    codec: AudioCodec,
    enable_fec: bool,
) {
    let _com = ComGuard::init_mta();
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }

    let mut packetizer = AudioPacketizer::new(session_id, codec, enable_fec);
    let mut resampler = StereoResampler::new(AUDIO_SAMPLE_RATE, AUDIO_SAMPLE_RATE);
    let mut raw_f32 = Vec::with_capacity(4096);
    let mut stereo_f32 = Vec::with_capacity(4096);
    let mut pcm_i16 = Vec::with_capacity(4096);
    let mut pkts: Vec<Vec<u8>> = Vec::with_capacity(8);
    let silent_5ms = [0i16; AUDIO_FRAME_I16_COUNT];

    while alive.load(Ordering::Acquire) {
        if !audio_enabled.load(Ordering::Acquire) {
            packetizer.reset_stream_pause();
            std::thread::sleep(Duration::from_millis(25));
            continue;
        }

        let init_res: windows::core::Result<(
            IMMDeviceEnumerator,
            Option<String>,
            IAudioClient,
            IAudioCaptureClient,
            MixFormatInfo,
        )> = unsafe {
            (|| {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let dev_id = read_device_id(&device);
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let mix_ptr = client.GetMixFormat()?;
                let _guard = MixFormatGuard(mix_ptr);
                let Some(info) = parse_wave_format(mix_ptr) else {
                    return Err(windows::core::Error::from_hresult(
                        windows::core::HRESULT(-2147024809i32), // E_INVALIDARG
                    ));
                };
                // 20 ms shared loopback buffer (200,000 * 100ns).
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    200_000,
                    0,
                    mix_ptr,
                    None,
                )?;
                let capture: IAudioCaptureClient = client.GetService()?;
                client.Start()?;
                Ok((enumerator, dev_id, client, capture, info))
            })()
        };

        let (enumerator, active_dev_id, client, capture, info) = match init_res {
            Ok(x) => x,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
        };

        resampler.set_rates(info.sample_rate, AUDIO_SAMPLE_RATE);
        let mut was_enabled = true;
        let mut last_dev_check = Instant::now();
        let mut last_capture_data = Instant::now();
        let mut last_silence_flush = Instant::now();

        while alive.load(Ordering::Acquire) {
            // Detect Windows default speaker/headset switch even when old endpoint stays alive.
            if last_dev_check.elapsed() >= Duration::from_millis(1500) {
                last_dev_check = Instant::now();
                let cur_id = unsafe { default_render_device_id(&enumerator) };
                if cur_id.is_some() && cur_id != active_dev_id {
                    break;
                }
            }

            let enabled_now = audio_enabled.load(Ordering::Acquire);
            if !enabled_now {
                if was_enabled {
                    packetizer.reset_stream_pause();
                    was_enabled = false;
                }
                unsafe {
                    while let Ok(n) = capture.GetNextPacketSize() {
                        if n == 0 {
                            break;
                        }
                        let mut ptr = std::ptr::null_mut();
                        let mut frames = 0u32;
                        let mut flags = 0u32;
                        if capture
                            .GetBuffer(&mut ptr, &mut frames, &mut flags, None, None)
                            .is_ok()
                        {
                            let _ = capture.ReleaseBuffer(frames);
                        } else {
                            break;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
            was_enabled = true;

            let mut pkt_frames = match unsafe { capture.GetNextPacketSize() } {
                Ok(n) => n,
                Err(_) => break,
            };

            // Windows WASAPI loopback emits 0 packets when desktop goes completely silent.
            // Inject trailing 5ms silence frames until the packetizer finishes its FEC block and
            // 60ms silence tail so the viewer fades cleanly without false underruns or stale pops!
            if pkt_frames == 0 {
                if !packetizer.is_paused()
                    && last_capture_data.elapsed() >= Duration::from_millis(15)
                    && last_silence_flush.elapsed() >= Duration::from_millis(5)
                {
                    pkts.clear();
                    packetizer.push_stereo_i16(&silent_5ms, &mut pkts);
                    for p in &pkts {
                        let _ = video_sock.send_to(p, video_peer);
                    }
                    last_silence_flush = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(3));
                continue;
            }

            let mut device_err = false;
            while pkt_frames > 0 && alive.load(Ordering::Acquire) {
                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                let got = unsafe {
                    capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                };
                if got.is_err() {
                    device_err = true;
                    break;
                }

                let n = num_frames as usize;
                let is_silent =
                    data_ptr.is_null() || (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;

                if n > 0 {
                    last_capture_data = Instant::now();
                    if is_silent {
                        stereo_f32.clear();
                        stereo_f32.resize(n * 2, 0.0);
                    } else {
                        unsafe {
                            decode_wasapi_capture_to_f32(data_ptr, n, info, &mut raw_f32);
                        }
                        mix_interleaved_f32_to_stereo(&raw_f32, info.channels, &mut stereo_f32);
                    }
                    pcm_i16.clear();
                    resampler.push_f32_to_i16(&stereo_f32, &mut pcm_i16);
                    pkts.clear();
                    packetizer.push_stereo_i16(&pcm_i16, &mut pkts);
                    for p in &pkts {
                        let _ = video_sock.send_to(p, video_peer);
                    }
                }

                if unsafe { capture.ReleaseBuffer(num_frames) }.is_err() {
                    device_err = true;
                    break;
                }

                pkt_frames = match unsafe { capture.GetNextPacketSize() } {
                    Ok(next) => next,
                    Err(_) => {
                        device_err = true;
                        break;
                    }
                };
            }

            if device_err {
                break;
            }
            std::thread::sleep(Duration::from_millis(3));
        }

        unsafe {
            let _ = client.Stop();
        }
        if alive.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Captures default Windows microphone (`eCapture`) via WASAPI shared mode,
/// resamples to 16 kHz mono PCM16 LE, runs pure-Rust adaptive `MicVad`, and emits
/// throttled `(level_0_to_1, is_speech)` updates plus completed utterances.
///
/// Automatically pauses/resets VAD when `!armed || muted` (zero TTS echo!),
/// and hot-swaps cleanly when the default Windows recording device changes.
pub fn run_wasapi_mic_vad<FL, FU>(
    alive: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    on_level: FL,
    on_utterance: FU,
) where
    FL: Fn(f32, bool) + Send + 'static,
    FU: Fn(Vec<u8>) + Send + 'static,
{
    run_wasapi_mic_vad_with_silence(
        alive,
        armed,
        muted,
        Arc::new(std::sync::atomic::AtomicU32::new(450)),
        on_level,
        on_utterance,
    );
}

pub fn run_wasapi_mic_vad_with_silence<FL, FU>(
    alive: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    silence_ms: Arc<std::sync::atomic::AtomicU32>,
    on_level: FL,
    on_utterance: FU,
) where
    FL: Fn(f32, bool) + Send + 'static,
    FU: Fn(Vec<u8>) + Send + 'static,
{
    run_wasapi_mic_vad_with_diag(
        alive,
        armed,
        muted,
        silence_ms,
        on_level,
        on_utterance,
        |_, _| {},
    );
}

pub fn run_wasapi_mic_vad_with_diag<FL, FU, FD>(
    alive: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    silence_ms: Arc<std::sync::atomic::AtomicU32>,
    on_level: FL,
    on_utterance: FU,
    on_diag: FD,
) where
    FL: Fn(f32, bool) + Send + 'static,
    FU: Fn(Vec<u8>) + Send + 'static,
    FD: Fn(&str, &str) + Send + 'static,
{
    let _com = ComGuard::init_mta();
    let mut vad = crate::desktop_ai::MicVad::new();
    vad.set_silence_cutoff_ms(silence_ms.load(Ordering::Relaxed));
    let mut raw_f32 = Vec::with_capacity(4096);
    let mut mono_16k_acc: Vec<i16> = Vec::with_capacity(1024);
    let mut last_level_emit = Instant::now();
    let mut last_speech_state = false;
    let mut last_err_log: Option<Instant> = None;

    while alive.load(Ordering::Acquire) {
        if !armed.load(Ordering::Acquire) {
            vad.reset();
            mono_16k_acc.clear();
            if last_speech_state {
                last_speech_state = false;
                on_level(0.0, false);
            }
            std::thread::sleep(Duration::from_millis(60));
            continue;
        }

        let init_res: windows::core::Result<(
            IMMDeviceEnumerator,
            Option<String>,
            IAudioClient,
            IAudioCaptureClient,
            MixFormatInfo,
        )> = unsafe {
            (|| {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let device = enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)?;
                let dev_id = read_device_id(&device);
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let mix_ptr = client.GetMixFormat()?;
                let _guard = MixFormatGuard(mix_ptr);
                let Some(info) = parse_wave_format(mix_ptr) else {
                    return Err(windows::core::Error::from_hresult(
                        windows::core::HRESULT(-2147024809i32),
                    ));
                };
                let mut def_period = 100_000i64;
                let _ = client.GetDevicePeriod(Some(&mut def_period), None);
                let buf_dur = (def_period * 2).clamp(200_000, 500_000);
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    0,
                    buf_dur,
                    0,
                    mix_ptr,
                    None,
                )?;
                let capture: IAudioCaptureClient = client.GetService()?;
                client.Start()?;
                Ok((enumerator, dev_id, client, capture, info))
            })()
        };

        let (enumerator, active_dev_id, client, capture, info) = match init_res {
            Ok(x) => {
                last_err_log = None;
                on_diag(
                    "MIC_OPEN",
                    &format!(
                        "id={} rate={}Hz ch={} bits={} fmt={:?}",
                        x.1.as_deref().unwrap_or("?"),
                        x.4.sample_rate,
                        x.4.channels,
                        x.4.bits_per_sample,
                        x.4.fmt,
                    ),
                );
                x
            }
            Err(e) => {
                if last_err_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
                    last_err_log = Some(Instant::now());
                    on_diag("MIC_ERR", &format!("WASAPI capture init failed: {e}"));
                }
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
        };

        let ch = info.channels.max(1);
        let src_rate = info.sample_rate.max(8_000) as f64;
        let ratio = src_rate / 16_000.0;
        let mut src_pos: f64 = 0.0;
        let mut mono_buf: Vec<f32> = Vec::with_capacity(4096);
        let mut last_dev_check = Instant::now();
        let mut silent_since: Option<Instant> = Some(Instant::now());
        let mut silent_reported = false;

        while alive.load(Ordering::Acquire) && armed.load(Ordering::Acquire) {
            if last_dev_check.elapsed() >= Duration::from_millis(1500) {
                last_dev_check = Instant::now();
                let cur_id = unsafe { default_capture_device_id(&enumerator) };
                if cur_id.is_some() && cur_id != active_dev_id {
                    break;
                }
            }

            let is_muted = muted.load(Ordering::Acquire);
            let mut pkt_frames = match unsafe { capture.GetNextPacketSize() } {
                Ok(n) => n,
                Err(_) => break,
            };
            if pkt_frames == 0 {
                if is_muted {
                    vad.reset();
                    mono_16k_acc.clear();
                    silent_since = Some(Instant::now());
                    if last_speech_state {
                        last_speech_state = false;
                        on_level(0.0, false);
                    }
                } else if !silent_reported
                    && silent_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(4))
                {
                    silent_reported = true;
                    on_diag(
                        "MIC_SILENT",
                        &format!(
                            "no audio packets/signal for 4s on device id={}",
                            active_dev_id.as_deref().unwrap_or("?")
                        ),
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }

            let mut device_err = false;
            while pkt_frames > 0 && alive.load(Ordering::Acquire) && armed.load(Ordering::Acquire) {
                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                if unsafe { capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None) }.is_err() {
                    device_err = true;
                    break;
                }
                let n = num_frames as usize;
                let silent = data_ptr.is_null() || (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                if !is_muted && n > 0 {
                    mono_buf.clear();
                    let mut peak_abs = 0.0f32;
                    if silent {
                        mono_buf.resize(n, 0.0);
                    } else {
                        unsafe {
                            decode_wasapi_capture_to_f32(data_ptr, n, info, &mut raw_f32);
                        }
                        let inv_ch = 1.0 / (ch as f32);
                        for f in 0..n {
                            let base = f * ch;
                            let mut sum = 0.0f32;
                            for c in 0..ch {
                                sum += raw_f32.get(base + c).copied().unwrap_or(0.0);
                            }
                            let m = (sum * inv_ch).clamp(-1.0, 1.0);
                            let a = m.abs();
                            if a > peak_abs {
                                peak_abs = a;
                            }
                            mono_buf.push(m);
                        }
                    }

                    if peak_abs > 1e-5 {
                        silent_since = None;
                        if silent_reported {
                            silent_reported = false;
                            on_diag("MIC_SIGNAL_OK", "non-zero microphone signal restored");
                        }
                    } else {
                        let start = *silent_since.get_or_insert_with(Instant::now);
                        if !silent_reported && start.elapsed() >= Duration::from_secs(4) {
                            silent_reported = true;
                            on_diag(
                                "MIC_SILENT",
                                &format!(
                                    "all-zero digital silence for 4s (muted or virtual input?) id={}",
                                    active_dev_id.as_deref().unwrap_or("?")
                                ),
                            );
                        }
                    }

                    // Linear resample from device sample rate (usually 48kHz/44.1kHz) -> 16 kHz mono i16
                    while src_pos < mono_buf.len() as f64 {
                        let i0 = src_pos.floor() as usize;
                        let frac = (src_pos - i0 as f64) as f32;
                        let s0 = mono_buf[i0];
                        let s1 = mono_buf.get(i0 + 1).copied().unwrap_or(s0);
                        let s = s0 + (s1 - s0) * frac;
                        mono_16k_acc.push(f32_to_i16(s));
                        src_pos += ratio;
                    }
                    src_pos -= mono_buf.len() as f64;
                    if src_pos < 0.0 {
                        src_pos = 0.0;
                    }

                    while mono_16k_acc.len() >= 320 {
                        let frame: Vec<i16> = mono_16k_acc.drain(..320).collect();
                        vad.set_silence_cutoff_ms(silence_ms.load(Ordering::Relaxed));
                        let (level, is_speech, completed) = vad.feed_pcm16_frame(&frame);
                        if is_speech != last_speech_state
                            || last_level_emit.elapsed() >= Duration::from_millis(100)
                        {
                            last_speech_state = is_speech;
                            last_level_emit = Instant::now();
                            on_level(level, is_speech);
                        }
                        if let Some(utt_pcm16) = completed {
                            on_utterance(utt_pcm16);
                        }
                    }
                } else if is_muted {
                    vad.reset();
                    mono_16k_acc.clear();
                    silent_since = Some(Instant::now());
                    if last_speech_state {
                        last_speech_state = false;
                        on_level(0.0, false);
                    }
                }

                if unsafe { capture.ReleaseBuffer(num_frames) }.is_err() {
                    device_err = true;
                    break;
                }
                pkt_frames = match unsafe { capture.GetNextPacketSize() } {
                    Ok(next) => next,
                    Err(_) => {
                        device_err = true;
                        break;
                    }
                };
            }

            if device_err {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        unsafe {
            let _ = client.Stop();
        }
        if alive.load(Ordering::Acquire) && armed.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Shared audio telemetry updated by the viewer WASAPI playback thread.
pub struct ViewerAudioTelemetry {
    pub active: AtomicBool,
    pub codec: AtomicU8,
    pub buf_ms: AtomicU32,
    pub fec_recovered: AtomicU64,
    pub packets_lost: AtomicU64,
}

impl Default for ViewerAudioTelemetry {
    fn default() -> Self {
        Self {
            active: AtomicBool::new(false),
            codec: AtomicU8::new(0),
            buf_ms: AtomicU32::new(0),
            fec_recovered: AtomicU64::new(0),
            packets_lost: AtomicU64::new(0),
        }
    }
}

fn open_wasapi_render_session() -> windows::core::Result<WasapiRenderSession> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let device_id = read_device_id(&device);

        // Bind `ev_guard` BEFORE `client` so even if an error returns early after `SetEventHandle`,
        // Rust's reverse local drop order drops `client` BEFORE `ev_guard` closes the event handle!
        let ev = CreateEventW(None, false, false, None)?;
        let ev_guard = WinEventGuard(ev);

        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let mix_ptr = client.GetMixFormat()?;
        let _guard = MixFormatGuard(mix_ptr);
        let Some(info) = parse_wave_format(mix_ptr) else {
            return Err(windows::core::Error::from_hresult(
                windows::core::HRESULT(-2147024809i32),
            ));
        };
        let mut def_period = 100_000i64;
        let _ = client.GetDevicePeriod(Some(&mut def_period), None);
        let buf_dur = (def_period * 3).clamp(250_000, 600_000);

        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            buf_dur,
            0,
            mix_ptr,
            None,
        )?;
        // Opt out of Windows automatic communications ducking so opening the Dive mic
        // or joining a call never auto-ducks remote desktop playback volume.
        if let Ok(ctl) = client.GetService::<IAudioSessionControl>() {
            if let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() {
                let _ = ctl2.SetDuckingPreference(true);
            }
        }
        client.SetEventHandle(ev_guard.0)?;
        let buffer_frames = client.GetBufferSize()?;
        let render: IAudioRenderClient = client.GetService()?;

        let ptr = render.GetBuffer(buffer_frames)?;
        if !ptr.is_null() {
            render.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
        }
        client.Start()?;
        Ok(WasapiRenderSession {
            render,
            client,
            ev_guard,
            enumerator,
            device_id,
            buffer_frames,
            info,
        })
    }
}

/// Runs native event-driven WASAPI shared-mode playback on the viewer until `running` becomes `false`.
/// Automatically recovers on default output device switches (speakers <-> headphones <-> Bluetooth).
#[allow(clippy::too_many_arguments)]
pub fn run_wasapi_player(
    running: Arc<AtomicBool>,
    audio_enabled: Arc<AtomicBool>,
    session_id_atomic: Arc<AtomicU64>,
    net_jitter_us: Arc<AtomicU32>,
    telemetry: Arc<ViewerAudioTelemetry>,
    audio_rx: mpsc::Receiver<Vec<u8>>,
) {
    let _com = ComGuard::init_mta();
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }

    let mut jitter = AudioJitterBuffer::new(0);
    let mut active_sid = 0u64;
    let mut resampler = StereoResampler::new(AUDIO_SAMPLE_RATE, AUDIO_SAMPLE_RATE);
    let mut out_f32_fifo: VecDeque<f32> = VecDeque::with_capacity(4800);
    let mut pull_i16 = vec![0i16; AUDIO_FRAME_I16_COUNT * 4];
    let mut tmp_f32 = Vec::with_capacity(AUDIO_FRAME_I16_COUNT * 4);
    let mut render_stereo = Vec::with_capacity(4800);
    let mut gain = if audio_enabled.load(Ordering::Relaxed) {
        1.0f32
    } else {
        0.0f32
    };
    let mut last_rx_packet: Option<Instant> = None;

    while running.load(Ordering::Acquire) {
        let session = match open_wasapi_render_session() {
            Ok(s) => s,
            Err(_) => {
                while audio_rx.try_recv().is_ok() {}
                telemetry.active.store(false, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
        };

        resampler.set_rates(AUDIO_SAMPLE_RATE, session.info.sample_rate);
        out_f32_fifo.clear();
        let mut last_dev_check = Instant::now();

        while running.load(Ordering::Acquire) {
            unsafe {
                WaitForSingleObject(session.ev_guard.0, 15);
            }

            // Detect default Windows audio output switch every 1.5s.
            if last_dev_check.elapsed() >= Duration::from_millis(1500) {
                last_dev_check = Instant::now();
                let cur_id = unsafe { default_render_device_id(&session.enumerator) };
                if cur_id.is_some() && cur_id != session.device_id {
                    break;
                }
            }

            let sid = session_id_atomic.load(Ordering::Acquire);
            if sid != active_sid {
                active_sid = sid;
                jitter.reset(sid);
                out_f32_fifo.clear();
            }

            let enabled = audio_enabled.load(Ordering::Acquire);
            while let Ok(pkt) = audio_rx.try_recv() {
                if enabled && active_sid != 0 && jitter.push_packet(&pkt) {
                    last_rx_packet = Some(Instant::now());
                }
            }

            jitter.update_network_jitter_us(net_jitter_us.load(Ordering::Relaxed));

            let padding = match unsafe { session.client.GetCurrentPadding() } {
                Ok(p) => p,
                Err(_) => break,
            };
            let avail = session.buffer_frames.saturating_sub(padding) as usize;
            if avail == 0 {
                continue;
            }

            if session.info.sample_rate == AUDIO_SAMPLE_RATE {
                let need_samples = avail * 2;
                if pull_i16.len() < need_samples {
                    pull_i16.resize(need_samples, 0);
                }
                jitter.pull_frames(&mut pull_i16[..need_samples]);
                render_stereo.clear();
                render_stereo.reserve(need_samples);
                for &s in &pull_i16[..need_samples] {
                    render_stereo.push(i16_to_f32(s));
                }
            } else {
                while out_f32_fifo.len() < avail * 2 {
                    let chunk_len = AUDIO_FRAME_SAMPLES * 2;
                    if pull_i16.len() < chunk_len {
                        pull_i16.resize(chunk_len, 0);
                    }
                    jitter.pull_frames(&mut pull_i16[..chunk_len]);
                    tmp_f32.clear();
                    resampler.push_i16_to_f32(&pull_i16[..chunk_len], &mut tmp_f32);
                    out_f32_fifo.extend(tmp_f32.iter().copied());
                }
                render_stereo.clear();
                render_stereo.reserve(avail * 2);
                for _ in 0..(avail * 2) {
                    render_stereo.push(out_f32_fifo.pop_front().unwrap_or(0.0));
                }
            }

            // Smooth 2 ms gain ramp BEFORE resetting buffers so mute/unmute NEVER clicks!
            let target_gain = if enabled { 1.0f32 } else { 0.0f32 };
            let step = 1.0f32 / ((session.info.sample_rate as f32 * 0.002).max(16.0));
            if (gain - target_gain).abs() > 0.0001 || target_gain == 0.0 {
                for f in 0..avail {
                    if gain < target_gain {
                        gain = (gain + step).min(target_gain);
                    } else if gain > target_gain {
                        gain = (gain - step).max(target_gain);
                    }
                    render_stereo[f * 2] *= gain;
                    render_stereo[f * 2 + 1] *= gain;
                }
            }
            if !enabled && gain <= 0.0001 {
                jitter.reset(active_sid);
                out_f32_fifo.clear();
            }

            let write_ok = unsafe {
                match session.render.GetBuffer(avail as u32) {
                    Ok(ptr) if !ptr.is_null() => {
                        encode_stereo_f32_to_wasapi(&render_stereo, avail, session.info, ptr);
                        session.render.ReleaseBuffer(avail as u32, 0).is_ok()
                    }
                    _ => false,
                }
            };
            if !write_ok {
                break;
            }

            let is_live = enabled
                && last_rx_packet.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
            telemetry.active.store(is_live, Ordering::Relaxed);
            telemetry
                .codec
                .store(jitter.stats.last_codec, Ordering::Relaxed);
            telemetry
                .buf_ms
                .store(jitter.buffered_ms(), Ordering::Relaxed);
            telemetry
                .fec_recovered
                .store(jitter.stats.fec_recovered, Ordering::Relaxed);
            telemetry
                .packets_lost
                .store(jitter.stats.packets_lost, Ordering::Relaxed);
        }

        drop(session);
        if running.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    telemetry.active.store(false, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasapi_sample_format_roundtrips_cleanly() {
        let src_stereo = [0.0f32, 0.5, -0.5, 0.25, -0.25, 0.99, -0.99, 0.0];
        let frames = src_stereo.len() / 2;

        for (fmt, bps, bytes_per_sample) in [
            (SampleFmt::Float32, 32u16, 4usize),
            (SampleFmt::Pcm16, 16, 2),
            (SampleFmt::Pcm24, 24, 3),
            (SampleFmt::Pcm32, 32, 4),
        ] {
            let info = MixFormatInfo {
                sample_rate: 48_000,
                channels: 2,
                bits_per_sample: bps,
                fmt,
            };
            // Deliberately test from an unaligned +1 byte offset to verify alignment-safety!
            let mut raw = vec![0u8; frames * info.channels * bytes_per_sample + 1];
            let mut decoded = Vec::new();
            unsafe {
                encode_stereo_f32_to_wasapi(&src_stereo, frames, info, raw.as_mut_ptr().add(1));
                decode_wasapi_capture_to_f32(raw.as_ptr().add(1), frames, info, &mut decoded);
            }
            assert_eq!(decoded.len(), src_stereo.len());
            for (a, b) in src_stereo.iter().zip(decoded.iter()) {
                assert!(
                    (a - b).abs() < 0.002,
                    "format {fmt:?} mismatch: {a} vs {b}"
                );
            }
        }
    }

    #[test]
    fn wasapi_probe_default_endpoint_runs_without_panicking() {
        let ep = probe_default_audio_endpoint();
        if let Some(desc) = ep {
            assert!(desc.contains("Hz"));
            assert!(desc.contains("ch"));
        }
    }
}
