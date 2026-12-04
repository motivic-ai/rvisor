#!/usr/bin/env bash
# Launches a headless X11 + noVNC (6080) + Chromium CDP (9222) desktop session
# for Vivid DesktopSandbox guests on both arm64 and x86-64 (#2895).
set -euo pipefail

export DISPLAY="${DISPLAY:-:99}"
DESKTOP_RESOLUTION="${DESKTOP_RESOLUTION:-1280x800x24}"
NOVNC_PORT="${NOVNC_PORT:-6080}"
VNC_PORT="${VNC_PORT:-5900}"
CDP_PORT="${CDP_PORT:-9222}"
if [[ -z "${CDP_INTERNAL_PORT:-}" ]]; then
    if [[ "$CDP_PORT" == "9223" ]]; then
        CDP_INTERNAL_PORT="9224"
    else
        CDP_INTERNAL_PORT="9223"
    fi
fi
DESKTOP_START_URL="${DESKTOP_START_URL:-about:blank}"
CHROME_USER_DATA_DIR="${CHROME_USER_DATA_DIR:-/tmp/vivid-chrome-profile}"

# Normalize WxH to WxHx24 and validate WxHxD before invoking Xvfb.
if [[ "$DESKTOP_RESOLUTION" =~ ^[0-9]+x[0-9]+$ ]]; then
    DESKTOP_RESOLUTION="${DESKTOP_RESOLUTION}x24"
fi
if [[ ! "$DESKTOP_RESOLUTION" =~ ^[0-9]+x[0-9]+x[0-9]+$ ]]; then
    echo "vivid-desktop-entrypoint: invalid DESKTOP_RESOLUTION '${DESKTOP_RESOLUTION}' (expected WxH or WxHxD)" >&2
    exit 2
fi
if [[ "$CDP_PORT" == "$CDP_INTERNAL_PORT" ]]; then
    echo "vivid-desktop-entrypoint: CDP_PORT (${CDP_PORT}) must differ from CDP_INTERNAL_PORT" >&2
    exit 2
fi
if [[ "$NOVNC_PORT" == "$VNC_PORT" ]]; then
    echo "vivid-desktop-entrypoint: NOVNC_PORT (${NOVNC_PORT}) must differ from VNC_PORT" >&2
    exit 2
fi

WIDTH="${DESKTOP_RESOLUTION%%x*}"
REST="${DESKTOP_RESOLUTION#*x}"
HEIGHT="${REST%%x*}"

PIDS=()

cleanup() {
    local idx pid
    for (( idx=${#PIDS[@]}-1; idx>=0; idx-- )); do
        pid="${PIDS[$idx]}"
        if kill -0 "$pid" 2>/dev/null; then
            kill "$pid" 2>/dev/null || true
        fi
    done
    wait 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p /tmp/.X11-unix "$CHROME_USER_DATA_DIR"
if [[ "$(id -u)" -eq 0 ]]; then
    chmod 1777 /tmp/.X11-unix
fi

# 1. Virtual X11 framebuffer.
Xvfb "$DISPLAY" -screen 0 "$DESKTOP_RESOLUTION" -ac +extension GLX +render -noreset &
PIDS+=($!)

for _ in $(seq 1 50); do
    if xdpyinfo -display "$DISPLAY" >/dev/null 2>&1; then
        break
    fi
    sleep 0.1
done
xdpyinfo -display "$DISPLAY" >/dev/null 2>&1

# 2. Lightweight window manager.
openbox &
PIDS+=($!)

# 3. VNC server bound strictly to IPv4 localhost; exposed externally via websockify/noVNC.
x11vnc \
    -display "$DISPLAY" \
    -rfbport "$VNC_PORT" \
    -localhost \
    -listen 127.0.0.1 \
    -no6 \
    -noipv6 \
    -forever \
    -shared \
    -nopw \
    -quiet &
PIDS+=($!)

# 4. noVNC + WebSocket proxy on NOVNC_PORT (default 6080).
websockify --web /usr/share/novnc "0.0.0.0:${NOVNC_PORT}" "127.0.0.1:${VNC_PORT}" &
PIDS+=($!)

# 5. Chromium with Chrome DevTools Protocol on localhost CDP_INTERNAL_PORT (default 9223),
# fronted on 0.0.0.0:CDP_PORT (default 9222) via socat because modern Chromium ignores
# --remote-debugging-address=0.0.0.0 and binds 127.0.0.1 only.
chromium \
    --no-sandbox \
    --disable-dev-shm-usage \
    --disable-gpu \
    --no-first-run \
    --no-default-browser-check \
    --user-data-dir="$CHROME_USER_DATA_DIR" \
    --remote-debugging-port="$CDP_INTERNAL_PORT" \
    --remote-allow-origins='*' \
    --window-position=0,0 \
    --window-size="${WIDTH},${HEIGHT}" \
    "$DESKTOP_START_URL" &
PIDS+=($!)

socat "TCP-LISTEN:${CDP_PORT},bind=0.0.0.0,reuseaddr,fork" "TCP:127.0.0.1:${CDP_INTERNAL_PORT}" &
PIDS+=($!)

if [[ $# -gt 0 ]]; then
    "$@"
    exit $?
fi

wait -n "${PIDS[@]}"
