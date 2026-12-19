#!/usr/bin/env bash
set -euo pipefail

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin:$PATH"

IOS_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CRATE_DIR="$IOS_ROOT/cm-ios-core"
OUT_FW="$IOS_ROOT/Frameworks/CmIosCore.xcframework"

echo "=== Building cm-ios-core for aarch64-apple-ios ==="
cargo build --manifest-path "$CRATE_DIR/Cargo.toml" --release --target aarch64-apple-ios

echo "=== Building cm-ios-core for aarch64-apple-ios-sim ==="
cargo build --manifest-path "$CRATE_DIR/Cargo.toml" --release --target aarch64-apple-ios-sim

DEV_LIB="$CRATE_DIR/target/aarch64-apple-ios/release/libcm_ios_core.a"
SIM_LIB="$CRATE_DIR/target/aarch64-apple-ios-sim/release/libcm_ios_core.a"

echo "=== Verifying slices ==="
lipo -info "$DEV_LIB"
lipo -info "$SIM_LIB"

rm -rf "$OUT_FW"
mkdir -p "$IOS_ROOT/Frameworks"

xcodebuild -create-xcframework \
  -library "$DEV_LIB" -headers "$CRATE_DIR/include" \
  -library "$SIM_LIB" -headers "$CRATE_DIR/include" \
  -output "$OUT_FW"

echo "=== Created $OUT_FW ==="
ls -lh "$DEV_LIB" "$SIM_LIB"
