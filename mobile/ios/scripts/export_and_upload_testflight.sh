#!/usr/bin/env bash
set -euo pipefail

# Generic TestFlight archive & export helper.
# Required environment variables:
#   APPLE_TEAM_ID   - Your 10-character Apple Developer Team ID
#   APP_BUNDLE_ID   - Your registered iOS Bundle Identifier (e.g. com.example.computermirror)
# Optional:
#   EXPORT_ONLY=1   - Export signed IPA locally instead of uploading to App Store Connect

: "${APPLE_TEAM_ID:?Set APPLE_TEAM_ID to your Apple Developer Team ID}"
: "${APP_BUNDLE_ID:?Set APP_BUNDLE_ID to your registered iOS Bundle Identifier}"

IOS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="$IOS_ROOT/build"
ARCHIVE_PATH="$BUILD_DIR/ComputerMirrorMobile.xcarchive"
EXPORT_DIR="$BUILD_DIR/export"
EXPORT_PLIST="$BUILD_DIR/ExportOptions.plist"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"

mkdir -p "$BUILD_DIR"

echo "=== Step 1: Build Rust XCFramework & regenerate xcodeproj ==="
"$IOS_ROOT/scripts/build_rust_ios.sh"
python3 "$IOS_ROOT/scripts/generate_xcodeproj.py"

echo "=== Step 2: Validate AppIcon alpha (must be opaque RGB) & PrivacyInfo ==="
ICON="$IOS_ROOT/ComputerMirrorMobile/Resources/Assets.xcassets/AppIcon.appiconset/AppIcon-1024.png"
PRIV="$IOS_ROOT/ComputerMirrorMobile/Resources/PrivacyInfo.xcprivacy"
[[ -f "$ICON" && -f "$PRIV" ]] || { echo "Missing AppIcon or PrivacyInfo.xcprivacy" >&2; exit 1; }
HAS_ALPHA="$(sips -g hasAlpha "$ICON" | awk '/hasAlpha:/ {print $2}')"
[[ "$HAS_ALPHA" == "no" ]] || { echo "AppIcon must not contain alpha channel" >&2; exit 1; }

echo "=== Step 3: Signed Release Archive (generic/platform=iOS) ==="
rm -rf "$ARCHIVE_PATH" "$EXPORT_DIR"
xcodebuild archive \
  -project "$IOS_ROOT/ComputerMirrorMobile.xcodeproj" \
  -scheme ComputerMirrorMobile \
  -configuration Release \
  -destination 'generic/platform=iOS' \
  -archivePath "$ARCHIVE_PATH" \
  -allowProvisioningUpdates

DEST="upload"
if [[ "${EXPORT_ONLY:-0}" == "1" ]]; then
  DEST="export"
fi

echo "=== Step 4: Write ExportOptions.plist (destination=$DEST) ==="
cat > "$EXPORT_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>destination</key>
	<string>${DEST}</string>
	<key>method</key>
	<string>app-store-connect</string>
	<key>signingStyle</key>
	<string>automatic</string>
	<key>stripSwiftSymbols</key>
	<true/>
	<key>teamID</key>
	<string>${APPLE_TEAM_ID}</string>
	<key>testFlightInternalTestingOnly</key>
	<true/>
	<key>uploadSymbols</key>
	<true/>
</dict>
</plist>
PLIST

echo "=== Step 5: Export / Upload Archive ==="
xcodebuild -exportArchive \
  -archivePath "$ARCHIVE_PATH" \
  -exportPath "$EXPORT_DIR" \
  -exportOptionsPlist "$EXPORT_PLIST" \
  -allowProvisioningUpdates

echo "=== Done ($DEST) ==="
