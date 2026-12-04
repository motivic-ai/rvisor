# Multi-arch (amd64 & arm64) Ubuntu 24.04 Vivid desktop guest image.
#
# Provides Xvfb + openbox + x11vnc + noVNC/websockify (port 6080) + native non-snap
# Chromium with CDP (port 9222) + xdotool + scrot for `rvisor.DesktopSandbox`.
#
# Built and packed into an ext4 guest image by:
#   cargo xtask fixtures --arch <x86_64|arm64> --vivid --vivid-desktop
ARG BASE_IMAGE=ubuntu:24.04
FROM ${BASE_IMAGE}

ENV DEBIAN_FRONTEND=noninteractive

# Install desktop stack and native non-snap Chromium from ppa:xtradeb/apps
# (Ubuntu 24.04's default `chromium-browser` is a snap dummy that cannot run
# without snapd inside a Vivid microVM). Both amd64 and arm64 packages are
# published for Noble.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        dbus-x11 \
        fonts-dejavu-core \
        fonts-liberation \
        gnupg \
        iproute2 \
        novnc \
        openbox \
        procps \
        python3-websockify \
        scrot \
        software-properties-common \
        x11vnc \
        xdotool \
        xvfb \
    && add-apt-repository -y ppa:xtradeb/apps \
    && apt-get update \
    && apt-get install -y --no-install-recommends chromium \
    && apt-get purge -y --auto-remove software-properties-common \
    && rm -rf /var/lib/apt/lists/* \
    && chromium --version

COPY --chmod=0755 fixtures/vivid/desktop/rvisor-desktop-start /usr/local/bin/rvisor-desktop-start
COPY --chmod=0755 fixtures/vivid/desktop/rvisor-desktop-ready /usr/local/bin/rvisor-desktop-ready
COPY --chmod=0755 fixtures/vivid/desktop/rvisor-desktop-ctl /usr/local/bin/rvisor-desktop-ctl
COPY --chmod=0755 fixtures/vivid/desktop/vivid-desktop-init /sbin/vivid-init

RUN mkdir -p /dev /proc /sys /run /tmp /run/rvisor-desktop \
    && chmod 1777 /tmp

EXPOSE 6080 9222
