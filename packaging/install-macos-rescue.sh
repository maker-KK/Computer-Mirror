#!/bin/sh
set -eu

# Installs the privileged macOS Out-of-Band Rescue LaunchDaemon
# (`net.computermirror.rescue`, root) so remote StatusPing, RestartHost,
# and OS Reboot (graceful / force) keep working even if the desktop host hangs.
#
# Usage:
#   sudo sh packaging/install-macos-rescue.sh \
#     [--binary /path/to/ComputerMirrorHost] \
#     [--user <console-user>] \
#     [--allowed-peers "100.64.0.10,100.64.0.20"] \
#     [--psk "secret"]

if [ "$(id -u)" -ne 0 ]; then
    echo "Error: Please run with sudo (root privileges required for /Library/LaunchDaemons)." >&2
    exit 1
fi

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/.." && pwd)

HOST_USER="${SUDO_USER:-}"
if [ -z "$HOST_USER" ] || [ "$HOST_USER" = "root" ]; then
    HOST_USER=$(/usr/bin/stat -f "%Su" /dev/console 2>/dev/null || true)
fi
if [ -z "$HOST_USER" ] || [ "$HOST_USER" = "root" ] || [ "$HOST_USER" = "loginwindow" ]; then
    echo "Error: Could not detect desktop user. Pass --user <username>." >&2
    exit 1
fi

SRC_BIN=""
ALLOWED_PEERS=""
PSK=""
RESCUE_PORT="48763"

while [ $# -gt 0 ]; do
    case "$1" in
        --binary)
            SRC_BIN="$2"; shift 2 ;;
        --user)
            HOST_USER="$2"; shift 2 ;;
        --allowed-peers)
            ALLOWED_PEERS="$2"; shift 2 ;;
        --psk)
            PSK="$2"; shift 2 ;;
        --rescue-port)
            RESCUE_PORT="$2"; shift 2 ;;
        -h|--help)
            echo "Usage: sudo sh $0 [--binary <path>] [--user <user>] [--allowed-peers <ip1,ip2>] [--psk <secret>] [--rescue-port <port>]"
            exit 0 ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1 ;;
    esac
done

USER_HOME=$(dscl . -read "/Users/$HOST_USER" NFSHomeDirectory 2>/dev/null | awk '{print $2}')
if [ -z "$USER_HOME" ]; then
    USER_HOME="/Users/$HOST_USER"
fi
USER_UID=$(id -u "$HOST_USER")

if [ -z "$SRC_BIN" ]; then
    for cand in \
        "$USER_HOME/Applications/Computer Mirror.app/Contents/MacOS/ComputerMirrorHost" \
        "/Applications/Computer Mirror.app/Contents/MacOS/ComputerMirrorHost" \
        "$REPO_ROOT/target/release/mirror-host"; do
        if [ -x "$cand" ]; then
            SRC_BIN="$cand"
            break
        fi
    done
fi

if [ -z "$SRC_BIN" ] || [ ! -x "$SRC_BIN" ]; then
    echo "Error: ComputerMirrorHost binary not found. Build with sh packaging/build-host-macos.sh first or pass --binary." >&2
    exit 1
fi

LABEL="net.computermirror.rescue"
PLIST="/Library/LaunchDaemons/${LABEL}.plist"
INSTALL_BIN="/usr/local/bin/ComputerMirrorHost"
CFG_DIR="/etc/computer-mirror"
CFG_PATH="${CFG_DIR}/computer-mirror.toml"
USER_CFG="${USER_HOME}/Library/Application Support/ComputerMirror/computer-mirror.toml"
LOG_PATH="/var/log/computer-mirror-rescue.log"

echo "[1/5] Installing root-owned Rescue binary -> $INSTALL_BIN"
mkdir -p /usr/local/bin
install -o root -g wheel -m 0755 "$SRC_BIN" "$INSTALL_BIN"

echo "[2/5] Preparing root Rescue config -> $CFG_PATH"
mkdir -p "$CFG_DIR"
chown root:wheel "$CFG_DIR"
chmod 0755 "$CFG_DIR"

if [ ! -f "$CFG_PATH" ] && [ -f "$USER_CFG" ]; then
    cp "$USER_CFG" "$CFG_PATH"
fi

python3 - "$CFG_PATH" "$HOST_USER" "$ALLOWED_PEERS" "$PSK" "$RESCUE_PORT" <<'PY'
import os, re, sys

cfg_path, host_user, peers_raw, psk, rescue_port = sys.argv[1:6]
if os.path.exists(cfg_path):
    with open(cfg_path, "r", encoding="utf-8") as f:
        text = f.read()
else:
    text = (
        "# Computer Mirror Out-of-Band Rescue (root LaunchDaemon)\n\n"
        "[host]\n"
        'bind_ip = "0.0.0.0"\n'
        "video_port = 48760\n"
        "control_port = 48761\n"
        "file_port = 48762\n"
        f"rescue_port = {rescue_port}\n"
        "allowed_peers = []\n"
        'auth_psk = ""\n'
        "allow_remote_rescue = true\n"
        "allow_remote_reboot = true\n"
    )

def set_host_key(src, key, value_literal):
    pat = re.compile(rf"(?m)^{re.escape(key)}\s*=.*$")
    if pat.search(src):
        return pat.sub(f"{key} = {value_literal}", src, count=1)
    if re.search(r"(?m)^\[host\]\s*$", src):
        return re.sub(r"(?m)^(\[host\]\s*\n)", rf"\1{key} = {value_literal}\n", src, count=1)
    return f"[host]\n{key} = {value_literal}\n" + src

text = set_host_key(text, "allow_remote_rescue", "true")
text = set_host_key(text, "allow_remote_reboot", "true")
text = set_host_key(text, "rescue_port", rescue_port)
text = set_host_key(text, "rescue_host_user", f'"{host_user}"')

if peers_raw.strip():
    ips = [p.strip() for p in peers_raw.split(",") if re.match(r"^\d+\.\d+\.\d+\.\d+$", p.strip())]
    if ips:
        arr = "[" + ", ".join(f'"{ip}"' for ip in ips) + "]"
        text = set_host_key(text, "allowed_peers", arr)

if psk:
    escaped = psk.replace("\\", "\\\\").replace('"', '\\"')
    text = set_host_key(text, "auth_psk", f'"{escaped}"')

with open(cfg_path, "w", encoding="utf-8") as f:
    f.write(text)
PY

chown root:wheel "$CFG_PATH"
chmod 0600 "$CFG_PATH"

echo "[3/5] Writing LaunchDaemon plist -> $PLIST"
cat <<EOF > "$PLIST"
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>${LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>${INSTALL_BIN}</string>
        <string>--rescue-daemon</string>
        <string>--config</string>
        <string>${CFG_PATH}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>Nice</key>
    <integer>-10</integer>
    <key>StandardOutPath</key>
    <string>${LOG_PATH}</string>
    <key>StandardErrorPath</key>
    <string>${LOG_PATH}</string>
</dict>
</plist>
EOF
chown root:wheel "$PLIST"
chmod 0644 "$PLIST"

echo "[4/5] Handing off UDP ${RESCUE_PORT} from user host to root LaunchDaemon..."
# Stop existing daemon first if already loaded.
launchctl bootout "system/${LABEL}" 2>/dev/null || true

# Temporarily stop user ComputerMirrorHost so root Rescue claims UDP 48763 first.
HOST_APP=""
for cand in "$USER_HOME/Applications/Computer Mirror.app" "/Applications/Computer Mirror.app"; do
    if [ -d "$cand" ]; then
        HOST_APP="$cand"
        break
    fi
done

WORKER_PIDS=$(ps -ax -o pid=,args= | awk '/ComputerMirrorHost/ && !/--rescue-daemon/ && !/awk/ {print $1}')
if [ -n "$WORKER_PIDS" ]; then
    for p in $WORKER_PIDS; do
        kill -TERM "$p" 2>/dev/null || true
    done
    sleep 1
fi

launchctl bootstrap system "$PLIST"
launchctl kickstart -k "system/${LABEL}" 2>/dev/null || true
sleep 1

if [ -n "$HOST_APP" ]; then
    echo "  Relaunching desktop host app ($HOST_APP) for user ${HOST_USER} (uid=${USER_UID})..."
    launchctl asuser "$USER_UID" /usr/bin/sudo -u "$HOST_USER" /usr/bin/open "$HOST_APP" || true
    sleep 2
fi

echo "[5/5] Verifying root Rescue LaunchDaemon and ports..."
launchctl print "system/${LABEL}" 2>/dev/null | grep -E "state =|pid =" || true
lsof -nP -i:48760-48765 2>/dev/null || true

VIEWER_BIN="$USER_HOME/Applications/Computer Mirror Viewer.app/Contents/MacOS/ComputerMirror"
if [ -x "$VIEWER_BIN" ]; then
    echo "--- Live Local Rescue StatusPing ---"
    "$VIEWER_BIN" --rescue status --host 127.0.0.1 || true
fi

echo ""
echo "macOS root Rescue LaunchDaemon installed! Remote OS reboot and worker recovery are now active."
