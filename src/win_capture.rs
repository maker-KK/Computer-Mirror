//! Zero-copy DXGI Desktop Duplication capture for Windows ARM64 & x64.
//!
//! - Captures directly into D3D11 GPU textures (0 bytes copied to CPU RAM).
//! - Event-driven via `AcquireNextFrame(timeout)` so updates encode immediately
//!   while static screens skip redundant work.
//! - Automatically recovers from `DXGI_ERROR_ACCESS_LOST` (UAC, resolution change, sleep/wake)
//!   without dropping the active remote session.

use crate::win_d3d::{win_err, D3dContext};
use crate::win_service::sync_thread_to_input_desktop;
use std::io;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub index: u8,
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
}

pub enum CaptureStatus {
    /// New desktop image copied on GPU into `Capture::surface()`.
    Frame {
        dirty_updated: bool,
        accumulated_frames: u32,
    },
    /// Desktop had no new pixels within timeout (reuse previous surface if keepalive needed).
    NoChange,
    /// Display topology / UAC / lock screen / sleep invalidated duplication — caller should
    /// re-read dimensions and rebuild the encoder if `d3d_recreated` is true.
    Reset {
        width: u32,
        height: u32,
        d3d_recreated: bool,
    },
}

pub struct DesktopCapture {
    d3d: D3dContext,
    monitor_idx: u8,
    dupl: Option<IDXGIOutputDuplication>,
    surface: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    pub monitor_count: u8,
    has_frame: bool,
    is_pattern: bool,
    pattern_frame: u32,
    last_desktop_check: Instant,
}

impl DesktopCapture {
    pub fn list_monitors(d3d: &D3dContext) -> io::Result<Vec<MonitorInfo>> {
        unsafe {
            let dxgi_dev: IDXGIDevice = d3d
                .device
                .cast()
                .map_err(|e| win_err("IDXGIDevice cast", e))?;
            let adapter: IDXGIAdapter = dxgi_dev
                .GetAdapter()
                .map_err(|e| win_err("GetAdapter", e))?;
            let mut list = Vec::new();
            let mut idx = 0u32;
            while let Ok(output) = adapter.EnumOutputs(idx) {
                if let Ok(desc) = output.GetDesc() {
                    let r = desc.DesktopCoordinates;
                    let w = (r.right - r.left).max(0) as u32;
                    let h = (r.bottom - r.top).max(0) as u32;
                    if w > 0 && h > 0 {
                        list.push(MonitorInfo {
                            index: idx as u8,
                            width: w,
                            height: h,
                            left: r.left,
                            top: r.top,
                        });
                    }
                }
                idx += 1;
                if idx >= 16 {
                    break;
                }
            }
            Ok(list)
        }
    }

    pub fn new(mut d3d: D3dContext, monitor_idx: u8) -> io::Result<Self> {
        let _ = sync_thread_to_input_desktop();
        let (dupl, width, height, left, top, monitor_count) =
            match Self::create_duplication(&d3d, monitor_idx) {
                Ok(ok) => ok,
                Err(_) => {
                    // Retry once after refreshing desktop binding and D3D11 device (needed when
                    // transitioning across Winlogon secure desktop <-> Default desktop).
                    let _ = sync_thread_to_input_desktop();
                    if let Ok(fresh) = D3dContext::new() {
                        d3d = fresh;
                    }
                    Self::create_duplication(&d3d, monitor_idx)?
                }
            };
        let surface = d3d.create_bgra_texture(width, height)?;
        Ok(Self {
            d3d,
            monitor_idx,
            dupl: Some(dupl),
            surface,
            width,
            height,
            left,
            top,
            monitor_count,
            has_frame: false,
            is_pattern: false,
            pattern_frame: 0,
            last_desktop_check: Instant::now(),
        })
    }

    /// Synthetic GPU test pattern capture (for headless/locked-screen HW encoder benchmarks).
    pub fn new_pattern(d3d: D3dContext, width: u32, height: u32) -> io::Result<Self> {
        let surface = d3d.create_bgra_texture(width, height)?;
        Ok(Self {
            d3d,
            monitor_idx: 0,
            dupl: None,
            surface,
            width,
            height,
            left: 0,
            top: 0,
            monitor_count: 1,
            has_frame: true,
            is_pattern: true,
            pattern_frame: 0,
            last_desktop_check: Instant::now(),
        })
    }

    fn create_duplication(
        d3d: &D3dContext,
        monitor_idx: u8,
    ) -> io::Result<(IDXGIOutputDuplication, u32, u32, i32, i32, u8)> {
        unsafe {
            let dxgi_dev: IDXGIDevice = d3d
                .device
                .cast()
                .map_err(|e| win_err("IDXGIDevice cast", e))?;
            let adapter: IDXGIAdapter = dxgi_dev
                .GetAdapter()
                .map_err(|e| win_err("GetAdapter", e))?;

            let monitors = Self::list_monitors(d3d)?;
            let monitor_count = monitors.len().max(1) as u8;
            let chosen = if (monitor_idx as usize) < monitors.len() {
                monitor_idx as u32
            } else {
                0
            };

            let output = adapter
                .EnumOutputs(chosen)
                .map_err(|e| win_err("EnumOutputs", e))?;
            let desc = output.GetDesc().map_err(|e| win_err("Output::GetDesc", e))?;
            let rect = desc.DesktopCoordinates;
            let width = (rect.right - rect.left).max(2) as u32;
            let height = (rect.bottom - rect.top).max(2) as u32;

            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| win_err("IDXGIOutput1 cast", e))?;
            let dupl = output1
                .DuplicateOutput(&d3d.device)
                .map_err(|e| win_err("DuplicateOutput", e))?;

            Ok((dupl, width, height, rect.left, rect.top, monitor_count))
        }
    }

    pub fn switch_monitor(&mut self, monitor_idx: u8) -> io::Result<(u32, u32, bool)> {
        self.monitor_idx = monitor_idx;
        self.recreate()
    }

    /// Rebuilds DXGI Desktop Duplication after desktop switches (`Default` <-> `Winlogon` / UAC),
    /// monitor switches, or mode changes. Drops the old duplication BEFORE recreating it and falls
    /// back to creating a fresh `D3dContext` if the previous device is bound to an old desktop.
    /// Returns `(width, height, d3d_recreated)`.
    pub fn recreate(&mut self) -> io::Result<(u32, u32, bool)> {
        if self.is_pattern {
            return Ok((self.width, self.height, false));
        }
        // Release previous duplication ownership FIRST so DuplicateOutput never hits E_ACCESSDENIED
        // against our own stale handle!
        self.dupl = None;
        let _ = sync_thread_to_input_desktop();
        self.last_desktop_check = Instant::now();

        let mut new_d3d: Option<D3dContext> = None;
        let (dupl, width, height, left, top, monitor_count) =
            match Self::create_duplication(&self.d3d, self.monitor_idx) {
                Ok(ok) => ok,
                Err(_) => {
                    let fresh = D3dContext::new()?;
                    let ok = Self::create_duplication(&fresh, self.monitor_idx)?;
                    new_d3d = Some(fresh);
                    ok
                }
            };
        let d3d_recreated = new_d3d.is_some();
        let target_d3d = new_d3d.as_ref().unwrap_or(&self.d3d);
        let new_surface = if d3d_recreated || width != self.width || height != self.height {
            Some(target_d3d.create_bgra_texture(width, height)?)
        } else {
            None
        };

        // Commit all state atomically only after both duplication and surface succeed.
        if let Some(fresh) = new_d3d {
            self.d3d = fresh;
        }
        if let Some(surf) = new_surface {
            self.surface = surf;
        }
        self.dupl = Some(dupl);
        self.width = width;
        self.height = height;
        self.left = left;
        self.top = top;
        self.monitor_count = monitor_count;
        self.has_frame = false;
        Ok((width, height, d3d_recreated))
    }

    pub fn d3d(&self) -> &D3dContext {
        &self.d3d
    }

    pub fn surface(&self) -> &ID3D11Texture2D {
        &self.surface
    }

    pub fn has_frame(&self) -> bool {
        self.has_frame
    }

    pub fn monitor_index(&self) -> u8 {
        self.monitor_idx
    }

    /// Acquires the next desktop frame on GPU. Immediately copies the GPU texture and releases
    /// DXGI ownership so DWM never stalls.
    pub fn acquire(&mut self, timeout_ms: u32) -> io::Result<CaptureStatus> {
        if self.is_pattern {
            // Animated moving GPU bar pattern (zero CPU copy after UpdateSubresource on small strip).
            self.pattern_frame = self.pattern_frame.wrapping_add(1);
            let bar_w = 64u32.min(self.width);
            let x = (self.pattern_frame * 16) % self.width.saturating_sub(bar_w).max(1);
            let color: [u8; 4] = [
                ((self.pattern_frame * 5) & 0xFF) as u8,
                ((self.pattern_frame * 11 + 80) & 0xFF) as u8,
                ((self.pattern_frame * 3 + 160) & 0xFF) as u8,
                255,
            ];
            let strip = vec![u32::from_ne_bytes(color); (bar_w * 64) as usize];
            let box_rect = windows::Win32::Graphics::Direct3D11::D3D11_BOX {
                left: x,
                top: 120,
                front: 0,
                right: x + bar_w,
                bottom: 184.min(self.height),
                back: 1,
            };
            unsafe {
                self.d3d.context.UpdateSubresource(
                    &self.surface,
                    0,
                    Some(&box_rect),
                    strip.as_ptr().cast(),
                    bar_w * 4,
                    0,
                );
            }
            return Ok(CaptureStatus::Frame {
                dirty_updated: true,
                accumulated_frames: 1,
            });
        }
        if self.dupl.is_none() {
            // Previous recreate() failed transiently during a desktop transition; recover DXGI now!
            let (w, h, d3d_recreated) = self.recreate()?;
            return Ok(CaptureStatus::Reset {
                width: w,
                height: h,
                d3d_recreated,
            });
        }
        let dupl = self.dupl.as_ref().unwrap();
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            let res = dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource);
            match res {
                Ok(()) => {
                    let dirty_updated =
                        info.AccumulatedFrames > 0 || info.TotalMetadataBufferSize > 0 || !self.has_frame;
                    if dirty_updated {
                        if let Some(res) = resource {
                            if let Ok(tex) = res.cast::<ID3D11Texture2D>() {
                                self.d3d.context.CopyResource(&self.surface, &tex);
                                self.has_frame = true;
                            }
                        }
                    }
                    let _ = dupl.ReleaseFrame();
                    if dirty_updated {
                        Ok(CaptureStatus::Frame {
                            dirty_updated: true,
                            accumulated_frames: info.AccumulatedFrames,
                        })
                    } else {
                        // Pointer-only update (viewer renders local cursor, so skip video frame!)
                        Ok(CaptureStatus::NoChange)
                    }
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    // Periodically detect silent desktop transitions (e.g. LockApp Default <->
                    // Winlogon secure desktop) even when DXGI returns WAIT_TIMEOUT instead of ACCESS_LOST.
                    if self.last_desktop_check.elapsed() >= Duration::from_millis(250) {
                        self.last_desktop_check = Instant::now();
                        if sync_thread_to_input_desktop() {
                            let (w, h, d3d_recreated) = self.recreate()?;
                            return Ok(CaptureStatus::Reset {
                                width: w,
                                height: h,
                                d3d_recreated,
                            });
                        }
                    }
                    Ok(CaptureStatus::NoChange)
                }
                Err(e)
                    if e.code() == DXGI_ERROR_ACCESS_LOST
                        || e.code() == DXGI_ERROR_INVALID_CALL =>
                {
                    let (w, h, d3d_recreated) = self.recreate()?;
                    Ok(CaptureStatus::Reset {
                        width: w,
                        height: h,
                        d3d_recreated,
                    })
                }
                Err(e) => Err(win_err("AcquireNextFrame", e)),
            }
        }
    }
}
