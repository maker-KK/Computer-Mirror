# Computer Mirror v2.4

[English](README.md) | **한국어**

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg)](#라이선스)
[![Rust](https://img.shields.io/badge/rust-2021-orange.svg)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/platforms-Win%20x64%20%7C%20Win%20ARM64%20%7C%20macOS%20%7C%20Ubuntu%20%7C%20iOS-informational.svg)](#4x4-전-플랫폼-호환-매트릭스)

**순수 Rust 기반 초저지연 네이티브 원격 데스크톱 & 제로클라우드 로컬 AI Computer-Use — Windows x64/ARM64, macOS, Ubuntu Linux(Wayland/X11) 4×4 전 조합 호환 + iOS·데스크탑 로컬 음성 원격 제어!**

`ffmpeg`/`mpv` 외부 프로세스 실행이나 가상 오디오/디스플레이 드라이버 없이 각 OS의 네이티브 GPU·미디어 파이프라인(**Windows DXGI+D3D11+Media Foundation**, **macOS ScreenCaptureKit+VideoToolbox+AudioToolbox+IOSurface**, **Ubuntu X11/Wayland Portal+PipeWire+인프로세스 `libavcodec` NVENC/VA-API+PulseAudio+SDL2**)을 직접 구동합니다.

---

## 최신 Dive 업데이트 (v2.4+ 실시간 음성 인터럽트 · CUA · 로컬 STT 실측)

- **실시간 한국어 음성 끼어들기(Barge-In) & 5-Way 듀플렉스 라우팅:** 에이전트가 화면을 조작하는 도중에도 턴 종료를 기다리지 않고 말로 즉시 개입할 수 있습니다. 발화 의도를 `Backchannel`(계속 진행) · `Stop`(즉시 안전 정지) · `ReplaceTask`(작업 즉시 교체) · `LiveSteer`(실행 중 방향 수정) · `QueueNext`(다음 작업 대기열) 5갈래로 분류하며, 100 ms 이내 진행 중 로컬 LLM HTTP 요청 중단, `steer_epoch` 구(舊) 액션 방화벽, 발화 시작 감지 선제 대기 가드까지 결합했습니다(실측 `LiveSteer 474 ms` / `ReplaceTask 230 ms`, Rust 릴리스 테스트 **122 / 122** 전 OS 통과).
- **A-B-A-B 창 진동(Oscillation) 탈출 가드 & 0 ms 한국어 창 올리기 규칙:** 두 창을 번갈아 포커스하는 무한 루프(`A → B → A → B`)를 자동 감지해 중단하며, `"어사이드 올려"` · `"맨 위로 올려"` 등 열린 창 직접 매칭 명령은 VLM 왕복 없이 **0 ms**로 즉시 실행합니다.
- **CUA 특화 로컬 VLM 저추론 예산 라우팅:** `Agent-Venus-35BA3B` (NVFP4) 등 로컬 CUA 모델에 맞춰 경량/복합 추론 예산(`fast_budget=64`, `complex_budget=192`)을 자동 조절합니다(웜 클릭 JSON ~1.28초, 좌표 오차 0.0 px).
- **추천 로컬 OpenAI HTTP STT — `Cohere Transcribe 2.0 (2B)`:** `desktop-ai.json`의 `asr_endpoint`를 로컬 OpenAI `/v1/audio/transcriptions` 서버에 연결할 수 있으며, 바로 띄워 쓸 수 있는 루프백 전용 보안 서버 스크립트([scripts/cohere_asr_server.py](scripts/cohere_asr_server.py))를 포함했습니다. RTX Spark N1X(BF16 CUDA) 19개 클립(표준 한영 혼용 11개 + 무음 팬 소음 + 원거리·빠른 발화·잔향 소음 하드 6개) 실측에서 `Cohere Transcribe 2.0`이 속도·원거리 정확도·무음 환각 차단 모두 1위를 기록했습니다.

| 로컬 STT 모델 (16 kHz WAV, BF16 CUDA) | VRAM | 표준 평균 지연 (11문장) | 긴급 `"멈춰"` | 원거리 하드 공정 CER (6문장) | 무음/팬 소음 (`12_silence_hum`) |
| --- | :---: | :---: | :---: | :---: | :---: |
| **`CohereLabs/cohere-transcribe-2.0` (2B, Apache-2.0)** | ~4.0 GiB | **261.8 ms** (1.72× 빠름) | **141.3 ms** | **2.71%** (1위) | ✅ `""` (**환각 0%**) |
| `openai/whisper-large-v3-turbo` | ~1.6 GiB | 450.8 ms | 390.8 ms | 4.99% | ❌ `"감사합니다."` |
| `Qwen/Qwen3-ASR-1.7B` | ~3.8 GiB | 530.2 ms | 183.0 ms | 8.83% | ❌ `"그렇죠."` |
| `CohereLabs/cohere-transcribe-2.0-nano` (450M) | ~0.9 GiB | 168.5 ms | 87.4 ms | 15.93% | ✅ `""` |

## v2.4 신규 기능 — 제로클라우드 로컬 AI Computer-Use (`mirror-ai` · `mirror-mobile` · iOS/macOS)

- **상주 UIA 고속 경로 + 온디맨드 비전 하이브리드:** 영속 UTF-8 Windows UIA 워커(`UiaWorker`)와 네이티브 OS 도구(`search_files`, `open_path`, `open_app`, `clipboard`)를 우선 실행하고, 화면 해석이 필요할 때만 실시간 프레임 비전을 호출합니다.
- **전송 버튼 없는 로컬 연속 음성 제어:** 로컬 WebSocket ASR(`Qwen3-ASR` 등) 연동 + `GainNode(0)` 무에코 격리 VAD 파이프라인으로 60fps 실시간 화면을 보며 말로 바로 PC를 조작합니다.
- **로컬 3-프로필 LLM 라우팅:** `smart` / `fast` / `accurate` 로컬 OpenAI 호환 서버를 CLI 옵션 또는 환경 변수(`CM_LLM_SMART_URL`, `CM_LLM_FAST_URL`, `CM_LLM_ACCURATE_URL`, `CM_LLM_API_KEY_FILE`, `CM_GATEWAY_URL`, `CM_ASR_ENDPOINT`)로 자유롭게 연결합니다.
- **유령 우클릭 없는 상태 추적형 `STOP` 킬스위치:** AI가 실제로 누르고 있던 마우스 버튼 비트마스크와 키만 선별 해제해 `STOP` 시 `WM_CONTEXTMENU` 팝업이 뜨지 않습니다.
- **사설 VPN 소유자 기반 무PIN 자동 인증:** 사설 VPN HTTPS 리버스 프록시가 주입한 인증 사용자 헤더와 로컬 소유자 계정을 대조해 PIN 없이 바로 연결하며, 비인가 직접 접속은 HTTP 401(Fail-Closed)로 차단합니다.
- **영어·한국어 다국어 지원 (`en` / `ko`):** Windows·macOS·Ubuntu·웹·iOS 전 플랫폼에서 OS 표시 언어를 자동 감지합니다(한국어 OS에서는 한국어, 그 외 모든 OS에서는 영어 기본 적용). `computer-mirror.toml`의 `[viewer] language = "auto" | "en" | "ko"`, `CM_LANG=en|ko` 환경 변수, 또는 각 앱의 언어 전환 메뉴(Windows 런처 상단 토글, Desktop AI 설정, 모바일 웹 토글, iOS/macOS 설정)에서 즉시 전환할 수 있으며 음성 인식(STT)/음성 출력(TTS)과 AI 시스템 프롬프트도 함께 전환됩니다.
- **네이티브 모바일·데스크탑 앱 포함:** `mirror-ai`(Windows/macOS), `mobile/macos/ComputerMirrorAI`(SwiftUI macOS), `mobile/ios/ComputerMirrorMobile`(SwiftUI + Metal + Rust C-ABI `cm-ios-core` iOS).

---

## 4×4 전 플랫폼 호환 매트릭스

4개 플랫폼 모두 완전히 동일한 바이너리 프로토콜(`CMV2` 영상 + RS FEC, `CMA2` 48 kHz 오디오 + XOR FEC, `CMC2` 제어 + HMAC-SHA256 PSK, `CMF2` 인증 TCP 파일 전송)을 사용하므로 **어떤 OS에서든 어떤 OS로 자유롭게 연결**할 수 있습니다.

| 뷰어 \ 호스트 | **Windows x64** | **Windows ARM64** | **macOS (Apple Silicon / Intel)** | **Ubuntu (x64 / ARM64)** |
| --- | :---: | :---: | :---: | :---: |
| **Windows x64** (`ComputerMirror.exe`) | ✅ 지원 | ✅ 지원 | ✅ 지원 | ✅ 지원 |
| **Windows ARM64** (`ComputerMirror.exe`) | ✅ 지원 | ✅ 지원 | ✅ 지원 | ✅ 지원 |
| **macOS** (`Computer Mirror Viewer.app`) | ✅ 지원 | ✅ 지원 | ✅ 지원 | ✅ 지원 |
| **Ubuntu** (`ComputerMirror`) | ✅ 지원 | ✅ 지원 | ✅ 지원 | ✅ 지원 |

### 플랫폼별 네이티브 파이프라인

| 플랫폼 | 호스트 엔진 (`mirror-host`) | 뷰어 엔진 (`mirror-viewer`) |
| --- | --- | --- |
| **Windows x64 & ARM64** | `DXGI` Desktop Duplication → `D3D11VideoProcessor` → HW MFT(`NVENC`/`VCN`/`QSV`), `WASAPI` 루프백, `SendInput`, `SYSTEM` 서비스(`Winlogon` 잠금화면 로그인·UAC·프라이버시 블랙스크린) | `D3D11VA` Zero-Copy 디코드 → `FLIP_DISCARD`(`ALLOW_TEARING`), `WASAPI`, Win32 GUI 런처(`+ 추가`/`편집`/`삭제`), 양방향 파일 매니저 & 드래그앤드랍 |
| **macOS (Apple Silicon & Intel, 13+)** | `ScreenCaptureKit`(`IOSurface`) → `VideoToolbox` HW HEVC/H.264, `SCK` 시스템 오디오, `CGEvent` + `NSPasteboard`, 메뉴 바 앱 | `VideoToolbox` HW 디코드 → Zero-Copy `IOSurface` `CALayer`, `AudioToolbox` `AudioQueue`, 네이티브 AppKit 창 & 호스트 선택기, Finder 드래그앤드랍 & 파일 송수신 |
| **Ubuntu Linux (x64 & ARM64)** | Wayland(`xdg-desktop-portal` RemoteDesktop + PipeWire) & X11(`XShm` + `XRandR` + `XTest`), 인프로세스 `libavcodec`(`NVENC` → `VA-API` → `V4L2-M2M` → `libx264`/`libx265`), PulseAudio/PipeWire-Pulse `@DEFAULT_MONITOR@` | `libavcodec`(`VA-API` / 초저지연 멀티스레드) → `SDL2` GPU 창(Wayland/X11 네이티브), PulseAudio/PipeWire-Pulse 재생, `zenity`/CLI 런처, 드래그앤드랍 & `Ctrl+Shift+T` 업로드 |

---

## 실측 루프백 벤치마크

`bench/v2-benchmark.py` 실측 결과 (실제 인코딩 → UDP + GF(256) RS FEC → 디코딩):

| 플랫폼 | 코덱 | 인코더 | 디코더 | 실측 FPS | 인코딩 | 디코딩 | RTT |
| --- | :---: | --- | --- | :---: | :---: | :---: | :---: |
| **Windows ARM64** (RTX N1X) | HEVC 1080p | `NVIDIA HEVC Encoder MFT` | `HEVCVideoExtension (D3D11VA)` | **59.6 fps** | 10.6 ms | **0.35 ms** | 0.49 ms |
| **macOS Apple Silicon** (M4) | HEVC 1200p | `Apple VideoToolbox HEVC (HW)` | `Apple VideoToolbox HEVC (HW)` | **59.5 fps** | **6.31 ms** | **2.72 ms** | 0.53 ms |
| **Ubuntu 24.04** (ARM64 + NVENC) | HEVC 720p | `Linux hevc_nvenc` | `libavcodec HEVC (SW)` | **59.5 fps** | **4.67 ms** | 4.34 ms | 0.59 ms |
| **Ubuntu 24.04** (ARM64 + NVENC) | H.264 720p | `Linux h264_nvenc` | `libavcodec H.264 (SW)` | **59.5 fps** | **4.68 ms** | 5.70 ms | 0.60 ms |

---

## 빠른 시작 및 소스 빌드

### 1. Windows (x64 & ARM64)

```powershell
# 호스트(ComputerMirrorHost.exe) + 뷰어(ComputerMirror.exe) 패키지 빌드
powershell -ExecutionPolicy Bypass -File packaging/build-windows.ps1 -Arch native -Zip
# 특정 아키텍처 지정: -Arch x64 또는 -Arch arm64
powershell -ExecutionPolicy Bypass -File packaging/build-windows.ps1 -Arch x64 -Zip
```

- **호스트 (트레이 모드):** `ComputerMirrorHost.exe` 실행 (긴급 프라이버시 커튼 해제: `Ctrl+Alt+Shift+P`).
- **호스트 (`SYSTEM` 서비스 권장 — 잠금 화면 로그인 & UAC 지원):** 관리자 PowerShell에서 실행:
  ```powershell
  powershell -ExecutionPolicy Bypass -File packaging/install-windows-service.ps1
  ```
  > **Tailscale**로 원격 접속하는 경우, `install-windows-service.ps1`이 Tailscale 무인 모드(`tailscale set --unattended`, `ForceDaemon=true`)를 자동으로 활성화해 재부팅 후 초기 Windows 로그인 전에도 즉시 원격 접속할 수 있도록 설정합니다.
- **뷰어:** `ComputerMirror.exe` 실행 후 **`+ 호스트 추가`**로 Windows / macOS / Ubuntu 호스트 IP를 등록해 바로 연결합니다.

### 2. macOS (Apple Silicon & Intel, macOS 13.0+)

```sh
# ~/Applications 에 호스트("Computer Mirror.app") + 뷰어("Computer Mirror Viewer.app") 동시 빌드
sh packaging/build-host-macos.sh
# 하드웨어 인코더 및 권한 점검:
"$HOME/Applications/Computer Mirror.app/Contents/MacOS/ComputerMirrorHost" --probe-hw
```

- **호스트:** `~/Applications/Computer Mirror.app` 실행 후 *시스템 설정 → 개인정보 보호 및 보안*에서 **화면 기록**과 **손쉬운 사용** 권한을 허용합니다.
- **뷰어:** `~/Applications/Computer Mirror Viewer.app`을 실행해 호스트를 선택(또는 `+ Add Host`)하고 연결합니다. Finder에서 파일을 뷰어 창으로 끌어다 놓으면 즉시 원격 PC로 전송됩니다.

### 3. Ubuntu Linux (22.04 / 24.04, x64 & ARM64, Wayland & X11)

```sh
# 필수 네이티브 라이브러리 설치
sudo apt-get update && sudo apt-get install -y \
  build-essential pkg-config \
  libavcodec-dev libavutil-dev libswscale-dev \
  libx11-dev libxext-dev libxtst-dev libxrandr-dev libxfixes-dev \
  libpulse-dev libsdl2-dev libpipewire-0.3-dev libdbus-1-dev zenity

# 호스트(ComputerMirrorHost) + 뷰어(ComputerMirror) 빌드
sh packaging/build-ubuntu.sh

# 호스트 실행 (Wayland 세션은 Portal+PipeWire 자동 사용, X11은 XShm+XTest 자동 사용)
./dist/Computer-Mirror-Ubuntu-*/ComputerMirrorHost

# 뷰어 실행 (GTK zenity 런처 또는 --host <IP>)
./dist/Computer-Mirror-Ubuntu-*/ComputerMirror
```

---

## 단축키

| 단축키 | 기능 |
| --- | --- |
| `F8` | 조작 모드 / 보기 전용 전환 |
| `F9` *(Windows)* | 적정 창 맞춤 (검은 여백 0) |
| `F10` / `Ctrl+Shift+B` *(Windows)* | 상단 바 숨기기 / 보이기 |
| `F11` / `Ctrl+Alt+F` | 전체 화면 전환 *(Windows: 마우스를 좌상단 모서리에 갖다 대면 호스트 전환 상단바가 자동 표시됩니다)* |
| `Ctrl+,` *(Windows)* | 환경설정 모달 |
| `Ctrl+Shift+T` | 양방향 파일 전송 (Windows 파일 매니저 / macOS·Ubuntu 업로드 선택기, 3개 OS 모두 드래그앤드랍 지원) |
| `Ctrl+Shift+A` | 원격 오디오 켜기 / 음소거 |
| `Ctrl+Shift+O` | 실시간 성능·지연 HUD (`Enc / Net / Dec / E2E ms`, `FPS`, `FEC`) |
| `Ctrl+Shift+M` | 원격 다중 모니터 전환 |
| `Ctrl+Alt+\`` *(macOS: `Ctrl+Opt+\``)* | **소프트웨어 KVM**: 직전 호스트와 즉시 왕복 전환 (화면 잠금 없이 전환 + 클립보드 자동 동기화) |
| `Ctrl+Alt+1` .. `9` *(macOS: `Ctrl+Opt+1..9`)* | **소프트웨어 KVM**: `computer-mirror.toml`의 `#1`..`#9` 호스트로 즉시 점프 (자기 자신 PC는 자동 숨김) |
| `Ctrl+Alt+[` / `Ctrl+Alt+]` *(macOS: `Ctrl+Opt+[/]`)* | **소프트웨어 KVM**: 이전 / 다음 호스트 순환 전환 |
| `한/영` *(Windows → macOS)* | macOS 입력 소스(한글/영문) 자동 전환 |
| `Alt+=` / `Alt+-` / `Alt+0` *(Windows)* | 최대 400% 확대 / 축소 / 초기화 (`Alt+좌클릭 드래그` 패닝) |
| `Ctrl+Alt+Shift+P` *(Windows 호스트)* | Windows 프라이버시 블랙 스크린 긴급 해제 |

---

## 언어 설정 (영어 · 한국어)

Computer Mirror는 실행 시 OS 표시 언어를 자동으로 감지합니다(한국어 OS → 한국어, 비한국어 OS → 영어 기본값). 필요에 따라 아래 방법으로 언어를 직접 지정할 수도 있습니다:

- **설정 파일 (`computer-mirror.toml`):** `[viewer]` 섹션에 `language = "auto" | "en" | "ko"` 지정
- **환경 변수:** `CM_LANG=en` 또는 `CM_LANG=ko` (또는 `COMPUTER_MIRROR_LANG`)
- **앱 내 즉시 전환:**
  - **Windows 런처:** 우측 상단 `EN` / `한국어` 버튼 클릭
  - **Desktop AI (`mirror-ai`):** **설정 → 언어** 선택
  - **모바일 웹 (`mirror-mobile`):** 상단 바 또는 로그인 화면의 `EN` / `한국어` 토글
  - **iOS (`ComputerMirrorMobile`) · macOS (`ComputerMirrorAI`):** **설정 → 언어** (`자동 / English / 한국어`)

---

## 보안 모델

- **안전한 기본 네트워크 경계:** `allowed_peers = []` 기본 상태에서는 루프백, 사설 LAN(RFC 1918), 링크로컬, Tailscale/CGNAT(`100.64.0.0/10`) 대역만 허용하며 **공인 WAN IP는 차단**합니다.
- **HMAC-SHA256 PSK 인증 (`auth_psk`):** 호스트와 뷰어에 동일한 비밀번호를 설정하면 270초 fail-closed 리플레이 캐시 + ±120초 타임스탬프 + 128-bit 솔트로 핸드셰이크를 보호합니다.
- **다중 사용자 환경 주의:** CLI `--psk` 인자는 로컬 프로세스 목록에 보일 수 있으므로 `COMPUTER_MIRROR_PSK` 환경변수 또는 권한이 제한된 `computer-mirror.toml` 사용을 권장합니다. 외부 망에서는 반드시 **Tailscale / WireGuard VPN** 위에서 사용하세요. 자세한 내용은 [SECURITY.md](SECURITY.md)를 참고하세요.

---

## 라이선스

Computer Mirror는 다음 두 라이선스 중 원하는 라이선스를 선택해 사용할 수 있는 **듀얼 라이선스(`MIT OR Apache-2.0`)**로 배포됩니다:

- **MIT License** ([LICENSE-MIT](LICENSE-MIT))
- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE))
