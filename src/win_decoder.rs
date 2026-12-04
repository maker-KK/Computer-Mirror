//! Zero-copy Hardware Video Decoder via Windows Media Foundation MFT + D3D11VA.
//!
//! - Decodes raw Annex-B HEVC / H.264 / AV1 frames directly into GPU `ID3D11Texture2D`
//!   (NV12 Texture2DArray slice) with ZERO CPU copies.
//! - Sets `CODECAPI_AVLowLatencyMode = TRUE` and `MF_LOW_LATENCY = 1` for immediate frame output.
//! - Automatically handles `MF_E_TRANSFORM_STREAM_CHANGE` on resolution or format updates.

use crate::protocol::VideoCodec;
use crate::win_d3d::{win_err, D3dContext};
use crate::win_encoder::enumerate_mft_names;
use std::io;
use std::time::Instant;
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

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

fn unpack_u64(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

pub fn probe_hardware_decoders() -> Vec<(VideoCodec, String, bool)> {
    let mut out = Vec::new();
    for codec in [VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1] {
        for (name, is_async) in enumerate_mft_names(MFT_CATEGORY_VIDEO_DECODER, codec, false) {
            out.push((codec, name, is_async));
        }
    }
    out
}

/// Decoded frame held directly on GPU VRAM (`ID3D11Texture2D` + `ArraySlice`).
/// Keep `_sample` alive until `VideoProcessorBlt` completes so the decoder DPB doesn't recycle the slice!
pub struct DecodedFrame {
    pub texture: ID3D11Texture2D,
    pub subresource_index: u32,
    pub surface_width: u32,
    pub surface_height: u32,
    pub visible_width: u32,
    pub visible_height: u32,
    pub decode_us: u16,
    _sample: IMFSample,
}

pub struct HwDecoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    need_input_tokens: usize,
    output_provides_samples: bool,
    output_buffer_size: u32,
    pub codec: VideoCodec,
    pub input_width: u32,
    pub input_height: u32,
    pub surface_width: u32,
    pub surface_height: u32,
    pub visible_width: u32,
    pub visible_height: u32,
    pub name: String,
    pub is_hardware: bool,
    frame_index: u64,
    fps: u32,
}

/// Checks if a working Media Foundation decoder MFT is registered on this PC for `codec`.
pub fn has_decoder(codec: VideoCodec) -> bool {
    !enumerate_mft_names(MFT_CATEGORY_VIDEO_DECODER, codec, false).is_empty()
}

/// Picks the best codec supported by this viewer (preferring HEVC -> AV1 -> H.264).
pub fn best_viewer_codec() -> VideoCodec {
    if has_decoder(VideoCodec::Hevc) {
        VideoCodec::Hevc
    } else if has_decoder(VideoCodec::Av1) {
        VideoCodec::Av1
    } else {
        VideoCodec::H264
    }
}

impl HwDecoder {
    pub fn new(
        d3d: &D3dContext,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
    ) -> io::Result<Self> {
        // Try Hardware/D3D11VA MFTs first, then ALL registered decoders (including Store extensions).
        let attempts = [
            (
                MFT_ENUM_FLAG_HARDWARE
                    | MFT_ENUM_FLAG_SYNCMFT
                    | MFT_ENUM_FLAG_ASYNCMFT
                    | MFT_ENUM_FLAG_SORTANDFILTER,
                true,
            ),
            (MFT_ENUM_FLAG_ALL, false),
        ];

        let mut last_err = io::Error::other("No video decoder MFT found");
        for (flags, prefer_hw) in attempts {
            match Self::try_init(d3d, codec, width, height, fps, flags, prefer_hw) {
                Ok(dec) => return Ok(dec),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    fn try_init(
        d3d: &D3dContext,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        flags: MFT_ENUM_FLAG,
        prefer_hw: bool,
    ) -> io::Result<Self> {
        unsafe {
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: codec_guid(codec),
            };
            let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(&in_info),
                None,
                &mut activates,
                &mut count,
            )
            .map_err(|e| win_err("MFTEnumEx(decoder)", e))?;

            if count == 0 || activates.is_null() {
                return Err(io::Error::other(format!(
                    "No decoder MFT found for {:?} (hw={prefer_hw})",
                    codec
                )));
            }

            let mut list = Vec::new();
            let slice = std::slice::from_raw_parts_mut(activates, count as usize);
            for slot in slice.iter_mut() {
                if let Some(a) = slot.take() {
                    list.push(a);
                }
            }
            CoTaskMemFree(Some(activates.cast()));

            let mut last_err = io::Error::other("All decoder MFT candidates failed");
            for act in list {
                let name = read_friendly_name(&act);
                let Ok(mft) = act.ActivateObject::<IMFTransform>() else {
                    continue;
                };
                match Self::configure_mft(d3d, mft, name, codec, width, height, fps) {
                    Ok(dec) => return Ok(dec),
                    Err(e) => {
                        eprintln!("[decoder] candidate failed: {e}");
                        last_err = e;
                    }
                }
            }
            Err(last_err)
        }
    }

    unsafe fn configure_mft(
        d3d: &D3dContext,
        mft: IMFTransform,
        name: String,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
    ) -> io::Result<Self> {
        let mut is_async = false;
        let mut is_d3d11_aware = false;
        if let Ok(attrs) = mft.GetAttributes() {
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                attrs
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(|e| win_err("MF_TRANSFORM_ASYNC_UNLOCK(dec)", e))?;
                is_async = true;
            }
            is_d3d11_aware = attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            let _ = attrs.SetUINT32(&CODECAPI_AV_LOW_LATENCY_MODE, 1);
        }

        // Attach D3D11 DXGI Device Manager for Zero-Copy D3D11VA output!
        let hw_ok = mft
            .ProcessMessage(
                MFT_MESSAGE_SET_D3D_MANAGER,
                d3d.dxgi_manager.as_raw() as usize,
            )
            .is_ok();
        let is_hardware = hw_ok || is_d3d11_aware;

        if let Ok(api) = mft.cast::<ICodecAPI>() {
            let v = VARIANT::from(true);
            let _ = api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &v);
        }

        // Set INPUT type FIRST (required order for MF decoders!).
        let in_type = MFCreateMediaType().map_err(|e| win_err("MFCreateMediaType(dec in)", e))?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| win_err("dec in major", e))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &codec_guid(codec))
            .map_err(|e| win_err("dec in subtype", e))?;
        in_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| win_err("dec in interlace", e))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
            .map_err(|e| win_err("dec in size", e))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps.max(1), 1))
            .map_err(|e| win_err("dec in fps", e))?;
        mft.SetInputType(0, &in_type, 0)
            .map_err(|e| win_err("SetInputType(decoder)", e))?;

        let (surf_w, surf_h, vis_w, vis_h) = Self::select_nv12_output_type(&mft, width, height)?;

        let stream_info = mft
            .GetOutputStreamInfo(0)
            .map_err(|e| win_err("GetOutputStreamInfo(decoder)", e))?;
        let provides = (stream_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
            != 0;
        let buf_size = stream_info.cbSize.max(surf_w * surf_h * 2);

        let event_gen = if is_async {
            Some(
                mft.cast::<IMFMediaEventGenerator>()
                    .map_err(|e| win_err("IMFMediaEventGenerator(dec)", e))?,
            )
        } else {
            None
        };

        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| win_err("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING(dec)", e))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| win_err("MFT_MESSAGE_NOTIFY_START_OF_STREAM(dec)", e))?;

        Ok(Self {
            mft,
            event_gen,
            need_input_tokens: 0,
            output_provides_samples: provides,
            output_buffer_size: buf_size,
            codec,
            input_width: width,
            input_height: height,
            surface_width: surf_w,
            surface_height: surf_h,
            visible_width: vis_w.min(width),
            visible_height: vis_h.min(height),
            name,
            is_hardware,
            frame_index: 0,
            fps: fps.max(1),
        })
    }

    unsafe fn select_nv12_output_type(
        mft: &IMFTransform,
        fallback_w: u32,
        fallback_h: u32,
    ) -> io::Result<(u32, u32, u32, u32)> {
        let mut idx = 0u32;
        while let Ok(mt) = mft.GetOutputAvailableType(0, idx) {
            if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
                if sub == MFVideoFormat_NV12 {
                    mft.SetOutputType(0, &mt, 0)
                        .map_err(|e| win_err("SetOutputType(NV12)", e))?;
                    let (sw, sh) = mt
                        .GetUINT64(&MF_MT_FRAME_SIZE)
                        .map(unpack_u64)
                        .unwrap_or((fallback_w, fallback_h));
                    let mut vis_w = sw;
                    let mut vis_h = sh;
                    let mut ap_bytes = [0u8; std::mem::size_of::<MFVideoArea>()];
                    if mt
                        .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut ap_bytes, None)
                        .is_ok()
                    {
                        let area: MFVideoArea = std::ptr::read_unaligned(ap_bytes.as_ptr().cast());
                        if area.Area.cx > 0 && area.Area.cy > 0 {
                            vis_w = area.Area.cx as u32;
                            vis_h = area.Area.cy as u32;
                        }
                    }
                    return Ok((sw.max(2), sh.max(2), vis_w.max(2), vis_h.max(2)));
                }
            }
            idx += 1;
        }
        Err(io::Error::other("Decoder MFT does not expose NV12 output"))
    }

    /// Feeds one complete Annex-B access unit and returns any immediately decoded GPU frames.
    /// Zero CPU copies when hardware D3D11VA is active!
    pub fn decode(&mut self, annexb: &[u8]) -> io::Result<Vec<DecodedFrame>> {
        let t0 = Instant::now();
        unsafe {
            let sample = MFCreateSample().map_err(|e| win_err("MFCreateSample(dec)", e))?;
            let buffer = MFCreateMemoryBuffer(annexb.len() as u32)
                .map_err(|e| win_err("MFCreateMemoryBuffer(dec)", e))?;
            let mut ptr = std::ptr::null_mut();
            buffer
                .Lock(&mut ptr, None, None)
                .map_err(|e| win_err("Lock(dec in)", e))?;
            std::ptr::copy_nonoverlapping(annexb.as_ptr(), ptr, annexb.len());
            let _ = buffer.Unlock();
            buffer
                .SetCurrentLength(annexb.len() as u32)
                .map_err(|e| win_err("SetCurrentLength(dec in)", e))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| win_err("AddBuffer(dec in)", e))?;

            let dur_100ns = 10_000_000i64 / (self.fps as i64);
            let pts_100ns = (self.frame_index as i64) * dur_100ns;
            self.frame_index += 1;
            let _ = sample.SetSampleTime(pts_100ns);
            let _ = sample.SetSampleDuration(dur_100ns);

            let mut frames = Vec::new();
            if self.event_gen.is_some() {
                // Async decoder MFT path.
                while self.need_input_tokens == 0 {
                    let ev = self
                        .event_gen
                        .as_ref()
                        .unwrap()
                        .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                        .map_err(|e| win_err("GetEvent(dec input)", e))?;
                    let ev_type = ev.GetType().map_err(|e| win_err("GetType(dec)", e))?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_tokens += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        if let Some(f) = self.pull_output(t0)? {
                            frames.push(f);
                        }
                    }
                }
                self.mft
                    .ProcessInput(0, &sample, 0)
                    .map_err(|e| win_err("ProcessInput(dec async)", e))?;
                self.need_input_tokens -= 1;

                // Drain available outputs until the decoder asks for more input or produces a frame.
                loop {
                    let ev = self
                        .event_gen
                        .as_ref()
                        .unwrap()
                        .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                        .map_err(|e| win_err("GetEvent(dec output)", e))?;
                    let ev_type = ev.GetType().map_err(|e| win_err("GetType(dec)", e))?;
                    if ev_type == METransformHaveOutput.0 as u32 {
                        if let Some(f) = self.pull_output(t0)? {
                            frames.push(f);
                            break;
                        }
                    } else if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_tokens += 1;
                        break;
                    }
                }
            } else {
                // Synchronous decoder MFT path (most Windows H.264/HEVC D3D11VA MFTs!).
                match self.mft.ProcessInput(0, &sample, 0) {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {
                        // Drain first, then feed input.
                        while let Some(f) = self.pull_output(t0)? {
                            frames.push(f);
                        }
                        self.mft
                            .ProcessInput(0, &sample, 0)
                            .map_err(|e| win_err("ProcessInput(dec retry)", e))?;
                    }
                    Err(e) => return Err(win_err("ProcessInput(dec sync)", e)),
                }

                // Drain all immediately ready output frames (usually exactly 1 in LowLatencyMode!).
                for _ in 0..8 {
                    match self.pull_output(t0)? {
                        Some(f) => frames.push(f),
                        None => break,
                    }
                }
            }

            Ok(frames)
        }
    }

    unsafe fn pull_output(&mut self, t0: Instant) -> io::Result<Option<DecodedFrame>> {
        for _ in 0..3 {
            let prealloc = if self.output_provides_samples {
                None
            } else {
                let s = MFCreateSample().map_err(|e| win_err("MFCreateSample(dec out)", e))?;
                let b = MFCreateMemoryBuffer(self.output_buffer_size)
                    .map_err(|e| win_err("MFCreateMemoryBuffer(dec out)", e))?;
                s.AddBuffer(&b).map_err(|e| win_err("AddBuffer(dec out)", e))?;
                Some(s)
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(prealloc),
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
                    let buf = sample
                        .GetBufferByIndex(0)
                        .map_err(|e| win_err("GetBufferByIndex(dec)", e))?;
                    if let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>() {
                        let mut tex_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
                        dxgi_buf
                            .GetResource(&ID3D11Texture2D::IID, &mut tex_ptr)
                            .map_err(|e| win_err("IMFDXGIBuffer::GetResource", e))?;
                        let texture = ID3D11Texture2D::from_raw(tex_ptr);
                        let subresource_index = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
                        let mut tex_desc =
                            windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
                        texture.GetDesc(&mut tex_desc);
                        let decode_us = t0.elapsed().as_micros().min(u16::MAX as u128) as u16;
                        return Ok(Some(DecodedFrame {
                            texture,
                            subresource_index,
                            surface_width: tex_desc.Width.max(self.surface_width),
                            surface_height: tex_desc.Height.max(self.surface_height),
                            visible_width: self.visible_width.min(tex_desc.Width),
                            visible_height: self.visible_height.min(tex_desc.Height),
                            decode_us,
                            _sample: sample,
                        }));
                    }
                    // Software fallback buffer (non-DXGI) — skip cleanly.
                    return Ok(None);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let (sw, sh, vw, vh) = Self::select_nv12_output_type(
                        &self.mft,
                        self.input_width,
                        self.input_height,
                    )?;
                    self.surface_width = sw;
                    self.surface_height = sh;
                    self.visible_width = vw.min(self.input_width);
                    self.visible_height = vh.min(self.input_height);
                    if let Ok(info) = self.mft.GetOutputStreamInfo(0) {
                        self.output_provides_samples = (info.dwFlags
                            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                            != 0;
                        self.output_buffer_size = info.cbSize.max(sw * sh * 2);
                    }
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) => return Err(win_err("ProcessOutput(decoder)", e)),
            }
        }
        Ok(None)
    }

    pub fn flush(&self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

impl Drop for HwDecoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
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
            let s = String::from_utf16_lossy(slice);
            CoTaskMemFree(Some(ptr.0.cast()));
            return s;
        }
    }
    "Hardware Decoder MFT".into()
}
