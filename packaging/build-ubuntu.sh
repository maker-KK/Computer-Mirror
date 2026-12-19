#!/bin/sh
set -eu
orig_pwd=$(pwd)
root=$(cd "$(dirname "$0")/.." && pwd)
arch=$(uname -m)
case "$arch" in
    x86_64) arch_label="x64" ;;
    aarch64|arm64) arch_label="arm64" ;;
    *) arch_label="$arch" ;;
esac

raw_out="${1:-$root/dist/Computer-Mirror-Ubuntu-$arch_label}"
case "$raw_out" in
    /*) out_dir="$raw_out" ;;
    *)  out_dir="$orig_pwd/$raw_out" ;;
esac

cd "$root"
if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
fi

cargo build --release --locked --bin mirror-host --bin mirror-viewer

case "$out_dir" in
    ""|"/"|"$HOME"|"$root")
        echo "Refusing to overwrite unsafe output directory: '$out_dir'" >&2
        exit 1
        ;;
esac
rm -rf "$out_dir"
mkdir -p "$out_dir"
cp target/release/mirror-host "$out_dir/ComputerMirrorHost"
cp target/release/mirror-viewer "$out_dir/ComputerMirror"
cp packaging/install-ubuntu-rescue.sh "$out_dir/"
cp packaging/uninstall-ubuntu-rescue.sh "$out_dir/"
cp packaging/computer-mirror.example.toml "$out_dir/"
cp packaging/QUICKSTART.txt "$out_dir/"
cp LICENSE-MIT LICENSE-APACHE "$out_dir/"
chmod +x "$out_dir/ComputerMirrorHost" "$out_dir/ComputerMirror" \
    "$out_dir/install-ubuntu-rescue.sh" "$out_dir/uninstall-ubuntu-rescue.sh"

echo "Built Ubuntu/Linux package ($arch_label): $out_dir"
