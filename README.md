# Computer Mirror v2.4

**English** | [한국어](README.ko.md)

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg)](#license)
[![Rust](https://img.shields.io/badge/rust-2021-orange.svg)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/platforms-Win%20x64%20%7C%20Win%20ARM64%20%7C%20macOS%20%7C%20Ubuntu%20%7C%20iOS-informational.svg)](#4x4-cross-platform-compatibility-matrix)

**Ultra-low-latency native remote desktop & zero-cloud local AI Computer-Use suite written in Rust — full 4×4 Host ↔ Viewer interoperability across Windows x64, Windows ARM64, macOS (Apple Silicon & Intel), and Ubuntu Linux (x64 & ARM64, Wayland & X11), plus iOS & Desktop AI voice control.**

Built directly on native OS GPU & media pipelines (**DXGI + Direct3D 11 + Media Foundation** on Windows, **ScreenCaptureKit + VideoToolbox + AudioToolbox + IOSurface** on macOS, **X11/Wayland Portal+PipeWire + in-process `libavcodec` NVENC/VA-API + PulseAudio + SDL2** on Ubuntu) with **zero `ffmpeg`/`mpv` subprocesses and zero virtual audio/display driver dependencies**.

---

## What's New in Dive (v2.4+ Duplex Voice & Local STT Update)

- **Preemptive Real-Time Voice Barge-In & 5-Way Duplex Intent Routing:** Interrupt or steer a running desktop agent mid-flight in Korean or English without waiting for the current VLM step to finish. Spoken utterances are classified into `Backchannel` (keep going), `Stop` (immediate safe halt), `ReplaceTask` (drop current goal & start new task), `LiveSteer` (inject highest-priority mid-flight correction), or `QueueNext` — backed by sub-100 ms abortable local LLM HTTP calls, a `steer_epoch` stale-action firewall, and speech-onset pause guards (`474 ms` LiveSteer / `230 ms` ReplaceTask E2E measured; **122 / 122** Rust release unit tests passing across all 4 OS targets).
- **A-B-A-B Window Oscillation Guard & 0 ms Instant Window-Raise Rules:** Detects repeating alternating window-focus loops (`A → B → A → B`) and aborts cleanly instead of looping, while direct open-window title matching and Korean raise phrases (`어사이드 올려`, `맨 위로 올려`) bring target windows to the foreground in **0 ms** with zero VLM round-trips.
- **CUA-Specialized Local VLM & Low-Reasoning Routing:** Supports local OpenAI-compatible CUA models such as `Agent-Venus-35BA3B` (NVFP4) with automatic low-reasoning budget tuning (`fast_budget=64`, `complex_budget=192`; ~1.28 s warm action JSON, 0.0 px coordinate error).
- **Recommended Local OpenAI HTTP STT — `Cohere Transcribe 2.0 (2B)`:** Point `asr_endpoint` in `desktop-ai.json` to any loopback OpenAI `/v1/audio/transcriptions` server (reference script included at [scripts/cohere_asr_server.py](scripts/cohere_asr_server.py)). In our 19-clip Korean + English code-switching & far-field noisy benchmark on RTX Spark N1X (BF16 CUDA), `CohereLabs/cohere-transcribe-2.0` beat Whisper-v3-Turbo and Qwen3-ASR-1.7B across speed, far-field accuracy, and silence hallucination (**0%**):

| Local STT Model (16 kHz WAV, BF16 CUDA) | VRAM | Avg Latency (11 cmds) | Urgent `"멈춰"` | Hard Far-Field Fair CER (6 noisy clips) | Silence / Fan Hum (`12_silence_hum`) |
| --- | :---: | :---: | :---: | :---: | :---: |
| **`CohereLabs/cohere-transcribe-2.0` (2B, Apache-2.0)** | ~4.0 GiB | **261.8 ms** (1.72× faster) | **141.3 ms** | **2.71%** (1st) | ✅ `""` (**0% hallucination**) |
| `openai/whisper-large-v3-turbo` | ~1.6 GiB | 450.8 ms | 390.8 ms | 4.99% | ❌ `"감사합니다."` |
| `Qwen/Qwen3-ASR-1.7B` | ~3.8 GiB | 530.2 ms | 183.0 ms | 8.83% | ❌ `"그렇죠."` |
| `CohereLabs/cohere-transcribe-2.0-nano` (450M) | ~0.9 GiB | 168.5 ms | 87.4 ms | 15.93% | ✅ `""` |

## What's New in v2.4 — Zero-Cloud Local AI Computer-Use (`mirror-ai` & `mirror-mobile` & iOS/macOS)

- **UIA Fast-Path + On-Demand Vision Hybrid Loop:** Persistent UTF-8 Windows UI Automation (`UiaWorker`) + direct OS tools (`search_files`, `open_path`, Start Menu `open_app`, `clipboard_read/write`) run before vision, falling back to live frame VLM only when needed.
- **Hands-Free Local Voice Control:** Continuous VAD voice pipeline supporting local WebSocket ASR (e.g., `Qwen3-ASR`) with zero-echo `GainNode(0)` Web Audio isolation — talk while watching your live 60 fps remote desktop without pressing Send.
- **3-Profile OpenAI-Compatible Local LLM Routing:** Switch between `smart`, `fast`, and `accurate` local LLM/VLM endpoints via CLI flags or environment variables (`CM_LLM_SMART_URL`, `CM_LLM_FAST_URL`, `CM_LLM_ACCURATE_URL`, `CM_LLM_API_KEY_FILE`, `CM_GATEWAY_URL`, `CM_ASR_ENDPOINT`).
- **State-Tracked Safe `STOP` Kill-Switch:** Tracks the exact mouse button bitmask and keys held by the agent so hitting `STOP` never fires phantom `MOUSEEVENTF_RIGHTUP` / `WM_CONTEXTMENU` popups.
- **Zero-PIN Private-VPN Owner Auto-Auth:** `mirror-mobile` verifies the identity header injected by your private VPN HTTPS reverse proxy against the local owner account (staying fail-closed HTTP 401 on unauthenticated access, with optional 6-digit PIN fallback).
- **English & Korean Localization (`en` / `ko`):** Automatic OS locale detection across Windows, macOS, Ubuntu, Web, and iOS — uses Korean on Korean OS locales and defaults to English on all other systems. Override anytime via `[viewer] language = "auto" | "en" | "ko"` in `computer-mirror.toml`, `CM_LANG=en|ko`, or the in-app language switchers (Windows Launcher pill, Desktop AI Settings, Mobile Web toggle, iOS Settings, and macOS AI Settings). Voice STT/TTS (`en-US` / `ko-KR`) and AI system prompts automatically follow the active language.
- **Native Mobile & Desktop Companions:** Includes `mirror-ai` (Windows/macOS/WebView), `mobile/macos/ComputerMirrorAI` (SwiftUI macOS app), and `mobile/ios/ComputerMirrorMobile` (native SwiftUI + Metal + Rust C-ABI `cm-ios-core` iOS app).

---

## 4×4 Cross-Platform Compatibility Matrix

Every platform speaks the exact same binary wire protocol (`CMV2` video + RS FEC, `CMA2` 48 kHz audio + XOR FEC, `CMC2` control + HMAC-SHA256 PSK, `CMF2` authenticated TCP file transfer). **Any of the 4 platforms can connect to any other:**

| Viewer \ Host | **Windows x64** | **Windows ARM64** | **macOS (M-series / Intel)** | **Ubuntu (x64 / ARM64)** |
| --- | :---: | :---: | :---: | :---: |
| **Windows x64** (`ComputerMirror.exe`) | ✅ Full | ✅ Full | ✅ Full | ✅ Full |
| **Windows ARM64** (`ComputerMirror.exe`) | ✅ Full | ✅ Full | ✅ Full | ✅ Full |
| **macOS** (`Computer Mirror Viewer.app`) | ✅ Full | ✅ Full | ✅ Full | ✅ Full |
| **Ubuntu** (`ComputerMirror`) | ✅ Full | ✅ Full | ✅ Full | ✅ Full |

### Platform Capabilities

| Platform | Host Engine | Viewer Engine |
| --- | --- | --- |
| **Windows x64 & ARM64** | `DXGI` Desktop Duplication → `D3D11VideoProcessor` → HW MFT (`NVENC`/`VCN`/`QSV`), `WASAPI` Loopback, `SendInput`, optional `SYSTEM` service (`Winlogon` lock-screen & UAC + Privacy Curtain) | `D3D11VA` Zero-Copy Decode → `FLIP_DISCARD` (`ALLOW_TEARING`), `WASAPI`, Win32 GUI Launcher (`+ Add`/`Edit`/`Delete`), Modeless File Manager & Drag & Drop |
| **macOS (Apple Silicon & Intel, 13+)** | `ScreenCaptureKit` (`IOSurface`) → `VideoToolbox` HW HEVC/H.264, `SCK` System Audio, `CGEvent` + `NSPasteboard`, Menu Bar App | `VideoToolbox` HW Decode → Zero-Copy `IOSurface` `CALayer`, `AudioToolbox` `AudioQueue`, Native AppKit Window + Host Picker, Finder Drag & Drop + Upload/Download |
| **Ubuntu Linux (x64 & ARM64)** | Wayland (`xdg-desktop-portal` RemoteDesktop + PipeWire) & X11 (`XShm` + `XRandR` + `XTest`), in-process `libavcodec` (`NVENC` → `VA-API` → `V4L2-M2M` → `libx264`/`libx265`), PulseAudio/PipeWire-Pulse `@DEFAULT_MONITOR@` | `libavcodec` (`VA-API` / low-delay multi-threaded) → `SDL2` GPU Window (native Wayland & X11), PulseAudio/PipeWire-Pulse Playback, `zenity`/CLI Launcher, Drag & Drop + `Ctrl+Shift+T` Upload |

---

## Key Features

- **Zero-Copy / Hardware-Accelerated Video:** End-to-end hardware pipelines with **0 ms in-place dynamic bitrate** and **0 ms instant PLI/IDR**.
- **0-RTT Loss Recovery:** Separate Video/Audio (`UDP 48760`) & Control (`UDP 48761`) sockets sized to 1220 B (Tailscale WireGuard MTU-safe) with **GF(256) Cauchy Reed-Solomon FEC**.
- **Native 48 kHz Stereo System Audio:** 5 ms `CMA2` packets + 1-of-4 XOR FEC + adaptive jitter buffer across Windows (`WASAPI`), macOS (`ScreenCaptureKit` / `AudioQueue`), and Ubuntu (`PulseAudio` / `PipeWire-Pulse`) — **zero virtual audio drivers**.
- **Bidirectional File Transfer (`CMF2`, `TCP 48762`):** Isolated from video UDP (zero video HoL blocking), 128-bit session-nonce authenticated, 64 KiB streaming, recursive folder transfer, FNV-1a integrity verification, atomic `.cm2part` writes, and **Drag & Drop** on Windows, macOS, and Ubuntu.
- **Physical ScanCode Input & Clipboard:** Preserves remote IME composition (Korean/CJK), modifier combos (`Ctrl+/`, `Shift+Drag`, `Win+E`), host-aware `Cmd`/`Ctrl` mapping on macOS, and event-driven clipboard sync.
- **Security by Default:** Private LAN (RFC 1918) + Tailscale (`100.64.0.0/10`) + loopback default boundary (public WAN blocked by default), optional zero-dependency **HMAC-SHA256 PSK authentication** with 270 s fail-closed replay cache, and fail-closed Windows `SYSTEM` service user impersonation.

---

## Architecture

```mermaid
flowchart LR
    subgraph Host["Host (Win x64/ARM64 · macOS · Ubuntu)"]
        Cap["DXGI / SCK / XShm / PipeWire"] --> Enc["HW Encoder (NVENC / VCN / VideoToolbox / VA-API)"]
        AudCap["WASAPI / SCK / PulseAudio (48 kHz)"] --> AudPkt["CMA2 Audio + XOR FEC"]
        Enc --> RS["GF(256) Reed-Solomon FEC (<=1220 B)"]
        InpRx["SendInput / CGEvent / XTest / Portal"]
        FileSrv["CMF2 File Server"]
    end

    subgraph Net["Private LAN / Tailscale / WireGuard"]
        U1["UDP 48760 (CMV2 Video + CMA2 Audio)"]
        U2["UDP 48761 (CMC2 Control + HMAC-SHA256 PSK)"]
        T1["TCP 48762 (CMF2 File Transfer)"]
    end

    subgraph Viewer["Viewer (Win x64/ARM64 · macOS · Ubuntu)"]
        FecRx["RS FEC Reassembler + Demux"] --> Dec["D3D11VA / VideoToolbox / libavcodec"]
        Dec --> Swap["D3D11 Flip-Discard / IOSurface CALayer / SDL2"]
        AudPlay["WASAPI / AudioQueue / PulseAudio"]
        UI["Input + HUD + Drag & Drop File Transfer"]
    end

    RS --> U1 --> FecRx
    AudPkt --> U1
    FecRx --> AudPlay
    UI <--> U2 <--> InpRx
    UI <--> T1 <--> FileSrv
```

---

## Measured Loopback Benchmarks

Verified via `bench/v2-benchmark.py` (real encode → UDP + GF(256) RS FEC → decode):

| Platform | Codec | Encoder | Decoder | Measured FPS | Encode | Decode | RTT |
| --- | :---: | --- | --- | :---: | :---: | :---: | :---: |
| **Windows ARM64** (RTX N1X Blackwell) | HEVC 1080p | `NVIDIA HEVC Encoder MFT` | `HEVCVideoExtension (D3D11VA)` | **59.6 fps** | 10.6 ms | **0.35 ms** | 0.49 ms |
| **macOS Apple Silicon** (M4) | HEVC 1200p | `Apple VideoToolbox HEVC (HW)` | `Apple VideoToolbox HEVC (HW)` | **59.5 fps** | **6.31 ms** | **2.72 ms** | 0.53 ms |
| **Ubuntu 24.04** (ARM64 + NVENC) | HEVC 720p | `Linux hevc_nvenc` | `libavcodec HEVC (SW)` | **59.5 fps** | **4.67 ms** | 4.34 ms | 0.59 ms |
| **Ubuntu 24.04** (ARM64 + NVENC) | H.264 720p | `Linux h264_nvenc` | `libavcodec H.264 (SW)` | **59.5 fps** | **4.68 ms** | 5.70 ms | 0.60 ms |

---

## Quick Start & Building from Source

### 1. Windows (x64 & ARM64)

```powershell
# Build both Host (ComputerMirrorHost.exe) and Viewer (ComputerMirror.exe)
powershell -ExecutionPolicy Bypass -File packaging/build-windows.ps1 -Arch native -Zip
# Or target x64 / arm64 explicitly:
powershell -ExecutionPolicy Bypass -File packaging/build-windows.ps1 -Arch x64 -Zip
```

- **Host (Tray Mode):** Double-click `ComputerMirrorHost.exe` (emergency privacy curtain hotkey: `Ctrl+Alt+Shift+P`).
- **Host (Recommended `SYSTEM` Service — Lock-Screen `Winlogon` + UAC):** Run in an elevated Administrator PowerShell:
  ```powershell
  powershell -ExecutionPolicy Bypass -File packaging/install-windows-service.ps1
  ```
  > If you connect over **Tailscale**, `install-windows-service.ps1` automatically enables Tailscale Unattended Mode (`tailscale set --unattended`, `ForceDaemon=true`) so the host comes online immediately after a reboot before initial Windows sign-in.
- **Viewer:** Launch `ComputerMirror.exe` and click **`+ Add Host`** (or switch `EN` / `한국어` in the top-right pill) to register any Windows, macOS, or Ubuntu host.

### 2. macOS (Apple Silicon & Intel, macOS 13.0+)

```sh
# Builds BOTH "Computer Mirror.app" (Host) and "Computer Mirror Viewer.app" (Viewer) into ~/Applications
sh packaging/build-host-macos.sh
# Verify hardware encoders & permissions:
"$HOME/Applications/Computer Mirror.app/Contents/MacOS/ComputerMirrorHost" --probe-hw
```

- **Host:** Open `~/Applications/Computer Mirror.app` and grant **Screen Recording** & **Accessibility** in *System Settings → Privacy & Security*.
- **Viewer:** Open `~/Applications/Computer Mirror Viewer.app`, pick a host (or `+ Add Host`), and connect! Drop files from Finder onto the viewer window to upload directly.

### 3. Ubuntu Linux (22.04 / 24.04, x64 & ARM64, Wayland & X11)

```sh
# Install native build & runtime libraries
sudo apt-get update && sudo apt-get install -y \
  build-essential pkg-config \
  libavcodec-dev libavutil-dev libswscale-dev \
  libx11-dev libxext-dev libxtst-dev libxrandr-dev libxfixes-dev \
  libpulse-dev libsdl2-dev libpipewire-0.3-dev libdbus-1-dev zenity

# Build Host (ComputerMirrorHost) & Viewer (ComputerMirror)
sh packaging/build-ubuntu.sh

# Run Host (auto-uses Wayland RemoteDesktop/PipeWire portal on Wayland, or XShm+XTest on X11)
./dist/Computer-Mirror-Ubuntu-*/ComputerMirrorHost

# Run Viewer (opens GTK zenity host picker, or pass --host <IP>)
./dist/Computer-Mirror-Ubuntu-*/ComputerMirror
```

---

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `F8` | Toggle input control / view-only mode |
| `F9` *(Windows)* | Smart aspect-ratio window fit (zero black bars) |
| `F10` / `Ctrl+Shift+B` *(Windows)* | Show / hide top toolbar |
| `F11` / `Ctrl+Alt+F` | Toggle fullscreen *(Windows: move cursor to the top-left corner to reveal the floating host-switcher toolbar)* |
| `Ctrl+,` *(Windows)* | Open Preferences modal |
| `Ctrl+Shift+T` | File Transfer (File Manager on Windows; Upload picker on macOS/Ubuntu; Drag & Drop works on all 3 OSes) |
| `Ctrl+Shift+A` | Toggle remote audio on / mute |
| `Ctrl+Shift+O` | Toggle live telemetry HUD (`Enc / Net / Dec / E2E ms`, `FPS`, `FEC`) |
| `Ctrl+Shift+M` | Cycle remote monitors |
| `Ctrl+Alt+\`` *(macOS: `Ctrl+Opt+\``)* | **Software KVM**: instant ping-pong toggle with the previously viewed host (without locking it, plus automatic cross-host clipboard sync) |
| `Ctrl+Alt+1` .. `9` *(macOS: `Ctrl+Opt+1..9`)* | **Software KVM**: jump directly to configured host `#1`..`#9` in `computer-mirror.toml` |
| `Ctrl+Alt+[` / `Ctrl+Alt+]` *(macOS: `Ctrl+Opt+[/]`)* | **Software KVM**: cycle previous / next configured host |
| `Alt+=` / `Alt+-` / `Alt+0` *(Windows)* | Zoom in / out / reset up to 400% (`Alt+Left Drag` to pan) |
| `Ctrl+Alt+Shift+P` *(Windows Host)* | Emergency dismiss for Privacy Curtain |

---

## Configuration & Security

Configuration is loaded from the first existing `computer-mirror.toml`:
1. User config directory: `%APPDATA%\ComputerMirror\` (Windows), `~/Library/Application Support/ComputerMirror/` (macOS), `~/.config/computer-mirror/` (Ubuntu/Linux)
2. Executable directory (`<exe_dir>/computer-mirror.toml`)
3. Windows Service config: `%ProgramData%\ComputerMirror\computer-mirror.toml` (ACL restricted to `SYSTEM` & `Administrators`)

See [packaging/computer-mirror.example.toml](packaging/computer-mirror.example.toml) for all options and [SECURITY.md](SECURITY.md) for the complete security model.

### Language Selection (English & Korean)

Computer Mirror automatically follows your OS display language (Korean on Korean OS locales; English by default on all other locales). You can also switch languages explicitly:

- **Config file (`computer-mirror.toml`):** Set `language = "auto"`, `"en"`, or `"ko"` under `[viewer]`.
- **Environment variable:** Set `CM_LANG=en` or `CM_LANG=ko` (or `COMPUTER_MIRROR_LANG`).
- **In-App Controls:**
  - **Windows Launcher:** Click the top-right `EN` / `한국어` pill.
  - **Desktop AI (`mirror-ai`):** Open **Settings → Language**.
  - **Mobile Web (`mirror-mobile`):** Tap the `EN` / `한국어` button in the top bar or login card.
  - **iOS (`ComputerMirrorMobile`) & macOS (`ComputerMirrorAI`):** Open **Settings → Language** (`Auto / English / 한국어`).

> **Security Tip:** On multi-user machines, configure your shared PSK via `COMPUTER_MIRROR_PSK` or a restricted `computer-mirror.toml` rather than `--psk` on the command line (CLI arguments are visible in local process listings). Always run over **Tailscale / WireGuard** across untrusted networks.

---

## Testing & Contributing

```sh
cargo test --release --locked
python3 bench/v2-benchmark.py target/release/mirror-host target/release/mirror-viewer hevc 5
```

See [docs/benchmark-baseline.md](docs/benchmark-baseline.md) and [CONTRIBUTING.md](CONTRIBUTING.md).

---

## License

Dual-licensed under either of:

- **MIT License** ([LICENSE-MIT](LICENSE-MIT))
- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE))

at your option.

## Support

If this project saved you time or helped your workflow, consider buying me a coffee!

<a href="https://buymeacoffee.com/ssoka" target="_blank"><img src="https://cdn.buymeacoffee.com/buttons/v2/default-yellow.png" alt="Buy Me A Coffee" height="45"></a>
