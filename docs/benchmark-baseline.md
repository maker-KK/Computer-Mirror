# Reference Baseline Benchmark Guide

## 1. Platform Notes (Windows ARM64 vs x64)

- Some third-party virtual display drivers (such as SudoVDA) currently ship **x64-only (`NTamd64`)** binaries and do not install on Windows ARM64 hosts.
- Computer Mirror v2.0 requires **no virtual display or virtual audio driver** and runs natively on both Windows x64 and Windows ARM64 (e.g., NVIDIA NVENC / AMD VCN / Intel QSV via Media Foundation Hardware MFTs) as well as macOS Apple Silicon (ScreenCaptureKit + VideoToolbox).
- For an apples-to-apples latency comparison on Windows hosts, compare against **Sunshine (native ARM64/x64 build with hardware encoder enabled)** paired with **Moonlight Qt (`Ctrl+Alt+Shift+S` stats overlay, D3D11VA hardware decode, V-Sync OFF)**.

---

## 2. Apples-to-Apples Measurement Protocol

Measure both setups over the **same network path** (Tailscale Direct or 5/6 GHz LAN), **1920×1200 or 1080p @ 60 fps**, **HEVC 20 Mbps**.

### A. Built-In Telemetry HUD (`Moonlight: Ctrl+Alt+Shift+S` vs `Computer Mirror v2: Ctrl+Shift+O`)

| Metric | Sunshine + Moonlight | Computer Mirror v2.0 (Native) | Target |
| --- | :---: | :---: | :---: |
| **Host Encoder** | Zero-Copy HW | Native D3D11 / SCK + HW Encoder (Zero-Copy) | Zero-Copy |
| **Viewer Decoder** | D3D11VA (Zero-Copy) | Native D3D11VA + Flip-Discard (`ALLOW_TEARING`) | Zero-Copy |
| **Host Capture + Encode (ms)** | *(measure)* | *(HUD `Enc ms`)* | **≤ 3–5 ms** |
| **Network RTT / 2 (ms)** | *(measure)* | *(HUD `Net ms`)* | **Same link** |
| **Client Decode + Render (ms)** | *(measure)* | *(HUD `Dec/Rnd ms`)* | **≤ 2–4 ms** |
| **Estimated Glass-to-Glass E2E (ms)** | *(measure)* | *(HUD `E2E ms`)* | **LAN ≤ 15 ms / WAN RTT+12 ms** |
| **5% Packet Loss Recovery** | 0-RTT FEC | GF(256) RS FEC (0-RTT) + instant PLI | **Zero stall** |
| **Dynamic Bitrate Change Freeze** | 0 ms | **0 ms** (`ICodecAPI` / `VTSessionSetProperty`) | **0 ms** |

### B. Automated Local GPU Loopback Benchmark

Run locally on any Windows host/viewer machine with a hardware GPU encoder/decoder:

```powershell
python bench/v2-benchmark.py target/release/mirror-host.exe target/release/mirror-viewer.exe hevc 5
```

On macOS Apple Silicon:

```sh
"$HOME/Applications/Computer Mirror.app/Contents/MacOS/ComputerMirrorHost" --bench-encode --codec hevc --seconds 5
```

### C. Practical Interactive Checklist

1. **Fast window drag & 60 fps scrolling/video**: verify smooth motion with zero micro-stutter.
2. **Real-time IME typing (Korean/CJK in VS Code / Notepad)**: verify live in-flight composition and shortcuts (`Ctrl+/`, `Ctrl+.`, `Shift+Drag`, `Ctrl+Wheel`, `Win+E`).
3. **High-speed wheel scrolling**: rapid scroll without input queueing lag.
4. **Large clipboard transfer (100 KB+ text & PNG screenshots)**: zero mouse/keyboard stall while transferring.
5. **Simultaneous file transfer (`CMF2` TCP 48762)**: upload/download a 100 MB+ file while video stays smoothly at 60 fps.

---

## 3. Dive Local Voice STT & Preemption Benchmarks (RTX Spark N1X, BF16 CUDA)

Measured across 19 local 16 kHz mono WAV clips (11 Korean + English code-switching commands, 1 two-second fan-hum silence clip, 1 real voice clip, and 6 fast/reverberant far-field noisy clips):

| Local STT Model | VRAM | Std Avg Latency (11 cmds) | `"멈춰"` Latency | Std Fair CER* | Hard Far-Field Avg | Hard Fair CER* | Silence Hallucination |
| --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **`CohereLabs/cohere-transcribe-2.0` (2B)** | 4,136 MiB | **261.8 ms** | **141.3 ms** | 0.99% | **259.1 ms** | **2.71%** | ✅ `""` (0%) |
| `openai/whisper-large-v3-turbo` | ~1.6 GiB | 450.8 ms | 390.8 ms | 0.45% | 450.7 ms | 4.99% | ❌ `"감사합니다."` |
| `Qwen/Qwen3-ASR-1.7B` | 3,893 MiB | 530.2 ms | 183.0 ms | 1.44% | 642.8 ms | 8.83% | ❌ `"그렇죠."` |
| `CohereLabs/cohere-transcribe-2.0-nano` (450M) | 896 MiB | 168.5 ms | 87.4 ms | 8.19% | 139.5 ms | 15.93% | ✅ `""` (0%) |

*\*Fair CER normalizes valid English/Hangul loanword spellings (`GitHub↔깃허브`, `VS↔브이에스`, `Agent-Venus↔에이전트 비너스`, `Skydive↔스카이다이브`).*

- **Dive Duplex Preemption E2E (isolated test harness):** `LiveSteer` **474 ms**, `ReplaceTask` **230 ms** (in-flight local LLM HTTP abort <100 ms).
- **CUA Local VLM (`Agent-Venus-35BA3B` NVFP4, `fast_budget=64` / `complex_budget=192`):** ~1.28 s warm structured action JSON (117.1 tok/s, 0.4 s TTFT, 0.0 px coordinate error).
- **Release Test Suite:** **122 / 122** `cargo test --release --locked` (`RUSTFLAGS="-D warnings"`).
