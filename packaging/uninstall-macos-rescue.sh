#!/bin/sh
set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "Error: Please run with sudo." >&2
    exit 1
fi

LABEL="net.computermirror.rescue"
PLIST="/Library/LaunchDaemons/${LABEL}.plist"
INSTALL_BIN="/usr/local/bin/ComputerMirrorHost"

echo "Stopping and removing ${LABEL}..."
launchctl bootout "system/${LABEL}" 2>/dev/null || true
rm -f "$PLIST" "$INSTALL_BIN"

echo "Removed macOS root Rescue LaunchDaemon. (Config remains in /etc/computer-mirror/computer-mirror.toml.)"
