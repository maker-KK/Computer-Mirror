//! Zero-copy Hardware Video Encoder via Windows Media Foundation MFT + D3D11.
//!
//! - Uses `MFT_ENUM_FLAG_HARDWARE` + `IMFDXGIDeviceManager` so NV12 GPU textures go
//!   directly into NVIDIA NVENC, AMD VCN, or Intel QSV hardware encoders
//!   with ZERO CPU copies.
//! - Supports 0ms dynamic bitrate adjustment (`CODECAPI_AVEncCommonMeanBitRate`) and
//!   0ms on-demand IDR keyframe insertion (`CODECAPI_AVEncVideoForceKeyFrame`) —
//!   NEVER restarts the encoder!
//! - Caches and prepends Annex-B VPS/SPS/PPS headers on keyframes so receivers recover instantly.

use crate::config::CodecChoice;
use crate::protocol::VideoCodec;
use crate::win_d3d::{win_err, D3dContext, GpuVideoProcessor};
use std::io;
use std::time::Instant;
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

/// CodecAPI GUIDs (from Windows SDK `codecapi.h`).
const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);
const CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE: GUID =
    GUID::from_u128(0x9651eae4_39b9_4ebf_85ef_d7f444ec7465);
const CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED: GUID =
    GUID::from_u128(0x98332df8_03cd_476b_89fa_3f9e442dec9f);
const CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT: GUID =
    GUID::from_u128(0x8d390aac_dc5c_4200_b57f_814d04babab2);
const CODECAPI_AV_ENC_VIDEO_MAX_KEYFRAME_DISTANCE: GUID =
    GUID::from_u128(0x2987123a_ba93_4704_b489_ec1e5f25292c);
const CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME: GUID =
    GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);
const CODECAPI_AV_ENC_H264_CABAC_ENABLE: GUID =
    GUID::from_u128(0xee6cad62_d305_4248_a50e_e1b255f7caf8);

// eAVEncCommonRateControlMode values
const RC_MODE_PEAK_CONSTRAINED_VBR: u32 = 2;
const RC_MODE_LOW_DELAY_VBR: u32 = 4;

fn codec_guid(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MFVideoFormat_AV1,
    }
}

fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[derive(Debug, Clone)]
pub struct EncoderProbeInfo {
    pub codec: VideoCodec,
    pub name: String,
    pub is_async: bool,
}

/// Enumerates all installed Windows Hardware Video Encoder MFTs for diagnostic `--probe-hw`.
pub fn probe_hardware_encoders() -> Vec<EncoderProbeInfo> {
    let mut results = Vec::new();
    for codec in [VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1] {
        for (name, is_async) in enumerate_mft_names(MFT_CATEGORY_VIDEO_ENCODER, codec, true) {
            results.push(EncoderProbeInfo {
                codec,
                name,
                is_async,
            });
        }
    }
    results
}

pub fn enumerate_mft_names(
    category: GUID,
    codec: VideoCodec,
    is_encoder: bool,
) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let type_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec_guid(codec),
    };
    let flags = if is_encoder {
        MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_SORTANDFILTER
    } else {
        MFT_ENUM_FLAG_ALL
    };
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        let res = if is_encoder {
            MFTEnumEx(
                category,
                flags,
                None,
                Some(&type_info),
                &mut activates,
                &mut count,
            )
        } else {
            MFTEnumEx(
                category,
                flags,
                Some(&type_info),
                None,
                &mut activates,
                &mut count,
            )
        };
        if res.is_err() || activates.is_null() {
            return out;
        }
        let slice = std::slice::from_raw_parts_mut(activates, count as usize);
        for slot in slice.iter_mut() {
            if let Some(act) = slot.take() {
                let name = read_friendly_name(&act);
                let is_async = act.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
                out.push((name, is_async));
            }
        }
        CoTaskMemFree(Some(activates.cast()));
    }
    out
}

fn read_friendly_name(act: &IMFActivate) -> String {
    unsafe {
        let mut ptr = windows::core::PWSTR::null();
        let mut len = 0u32;
        if act
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut ptr, &mut len)
            .is_ok()
            && !ptr.is_null()
        {
            let slice = std::slice::from_raw_parts(ptr.0, len as usize);
            let s = String::from_utf8_lossy(&String::from_utf16_lossy(slice).into_bytes()).into_owned();
            CoTaskMemFree(Some(ptr.0.cast()));
            return s;
        }
    }
    "Hardware MFT".into()
}

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub encode_us: u16,
}

pub struct HwEncoder {
    _d3d: D3dContext,
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    vp: GpuVideoProcessor,
    nv12_pool: Vec<ID3D11Texture2D>,
    pool_idx: usize,
    output_provides_samples: bool,
    output_buffer_size: u32,
    need_input_tokens: usize,
    in_flight: usize,
    in_flight_times: std::collections::VecDeque<Instant>,
    frame_index: u64,
    pub codec: VideoCodec,
    pub src_width: u32,
    pub src_height: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub name: String,
    cached_headers: Vec<u8>,
}

impl HwEncoder {
    pub fn new(
        d3d: D3dContext,
        src_w: u32,
        src_h: u32,
        enc_w: u32,
        enc_h: u32,
        fps: u32,
        bitrate_bps: u32,
        choice: CodecChoice,
    ) -> io::Result<Self> {
        let candidates: Vec<VideoCodec> = match choice {
            CodecChoice::Auto => vec![VideoCodec::Hevc, VideoCodec::H264],
            CodecChoice::Hevc => vec![VideoCodec::Hevc, VideoCodec::H264],
            CodecChoice::H264 => vec![VideoCodec::H264],
            // Viewers requesting AV1 may lack an HEVC decoder, so fall back to universal H.264.
            CodecChoice::Av1 => vec![VideoCodec::Av1, VideoCodec::H264],
        };

        let mut last_err = io::Error::other("No hardware video encoder MFT found");
        for codec in candidates {
            match Self::try_init(
                d3d.clone(),
                src_w,
                src_h,
                enc_w,
                enc_h,
                fps,
                bitrate_bps,
                codec,
            ) {
                Ok(enc) => return Ok(enc),
                Err(e) => {
                    eprintln!("[encoder] {:?} hardware MFT failed: {e}", codec);
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    fn try_init(
        d3d: D3dContext,
        src_w: u32,
        src_h: u32,
        enc_w: u32,
        enc_h: u32,
        fps: u32,
        bitrate_bps: u32,
        codec: VideoCodec,
    ) -> io::Result<Self> {
        unsafe {
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: codec_guid(codec),
            };
            let flags = MFT_ENUM_FLAG_HARDWARE
                | MFT_ENUM_FLAG_ASYNCMFT
                | MFT_ENUM_FLAG_SYNCMFT
                | MFT_ENUM_FLAG_SORTANDFILTER;

            let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(&out_info),
                &mut activates,
                &mut count,
            )
            .map_err(|e| win_err("MFTEnumEx(encoder)", e))?;

            if count == 0 || activates.is_null() {
                return Err(io::Error::other(format!(
                    "No hardware encoder MFT registered for {:?}",
                    codec
                )));
            }

            let mut list: Vec<IMFActivate> = Vec::new();
            let slice = std::slice::from_raw_parts_mut(activates, count as usize);
            for slot in slice.iter_mut() {
                if let Some(a) = slot.take() {
                    list.push(a);
                }
            }
            CoTaskMemFree(Some(activates.cast()));

            let mut last_err = io::Error::other("All hardware encoder MFT activations failed");
            for act in list {
                let name = read_friendly_name(&act);
                let activated: Result<IMFTransform, _> = act.ActivateObject();
                let Ok(mft) = activated else {
                    continue;
                };
                match Self::configure_mft(
                    d3d.clone(),
                    mft,
                    name,
                    src_w,
                    src_h,
                    enc_w,
                    enc_h,
                    fps,
                    bitrate_bps,
                    codec,
                ) {
                    Ok(enc) => return Ok(enc),
                    Err(e) => {
                        eprintln!("[encoder] candidate init failed: {e}");
                        last_err = e;
                    }
                }
            }
            Err(last_err)
        }
    }

    unsafe fn configure_mft(
        d3d: D3dContext,
        mft: IMFTransform,
        name: String,
        src_w: u32,
        src_h: u32,
        enc_w: u32,
        enc_h: u32,
        fps: u32,
        bitrate_bps: u32,
        codec: VideoCodec,
    ) -> io::Result<Self> {
        // 1. Unlock Async MFT if required.
        let mut is_async = false;
        if let Ok(attrs) = mft.GetAttributes() {
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                attrs
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(|e| win_err("MF_TRANSFORM_ASYNC_UNLOCK", e))?;
                is_async = true;
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        }

        // 2. Attach D3D11 DXGI Device Manager for Zero-Copy VRAM input!
        mft.ProcessMessage(
            MFT_MESSAGE_SET_D3D_MANAGER,
            d3d.dxgi_manager.as_raw() as usize,
        )
        .map_err(|e| win_err("MFT_MESSAGE_SET_D3D_MANAGER(encoder)", e))?;

        // 3. Configure ICodecAPI for Ultra-Low-Latency (0 B-frames, Long GOP, LowDelayVBR).
        let codec_api: Option<ICodecAPI> = mft.cast().ok();
        if let Some(ref api) = codec_api {
            let _ = set_codec_bool(api, &CODECAPI_AV_LOW_LATENCY_MODE, true);
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT, 0);
            if set_codec_u32(
                api,
                &CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE,
                RC_MODE_LOW_DELAY_VBR,
            )
            .is_err()
            {
                let _ = set_codec_u32(
                    api,
                    &CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE,
                    RC_MODE_PEAK_CONSTRAINED_VBR,
                );
            }
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE, bitrate_bps);
            let _ = set_codec_u32(
                api,
                &CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE,
                bitrate_bps.saturating_mul(3) / 2,
            );
            let _ = set_codec_u32(
                api,
                &CODECAPI_AV_ENC_VIDEO_MAX_KEYFRAME_DISTANCE,
                fps.saturating_mul(10),
            );
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED, 20);
            if codec == VideoCodec::H264 {
                let _ = set_codec_bool(api, &CODECAPI_AV_ENC_H264_CABAC_ENABLE, true);
            }
        }

        // 4. Set OUTPUT media type FIRST (required order for MF encoders!).
        let out_type = MFCreateMediaType().map_err(|e| win_err("MFCreateMediaType(out)", e))?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| win_err("out major", e))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &codec_guid(codec))
            .map_err(|e| win_err("out subtype", e))?;
        out_type
            .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
            .map_err(|e| win_err("out bitrate", e))?;
        out_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| win_err("out interlace", e))?;
        out_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(enc_w, enc_h))
            .map_err(|e| win_err("out size", e))?;
        out_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|e| win_err("out fps", e))?;
        out_type
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
            .map_err(|e| win_err("out par", e))?;
        mft.SetOutputType(0, &out_type, 0)
            .map_err(|e| win_err("SetOutputType(encoder)", e))?;

        // 5. Set INPUT media type (NV12 GPU surface).
        let in_type = MFCreateMediaType().map_err(|e| win_err("MFCreateMediaType(in)", e))?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| win_err("in major", e))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| win_err("in subtype", e))?;
        in_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| win_err("in interlace", e))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(enc_w, enc_h))
            .map_err(|e| win_err("in size", e))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|e| win_err("in fps", e))?;
        in_type
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
            .map_err(|e| win_err("in par", e))?;
        mft.SetInputType(0, &in_type, 0)
            .map_err(|e| win_err("SetInputType(encoder)", e))?;

        // Re-apply low-latency settings after media types (some MFTs reset defaults on SetOutputType).
        if let Some(ref api) = codec_api {
            let _ = set_codec_bool(api, &CODECAPI_AV_LOW_LATENCY_MODE, true);
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT, 0);
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED, 0);
            let _ = set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE, bitrate_bps);
        }

        let stream_info = mft
            .GetOutputStreamInfo(0)
            .map_err(|e| win_err("GetOutputStreamInfo(encoder)", e))?;
        let provides = (stream_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
            != 0;
        let buf_size = stream_info.cbSize.max(512 * 1024);

        let event_gen = if is_async {
            Some(
                mft.cast::<IMFMediaEventGenerator>()
                    .map_err(|e| win_err("IMFMediaEventGenerator cast", e))?,
            )
        } else {
            None
        };

        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| win_err("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING", e))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| win_err("MFT_MESSAGE_NOTIFY_START_OF_STREAM", e))?;

        // Create GPU BGRA -> NV12 VideoProcessor + ring pool of 4 GPU NV12 textures.
        let vp = GpuVideoProcessor::new(d3d.clone(), src_w, src_h, enc_w, enc_h, fps)?;
        let mut nv12_pool = Vec::with_capacity(4);
        for _ in 0..4 {
            nv12_pool.push(d3d.create_nv12_texture(enc_w, enc_h)?);
        }

        Ok(Self {
            _d3d: d3d,
            mft,
            event_gen,
            codec_api,
            vp,
            nv12_pool,
            pool_idx: 0,
            output_provides_samples: provides,
            output_buffer_size: buf_size,
            need_input_tokens: 0,
            in_flight: 0,
            in_flight_times: std::collections::VecDeque::with_capacity(4),
            frame_index: 0,
            codec,
            src_width: src_w,
            src_height: src_h,
            width: enc_w,
            height: enc_h,
            fps,
            bitrate_bps,
            name,
            cached_headers: Vec::new(),
        })
    }

    /// 0ms on-demand keyframe (IDR) request in response to receiver PLI or new viewer!
    pub fn force_keyframe(&self) {
        if let Some(ref api) = self.codec_api {
            unsafe {
                let _ = set_codec_u32(api, &CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME, 1);
            }
        }
    }

    /// 0ms dynamic in-place bitrate reconfiguration — ZERO encoder restart or freeze!
    pub fn set_bitrate(&mut self, bitrate_bps: u32) {
        self.bitrate_bps = bitrate_bps;
        if let Some(ref api) = self.codec_api {
            unsafe {
                let _ = set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE, bitrate_bps);
                let _ = set_codec_u32(
                    api,
                    &CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE,
                    bitrate_bps.saturating_mul(3) / 2,
                );
            }
        }
    }

    /// Converts `src_bgra` -> GPU `NV12` via `ID3D11VideoProcessor` and feeds directly to HW MFT.
    /// Zero CPU pixel downloads!
    pub fn encode(&mut self, src_bgra: &ID3D11Texture2D, force_idr: bool) -> io::Result<Option<EncodedFrame>> {
        let t0 = Instant::now();
        if force_idr {
            self.force_keyframe();
        }

        let nv12_tex = self.nv12_pool[self.pool_idx].clone();
        self.pool_idx = (self.pool_idx + 1) % self.nv12_pool.len();

        // Pure GPU BGRA -> NV12 color conversion & optional scaling (<0.3ms).
        self.vp.blit(src_bgra, 0, &nv12_tex, None, None)?;

        unsafe {
            let sample = MFCreateSample().map_err(|e| win_err("MFCreateSample", e))?;
            let buffer = MFCreateDXGISurfaceBuffer(
                &ID3D11Texture2D::IID,
                &nv12_tex,
                0,
                false,
            )
            .map_err(|e| win_err("MFCreateDXGISurfaceBuffer", e))?;
            let buf_2d: IMF2DBuffer = buffer
                .cast()
                .map_err(|e| win_err("IMF2DBuffer cast", e))?;
            let len = buf_2d
                .GetContiguousLength()
                .map_err(|e| win_err("GetContiguousLength", e))?;
            buffer
                .SetCurrentLength(len)
                .map_err(|e| win_err("SetCurrentLength", e))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| win_err("AddBuffer", e))?;

            let frame_dur_100ns = (10_000_000i64) / (self.fps.max(1) as i64);
            let pts_100ns = (self.frame_index as i64) * frame_dur_100ns;
            self.frame_index += 1;
            let _ = sample.SetSampleTime(pts_100ns);
            let _ = sample.SetSampleDuration(frame_dur_100ns);

            if let Some(gen) = self.event_gen.clone() {
                // Async Hardware MFT path (NVIDIA NVENC MFT / AMD VCN MFT / Intel QSV MFT).
                // Drain any already-ready events without blocking first.
                let mut completed: Option<EncodedFrame> = None;
                while let Ok(ev) = gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    if let Ok(ev_type) = ev.GetType() {
                        if ev_type == METransformNeedInput.0 as u32 {
                            self.need_input_tokens += 1;
                        } else if ev_type == METransformHaveOutput.0 as u32 {
                            let start_t = self.in_flight_times.pop_front().unwrap_or(t0);
                            self.in_flight = self.in_flight.saturating_sub(1);
                            if let Some(f) = self.pull_output(start_t)? {
                                completed = Some(f);
                            }
                        }
                    }
                }

                // Wait for an input token (collecting any output along the way).
                while self.need_input_tokens == 0 {
                    let ev = gen
                        .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                        .map_err(|e| win_err("GetEvent(wait input)", e))?;
                    let ev_type = ev.GetType().map_err(|e| win_err("Event::GetType", e))?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_tokens += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        let start_t = self.in_flight_times.pop_front().unwrap_or(t0);
                        self.in_flight = self.in_flight.saturating_sub(1);
                        if let Some(f) = self.pull_output(start_t)? {
                            completed = Some(f);
                        }
                    }
                }

                self.mft
                    .ProcessInput(0, &sample, 0)
                    .map_err(|e| win_err("ProcessInput(async)", e))?;
                self.need_input_tokens -= 1;
                self.in_flight += 1;
                self.in_flight_times.push_back(t0);

                if completed.is_some() {
                    return Ok(completed);
                }

                // Wait for METransformHaveOutput! Do NOT prematurely return on METransformNeedInput
                // unless the driver genuinely requires >1 frame queued in flight before emitting output.
                loop {
                    let ev = gen
                        .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                        .map_err(|e| win_err("GetEvent(wait output)", e))?;
                    let ev_type = ev.GetType().map_err(|e| win_err("Event::GetType", e))?;
                    if ev_type == METransformHaveOutput.0 as u32 {
                        let start_t = self.in_flight_times.pop_front().unwrap_or(t0);
                        self.in_flight = self.in_flight.saturating_sub(1);
                        return self.pull_output(start_t);
                    } else if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_tokens += 1;
                        // Only bail for priming on the very first frame if driver asks for a second
                        // input before producing frame 0 (prevents deadlock while keeping 0-frame delay
                        // for all subsequent frames!).
                        if self.frame_index <= 2 && self.in_flight < 2 {
                            return Ok(None);
                        }
                    }
                }
            } else {
                // Synchronous MFT path.
                self.mft
                    .ProcessInput(0, &sample, 0)
                    .map_err(|e| win_err("ProcessInput(sync)", e))?;
                self.pull_output(t0)
            }
        }
    }

    unsafe fn pull_output(&mut self, t0: Instant) -> io::Result<Option<EncodedFrame>> {
        let prealloc_sample = if self.output_provides_samples {
            None
        } else {
            let s = MFCreateSample().map_err(|e| win_err("MFCreateSample(out)", e))?;
            let b = MFCreateMemoryBuffer(self.output_buffer_size)
                .map_err(|e| win_err("MFCreateMemoryBuffer(out)", e))?;
            s.AddBuffer(&b).map_err(|e| win_err("AddBuffer(out)", e))?;
            Some(s)
        };

        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(prealloc_sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let res = self.mft.ProcessOutput(0, &mut out_buf, &mut status);

        let sample_opt = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
        let _events_opt = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);

        match res {
            Ok(()) => {
                let Some(sample) = sample_opt else {
                    return Ok(None);
                };
                let is_clean_point = sample
                    .GetUINT32(&MFSampleExtension_CleanPoint)
                    .unwrap_or(0)
                    != 0;
                let buf = sample
                    .ConvertToContiguousBuffer()
                    .map_err(|e| win_err("ConvertToContiguousBuffer", e))?;
                let mut ptr = std::ptr::null_mut();
                let mut cur_len = 0u32;
                buf.Lock(&mut ptr, None, Some(&mut cur_len))
                    .map_err(|e| win_err("IMFMediaBuffer::Lock", e))?;
                let mut data = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
                let _ = buf.Unlock();

                if data.is_empty() {
                    return Ok(None);
                }

                // Cache VPS/SPS/PPS headers and ensure every keyframe carries them!
                let (has_headers, has_idr_nal) = scan_nal_headers(self.codec, &data, &mut self.cached_headers);
                let is_keyframe = is_clean_point || has_idr_nal;
                if is_keyframe && !has_headers && !self.cached_headers.is_empty() {
                    let mut combined = Vec::with_capacity(self.cached_headers.len() + data.len());
                    combined.extend_from_slice(&self.cached_headers);
                    combined.extend_from_slice(&data);
                    data = combined;
                }

                let encode_us = t0.elapsed().as_micros().min(u16::MAX as u128) as u16;
                Ok(Some(EncodedFrame {
                    data,
                    is_keyframe,
                    encode_us,
                }))
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) => Err(win_err("ProcessOutput(encoder)", e)),
        }
    }
}

impl Drop for HwEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

unsafe fn set_codec_bool(api: &ICodecAPI, guid: &GUID, val: bool) -> windows::core::Result<()> {
    let v = VARIANT::from(val);
    api.SetValue(guid, &v)
}

unsafe fn set_codec_u32(api: &ICodecAPI, guid: &GUID, val: u32) -> windows::core::Result<()> {
    let v = VARIANT::from(val);
    api.SetValue(guid, &v)
}

/// Scans an Annex-B bitstream for parameter-set NALs (H.264 SPS/PPS, HEVC VPS/SPS/PPS)
/// and IDR slices, caching the latest parameter sets for instant mid-stream recovery.
fn scan_nal_headers(codec: VideoCodec, data: &[u8], cache: &mut Vec<u8>) -> (bool, bool) {
    if codec == VideoCodec::Av1 {
        // Check AV1 OBU header: first OBU type == 1 (OBU_SEQUENCE_HEADER) indicates a keyframe access unit.
        let is_seq_hdr = data
            .first()
            .is_some_and(|&b| ((b >> 3) & 0x0F) == 1);
        return (true, is_seq_hdr);
    }
    let mut positions = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                positions.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                positions.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut found_header = false;
    let mut found_idr = false;
    let mut new_headers = Vec::new();

    for idx in 0..positions.len() {
        let (sc_start, nal_start) = positions[idx];
        let nal_end = if idx + 1 < positions.len() {
            positions[idx + 1].0
        } else {
            data.len()
        };
        if nal_start >= nal_end {
            continue;
        }
        let b0 = data[nal_start];
        match codec {
            VideoCodec::H264 => {
                let ntype = b0 & 0x1F;
                if ntype == 7 || ntype == 8 {
                    found_header = true;
                    new_headers.extend_from_slice(&data[sc_start..nal_end]);
                } else if ntype == 5 {
                    found_idr = true;
                }
            }
            VideoCodec::Hevc => {
                let ntype = (b0 >> 1) & 0x3F;
                if (32..=34).contains(&ntype) {
                    found_header = true;
                    new_headers.extend_from_slice(&data[sc_start..nal_end]);
                } else if (16..=21).contains(&ntype) {
                    found_idr = true;
                }
            }
            VideoCodec::Av1 => {}
        }
    }
    if found_header {
        *cache = new_headers;
    }
    (found_header, found_idr)
}


