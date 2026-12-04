//! Shared Windows Direct3D 11, DXGI, Media Foundation, and GPU VideoProcessor utilities.
//! Compiles identically for Windows ARM64 and Windows x64.

use std::io;
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIAdapter};
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIDeviceManager, MFCreateDXGIDeviceManager, MFShutdown, MFStartup, MFSTARTUP_NOSOCKET,
    MF_VERSION,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    COINIT_MULTITHREADED,
};

pub fn win_err(ctx: &str, err: windows::core::Error) -> io::Error {
    io::Error::other(format!("{ctx}: {err} (0x{:08x})", err.code().0 as u32))
}

/// RAII guard for COM (MTA) + Media Foundation lifetime.
pub struct MfGuard {
    com_init: bool,
    mf_init: bool,
}

impl MfGuard {
    pub fn init() -> io::Result<Self> {
        Self::init_with_com(COINIT_MULTITHREADED)
    }

    /// Initializes COM as STA (`COINIT_APARTMENTTHREADED`) + Media Foundation.
    /// Required on Win32 UI threads that invoke Shell dialogs (`IFileOpenDialog`, `ShellExecuteW`).
    pub fn init_sta() -> io::Result<Self> {
        Self::init_with_com(COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
    }

    fn init_with_com(coinit: windows::Win32::System::Com::COINIT) -> io::Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, coinit);
            let com_init = hr.is_ok();
            // RPC_E_CHANGED_MODE (0x80010106) means COM is already initialized on this thread.
            if hr.is_err() && hr.0 as u32 != 0x80010106 {
                return Err(io::Error::other(format!(
                    "CoInitializeEx failed: 0x{:08x}",
                    hr.0 as u32
                )));
            }
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| win_err("MFStartup", e))?;
            Ok(Self {
                com_init,
                mf_init: true,
            })
        }
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            if self.mf_init {
                let _ = MFShutdown();
            }
            if self.com_init {
                CoUninitialize();
            }
        }
    }
}

/// RAII guard setting Windows multimedia timer resolution to 1ms (down from 15.6ms default).
pub struct HighResTimer;

impl HighResTimer {
    pub fn enable() -> Self {
        unsafe {
            windows_sys::Win32::Media::timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Media::timeEndPeriod(1);
        }
    }
}

/// Shared hardware D3D11 device + VideoDevice + Media Foundation DXGI Device Manager.
#[derive(Clone)]
pub struct D3dContext {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub video_device: ID3D11VideoDevice,
    pub video_context: ID3D11VideoContext,
    pub dxgi_manager: IMFDXGIDeviceManager,
    pub reset_token: u32,
    pub adapter_name: String,
}

impl D3dContext {
    pub fn new() -> io::Result<Self> {
        unsafe {
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| win_err("D3D11CreateDevice", e))?;

            let device = device.ok_or_else(|| io::Error::other("D3D11 device null"))?;
            let context = context.ok_or_else(|| io::Error::other("D3D11 context null"))?;

            // Enable multithread protection — mandatory for Media Foundation Hardware MFTs!
            let mt: ID3D11Multithread = device
                .cast()
                .map_err(|e| win_err("ID3D11Multithread cast", e))?;
            let _ = mt.SetMultithreadProtected(true);

            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| win_err("ID3D11VideoDevice cast", e))?;
            let video_context: ID3D11VideoContext = context
                .cast()
                .map_err(|e| win_err("ID3D11VideoContext cast", e))?;

            let mut reset_token = 0u32;
            let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager)
                .map_err(|e| win_err("MFCreateDXGIDeviceManager", e))?;
            let dxgi_manager =
                dxgi_manager.ok_or_else(|| io::Error::other("IMFDXGIDeviceManager null"))?;
            dxgi_manager
                .ResetDevice(&device, reset_token)
                .map_err(|e| win_err("IMFDXGIDeviceManager::ResetDevice", e))?;

            let adapter_name = Self::query_adapter_name(&device);

            Ok(Self {
                device,
                context,
                video_device,
                video_context,
                dxgi_manager,
                reset_token,
                adapter_name,
            })
        }
    }

    fn query_adapter_name(device: &ID3D11Device) -> String {
        unsafe {
            let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() else {
                return "Unknown GPU".into();
            };
            let Ok(adapter): Result<IDXGIAdapter, _> = dxgi_dev.GetAdapter() else {
                return "Unknown GPU".into();
            };
            let Ok(desc) = adapter.GetDesc() else {
                return "Unknown GPU".into();
            };
            let end = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            String::from_utf16_lossy(&desc.Description[..end])
        }
    }

    pub fn create_nv12_texture(&self, width: u32, height: u32) -> io::Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| win_err("CreateTexture2D(NV12)", e))?;
        }
        tex.ok_or_else(|| io::Error::other("NV12 texture null"))
    }

    pub fn create_bgra_texture(&self, width: u32, height: u32) -> io::Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| win_err("CreateTexture2D(BGRA)", e))?;
        }
        tex.ok_or_else(|| io::Error::other("BGRA texture null"))
    }
}

/// Pure-GPU zero-copy color-space converter and scaler using `ID3D11VideoProcessor`.
/// Used on Host (BGRA -> NV12 + optional scale) and Viewer (NV12 TextureArray -> BGRA SwapChain).
pub struct GpuVideoProcessor {
    d3d: D3dContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    pub in_w: u32,
    pub in_h: u32,
    pub out_w: u32,
    pub out_h: u32,
}

impl GpuVideoProcessor {
    pub fn new(
        d3d: D3dContext,
        in_w: u32,
        in_h: u32,
        out_w: u32,
        out_h: u32,
        fps: u32,
    ) -> io::Result<Self> {
        unsafe {
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: fps,
                    Denominator: 1,
                },
                InputWidth: in_w,
                InputHeight: in_h,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: fps,
                    Denominator: 1,
                },
                OutputWidth: out_w,
                OutputHeight: out_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = d3d
                .video_device
                .CreateVideoProcessorEnumerator(&desc)
                .map_err(|e| win_err("CreateVideoProcessorEnumerator", e))?;
            let processor = d3d
                .video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| win_err("CreateVideoProcessor", e))?;

            // Disable automatic driver post-processing (sharpening/denoise/contrast) to avoid latency & text haloing.
            d3d.video_context
                .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            // Standard BT.709 color space on both ends for crisp desktop text & accurate blacks.
            // Bit 2 of D3D11_VIDEO_PROCESSOR_COLOR_SPACE is YCbCr_Matrix (1 = BT.709).
            let cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 };
            d3d.video_context
                .VideoProcessorSetStreamColorSpace(&processor, 0, &cs);
            d3d.video_context
                .VideoProcessorSetOutputColorSpace(&processor, &cs);

            // Pure black letterbox background for viewer presentation.
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            d3d.video_context
                .VideoProcessorSetOutputBackgroundColor(&processor, false, &black);

            Ok(Self {
                d3d,
                enumerator,
                processor,
                in_w,
                in_h,
                out_w,
                out_h,
            })
        }
    }

    /// Blits `src` (with optional `array_slice` for decoder Texture2DArray!) to `dst` entirely on GPU.
    pub fn blit(
        &self,
        src: &ID3D11Texture2D,
        array_slice: u32,
        dst: &ID3D11Texture2D,
        src_rect: Option<RECT>,
        dst_rect: Option<RECT>,
    ) -> io::Result<()> {
        unsafe {
            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: array_slice,
                    },
                },
            };
            let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
            self.d3d
                .video_device
                .CreateVideoProcessorInputView(src, &self.enumerator, &in_view_desc, Some(&mut in_view))
                .map_err(|e| win_err("CreateVideoProcessorInputView", e))?;
            let in_view = in_view.ok_or_else(|| io::Error::other("input view null"))?;

            let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
            self.d3d
                .video_device
                .CreateVideoProcessorOutputView(
                    dst,
                    &self.enumerator,
                    &out_view_desc,
                    Some(&mut out_view),
                )
                .map_err(|e| win_err("CreateVideoProcessorOutputView", e))?;
            let out_view = out_view.ok_or_else(|| io::Error::other("output view null"))?;

            if let Some(r) = src_rect {
                self.d3d
                    .video_context
                    .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&r));
            } else {
                self.d3d
                    .video_context
                    .VideoProcessorSetStreamSourceRect(&self.processor, 0, false, None);
            }
            if let Some(r) = dst_rect {
                self.d3d
                    .video_context
                    .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&r));
                self.d3d
                    .video_context
                    .VideoProcessorSetOutputTargetRect(&self.processor, false, None);
            } else {
                self.d3d
                    .video_context
                    .VideoProcessorSetStreamDestRect(&self.processor, 0, false, None);
            }

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };

            let res = self.d3d.video_context.VideoProcessorBlt(
                &self.processor,
                &out_view,
                0,
                std::slice::from_ref(&stream),
            );

            // Ensure COM reference on ManuallyDrop<Option<ID3D11VideoProcessorInputView>> is released.
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurfaceRight);

            res.map_err(|e| win_err("VideoProcessorBlt", e))
        }
    }
}

/// Computes an even-dimension target size fitting `src_w x src_h` inside `max_w x max_h`
/// while preserving aspect ratio (or returning source size when `max_w == 0 || max_h == 0`).
pub fn compute_encode_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let mut w = src_w;
    let mut h = src_h;
    if max_w >= 320 && max_h >= 240 && (w > max_w || h > max_h) {
        let scale_w = max_w as f64 / w as f64;
        let scale_h = max_h as f64 / h as f64;
        let scale = scale_w.min(scale_h);
        w = ((w as f64 * scale).round() as u32).max(320);
        h = ((h as f64 * scale).round() as u32).max(240);
    }
    // Video codecs (NV12 4:2:0) require even width & height.
    ((w & !1).max(2), (h & !1).max(2))
}

#[allow(dead_code)]
pub fn texture_desc(tex: &ID3D11Texture2D) -> (u32, u32, DXGI_FORMAT) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    (desc.Width, desc.Height, desc.Format)
}
