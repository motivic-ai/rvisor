# Multi-arch (linux/arm64 and linux/amd64) Vivid DesktopSandbox rootfs image (#2895).
#
# Uses Debian bookworm-slim rather than Ubuntu 24.04 because Ubuntu 24.04's
# `chromium-browser` apt package is a snap transitional stub that cannot run in
# a snapless Vivid VM rootfs on either arm64 or amd64, whereas Debian bookworm
# ships an official native `chromium` package on both architectures.
FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive \
    DISPLAY=:99 \
    DESKTOP_RESOLUTION=1280x800x24 \
    NOVNC_PORT=6080 \
    CDP_PORT=9222 \
    DESKTOP_START_URL=about:blank

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        chromium \
        curl \
        dbus-x11 \
        fonts-dejavu-core \
        novnc \
        openbox \
        procps \
        scrot \
        socat \
        websockify \
        x11-utils \
        x11vnc \
        xdotool \
        xvfb \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /tmp/.X11-unix /run/vivid-desktop \
    && chmod 1777 /tmp/.X11-unix

COPY vivid-desktop-entrypoint.sh /usr/local/bin/vivid-desktop-entrypoint
COPY desktop-smoke.sh /usr/local/bin/vivid-desktop-smoke
RUN chmod 0755 /usr/local/bin/vivid-desktop-entrypoint /usr/local/bin/vivid-desktop-smoke

EXPOSE 6080 9222

ENTRYPOINT ["/usr/local/bin/vivid-desktop-entrypoint"]
