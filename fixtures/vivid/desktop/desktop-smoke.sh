#!/usr/bin/env bash
# End-to-end smoke check for the Vivid DesktopSandbox stack (#2895):
# verifies noVNC (6080), Chromium CDP (9222), raw VNC (5900) non-exposure,
# xdotool input, and scrot PNG capture.
set -euo pipefail

DISPLAY="${DISPLAY:-:99}"
NOVNC_PORT="${NOVNC_PORT:-6080}"
VNC_PORT="${VNC_PORT:-5900}"
CDP_PORT="${CDP_PORT:-9222}"
SHOT="$(mktemp /tmp/vivid-desktop-smoke-XXXXXX.png)"
trap 'rm -f "$SHOT"' EXIT

echo "arch=$(uname -m) display=${DISPLAY} novnc=${NOVNC_PORT} vnc=${VNC_PORT} cdp=${CDP_PORT}"

# 1. Wait for noVNC HTTP endpoint on port 6080.
for _ in $(seq 1 60); do
    if curl -fsS "http://127.0.0.1:${NOVNC_PORT}/vnc.html" >/dev/null 2>&1; then
        break
    fi
    sleep 0.2
done
NOVNC_CODE="$(curl -sS -o /dev/null -w '%{http_code}' "http://127.0.0.1:${NOVNC_PORT}/vnc.html")"
if [[ "$NOVNC_CODE" != "200" ]]; then
    echo "FAIL: noVNC /vnc.html returned HTTP ${NOVNC_CODE}" >&2
    exit 1
fi
echo "PASS: noVNC HTTP ${NOVNC_CODE} on port ${NOVNC_PORT}"

# 2. Wait for Chromium CDP /json/version on port 9222.
CDP_JSON=""
for _ in $(seq 1 100); do
    if CDP_JSON="$(curl -fsS "http://127.0.0.1:${CDP_PORT}/json/version" 2>/dev/null)"; then
        break
    fi
    sleep 0.2
done
if [[ -z "$CDP_JSON" ]] || ! grep -q '"webSocketDebuggerUrl"' <<<"$CDP_JSON"; then
    echo "FAIL: Chromium CDP /json/version not ready: ${CDP_JSON}" >&2
    exit 1
fi
BROWSER="$(grep -o '"Browser": *"[^"]*"' <<<"$CDP_JSON" | head -n 1 || true)"
echo "PASS: Chromium CDP ready on port ${CDP_PORT} (${BROWSER})"

# 2b. Verify both noVNC (6080) and CDP (9222) listen on 0.0.0.0 (tunnel-reachable on eth0)
#     and raw VNC (5900) is NOT exposed on 0.0.0.0 or [::].
NOVNC_HEX="$(printf '%04X' "$NOVNC_PORT")"
VNC_HEX="$(printf '%04X' "$VNC_PORT")"
CDP_HEX="$(printf '%04X' "$CDP_PORT")"
if ! awk -v p="00000000:${NOVNC_HEX}" '$2 == p && $4 == "0A" { found=1 } END { exit !found }' /proc/net/tcp; then
    echo "FAIL: noVNC port ${NOVNC_PORT} is not bound on 0.0.0.0" >&2
    exit 1
fi
if ! awk -v p="00000000:${CDP_HEX}" '$2 == p && $4 == "0A" { found=1 } END { exit !found }' /proc/net/tcp; then
    echo "FAIL: CDP port ${CDP_PORT} is not bound on 0.0.0.0" >&2
    exit 1
fi
if awk -v p="00000000:${VNC_HEX}" '$2 == p && $4 == "0A" { found=1 } END { exit !found }' /proc/net/tcp; then
    echo "FAIL: raw VNC port ${VNC_PORT} is exposed on 0.0.0.0" >&2
    exit 1
fi
if [[ -r /proc/net/tcp6 ]] && awk -v p="00000000000000000000000000000000:${VNC_HEX}" '$2 == p && $4 == "0A" { found=1 } END { exit !found }' /proc/net/tcp6; then
    echo "FAIL: raw VNC port ${VNC_PORT} is exposed on [::]" >&2
    exit 1
fi
echo "PASS: noVNC (${NOVNC_PORT}) and CDP (${CDP_PORT}) bound on 0.0.0.0; raw VNC (${VNC_PORT}) localhost-only"

# 3. Exercise xdotool pointer + keyboard input on DISPLAY.
DISPLAY="$DISPLAY" xdotool mousemove 640 400 click 1
DISPLAY="$DISPLAY" xdotool type --delay 5 "rvisor"
DISPLAY="$DISPLAY" xdotool key Return
echo "PASS: xdotool click/type/key succeeded"

# 4. Capture a real desktop PNG screenshot via scrot and verify PNG magic + non-zero size.
DISPLAY="$DISPLAY" scrot -o "$SHOT"
MAGIC="$(od -An -tx1 -N4 "$SHOT" | tr -d ' \n')"
BYTES="$(wc -c < "$SHOT" | tr -d ' ')"
if [[ "$MAGIC" != "89504e47" ]] || [[ "$BYTES" -lt 1024 ]]; then
    echo "FAIL: invalid screenshot (magic=${MAGIC}, bytes=${BYTES})" >&2
    exit 1
fi
echo "PASS: scrot screenshot captured (${BYTES} bytes, PNG magic ${MAGIC})"
