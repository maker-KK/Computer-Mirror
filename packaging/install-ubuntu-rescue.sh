#!/usr/bin/env bash
set -euo pipefail

# Computer Mirror v2 — Ubuntu/Linux Out-of-Band Rescue Daemon Installer
#
# Installs `computer-mirror-rescue.service` as an ultra-lightweight root systemd
# service (OOMScoreAdjust=-950, Nice=-15, zero X11/GPU/CUDA dependencies) so remote
# StatusPing, Host worker restart, and Graceful/Force OS reboot (with SysRq kernel
# fallback) continue to work even when CUDA/OOM/Xorg freezes the desktop session.

SERVICE_NAME="computer-mirror-rescue.service"
UNIT_PATH="/etc/systemd/system/${SERVICE_NAME}"
INSTALL_BIN="/usr/local/bin/ComputerMirrorHost"
INSTALL_VIEWER="/usr/local/bin/ComputerMirror"
CONFIG_DIR="/etc/computer-mirror"
CONFIG_PATH="${CONFIG_DIR}/computer-mirror.toml"

SOURCE_BIN=""
TARGET_USER=""
CLI_PSK=""
ALLOW_REBOOT="true"
ALLOWED_PEERS_CSV=""
WITH_HOST_SERVICE="false"
CONFIGURE_UFW="true"

usage() {
    cat <<'EOF'
Usage: sudo ./install-ubuntu-rescue.sh [OPTIONS]

Options:
  --source-bin <path>       Path to ComputerMirrorHost binary (auto-detected if omitted)
  --user <username>         Desktop username running ComputerMirrorHost (auto-detected)
  --psk <secret>            Set auth_psk in /etc/computer-mirror/computer-mirror.toml
  --allowed-peers <csv>     Comma-separated trusted viewer IPs (e.g. "100.64.0.10,100.64.0.20")
  --allow-reboot            Enable allow_remote_reboot = true (default)
  --no-allow-reboot         Keep allow_remote_reboot = false (StatusPing + RestartHost only)
  --with-host-service       Also install systemd --user unit for ComputerMirrorHost + linger
  --skip-firewall           Do not touch UFW rules
  -h, --help                Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --source-bin)      SOURCE_BIN="${2:-}"; shift 2 ;;
        --user)            TARGET_USER="${2:-}"; shift 2 ;;
        --psk)             CLI_PSK="${2:-}"; shift 2 ;;
        --allowed-peers)   ALLOWED_PEERS_CSV="${2:-}"; shift 2 ;;
        --allow-reboot)    ALLOW_REBOOT="true"; shift ;;
        --no-allow-reboot) ALLOW_REBOOT="false"; shift ;;
        --with-host-service) WITH_HOST_SERVICE="true"; shift ;;
        --skip-firewall)   CONFIGURE_UFW="false"; shift ;;
        -h|--help)         usage; exit 0 ;;
        *)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [[ "${EUID}" -ne 0 ]]; then
    echo "Error: Please run as root (e.g. sudo $0)" >&2
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." 2>/dev/null && pwd || echo "${SCRIPT_DIR}")"
ARCH_RAW="$(uname -m)"
case "${ARCH_RAW}" in
    x86_64) ARCH_LABEL="x64" ;;
    aarch64|arm64) ARCH_LABEL="arm64" ;;
    *) ARCH_LABEL="${ARCH_RAW}" ;;
esac

if [[ -z "${SOURCE_BIN}" ]]; then
    for cand in \
        "${SCRIPT_DIR}/ComputerMirrorHost" \
        "${REPO_ROOT}/dist/Computer-Mirror-Ubuntu-${ARCH_LABEL}/ComputerMirrorHost" \
        "${REPO_ROOT}/target/release/mirror-host" \
        "${INSTALL_BIN}"; do
        if [[ -x "${cand}" ]]; then
            SOURCE_BIN="${cand}"
            break
        fi
    done
fi

if [[ -z "${SOURCE_BIN}" || ! -x "${SOURCE_BIN}" ]]; then
    echo "Error: ComputerMirrorHost binary not found. Run packaging/build-ubuntu.sh first or pass --source-bin <path>." >&2
    exit 1
fi

# Auto-detect desktop username if not provided
if [[ -z "${TARGET_USER}" ]]; then
    if [[ -n "${SUDO_USER:-}" && "${SUDO_USER}" != "root" ]]; then
        TARGET_USER="${SUDO_USER}"
    else
        # Pick the first non-root active /run/user/<uid> session
        for d in /run/user/*; do
            [[ -d "$d" ]] || continue
            uid="${d##*/}"
            if [[ "$uid" =~ ^[0-9]+$ && "$uid" -ge 1000 ]]; then
                u="$(getent passwd "$uid" | cut -d: -f1 || true)"
                if [[ -n "$u" ]]; then
                    TARGET_USER="$u"
                    break
                fi
            fi
        done
    fi
fi

TARGET_HOME=""
TARGET_UID=""
if [[ -n "${TARGET_USER}" ]]; then
    TARGET_UID="$(id -u "${TARGET_USER}" 2>/dev/null || true)"
    TARGET_HOME="$(getent passwd "${TARGET_USER}" | cut -d: -f6 || true)"
fi

echo "[1/6] Deploying ComputerMirrorHost -> ${INSTALL_BIN}"
mkdir -p /usr/local/bin "${CONFIG_DIR}"
if [[ "$(realpath "${SOURCE_BIN}")" != "$(realpath -m "${INSTALL_BIN}")" ]]; then
    install -m 0755 -o root -g root "${SOURCE_BIN}" "${INSTALL_BIN}"
fi

# Also install viewer CLI next to it if present (handy for local --rescue status self-test)
SOURCE_DIR="$(dirname "${SOURCE_BIN}")"
if [[ -x "${SOURCE_DIR}/ComputerMirror" && "$(realpath "${SOURCE_DIR}/ComputerMirror")" != "$(realpath -m "${INSTALL_VIEWER}")" ]]; then
    install -m 0755 -o root -g root "${SOURCE_DIR}/ComputerMirror" "${INSTALL_VIEWER}"
fi

echo "[2/6] Preparing hardened Rescue config -> ${CONFIG_PATH}"
USER_CFG=""
if [[ -n "${TARGET_HOME}" && -f "${TARGET_HOME}/.config/computer-mirror/computer-mirror.toml" ]]; then
    USER_CFG="${TARGET_HOME}/.config/computer-mirror/computer-mirror.toml"
fi

if [[ ! -f "${CONFIG_PATH}" ]]; then
    if [[ -n "${USER_CFG}" ]]; then
        cp "${USER_CFG}" "${CONFIG_PATH}"
        echo "  Imported base settings from ${USER_CFG}"
    else
        cat > "${CONFIG_PATH}" <<'EOF'
# Computer Mirror v2 — System Out-of-Band Rescue Configuration
[host]
bind_ip = "0.0.0.0"
video_port = 48760
control_port = 48761
file_port = 48762
rescue_port = 48763
allowed_peers = []
auth_psk = ""
allow_remote_rescue = true
allow_remote_reboot = false
rescue_host_service = "computer-mirror-host.service"
rescue_host_user = ""
EOF
    fi
fi

# Helper to upsert a [host] key cleanly without corrupting other sections.
upsert_host_key() {
    local file="$1"
    local key="$2"
    local raw_value="$3"
    python3 - "$file" "$key" "$raw_value" <<'PY'
import re, sys, pathlib
p = pathlib.Path(sys.argv[1])
key = sys.argv[2]
val = sys.argv[3]
lines = p.read_text(encoding="utf-8").splitlines()
out = []
in_host = False
replaced = False
saw_host = False
for line in lines:
    stripped = line.strip()
    if stripped.startswith("[") and stripped.endswith("]"):
        if in_host and not replaced:
            out.append(f"{key} = {val}")
            replaced = True
        in_host = (stripped.lower() == "[host]")
        if in_host:
            saw_host = True
        out.append(line)
        continue
    if in_host and re.match(rf"^{re.escape(key)}\s*=", stripped):
        out.append(f"{key} = {val}")
        replaced = True
        continue
    out.append(line)
if not saw_host:
    out.insert(0, "[host]")
    out.insert(1, f"{key} = {val}")
elif not replaced:
    out.append(f"{key} = {val}")
p.write_text("\n".join(out) + "\n", encoding="utf-8")
PY
}

upsert_host_key "${CONFIG_PATH}" "allow_remote_rescue" "true"
upsert_host_key "${CONFIG_PATH}" "allow_remote_reboot" "${ALLOW_REBOOT}"

if [[ -n "${TARGET_USER}" ]]; then
    ESC_USER="$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "${TARGET_USER}")"
    upsert_host_key "${CONFIG_PATH}" "rescue_host_user" "${ESC_USER}"
fi

if [[ -n "${CLI_PSK}" ]]; then
    ESC_PSK="$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "${CLI_PSK}")"
    upsert_host_key "${CONFIG_PATH}" "auth_psk" "${ESC_PSK}"
fi

if [[ -n "${ALLOWED_PEERS_CSV}" ]]; then
    PEERS_TOML="$(python3 - "${ALLOWED_PEERS_CSV}" <<'PY'
import json, sys
items = [x.strip() for x in sys.argv[1].split(",") if x.strip()]
print("[" + ", ".join(json.dumps(i) for i in items) + "]")
PY
)"
    upsert_host_key "${CONFIG_PATH}" "allowed_peers" "${PEERS_TOML}"
fi

chown root:root "${CONFIG_DIR}" "${CONFIG_PATH}"
chmod 0755 "${CONFIG_DIR}"
chmod 0600 "${CONFIG_PATH}"

# Warn clearly if remote reboot is enabled without PSK or explicit allowed_peers (fail-closed guard)
if [[ "${ALLOW_REBOOT}" == "true" ]]; then
    HAS_AUTH="$(python3 - "${CONFIG_PATH}" <<'PY'
import re, pathlib, sys
txt = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8")
has_psk = bool(re.search(r'(?m)^(auth_psk|rescue_psk)\s*=\s*"[^"]+"', txt))
has_peers = bool(re.search(r'(?m)^allowed_peers\s*=\s*\[\s*"[^"]+"', txt))
print("yes" if (has_psk or has_peers) else "no")
PY
)"
    if [[ "${HAS_AUTH}" != "yes" ]]; then
        echo ""
        echo "  [IMPORTANT] Fail-Closed Security Notice:"
        echo "  Neither auth_psk/rescue_psk nor explicit allowed_peers is set in ${CONFIG_PATH}."
        echo "  StatusPing and RestartHost work on private LAN/Tailscale, but remote OS reboot"
        echo "  will return AuthRequired until you set EITHER auth_psk OR allowed_peers!"
        echo "  Example:"
        echo "    sudo $0 --psk \"your-shared-secret\""
        echo "    sudo $0 --allowed-peers \"100.x.x.x,100.y.y.y\""
        echo ""
    fi
fi

echo "[3/6] Installing systemd unit -> ${UNIT_PATH}"
cat > "${UNIT_PATH}" <<EOF
[Unit]
Description=Computer Mirror v2 Out-of-Band Rescue Daemon (Host Restart & Remote Reboot)
After=network-online.target tailscaled.service
Wants=network-online.target

[Service]
Type=simple
User=root
ExecStart=${INSTALL_BIN} --rescue-daemon --config ${CONFIG_PATH}
KillMode=process
Restart=always
RestartSec=1
OOMScoreAdjust=-950
Nice=-15
CPUWeight=1000
MemoryMin=8M
IOSchedulingClass=best-effort
IOSchedulingPriority=0
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
EOF

chmod 0644 "${UNIT_PATH}"

if [[ "${WITH_HOST_SERVICE}" == "true" && -n "${TARGET_USER}" && -n "${TARGET_HOME}" ]]; then
    echo "[4/6] Installing systemd --user host unit for ${TARGET_USER}..."
    USER_UNIT_DIR="${TARGET_HOME}/.config/systemd/user"
    mkdir -p "${USER_UNIT_DIR}"
    cat > "${USER_UNIT_DIR}/computer-mirror-host.service" <<EOF
[Unit]
Description=Computer Mirror v2 Native Ubuntu Host
After=graphical-session.target network-online.target

[Service]
Type=simple
Environment=DISPLAY=:0
ExecStart=${INSTALL_BIN}
Restart=always
RestartSec=2
TimeoutStopSec=5

[Install]
WantedBy=graphical-session.target
EOF
    chown -R "${TARGET_USER}:${TARGET_USER}" "${TARGET_HOME}/.config/systemd"
    loginctl enable-linger "${TARGET_USER}" 2>/dev/null || true
    if [[ -n "${TARGET_UID}" && -S "/run/user/${TARGET_UID}/bus" ]]; then
        runuser -u "${TARGET_USER}" -- env \
            "XDG_RUNTIME_DIR=/run/user/${TARGET_UID}" \
            "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/${TARGET_UID}/bus" \
            systemctl --user daemon-reload || true
        runuser -u "${TARGET_USER}" -- env \
            "XDG_RUNTIME_DIR=/run/user/${TARGET_UID}" \
            "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/${TARGET_UID}/bus" \
            systemctl --user enable --now computer-mirror-host.service || true
    fi
else
    echo "[4/6] Skipping user host unit installation (pass --with-host-service to install it)."
fi

if [[ "${CONFIGURE_UFW}" == "true" ]] && command -v ufw >/dev/null 2>&1; then
    if ufw status 2>/dev/null | grep -qi "Status: active"; then
        echo "[5/6] UFW is active — allowing UDP 48763 on private LAN & Tailscale subnets..."
        for cidr in 10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 100.64.0.0/10; do
            ufw allow from "${cidr}" to any port 48763 proto udp comment "Computer Mirror Rescue" >/dev/null || true
        done
    else
        echo "[5/6] UFW inactive; no firewall changes required."
    fi
else
    echo "[5/6] Firewall step skipped."
fi

echo "[6/6] Enabling and starting ${SERVICE_NAME}..."
# If the desktop user host is currently holding UDP 48763 in fallback mode, pause it briefly
# so the privileged root Rescue daemon claims UDP 48763 first, then restart the host (which
# automatically detects the root daemon and yields cleanly).
RESTART_USER_HOST="false"
if [[ -n "${TARGET_USER}" && -n "${TARGET_UID}" && -S "/run/user/${TARGET_UID}/bus" ]]; then
    if runuser -u "${TARGET_USER}" -- env \
        "XDG_RUNTIME_DIR=/run/user/${TARGET_UID}" \
        "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/${TARGET_UID}/bus" \
        systemctl --user is-active --quiet computer-mirror-host.service 2>/dev/null; then
        echo "  Pausing user computer-mirror-host.service briefly so root Rescue claims UDP 48763 first..."
        runuser -u "${TARGET_USER}" -- env \
            "XDG_RUNTIME_DIR=/run/user/${TARGET_UID}" \
            "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/${TARGET_UID}/bus" \
            systemctl --user stop computer-mirror-host.service || true
        RESTART_USER_HOST="true"
        sleep 0.5
    fi
fi

systemctl daemon-reload
systemctl enable "${SERVICE_NAME}"
systemctl restart "${SERVICE_NAME}"
sleep 1

if [[ "${RESTART_USER_HOST}" == "true" ]]; then
    echo "  Restarting user computer-mirror-host.service (will yield UDP 48763 to root Rescue)..."
    runuser -u "${TARGET_USER}" -- env \
        "XDG_RUNTIME_DIR=/run/user/${TARGET_UID}" \
        "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/${TARGET_UID}/bus" \
        systemctl --user start computer-mirror-host.service || true
    sleep 1
fi

systemctl --no-pager --lines=10 status "${SERVICE_NAME}" || true
ss -ulnp 2>/dev/null | grep 48763 || true

if [[ -x "${INSTALL_VIEWER}" ]]; then
    echo "--- Loopback Rescue Self-Test ---"
    "${INSTALL_VIEWER}" --rescue status --host 127.0.0.1 --config "${CONFIG_PATH}" || true
fi

echo ""
echo "Installed Computer Mirror Out-of-Band Rescue Daemon successfully!"
echo "Config: ${CONFIG_PATH} (chmod 600, hot-reloads within 2s)"
echo "Logs:   journalctl -u ${SERVICE_NAME} -f"
