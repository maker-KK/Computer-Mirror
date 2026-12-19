#!/usr/bin/env bash
set -euo pipefail

SERVICE_NAME="computer-mirror-rescue.service"
UNIT_PATH="/etc/systemd/system/${SERVICE_NAME}"

if [[ "${EUID}" -ne 0 ]]; then
    echo "Error: Please run as root (e.g. sudo $0)" >&2
    exit 1
fi

echo "Stopping and removing ${SERVICE_NAME}..."
systemctl disable --now "${SERVICE_NAME}" 2>/dev/null || true
rm -f "${UNIT_PATH}"
systemctl daemon-reload

echo "Removed ${SERVICE_NAME}. Configuration in /etc/computer-mirror/computer-mirror.toml was preserved."
