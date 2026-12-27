#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${1:-$HOME/Applications}"
mkdir -p "$OUT_DIR"
APP="$OUT_DIR/Computer Mirror AI.app"
SRC="$ROOT/mobile/macos/ComputerMirrorAI/ComputerMirrorAIApp.swift"

echo "=== Building native macOS SwiftUI app: $APP ==="
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

swiftc -O -parse-as-library \
  -target arm64-apple-macos13.0 \
  -framework AppKit \
  -framework ApplicationServices \
  -framework ImageIO \
  -framework UniformTypeIdentifiers \
  -framework SwiftUI \
  -framework Speech \
  -framework AVFoundation \
  -framework Carbon \
  -framework CoreGraphics \
  -framework Security \
  "$SRC" \
  -o "$APP/Contents/MacOS/ComputerMirrorAI"

if [[ -f "$ROOT/packaging/icons/ComputerMirror.icns" ]]; then
  cp "$ROOT/packaging/icons/ComputerMirror.icns" "$APP/Contents/Resources/ComputerMirror.icns"
fi

cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>ko</string>
  <key>CFBundleDisplayName</key><string>Computer Mirror AI</string>
  <key>CFBundleExecutable</key><string>ComputerMirrorAI</string>
  <key>CFBundleIconFile</key><string>ComputerMirror</string>
  <key>CFBundleIdentifier</key><string>io.github.computermirror.ai.macos</string>
  <key>CFBundleName</key><string>Computer Mirror AI</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>음성 명령으로 Mac 및 원격 PC를 제어하기 위해 마이크 접근이 필요합니다.</string>
  <key>NSSpeechRecognitionUsageDescription</key><string>한국어 음성을 실시간으로 인식해 AI 원격 제어 명령을 실행합니다.</string>
</dict>
</plist>
PLIST

codesign --force --sign - --identifier "io.github.computermirror.ai.macos" "$APP"
codesign --verify --strict "$APP"
echo "=== Built native macOS AI app: $APP ==="
ls -lh "$APP/Contents/MacOS/ComputerMirrorAI"
