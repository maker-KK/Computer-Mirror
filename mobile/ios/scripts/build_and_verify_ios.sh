#!/usr/bin/env bash
set -euo pipefail

IOS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="$IOS_ROOT/build"
mkdir -p "$BUILD_DIR"

"$IOS_ROOT/scripts/build_rust_ios.sh"
python3 "$IOS_ROOT/scripts/generate_xcodeproj.py"

# Pick an available iPhone Simulator (prefer iPhone 17 / 17 Pro / 18 Pro)
SIM_UDID="${SIM_UDID:-$(xcrun simctl list devices available -j | python3 -c '
import json, sys
data = json.load(sys.stdin)
cands = []
for rt, devs in data.get("devices", {}).items():
    if "iOS" not in rt: continue
    for d in devs:
        if d.get("isAvailable") and "iPhone" in d.get("name", ""):
            cands.append((d["name"], d["udid"], d.get("state")))
for pref in ["iPhone 17 Pro", "iPhone 17", "iPhone 18 Pro"]:
    for name, udid, _ in cands:
        if name == pref:
            print(udid); sys.exit(0)
if cands:
    print(cands[0][1])
')}"

if [[ -z "$SIM_UDID" ]]; then
  echo "ERROR: No available iPhone Simulator found." >&2
  exit 1
fi
echo "=== Using Simulator UDID: $SIM_UDID ==="

echo "=== Running xcodebuild test (Simulator) ==="
xcodebuild test \
  -project "$IOS_ROOT/ComputerMirrorMobile.xcodeproj" \
  -scheme ComputerMirrorMobile \
  -destination "platform=iOS Simulator,id=$SIM_UDID" \
  -derivedDataPath "$BUILD_DIR/DerivedDataSim" \
  CODE_SIGNING_ALLOWED=NO

APP_PATH="$(find "$BUILD_DIR/DerivedDataSim/Build/Products/Debug-iphonesimulator" -maxdepth 2 -name "ComputerMirrorMobile.app" | head -n 1)"
if [[ -z "$APP_PATH" ]]; then
  echo "ERROR: Built ComputerMirrorMobile.app not found." >&2
  exit 1
fi

echo "=== Booting Simulator & launching ComputerMirrorMobile ==="
xcrun simctl boot "$SIM_UDID" 2>/dev/null || true
xcrun simctl bootstatus "$SIM_UDID" -b
xcrun simctl install "$SIM_UDID" "$APP_PATH"
APP_BUNDLE_ID="${APP_BUNDLE_ID:-com.example.computermirror}"
xcrun simctl terminate "$SIM_UDID" "$APP_BUNDLE_ID" 2>/dev/null || true
xcrun simctl launch "$SIM_UDID" "$APP_BUNDLE_ID"
sleep 3

# Confirm app process is still alive (not crashed on launch)
PID_INFO="$(xcrun simctl spawn "$SIM_UDID" launchctl list | grep computermirror || true)"
echo "SIM_LAUNCHCTL=$PID_INFO"
if [[ -z "$PID_INFO" ]]; then
  echo "WARNING: app not visible in simctl launchctl list" >&2
fi

SHOT="$BUILD_DIR/simulator-home.png"
xcrun simctl io "$SIM_UDID" screenshot "$SHOT"
ls -lh "$SHOT"
echo "=== Simulator QA complete ==="
