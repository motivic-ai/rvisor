"""Shared E2E harness: CaseResult, HTTP helpers, runner, and managed local stack/data launchers."""

from __future__ import annotations

from dataclasses import dataclass
import http.client
import json
import os
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable, Mapping, Sequence
from urllib.parse import urlsplit

# Allow running directly as `python3 e2e/run_e2e.py` without requiring `pip install -e python`.
_REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
_SDK_SRC = os.path.join(_REPO_ROOT, "python", "src")
if _SDK_SRC not in sys.path and os.path.isdir(_SDK_SRC):
    sys.path.insert(0, _SDK_SRC)

import rvisor  # noqa: E402
from rvisor.client import resolve_api_key, resolve_api_url  # noqa: E402
from rvisor.data_client import resolve_data_url  # noqa: E402
from rvisor.errors import ConfigurationError, UnsupportedOperationError  # noqa: E402

# Monotonic binary version tag matching `rvisor_protocol::BINARY_VERSION_TAG`.
_BINARY_VERSION = "v1"

def _http_request(
    base_url: str,
    method: str,
    path: str,
    *,
    api_key: str | None = None,
    json_body: Mapping[str, Any] | None = None,
    accept: str = "application/json",
    timeout: float = 10.0,
) -> tuple[int, dict[str, str], str]:
    """Perform a single HTTP/1.1 request and return `(status, lowercased_headers, body_text)`."""
    parts = urlsplit(base_url)
    conn_cls = http.client.HTTPSConnection if parts.scheme == "https" else http.client.HTTPConnection
    conn = conn_cls(parts.hostname, parts.port, timeout=timeout)
    headers: dict[str, str] = {"Accept": accept}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    body_bytes: bytes | None = None
    if json_body is not None:
        body_bytes = json.dumps(json_body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    try:
        conn.request(method, path, body=body_bytes, headers=headers)
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        hdrs = {k.lower(): v for k, v in resp.getheaders()}
        return resp.status, hdrs, raw
    finally:
        conn.close()


@dataclass
class CaseResult:
    tier: str
    name: str
    status: str  # "pass" | "fail" | "skip"
    duration_ms: float
    detail: str = ""


class _SkipCase(Exception):
    """Raised when an E2E case is intentionally skipped for host/environment reasons."""


def _percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    idx = int(round((pct / 100.0) * (len(sorted_vals) - 1)))
    idx = max(0, min(len(sorted_vals) - 1, idx))
    return sorted_vals[idx]


def _safe_api_url() -> str:
    try:
        return resolve_api_url()
    except ConfigurationError:
        return ""


def _safe_data_url() -> str:
    try:
        return resolve_data_url()
    except ConfigurationError:
        return ""


def _run_case(
    tier: str,
    name: str,
    fn: Callable[[], str | None],
    *,
    strict: bool,
) -> CaseResult:
    t0 = time.perf_counter()
    try:
        note = fn() or ""
        return CaseResult(
            tier=tier,
            name=name,
            status="pass",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            detail=note,
        )
    except _SkipCase as exc:
        return CaseResult(
            tier=tier,
            name=name,
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            detail=str(exc),
        )
    except UnsupportedOperationError as exc:
        elapsed = (time.perf_counter() - t0) * 1000.0
        if strict:
            return CaseResult(
                tier=tier,
                name=name,
                status="fail",
                duration_ms=elapsed,
                detail=f"strict mode failed on HTTP 501: {exc}",
            )
        return CaseResult(
            tier=tier,
            name=name,
            status="skip",
            duration_ms=elapsed,
            detail=f"not implemented on server (HTTP 501): {exc.message}",
        )
    except Exception as exc:
        return CaseResult(
            tier=tier,
            name=name,
            status="fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            detail=f"{type(exc).__name__}: {exc}",
        )


# Warden `Ready` precedes the guest's own `rt_sigaction(SIGTERM)`; terminate after this settle.
# Issue #338 tracks a guest-driven ready signal to replace both settles.
_GUEST_SIGTERM_SETTLE_S = 0.25
_GUEST_SIGTERM_RETRY_SETTLE_S = 1.0
# `128 + SIGTERM`: the guest died by the default action before installing its handler.
_SIGTERM_DEFAULT_EXIT = 143




def _find_workspace_binary(name: str, *, prefer_release: bool = False) -> str | None:
    target_roots: list[str] = []
    env_target = os.environ.get("CARGO_TARGET_DIR", "").strip()
    if env_target:
        target_roots.append(env_target)
    target_roots.append(os.path.join(_REPO_ROOT, "target"))
    profiles = ("release", "debug") if prefer_release else ("debug", "release")
    for root in target_roots:
        for profile in profiles:
            candidate = os.path.join(root, profile, name)
            if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
                return candidate
    return shutil.which(name)


def _find_data_binary() -> str | None:
    return _find_workspace_binary("rvisor-infra-data")


class _ManagedLocalStack:
    """RAII launcher for `rvisor local up --mode <real|auto|sim>` in E2E runs."""

    def __init__(
        self,
        rvisor_bin: str,
        *,
        mode: str = "real",
        worker: str = "null",
        capacity: int = 256,
        strict_g1: bool = False,
        api_key: str | None = None,
        shell: bool = False,
        ubuntu_tarball: str | None = None,
        bind_host: str | None = None,
        egress_uplink_allow: Sequence[str] | None = None,
        startup_timeout: float = 15.0,
    ) -> None:
        self._tmpdir = tempfile.TemporaryDirectory(prefix="rvisor-e2e-stack-")
        self._proc: subprocess.Popen[bytes] | None = None
        self._log_fh: Any = None
        self._log_path = os.path.join(self._tmpdir.name, "local-stack.log")
        self.api_url: str | None = None
        self.api_key: str | None = api_key
        self.rpc_url: str | None = None
        self.data_url: str | None = None
        self.spec_digest: str | None = None
        self.image_digest: str | None = None
        self.shell_spec_digest: str | None = None
        self.ubuntu_image_id: str | None = None
        try:
            state_dir = os.path.join(self._tmpdir.name, "state")
            env_file = os.path.join(self._tmpdir.name, "stack.env")
            addr_file = os.path.join(self._tmpdir.name, "stack.addr")
            os.makedirs(state_dir, exist_ok=True)
            bin_dir = os.path.dirname(os.path.abspath(rvisor_bin))
            cmd = [
                rvisor_bin,
                "local",
                "up",
                "--mode",
                mode,
                "--worker",
                worker,
                "--port",
                "0",
                "--state-dir",
                state_dir,
                "--bin-dir",
                bin_dir,
                "--env-file",
                env_file,
                "--addr-file",
                addr_file,
                "--capacity",
                str(capacity),
                "--startup-timeout-ms",
                str(int(startup_timeout * 1000)),
                "--exit-on-stdin-eof",
            ]
            if strict_g1:
                cmd.append("--strict-g1")
            if api_key:
                cmd.extend(["--api-key", api_key])
            if shell:
                cmd.append("--shell")
            if ubuntu_tarball:
                cmd.extend(["--ubuntu-tarball", ubuntu_tarball])
            if bind_host:
                cmd.extend(["--bind-host", bind_host])
            for cidr in egress_uplink_allow or ():
                cmd.extend(["--egress-uplink-allow", cidr])

            self._log_fh = open(self._log_path, "wb")
            self._proc = subprocess.Popen(
                cmd,
                stdin=subprocess.PIPE,
                stdout=self._log_fh,
                stderr=subprocess.STDOUT,
                start_new_session=(os.name == "posix"),
            )

            deadline = time.monotonic() + startup_timeout
            while time.monotonic() < deadline:
                if os.path.isfile(env_file):
                    with open(env_file, "r", encoding="utf-8") as fh:
                        text = fh.read()
                    parsed: dict[str, str] = {}
                    for raw_line in text.splitlines():
                        line = raw_line.strip()
                        if "=" in line and not line.startswith("#"):
                            k, v = line.split("=", 1)
                            parsed[k.strip()] = v.strip()
                    if parsed.get("RVISOR_API_URL"):
                        self.api_url = parsed["RVISOR_API_URL"]
                        self.rpc_url = parsed.get("RVISOR_RPC_URL") or None
                        self.data_url = parsed.get("RVISOR_DATA_URL") or None
                        self.spec_digest = parsed.get("RVISOR_SPEC_DIGEST") or None
                        self.image_digest = parsed.get("RVISOR_IMAGE_DIGEST") or None
                        self.shell_spec_digest = parsed.get("RVISOR_SHELL_SPEC_DIGEST") or None
                        self.ubuntu_image_id = parsed.get("RVISOR_UBUNTU_IMAGE_ID") or None
                        break
                if self._proc.poll() is not None:
                    break
                time.sleep(0.025)

            if not self.api_url:
                logs = self._read_logs()
                rc = self._proc.poll()
                raise RuntimeError(
                    f"`rvisor local up --mode {mode} --worker {worker}` failed to start "
                    f"(rc={rc}):\n{logs}"
                )
        except BaseException:
            self.close()
            raise

    def _read_logs(self) -> str:
        try:
            if self._log_fh is not None:
                self._log_fh.flush()
            with open(self._log_path, "r", encoding="utf-8", errors="replace") as fh:
                return fh.read()[-4000:]
        except OSError:
            return ""

    def close(self) -> None:
        proc = self._proc
        self._proc = None
        try:
            if proc is not None:
                try:
                    if proc.stdin is not None:
                        proc.stdin.close()
                except OSError:
                    pass
                if proc.poll() is None:
                    try:
                        proc.wait(timeout=3.0)
                    except subprocess.TimeoutExpired:
                        # SIGTERM the exact PID so `rvisor`'s Drop reaps its stack children;
                        # they lead their own process groups, so the SIGKILL fallback cannot.
                        proc.terminate()
                        try:
                            proc.wait(timeout=10.0)
                        except subprocess.TimeoutExpired:
                            if os.name == "posix":
                                try:
                                    os.killpg(proc.pid, signal.SIGKILL)
                                except ProcessLookupError:
                                    pass
                            else:
                                proc.kill()
                            try:
                                proc.wait(timeout=2.0)
                            except subprocess.TimeoutExpired:
                                pass
        finally:
            if self._log_fh is not None:
                try:
                    self._log_fh.close()
                except OSError:
                    pass
                self._log_fh = None
            self._tmpdir.cleanup()


class _ManagedDataServer:
    """Best-effort RAII launcher for a locally built `rvisor-infra-data` binary."""

    def __init__(self, binary: str) -> None:
        self._tmpdir = tempfile.TemporaryDirectory(prefix="rvisor-e2e-data-")
        self._proc: subprocess.Popen[bytes] | None = None
        self.url: str | None = None
        try:
            state_dir = os.path.join(self._tmpdir.name, "data-state")
            addr_file = os.path.join(self._tmpdir.name, "data.addr")
            os.makedirs(state_dir, exist_ok=True)
            self._proc = subprocess.Popen(
                [
                    binary,
                    "--listen",
                    "127.0.0.1:0",
                    "--state-dir",
                    state_dir,
                    "--addr-file",
                    addr_file,
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            deadline = time.monotonic() + 3.0
            while time.monotonic() < deadline:
                if os.path.isfile(addr_file):
                    with open(addr_file, "r", encoding="utf-8") as fh:
                        text = fh.read().strip()
                    if text:
                        self.url = text.splitlines()[0].strip()
                        break
                if self._proc.poll() is not None:
                    break
                time.sleep(0.02)
            if not self.url:
                self.close()
        except BaseException:
            self.close()
            raise

    def close(self) -> None:
        if self._proc is not None:
            if self._proc.poll() is None:
                self._proc.terminate()
                try:
                    self._proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    self._proc.kill()
                    self._proc.wait(timeout=2.0)
            self._proc = None
        self._tmpdir.cleanup()



def _ms_stats(vals: list[float]) -> dict[str, float]:
    s = sorted(vals)
    if not s:
        return {"n": 0}
    return {"n": len(s), "min": round(s[0], 3), "p50": round(_percentile(s, 50), 3), "max": round(s[-1], 3)}



def _terminate_process_group(proc: subprocess.Popen[str]) -> None:
    """Terminate a child process and its POSIX process group cleanly, then reap it."""
    if os.name == "posix":
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            proc.wait(timeout=2.0)
            return
        except subprocess.TimeoutExpired:
            pass
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    else:
        proc.kill()
    try:
        proc.communicate(timeout=5.0)
    except Exception:
        try:
            proc.wait(timeout=5.0)
        except Exception:
            pass


