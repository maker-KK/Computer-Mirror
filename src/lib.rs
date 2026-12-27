//! Computer Mirror v2.0 — Ultra-low-latency native remote desktop engine.
//!
//! Full 4-platform cross-compatibility (Host & Viewer):
//! - Windows x64 & Windows ARM64 (DXGI + D3D11 + Media Foundation + WASAPI + Win32)
//! - macOS Apple Silicon & Intel (ScreenCaptureKit + VideoToolbox + AudioToolbox + AppKit)
//! - Ubuntu / Linux x64 & ARM64 (X11/Wayland Portal+PipeWire + libavcodec HW + PulseAudio + SDL2)
//!
//! Licensed under either of Apache License, Version 2.0 or MIT license at your option.

pub mod agent_ipc;
pub mod audio;
pub mod auth;
pub mod config;
pub mod desktop_ai;
pub mod dive_runtime;
pub mod fec;
pub mod fec_transport;
pub mod file_transfer;
pub mod gestures;
pub mod i18n;
pub mod instant_cmd;
pub mod mobile_ai;
pub mod mobile_ws;
pub mod overlay_win;
pub mod protocol;
pub mod rescue;
pub mod viewer_core;
pub mod voiceprint;

// Native v2 macOS Host & Viewer (ScreenCaptureKit + VideoToolbox + AudioToolbox + AppKit).
#[cfg(target_os = "macos")]
pub mod mac_host_v2;
#[cfg(target_os = "macos")]
pub mod mac_viewer;

// Native v2 Ubuntu/Linux Host & Viewer (X11/Wayland + libavcodec HW + PulseAudio + SDL2).
#[cfg(target_os = "linux")]
pub mod linux_host;
#[cfg(target_os = "linux")]
pub mod linux_rescue;
#[cfg(target_os = "linux")]
pub mod linux_viewer;

// Native v2 Windows Host & Viewer (DXGI + D3D11 + Media Foundation + WASAPI + Win32).
#[cfg(windows)]
pub mod win_audio;
#[cfg(windows)]
pub mod win_capture;
#[cfg(windows)]
pub mod win_clipboard;
#[cfg(windows)]
pub mod win_d3d;
#[cfg(windows)]
pub mod win_decoder;
#[cfg(windows)]
pub mod win_encoder;
#[cfg(windows)]
pub mod win_file_ui;
#[cfg(windows)]
pub mod win_host_ui;
#[cfg(windows)]
pub mod win_input;
#[cfg(windows)]
pub mod win_service;
#[cfg(windows)]
pub mod win_viewer;
