# Vivid Desktop Guest Fixture & Image Template (#2895)

Guest scripts, multi-arch image templates (`linux/amd64` and `linux/arm64`), and standalone ext4 fixture contract for Vivid VNC + Chromium CDP (`DesktopSandbox`).

## Why `debian:bookworm-slim`

Ubuntu 24.04's `chromium-browser` apt package is a transitional snap wrapper that requires `snapd` and fails inside snapless Vivid root filesystems on both `arm64` and `amd64`. `debian:bookworm-slim` ships an official native `chromium` package on both `linux/arm64` and `linux/amd64` with zero third-party PPAs.

## Vivid Guest Kernel Requirements

Both `fixtures/vivid/x86_64.config` and `fixtures/vivid/arm64.config` enable the kernel features needed by this desktop stack (`CONFIG_SYSVIPC`, `CONFIG_UNIX98_PTYS`, `CONFIG_TMPFS_POSIX_ACL`, `CONFIG_TMPFS_XATTR`, `CONFIG_IPV6`, `CONFIG_PACKET`, Linux namespaces, and `CONFIG_SECCOMP_FILTER`).

## 1. Standalone ext4 Fixture (`docker/vivid-desktop.Dockerfile` + `xtask`)

Built into a standalone ext4 fixture by `cargo xtask fixtures --vivid --vivid-desktop`.

### Guest Contract

| Surface | Default | Environment Override |
|---|---|---|
| X11 display | `:99` | `RVISOR_DESKTOP_DISPLAY` |
| Screen geometry | `1280x720x24` | `RVISOR_DESKTOP_RESOLUTION` |
| noVNC / websockify HTTP + WS | `0.0.0.0:6080` (`/vnc.html`) | `RVISOR_VNC_PORT` |
| x11vnc RFB (loopback only) | `127.0.0.1:5900` | `RVISOR_VNC_RFB_PORT` |
| VNC password | unset (`-nopw`) | `RVISOR_VNC_PASSWORD` |
| Chromium CDP | `0.0.0.0:9222` (`/json/version`) | `RVISOR_CDP_PORT` |
| Initial Chromium URL | `about:blank` | `RVISOR_DESKTOP_URL` |

### Installed Binaries

- `/sbin/vivid-init` (`vivid-desktop-init`): PID 1 init for standalone ext4 boots; mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/run`, `/tmp`, brings up `lo`, prints `VIVID-DESKTOP-READY` to `/dev/console`, and execs `/sbin/rvisor-vivid-agent --channel <dev>` when `rvisor.agent=<dev>` is passed on the kernel command line.
- `/usr/local/bin/rvisor-desktop-start`: idempotently starts `Xvfb`, `openbox`, `x11vnc`, `websockify` (`--web=/usr/share/novnc`), and Chromium (`--no-sandbox --remote-debugging-port=9222`) with PID files and logs under `/run/rvisor-desktop/`. Pass `--stop` to tear down all services cleanly.
- `/usr/local/bin/rvisor-desktop-ready [--timeout <secs>]`: polls until X11 (`xdotool getdisplaygeometry`), noVNC (`http://127.0.0.1:6080/vnc.html`), and Chromium CDP (`http://127.0.0.1:9222/json/version` containing `"webSocketDebuggerUrl"`) all succeed, then prints a single-line JSON summary and exits 0.
- `/usr/local/bin/rvisor-desktop-ctl`: guest control CLI used by `rvisor.DesktopSandbox`:
  - `geometry` -> `WIDTH HEIGHT`
  - `screenshot [path|-]` -> PNG via `scrot` (to file or stdout)
  - `click <x> <y> [button]` -> `xdotool mousemove <x> <y> click <button>`
  - `type <text...>` -> `xdotool type --delay 12 -- <text>`
  - `press <key>` -> `xdotool key -- <key>`

### Building the Fixture

```sh
# x86_64 Linux (native):
cargo xtask fixtures --arch x86_64 --vivid --vivid-desktop

# arm64 Linux (native or cross):
cargo xtask fixtures --arch arm64 --vivid --vivid-desktop
```

Output is written to `target/fixtures/<arch>-vivid-desktop/`:

- `rootfs-desktop.ext4`: 2 GiB sparse ext4 root filesystem with `/sbin/rvisor-vivid-agent` and the desktop stack installed.
- `MANIFEST`: SHA-256 digests of inputs and `rootfs-desktop.ext4`.

### Running the KVM Integration Test

```sh
cargo xtask linux-test rvisor-vivid desktop_fixture
```

Set `RVISOR_VIVID_DESKTOP_FIXTURE` to point at a custom directory containing `rootfs-desktop.ext4` (and `RVISOR_VIVID_FIXTURE` for the kernel directory) if not using `target/fixtures/`.

## 2. Standalone Container Template (`fixtures/vivid/desktop/Dockerfile`)

Multi-arch (`linux/arm64` and `linux/amd64`) container image template providing `Xvfb` (`DISPLAY=:99`, default `1280x800x24`) + `openbox`, `x11vnc` (localhost `5900`) + `noVNC`/`websockify` on port **`6080`**, native Debian `chromium` with CDP on port **`9222`**, `xdotool`, and `scrot`:

```sh
# Build for arm64 (or --platform linux/amd64 for x86-64):
docker build --platform linux/arm64 -t rvisor-vivid-desktop:arm64 fixtures/vivid/desktop

# Run the built-in self-check (starts Xvfb, openbox, x11vnc, noVNC:6080, Chromium CDP:9222,
# verifies HTTP 200 on noVNC, CDP /json/version, xdotool input, and scrot PNG capture):
docker run --rm --platform linux/arm64 rvisor-vivid-desktop:arm64 /usr/local/bin/vivid-desktop-smoke
```

## Consumers

- **`devex`**: `rvisor.DesktopSandbox` drives `/usr/local/bin/rvisor-desktop-start`, `/usr/local/bin/rvisor-desktop-ready`, `/usr/local/bin/rvisor-desktop-ctl`, noVNC on port `6080`, and Chromium CDP on port `9222`.
- **`platform-x86` & `platform-arm64`**: `docker/vivid-desktop.Dockerfile`, `fixtures/vivid/desktop/Dockerfile`, and `cargo xtask fixtures --arch <x86_64|arm64> --vivid --vivid-desktop` are multi-arch with matching desktop kernel options in `fixtures/vivid/x86_64.config` and `fixtures/vivid/arm64.config`.
