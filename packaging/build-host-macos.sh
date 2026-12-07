#!/bin/sh
set -eu
orig_pwd=$(pwd)
root=$(cd "$(dirname "$0")/.." && pwd)

# Resolve relative destination BEFORE cd "$root" so callers from any directory work cleanly.
raw_out="${1:-$HOME/Applications}"
case "$raw_out" in
    /*) out_dir="$raw_out" ;;
    *)  out_dir="$orig_pwd/$raw_out" ;;
esac
while [ "$out_dir" != "/" ] && [ "${out_dir%/}" != "$out_dir" ]; do
    out_dir="${out_dir%/}"
done

# Optional second argument: Rust target triple (e.g. aarch64-apple-darwin or x86_64-apple-darwin)
target_triple="${2:-}"

cd "$root"

if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
fi

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"

if [ -n "$target_triple" ]; then
    cargo build --release --locked --target "$target_triple" --bin mirror-host --bin mirror-viewer
    bin_dir="target/$target_triple/release"
else
    cargo build --release --locked --bin mirror-host --bin mirror-viewer
    bin_dir="target/release"
fi

sign_app() {
    app_path="$1"
    bundle_id="$2"
    SIGN_ID="${CM_CODESIGN_ID:-}"
    if [ -z "$SIGN_ID" ]; then
        SIGN_ID=$(security find-identity -v -p codesigning 2>/dev/null | awk -F'"' '/Apple Development:/ {print $2; exit}')
    fi
    SIGNED=0
    if [ -n "$SIGN_ID" ]; then
        echo "Signing $app_path with stable identity: $SIGN_ID"
        if codesign --force --sign "$SIGN_ID" --identifier "$bundle_id" "$app_path"; then
            SIGNED=1
        else
            echo "Warning: stable signing failed (keychain locked?); falling back to ad-hoc (-)"
        fi
    fi
    if [ "$SIGNED" -eq 0 ]; then
        echo "Signing $app_path ad-hoc (-)"
        codesign --force --sign - --identifier "$bundle_id" "$app_path"
    fi
    codesign --verify --strict "$app_path"
}

# If caller explicitly passed a `.app` path, build just the Host bundle there (backwards-compatible).
case "$out_dir" in
    *.app)
        parent_dir=$(dirname "$out_dir")
        mkdir -p "$parent_dir"
        out_dir="$(cd "$parent_dir" && pwd)/$(basename "$out_dir")"
        host_app="$out_dir"
        viewer_app=""
        ;;
    *)
        mkdir -p "$out_dir"
        out_dir=$(cd "$out_dir" && pwd)
        host_app="$out_dir/Computer Mirror.app"
        viewer_app="$out_dir/Computer Mirror Viewer.app"
        ;;
esac

find_running_host_pids() {
    ps -xww -o pid=,command= | CM_TARGET_EXEC="$1" awk '
        BEGIN { target = ENVIRON["CM_TARGET_EXEC"] }
        {
            pid = $1
            sub(/^[[:space:]]*[0-9]+[[:space:]]+/, "")
            if (length(target) > 0 && index($0, target) == 1 && (length($0) == length(target) || substr($0, length(target) + 1, 1) == " ")) {
                print pid
            }
        }
    '
}

# 1. Host .app bundle
host_exec="$host_app/Contents/MacOS/ComputerMirrorHost"
was_running=0
running_pids=$(find_running_host_pids "$host_exec")
if [ -n "$running_pids" ]; then
    was_running=1
    echo "Stopping running macOS Host (PID: $(printf '%s' "$running_pids" | tr '\n' ' ')) before upgrade..."
    for p in $running_pids; do
        kill -TERM "$p" 2>/dev/null || true
    done
    wait_i=0
    while [ "$wait_i" -lt 30 ]; do
        if [ -z "$(find_running_host_pids "$host_exec")" ]; then
            break
        fi
        sleep 0.1
        wait_i=$((wait_i + 1))
    done
    leftover_pids=$(find_running_host_pids "$host_exec")
    if [ -n "$leftover_pids" ]; then
        for p in $leftover_pids; do
            kill -KILL "$p" 2>/dev/null || true
        done
        sleep 0.2
    fi
fi

mkdir -p "$host_app/Contents/MacOS" "$host_app/Contents/Resources"
cp packaging/icons/ComputerMirror.icns "$host_app/Contents/Resources/ComputerMirror.icns"
cp LICENSE-MIT LICENSE-APACHE "$host_app/Contents/Resources/"
rm -f "$host_exec"
cp "$bin_dir/mirror-host" "$host_exec"
cp packaging/Info.plist "$host_app/Contents/Info.plist"
sign_app "$host_app" "net.computermirror.host"
echo "Built macOS Host: $host_app"
if [ "$was_running" -eq 1 ] && [ "${CM_NO_RELAUNCH:-0}" != "1" ]; then
    echo "Relaunching updated macOS Host: $host_app"
    open "$host_app"
fi

# 2. Viewer .app bundle
if [ -n "$viewer_app" ]; then
    mkdir -p "$viewer_app/Contents/MacOS" "$viewer_app/Contents/Resources"
    cp packaging/icons/ComputerMirror.icns "$viewer_app/Contents/Resources/ComputerMirror.icns"
    cp LICENSE-MIT LICENSE-APACHE "$viewer_app/Contents/Resources/"
    rm -f "$viewer_app/Contents/MacOS/ComputerMirror"
    cp "$bin_dir/mirror-viewer" "$viewer_app/Contents/MacOS/ComputerMirror"
    cp packaging/Info-Viewer.plist "$viewer_app/Contents/Info.plist"
    sign_app "$viewer_app" "net.computermirror.viewer"
    echo "Built macOS Viewer: $viewer_app"
fi
