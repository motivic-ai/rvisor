# Vivid DesktopSandbox Image Template (#2895)

Multi-arch (`linux/arm64` and `linux/amd64`) desktop rootfs image providing:

- **X11 virtual display:** `Xvfb` (`DISPLAY=:99`, default `1280x800x24`) + `openbox`
- **VNC / browser access:** `x11vnc` (localhost `5900`) + `noVNC` / `websockify` on port **`6080`**
- **Browser automation:** native Debian `chromium` with Chrome DevTools Protocol on port **`9222`**
- **Input & capture:** `xdotool` (`.click()`, `.type()`, `.press()`) and `scrot` (`.screenshot()`)

## Why `debian:bookworm-slim`

Ubuntu 24.04's `chromium-browser` apt package is a transitional snap wrapper that requires `snapd` and fails inside snapless Vivid root filesystems on both `arm64` and `amd64`. `debian:bookworm-slim` ships an official native `chromium` package on both `linux/arm64` and `linux/amd64` with zero third-party PPAs.

## Build & Smoke Test

```sh
# Build for arm64 (or --platform linux/amd64 for x86-64):
docker build --platform linux/arm64 -t rvisor-vivid-desktop:arm64 fixtures/vivid/desktop

# Run the built-in self-check (starts Xvfb, openbox, x11vnc, noVNC:6080, Chromium CDP:9222,
# verifies HTTP 200 on noVNC, CDP /json/version, xdotool input, and scrot PNG capture):
docker run --rm --platform linux/arm64 rvisor-vivid-desktop:arm64 /usr/local/bin/vivid-desktop-smoke
```

## Vivid Guest Kernel Requirements

`fixtures/vivid/arm64.config` enables the kernel features needed by this desktop stack (`CONFIG_SYSVIPC`, `CONFIG_UNIX98_PTYS`, `CONFIG_TMPFS_POSIX_ACL`, `CONFIG_TMPFS_XATTR`, `CONFIG_IPV6`, `CONFIG_PACKET`, Linux namespaces, and `CONFIG_SECCOMP_FILTER`).
