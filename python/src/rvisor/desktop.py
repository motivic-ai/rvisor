"""High-level Vivid desktop sandbox wrapper (`rvisor.DesktopSandbox`).

Drives the Vivid desktop guest image contract (`fixtures/vivid/desktop/` and
`docker/vivid-desktop.Dockerfile`):
- `/usr/local/bin/rvisor-desktop-start [--stop]`
- `/usr/local/bin/rvisor-desktop-ready [--timeout <secs>]`
- `/usr/local/bin/rvisor-desktop-ctl {geometry|screenshot|click|type|press}`
- `noVNC` / `websockify` on port `6080` (`/vnc.html`)
- Chromium DevTools Protocol (CDP) on port `9222` (`/json/version`)
"""

from __future__ import annotations

import base64
import binascii
from dataclasses import dataclass
import json
import math
from pathlib import Path
from typing import Any, Mapping, Sequence

from .client import Client
from .errors import NotFoundError, RvisorError
from .sdk import App, Image, Sandbox, Tunnel
from .types import (
    ExecResult,
    GuestArch,
    GuestArchLiteral,
    JobRuntime,
    JobTier,
    RuntimeLiteral,
    Snapshot,
    TerminateResponse,
    TierLiteral,
)

DEFAULT_DESKTOP_DISPLAY = ":99"
DEFAULT_DESKTOP_RESOLUTION = "1280x720x24"
DEFAULT_DESKTOP_URL = "about:blank"
DEFAULT_VNC_PORT = 6080
DEFAULT_CDP_PORT = 9222

_PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
# `POST /v1/sandboxes/<id>/exec` returns UTF-8 JSON `stdout`, so transfer PNG
# bytes losslessly by writing to a guest temp file via `rvisor-desktop-ctl`
# and base64-encoding it. Static command string: zero interpolated user input.
_SCREENSHOT_B64_SH = (
    'tmp=$(mktemp /tmp/rvisor-shot-XXXXXX.png); '
    'trap \'rm -f "$tmp"\' EXIT INT TERM; '
    'rvisor-desktop-ctl screenshot "$tmp" && base64 "$tmp"'
)


def _validate_port(port: int, name: str) -> int:
    if isinstance(port, bool) or not isinstance(port, int) or port < 1 or port > 65535:
        raise ValueError(f"{name} must be an integer between 1 and 65535, got {port!r}")
    return port


def _validate_timeout_secs(timeout: float, name: str = "timeout") -> int:
    if isinstance(timeout, bool) or not isinstance(timeout, (int, float)):
        raise ValueError(f"{name} must be a positive finite number, got {timeout!r}")
    if not math.isfinite(timeout) or timeout <= 0:
        raise ValueError(f"{name} must be a positive finite number, got {timeout!r}")
    return max(1, math.ceil(timeout))


def _validate_non_empty_str(value: str, name: str) -> str:
    if not isinstance(value, str):
        raise TypeError(f"{name} must be a str, got {type(value).__name__}")
    if not value.strip():
        raise ValueError(f"{name} must not be empty")
    return value


def _parse_geometry(raw: str) -> tuple[int, int]:
    cleaned = raw.strip()
    if not cleaned:
        raise ValueError("desktop geometry output is empty")
    parts = cleaned.split()
    if len(parts) == 1 and ("x" in parts[0] or "X" in parts[0]):
        parts = parts[0].lower().split("x")
    if len(parts) != 2:
        raise ValueError(f"expected 'WIDTH HEIGHT' geometry, got {raw!r}")
    try:
        width = int(parts[0])
        height = int(parts[1])
    except ValueError as exc:
        raise ValueError(f"invalid desktop geometry {raw!r}") from exc
    if width <= 0 or height <= 0:
        raise ValueError(f"desktop geometry dimensions must be positive, got {width}x{height}")
    return (width, height)


@dataclass(frozen=True)
class DesktopReadyInfo:
    """Readiness report returned by `rvisor-desktop-ready`."""

    display: str
    width: int
    height: int
    vnc_port: int
    cdp_port: int
    cdp_version: dict[str, Any]

    @property
    def geometry(self) -> tuple[int, int]:
        return (self.width, self.height)

    @property
    def web_socket_debugger_url(self) -> str | None:
        raw = self.cdp_version.get("webSocketDebuggerUrl")
        return raw if isinstance(raw, str) and raw else None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> DesktopReadyInfo:
        if not isinstance(data, Mapping):
            raise ValueError(f"expected mapping for DesktopReadyInfo, got {type(data).__name__}")

        raw_display = data.get("display")
        if not isinstance(raw_display, str) or not raw_display.strip():
            raise ValueError("DesktopReadyInfo missing non-empty 'display'")

        if "geometry" in data and data["geometry"] is not None:
            if not isinstance(data["geometry"], str):
                raise ValueError(
                    f"DesktopReadyInfo 'geometry' must be a str, got {type(data['geometry']).__name__}"
                )
            width, height = _parse_geometry(data["geometry"])
        else:
            raw_w = data.get("width")
            raw_h = data.get("height")
            if (
                isinstance(raw_w, bool)
                or not isinstance(raw_w, int)
                or isinstance(raw_h, bool)
                or not isinstance(raw_h, int)
                or raw_w <= 0
                or raw_h <= 0
            ):
                raise ValueError("DesktopReadyInfo missing valid 'geometry' or positive 'width'/'height'")
            width, height = raw_w, raw_h

        vnc_port = _validate_port(data.get("vnc_port"), "vnc_port")  # type: ignore[arg-type]
        cdp_port = _validate_port(data.get("cdp_port"), "cdp_port")  # type: ignore[arg-type]

        raw_cdp = data.get("cdp_version")
        if not isinstance(raw_cdp, Mapping):
            raise ValueError("DesktopReadyInfo missing mapping 'cdp_version'")

        return cls(
            display=raw_display.strip(),
            width=width,
            height=height,
            vnc_port=vnc_port,
            cdp_port=cdp_port,
            cdp_version=dict(raw_cdp),
        )


class DesktopSandbox:
    """High-level wrapper around a Vivid desktop `Sandbox`.

    Starts the guest Xvfb + openbox + noVNC + Chromium CDP stack, exposes optional
    tunnels for noVNC (`6080`) and CDP (`9222`), and provides typed methods for
    screenshots and GUI input via `rvisor-desktop-ctl`.
    """

    def __init__(
        self,
        sandbox: Sandbox,
        *,
        display: str = DEFAULT_DESKTOP_DISPLAY,
        resolution: str = DEFAULT_DESKTOP_RESOLUTION,
        start_url: str = DEFAULT_DESKTOP_URL,
        vnc_password: str | None = None,
        vnc_port: int = DEFAULT_VNC_PORT,
        cdp_port: int = DEFAULT_CDP_PORT,
        vnc_tunnel: Tunnel | None = None,
        cdp_tunnel: Tunnel | None = None,
        ready_info: DesktopReadyInfo | None = None,
        owns_sandbox: bool = False,
    ) -> None:
        self._sandbox = sandbox
        self._display = _validate_non_empty_str(display, "display")
        self._resolution = _validate_non_empty_str(resolution, "resolution")
        self._start_url = _validate_non_empty_str(start_url, "start_url")
        self._vnc_password = vnc_password
        self._vnc_port = _validate_port(vnc_port, "vnc_port")
        self._cdp_port = _validate_port(cdp_port, "cdp_port")
        self._vnc_tunnel = vnc_tunnel
        self._cdp_tunnel = cdp_tunnel
        self._ready_info = ready_info
        self._owns_sandbox = bool(owns_sandbox)
        self._closed = False

    @classmethod
    def create(
        cls,
        *,
        image: Image | Snapshot | str | None = None,
        runtime: RuntimeLiteral | JobRuntime = "vivid",
        display: str = DEFAULT_DESKTOP_DISPLAY,
        resolution: str = DEFAULT_DESKTOP_RESOLUTION,
        start_url: str = DEFAULT_DESKTOP_URL,
        vnc_password: str | None = None,
        vnc_port: int = DEFAULT_VNC_PORT,
        cdp_port: int = DEFAULT_CDP_PORT,
        expose_tunnels: bool = True,
        public_tunnels: bool = False,
        ready_timeout: float = 30.0,
        vcpus: float | None = None,
        cpu: float | None = None,
        ram_mib: int | None = None,
        memory: int | None = None,
        disk_mib: int | None = None,
        tier: TierLiteral | JobTier = "on-demand",
        arch: GuestArchLiteral | GuestArch | None = None,
        region: str | None = None,
        env: Mapping[str, str] | None = None,
        app: App | None = None,
        client: Client | None = None,
    ) -> DesktopSandbox:
        """Boot a Vivid desktop sandbox, start the desktop stack, wait for readiness,
        and optionally expose noVNC (`6080`) and Chromium CDP (`9222`) tunnels.
        """
        _validate_non_empty_str(display, "display")
        _validate_non_empty_str(resolution, "resolution")
        _validate_non_empty_str(start_url, "start_url")
        _validate_port(vnc_port, "vnc_port")
        _validate_port(cdp_port, "cdp_port")
        _validate_timeout_secs(ready_timeout, "ready_timeout")

        if cpu is not None and vcpus is not None:
            raise ValueError("pass either `cpu` or `vcpus`, not both")
        if memory is not None and ram_mib is not None:
            raise ValueError("pass either `memory` or `ram_mib`, not both")

        resolved_vcpus = vcpus if vcpus is not None else cpu
        resolved_ram_mib = ram_mib if ram_mib is not None else memory

        sb = Sandbox.create(
            image=image,
            runtime=runtime,
            tier=tier,
            vcpus=resolved_vcpus,
            ram_mib=resolved_ram_mib,
            disk_mib=disk_mib,
            arch=arch,
            region=region,
            env=env,
            wait=True,
            app=app,
            client=client,
        )

        desktop = cls(
            sb,
            display=display,
            resolution=resolution,
            start_url=start_url,
            vnc_password=vnc_password,
            vnc_port=vnc_port,
            cdp_port=cdp_port,
            owns_sandbox=True,
        )
        try:
            desktop.start(
                display=display,
                resolution=resolution,
                start_url=start_url,
                vnc_password=vnc_password,
            )
            desktop.wait_ready(timeout=ready_timeout)
            if expose_tunnels:
                desktop.expose_tunnels(public=public_tunnels)
        except BaseException:
            try:
                sb.terminate()
            except Exception:
                pass
            raise
        return desktop

    @classmethod
    def from_sandbox(
        cls,
        sandbox: Sandbox,
        *,
        display: str = DEFAULT_DESKTOP_DISPLAY,
        resolution: str = DEFAULT_DESKTOP_RESOLUTION,
        start_url: str = DEFAULT_DESKTOP_URL,
        vnc_password: str | None = None,
        vnc_port: int = DEFAULT_VNC_PORT,
        cdp_port: int = DEFAULT_CDP_PORT,
        expose_tunnels: bool = False,
        public_tunnels: bool = False,
        wait: bool = False,
        ready_timeout: float = 30.0,
        owns_sandbox: bool = False,
    ) -> DesktopSandbox:
        """Attach to an already-running Vivid desktop `Sandbox`."""
        desktop = cls(
            sandbox,
            display=display,
            resolution=resolution,
            start_url=start_url,
            vnc_password=vnc_password,
            vnc_port=vnc_port,
            cdp_port=cdp_port,
            owns_sandbox=owns_sandbox,
        )
        if wait:
            desktop.wait_ready(timeout=ready_timeout)
        if expose_tunnels:
            desktop.expose_tunnels(public=public_tunnels)
        return desktop

    @property
    def id(self) -> str:
        return self._sandbox.id

    @property
    def sandbox(self) -> Sandbox:
        return self._sandbox

    @property
    def display(self) -> str:
        return self._display

    @property
    def vnc_port(self) -> int:
        return self._vnc_port

    @property
    def cdp_port(self) -> int:
        return self._cdp_port

    @property
    def vnc_tunnel(self) -> Tunnel | None:
        return self._vnc_tunnel

    @property
    def cdp_tunnel(self) -> Tunnel | None:
        return self._cdp_tunnel

    @property
    def vnc_url(self) -> str | None:
        if self._vnc_tunnel is None or not self._vnc_tunnel.url:
            return None
        base = self._vnc_tunnel.url.rstrip("/")
        if base.endswith("/vnc.html"):
            return base
        return f"{base}/vnc.html"

    @property
    def cdp_url(self) -> str | None:
        if self._cdp_tunnel is None or not self._cdp_tunnel.url:
            return None
        return self._cdp_tunnel.url.rstrip("/")

    @property
    def ready_info(self) -> DesktopReadyInfo | None:
        return self._ready_info

    def _exec_checked(
        self,
        argv: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        timeout: float | None = None,
        label: str | None = None,
    ) -> ExecResult:
        res = self._sandbox.exec(list(argv), env=env, timeout=timeout)
        if res.exit_code != 0:
            cmd_label = label or (argv[0] if argv else "desktop command")
            details: list[str] = []
            stderr = res.stderr.strip()
            stdout = res.stdout.strip()
            if stderr:
                details.append(f"stderr={stderr[:400]!r}")
            if stdout:
                details.append(f"stdout={stdout[:400]!r}")
            suffix = f" ({', '.join(details)})" if details else ""
            raise RvisorError(f"{cmd_label} failed with exit code {res.exit_code}{suffix}")
        return res

    def expose_tunnels(self, *, public: bool = False) -> tuple[Tunnel, Tunnel]:
        """Expose (or reuse) tunnels for the noVNC and Chromium CDP ports."""
        self._vnc_tunnel = self._sandbox.tunnel(self._vnc_port, public=public)
        self._cdp_tunnel = self._sandbox.tunnel(self._cdp_port, public=public)
        return (self._vnc_tunnel, self._cdp_tunnel)

    def start(
        self,
        *,
        display: str | None = None,
        resolution: str | None = None,
        start_url: str | None = None,
        vnc_password: str | None = None,
        timeout: float = 30.0,
    ) -> None:
        """Start (idempotently) the guest desktop stack via `rvisor-desktop-start`."""
        eff_display = _validate_non_empty_str(
            self._display if display is None else display, "display"
        )
        eff_resolution = _validate_non_empty_str(
            self._resolution if resolution is None else resolution, "resolution"
        )
        eff_url = _validate_non_empty_str(
            self._start_url if start_url is None else start_url, "start_url"
        )
        eff_password = self._vnc_password if vnc_password is None else vnc_password

        self._display = eff_display
        self._resolution = eff_resolution
        self._start_url = eff_url
        self._vnc_password = eff_password

        env: dict[str, str] = {
            "RVISOR_DESKTOP_DISPLAY": eff_display,
            "RVISOR_DESKTOP_RESOLUTION": eff_resolution,
            "RVISOR_DESKTOP_URL": eff_url,
            "RVISOR_VNC_PORT": str(self._vnc_port),
            "RVISOR_CDP_PORT": str(self._cdp_port),
        }
        if eff_password:
            env["RVISOR_VNC_PASSWORD"] = eff_password

        self._exec_checked(["rvisor-desktop-start"], env=env, timeout=timeout)

    def stop_desktop(self, *, timeout: float = 30.0) -> None:
        """Stop all desktop guest services via `rvisor-desktop-start --stop`."""
        self._exec_checked(
            ["rvisor-desktop-start", "--stop"],
            env={"RVISOR_DESKTOP_DISPLAY": self._display},
            timeout=timeout,
            label="rvisor-desktop-start --stop",
        )

    def wait_ready(self, *, timeout: float = 30.0) -> DesktopReadyInfo:
        """Wait for X11, noVNC, and Chromium CDP readiness via `rvisor-desktop-ready`."""
        timeout_secs = _validate_timeout_secs(timeout, "timeout")
        exec_timeout = min(3600.0, float(timeout_secs) + 15.0)
        res = self._exec_checked(
            ["rvisor-desktop-ready", "--timeout", str(timeout_secs)],
            env={
                "RVISOR_DESKTOP_DISPLAY": self._display,
                "RVISOR_VNC_PORT": str(self._vnc_port),
                "RVISOR_CDP_PORT": str(self._cdp_port),
            },
            timeout=exec_timeout,
            label="rvisor-desktop-ready",
        )
        lines = [line.strip() for line in res.stdout.splitlines() if line.strip()]
        if not lines:
            raise RvisorError("rvisor-desktop-ready returned empty stdout")
        try:
            payload = json.loads(lines[-1])
        except json.JSONDecodeError as exc:
            raise RvisorError(f"rvisor-desktop-ready returned invalid JSON: {exc}") from exc
        try:
            info = DesktopReadyInfo.from_dict(payload)
        except ValueError as exc:
            raise RvisorError(f"rvisor-desktop-ready returned invalid payload: {exc}") from exc
        self._ready_info = info
        return info

    def geometry(self, *, timeout: float = 15.0) -> tuple[int, int]:
        """Return the current X11 screen `(width, height)` via `rvisor-desktop-ctl geometry`."""
        res = self._exec_checked(
            ["rvisor-desktop-ctl", "geometry"],
            env={"RVISOR_DESKTOP_DISPLAY": self._display},
            timeout=timeout,
            label="rvisor-desktop-ctl geometry",
        )
        try:
            return _parse_geometry(res.stdout)
        except ValueError as exc:
            raise RvisorError(f"rvisor-desktop-ctl geometry returned invalid output: {exc}") from exc

    def screenshot(
        self,
        path: str | Path | None = None,
        *,
        timeout: float = 30.0,
    ) -> bytes:
        """Capture a PNG screenshot of the desktop and return raw PNG bytes.

        If `path` is provided, the PNG bytes are also written to that path.
        Uses `rvisor-desktop-ctl screenshot` piped through `base64` so binary PNG
        bytes transfer losslessly over the UTF-8 JSON `exec` API.
        """
        res = self._exec_checked(
            ["sh", "-eu", "-c", _SCREENSHOT_B64_SH],
            env={"RVISOR_DESKTOP_DISPLAY": self._display},
            timeout=timeout,
            label="rvisor-desktop-ctl screenshot",
        )
        encoded = res.stdout.strip()
        if not encoded:
            raise RvisorError("rvisor-desktop-ctl screenshot returned empty output")
        try:
            data = base64.b64decode(encoded, validate=False)
        except (binascii.Error, ValueError) as exc:
            raise RvisorError(f"rvisor-desktop-ctl screenshot returned invalid base64: {exc}") from exc
        if not data.startswith(_PNG_SIGNATURE):
            raise RvisorError("rvisor-desktop-ctl screenshot did not return valid PNG data")
        if path is not None:
            out_path = Path(path)
            out_path.write_bytes(data)
        return data

    def click(
        self,
        x: int,
        y: int,
        *,
        button: int = 1,
        timeout: float = 15.0,
    ) -> None:
        """Move the cursor to `(x, y)` and click mouse `button` (`1..=5`)."""
        if isinstance(x, bool) or not isinstance(x, int) or x < 0:
            raise ValueError(f"x must be a non-negative int, got {x!r}")
        if isinstance(y, bool) or not isinstance(y, int) or y < 0:
            raise ValueError(f"y must be a non-negative int, got {y!r}")
        if isinstance(button, bool) or not isinstance(button, int) or button < 1 or button > 5:
            raise ValueError(f"button must be an int between 1 and 5, got {button!r}")
        self._exec_checked(
            ["rvisor-desktop-ctl", "click", str(x), str(y), str(button)],
            env={"RVISOR_DESKTOP_DISPLAY": self._display},
            timeout=timeout,
            label="rvisor-desktop-ctl click",
        )

    def type_text(self, text: str, *, timeout: float = 30.0) -> None:
        """Type literal `text` into the focused X11 window via argv (no shell interpolation)."""
        if not isinstance(text, str):
            raise TypeError(f"text must be a str, got {type(text).__name__}")
        if not text:
            raise ValueError("text must not be empty")
        self._exec_checked(
            ["rvisor-desktop-ctl", "type", text],
            env={"RVISOR_DESKTOP_DISPLAY": self._display},
            timeout=timeout,
            label="rvisor-desktop-ctl type",
        )

    def press(self, key: str, *, timeout: float = 15.0) -> None:
        """Send an X11 keysym / chord (e.g. `'Return'`, `'ctrl+l'`) via `rvisor-desktop-ctl press`."""
        _validate_non_empty_str(key, "key")
        self._exec_checked(
            ["rvisor-desktop-ctl", "press", key],
            env={"RVISOR_DESKTOP_DISPLAY": self._display},
            timeout=timeout,
            label="rvisor-desktop-ctl press",
        )

    def terminate(
        self,
        *,
        grace: float | None = None,
        grace_ms: int | None = None,
    ) -> TerminateResponse:
        """Terminate the underlying Vivid sandbox."""
        self._closed = True
        return self._sandbox.terminate(grace=grace, grace_ms=grace_ms)

    def close(self) -> None:
        """Terminate the underlying sandbox if this `DesktopSandbox` owns it."""
        if not self._owns_sandbox or self._closed:
            self._closed = True
            return
        self._closed = True
        try:
            self._sandbox.terminate()
        except NotFoundError:
            pass

    def __enter__(self) -> DesktopSandbox:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if not self._owns_sandbox or self._closed:
            return
        self._closed = True
        try:
            self._sandbox.terminate()
        except NotFoundError:
            pass
        except RvisorError:
            if exc_type is None:
                raise

    def __repr__(self) -> str:
        return f"DesktopSandbox(id={self.id!r}, display={self._display!r})"


__all__ = [
    "DEFAULT_CDP_PORT",
    "DEFAULT_DESKTOP_DISPLAY",
    "DEFAULT_DESKTOP_RESOLUTION",
    "DEFAULT_DESKTOP_URL",
    "DEFAULT_VNC_PORT",
    "DesktopReadyInfo",
    "DesktopSandbox",
]
