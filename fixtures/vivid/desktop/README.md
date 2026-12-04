# Vivid Desktop Guest Fixture

Guest scripts and contract for the Vivid VNC + Chromium CDP desktop image (`docker/vivid-desktop.Dockerfile`), built into a standalone ext4 fixture by `cargo xtask fixtures --vivid --vivid-desktop`.

## Guest Contract

| Surface | Default | Environment Override |
|---|---|---|
| X11 display | `:99` | `RVISOR_DESKTOP_DISPLAY` |
| Screen geometry | `1280x720x24` | `RVISOR_DESKTOP_RESOLUTION` |
| noVNC / websockify HTTP + WS | `0.0.0.0:6080` (`/vnc.html`) | `RVISOR_VNC_PORT` |
| x11vnc RFB (loopback only) | `127.0.0.1:5900` | `RVISOR_VNC_RFB_PORT` |
| VNC password | unset (`-nopw`) | `RVISOR_VNC_PASSWORD` |
| Chromium CDP | `0.0.0.0:9222` (`/json/version`) | `RVISOR_CDP_PORT` |
| Initial Chromium URL | `about:blank` | `RVISOR_DESKTOP_URL` |

## Installed Binaries

- `/sbin/vivid-init` (`vivid-desktop-init`): PID 1 init for standalone ext4 boots; mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/run`, `/tmp`, brings up `lo`, prints `VIVID-DESKTOP-READY` to `/dev/console`, and execs `/sbin/rvisor-vivid-agent --channel <dev>` when `rvisor.agent=<dev>` is passed on the kernel command line.
- `/usr/local/bin/rvisor-desktop-start`: idempotently starts `Xvfb`, `openbox`, `x11vnc`, `websockify` (`--web=/usr/share/novnc`), and Chromium (`--no-sandbox --remote-debugging-port=9222`) with PID files and logs under `/run/rvisor-desktop/`. Pass `--stop` to tear down all services cleanly.
- `/usr/local/bin/rvisor-desktop-ready [--timeout <secs>]`: polls until X11 (`xdotool getdisplaygeometry`), noVNC (`http://127.0.0.1:6080/vnc.html`), and Chromium CDP (`http://127.0.0.1:9222/json/version` containing `"webSocketDebuggerUrl"`) all succeed, then prints a single-line JSON summary and exits 0.
- `/usr/local/bin/rvisor-desktop-ctl`: guest control CLI used by `rvisor.DesktopSandbox`:
  - `geometry` -> `WIDTH HEIGHT`
  - `screenshot [path|-]` -> PNG via `scrot` (to file or stdout)
  - `click <x> <y> [button]` -> `xdotool mousemove --sync <x> <y> click <button>`
  - `type <text...>` -> `xdotool type --delay 12 -- <text>`
  - `press <key>` -> `xdotool key -- <key>`

## Building the Fixture

```sh
# x86_64 Linux (native):
cargo xtask fixtures --arch x86_64 --vivid --vivid-desktop

# arm64 Linux (native or cross):
cargo xtask fixtures --arch arm64 --vivid --vivid-desktop
```

Output is written to `target/fixtures/<arch>-vivid-desktop/`:

- `rootfs-desktop.ext4`: 2 GiB sparse ext4 root filesystem with `/sbin/rvisor-vivid-agent` and the desktop stack installed.
- `MANIFEST`: SHA-256 digests of inputs and `rootfs-desktop.ext4`.

## Running the KVM Integration Test

```sh
cargo xtask linux-test rvisor-vivid desktop_fixture
```

Set `RVISOR_VIVID_DESKTOP_FIXTURE` to point at a custom directory containing `rootfs-desktop.ext4` (and `RVISOR_VIVID_FIXTURE` for the kernel directory) if not using `target/fixtures/`.

## Consumers

- **`devex`**: `rvisor.DesktopSandbox` drives `/usr/local/bin/rvisor-desktop-start`, `/usr/local/bin/rvisor-desktop-ready`, `/usr/local/bin/rvisor-desktop-ctl`, noVNC on port `6080`, and Chromium CDP on port `9222`.
- **`platform-arm64`**: `docker/vivid-desktop.Dockerfile` and `cargo xtask fixtures --arch arm64 --vivid --vivid-desktop` are multi-arch; once `fixtures/vivid/arm64.config` adds the same desktop kernel options, arm64 can boot the identical guest image.
