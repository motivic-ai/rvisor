"""Remote (`remote`) and interactive PTY (`shell`) E2E tiers."""

from __future__ import annotations

import http.client
import json
import os
import secrets
import select
import signal
import subprocess
import sys
import time
from typing import Any, Mapping
from urllib.parse import urlsplit

from harness import (
    CaseResult,
    _GUEST_SIGTERM_RETRY_SETTLE_S,
    _GUEST_SIGTERM_SETTLE_S,
    _SIGTERM_DEFAULT_EXIT,
    _SkipCase,
    _find_workspace_binary,
    _http_request,
    _ms_stats,
    _run_case,
    _safe_api_url,
    _safe_data_url,
    _terminate_process_group,
    resolve_api_key,
    resolve_api_url,
    rvisor,
)
from rvisor.client import generate_request_id

_REMOTE_GUEST_OUTPUT = "not readable through the API yet (issue 356): exit status only"

_CLIENT_ENV_KEYS = (
    "RVISOR_API_URL",
    "RVISOR_API_KEY",
    "RVISOR_RPC_URL",
    "RVISOR_SPEC_DIGEST",
    "RVISOR_SHELL_SPEC_DIGEST",
    "RVISOR_UBUNTU_IMAGE_ID",
    "RVISOR_DATA_URL",
)


def _read_client_env(path: str) -> dict[str, str]:
    with open(path, "r", encoding="utf-8") as fh:
        pairs = [line.strip().partition("=") for line in fh]
    return {k: v for k, sep, v in pairs if sep and k in _CLIENT_ENV_KEYS and v}


def _shell_spec_digest(
    explicit: str | None,
    local_stack: str | None,
    client_env: Mapping[str, str],
    environ: Mapping[str, str],
) -> str | None:
    return (
        explicit
        or local_stack
        or client_env.get("RVISOR_SHELL_SPEC_DIGEST")
        or client_env.get("RVISOR_SPEC_DIGEST")
        or environ.get("RVISOR_SHELL_SPEC_DIGEST")
        or environ.get("RVISOR_SPEC_DIGEST")
    )


def _unauthenticated_status(url: str) -> int:
    parts = urlsplit(url)
    conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=10.0)
    try:
        conn.request("GET", "/v1/sandboxes")
        return conn.getresponse().status
    finally:
        conn.close()


def run_remote_tier(
    *, guest: rvisor.Image | None, iterations: int
) -> tuple[list[CaseResult], dict[str, Any]]:
    """Against a stack this run did not start: boot the seeded fixture, SIGTERM it, read its exit."""
    ready_ms: list[float] = []
    exit_ms: list[float] = []
    get_ms: list[float] = []
    exit_codes: list[int] = []
    sigterm_retries = 0

    def case_auth_enforced() -> str:
        status = _unauthenticated_status(resolve_api_url())
        if status != 401:
            raise AssertionError(f"GET /v1/sandboxes without a key returned {status}, expected 401")
        return "GET without a key -> 401"

    def case_health_and_workers() -> str:
        with rvisor.admin.AdminClient() as adm:
            if not adm.health().ok:
                raise AssertionError("/healthz not ok")
            workers = adm.list_workers()
            if not workers:
                raise AssertionError("no worker joined the stack")
            return f"workers={len(workers)}"

    def boot_and_exit(settle_s: float = _GUEST_SIGTERM_SETTLE_S) -> None:
        nonlocal sigterm_retries
        assert guest is not None
        req_id = generate_request_id()
        sb: rvisor.Sandbox | None = None
        try:
            t0 = time.perf_counter()
            sb = rvisor.Sandbox.create(image=guest, idempotency_key=req_id, wait=True)
            ready = (time.perf_counter() - t0) * 1000.0
            if sb.state != "running":
                raise AssertionError(f"guest {sb.id} is `{sb.state}` after create, expected `running`")
            for _ in range(10):
                t0 = time.perf_counter()
                if sb.status().is_exited:
                    raise AssertionError(f"guest {sb.id} exited before SIGTERM: {sb.info}")
                get_ms.append((time.perf_counter() - t0) * 1000.0)
            time.sleep(settle_s)
            t0 = time.perf_counter()
            sb.terminate()
            final = sb.wait(timeout=10.0, poll_interval=0.005)
            done = (time.perf_counter() - t0) * 1000.0
        except BaseException:
            # The request id names the sandbox even when the create call itself failed.
            try:
                (sb or rvisor.Sandbox.create(image=guest, idempotency_key=req_id, wait=False)).terminate()
            except rvisor.RvisorError as exc:
                held = sb.id if sb is not None else f"request_id={req_id}"
                print(f"[remote] could not terminate sandbox {held}; it may be left behind: {exc}", file=sys.stderr)
            raise
        if final.exit is None:
            raise AssertionError(f"guest {sb.id} has no exit record")
        if final.exit.exit_code == _SIGTERM_DEFAULT_EXIT and sigterm_retries == 0:
            sigterm_retries += 1
            return boot_and_exit(_GUEST_SIGTERM_RETRY_SETTLE_S)
        ready_ms.append(ready)
        exit_ms.append(done)
        exit_codes.append(final.exit.exit_code)
        if final.exit.exit_code != 0 or final.exit.exit_count != 1:
            raise AssertionError(f"expected exit_code=0 exit_count=1, got {final.exit}")

    def case_guest_lifecycle() -> str:
        if guest is None:
            raise RuntimeError(
                "no guest: pass --spec-digest <hex>, the RVISOR_SPEC_DIGEST value "
                "`rvisor local up --worker real` prints"
            )
        for _ in range(iterations):
            boot_and_exit()
        r, e = _ms_stats(ready_ms), _ms_stats(exit_ms)
        return (
            f"iters={iterations} create_to_ready_p50_ms={r['p50']:.2f} "
            f"terminate_to_exit_p50_ms={e['p50']:.2f} exit_code=0; guest output {_REMOTE_GUEST_OUTPUT}"
        )

    auth_case = (
        _run_case("remote", "auth_enforced", case_auth_enforced, strict=True)
        if resolve_api_key() is not None
        else CaseResult(tier="remote", name="auth_enforced", status="skip", duration_ms=0.0, detail="no key configured")
    )
    results = [auth_case] + [
        _run_case("remote", name, fn, strict=True)
        for name, fn in (
            ("health_and_workers", case_health_and_workers),
            ("guest_lifecycle", case_guest_lifecycle),
        )
    ]
    summary = {
        "api_url": _safe_api_url(),
        "transport": "rvrp" if os.environ.get("RVISOR_RPC_URL") else "http",
        "iterations": iterations,
        "create_to_ready_ms": _ms_stats(ready_ms),
        "terminate_to_exit_ms": _ms_stats(exit_ms),
        "get_sandbox_rtt_ms": _ms_stats(get_ms),
        "exit_codes": exit_codes,
        "sigterm_retries": sigterm_retries,
        "guest_output": _REMOTE_GUEST_OUTPUT,
        "ok": all(r.status != "fail" for r in results),
    }
    return results, summary


_SIM_SHELL_DUMMY_SPEC_DIGEST = "0" * 64


def _pty_read_until(
    master_fd: int,
    proc: subprocess.Popen[bytes],
    needles: tuple[bytes, ...],
    buf: bytearray,
    deadline: float,
) -> bytes:
    """Read from `master_fd` until any needle appears in `buf` or deadline/exit."""
    import select

    while True:
        for n in needles:
            if n in buf:
                return n
        rem = deadline - time.monotonic()
        if rem <= 0.0:
            raise AssertionError(
                f"timed out waiting for {[n.decode('utf-8', 'replace') for n in needles]!r}; "
                f"captured={buf[-600:].decode('utf-8', 'replace')!r}"
            )
        rlist, _, _ = select.select([master_fd], [], [], min(0.05, rem))
        if rlist:
            try:
                chunk = os.read(master_fd, 4096)
            except OSError:
                chunk = b""
            if chunk:
                buf.extend(chunk)
                continue
            # PTY EOF (slave closed)
            for n in needles:
                if n in buf:
                    return n
            raise AssertionError(
                f"rvisor shell closed pty before {[n.decode('utf-8', 'replace') for n in needles]!r} "
                f"(rc={proc.poll()}); captured={buf[-600:].decode('utf-8', 'replace')!r}"
            )
        if proc.poll() is not None:
            # Drain any remaining bytes buffered in the pty.
            while True:
                r2, _, _ = select.select([master_fd], [], [], 0.01)
                if not r2:
                    break
                try:
                    chunk = os.read(master_fd, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                buf.extend(chunk)
            for n in needles:
                if n in buf:
                    return n
            raise AssertionError(
                f"rvisor shell exited early (rc={proc.returncode}) before "
                f"{[n.decode('utf-8', 'replace') for n in needles]!r}; "
                f"captured={buf[-600:].decode('utf-8', 'replace')!r}"
            )


def run_shell_tier(
    *,
    rvisor_bin: str | None,
    spec_digest: str | None,
    is_sim: bool,
    step_timeout: float = 20.0,
) -> tuple[list[CaseResult], dict[str, Any]]:
    """Drive `rvisor shell` on a real Unix pty, check exit status, ephemeral cleanup, and output."""
    summary: dict[str, Any] = {
        "api_url": _safe_api_url(),
        "mode": "sim" if is_sim else "real",
        "first_prompt_ms": None,
        "exit_code": None,
        "job_id": None,
        "ok": False,
    }
    state: dict[str, Any] = {"before_ids": set(), "job_id": None, "marker": "rvisor-shell-e2e-ok"}

    def case_pty_interactive_and_exit_status() -> str:
        if os.name != "posix":
            raise _SkipCase("pty shell tier requires a POSIX host")
        import fcntl
        import pty
        import struct
        import termios

        bin_path = rvisor_bin or _find_workspace_binary("rvisor")
        if not bin_path:
            raise AssertionError(
                "could not find `rvisor` binary (run `cargo build -p rvisor` or pass `--rvisor-bin`)"
            )
        effective_digest = spec_digest or (_SIM_SHELL_DUMMY_SPEC_DIGEST if is_sim else None)
        if not effective_digest:
            raise AssertionError(
                "shell tier requires RVISOR_SHELL_SPEC_DIGEST / --spec-digest (or `--local-stack --worker real --shell`)"
            )

        client = rvisor.Client()
        try:
            state["before_ids"] = {sb.job_id for sb in client.list_sandboxes()}
        finally:
            client.close()

        master_fd, slave_fd = pty.openpty()
        proc: subprocess.Popen[bytes] | None = None
        buf = bytearray()
        try:
            winsz = struct.pack("HHHH", 24, 80, 0, 0)
            fcntl.ioctl(master_fd, termios.TIOCSWINSZ, winsz)

            cmd = [bin_path, "shell", "--spec-digest", effective_digest]
            env = os.environ.copy()
            t0 = time.monotonic()
            proc = subprocess.Popen(
                cmd,
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                env=env,
                start_new_session=True,
                close_fds=True,
            )
            os.close(slave_fd)
            slave_fd = -1

            deadline = time.monotonic() + step_timeout
            if is_sim:
                _pty_read_until(master_fd, proc, (b"sim$ ",), buf, deadline)
                first_prompt_ms = round((time.monotonic() - t0) * 1000.0, 2)
                summary["first_prompt_ms"] = first_prompt_ms
                os.write(master_fd, f"echo {state['marker']}\r".encode("utf-8"))
                # Wait for the echoed response line, not just the typed command echo.
                _pty_read_until(
                    master_fd,
                    proc,
                    (f"\r\n{state['marker']}\r\n".encode("utf-8"),),
                    buf,
                    deadline,
                )
                os.write(master_fd, b"exit 7\r")
            else:
                # Wait for any first output from the shell (prompt or banner).
                _pty_read_until(master_fd, proc, (b"#", b"$", b"\n"), buf, deadline)
                first_prompt_ms = round((time.monotonic() - t0) * 1000.0, 2)
                summary["first_prompt_ms"] = first_prompt_ms
                # Build the marker dynamically so raw PTY input echo cannot satisfy the check.
                os.write(
                    master_fd,
                    b"printf '%s-%s\\n' rvisor shell-e2e-ok; cat /etc/os-release\r",
                )
                _pty_read_until(master_fd, proc, (state["marker"].encode("utf-8"),), buf, deadline)
                _pty_read_until(master_fd, proc, (b"Ubuntu",), buf, deadline)
                if _safe_data_url():
                    os.write(
                        master_fd,
                        b"test -c /run/rvisor/data && printf '%s-%s\\n' rvisor data-dev-ok\r",
                    )
                    _pty_read_until(master_fd, proc, (b"rvisor-data-dev-ok",), buf, deadline)
                os.write(master_fd, b"exit 7\r")

            # Drain pty while waiting for exit.
            exit_deadline = time.monotonic() + step_timeout
            import select

            while proc.poll() is None:
                rem = exit_deadline - time.monotonic()
                if rem <= 0.0:
                    raise AssertionError(
                        f"rvisor shell did not exit after `exit 7`; captured={buf[-400:].decode('utf-8', 'replace')!r}"
                    )
                rlist, _, _ = select.select([master_fd], [], [], min(0.05, rem))
                if rlist:
                    try:
                        chunk = os.read(master_fd, 4096)
                    except OSError:
                        chunk = b""
                    if chunk:
                        buf.extend(chunk)

            rc = proc.returncode
            summary["exit_code"] = rc
            if rc != 7:
                raise AssertionError(
                    f"expected `rvisor shell` exit code 7 after `exit 7`, got {rc}; "
                    f"captured={buf[-600:].decode('utf-8', 'replace')!r}"
                )
            return (
                f"mode={summary['mode']} first_prompt_ms={summary['first_prompt_ms']:.2f} "
                f"exit_code={rc}"
            )
        finally:
            if proc is not None and proc.poll() is None:
                _terminate_process_group(proc)
            if slave_fd >= 0:
                try:
                    os.close(slave_fd)
                except OSError:
                    pass
            try:
                os.close(master_fd)
            except OSError:
                pass

    def case_ephemeral_cleanup_and_output() -> str:
        client = rvisor.Client()
        try:
            # `rvisor shell` exits as soon as the console Exit frame arrives; poll briefly
            # for the worker's exit record to settle in the control plane.
            poll_deadline = time.monotonic() + min(step_timeout, 5.0)
            sb = None
            while True:
                after = client.list_sandboxes()
                created = [s for s in after if s.job_id not in state["before_ids"]]
                if created:
                    sb = created[-1]
                    if sb.state == "exited":
                        break
                if time.monotonic() >= poll_deadline:
                    break
                time.sleep(0.05)
            if sb is None:
                raise AssertionError("shell session created no visible sandbox record")
            state["job_id"] = sb.job_id
            summary["job_id"] = sb.job_id
            if sb.state != "exited":
                raise AssertionError(
                    f"ephemeral shell sandbox {sb.job_id} expected state=exited, got {sb.state!r}"
                )
            out = client.sandbox_logs(sb.job_id)
            text = out.data.decode("utf-8", errors="replace")
            if state["marker"] not in text:
                raise AssertionError(
                    f"sandbox_logs({sb.job_id}) missing marker {state['marker']!r}; got {text[-300:]!r}"
                )
            return f"job_id={sb.job_id} state={sb.state} output_bytes={len(out.data)}"
        finally:
            client.close()

    results = [
        _run_case("shell", "pty_interactive_and_exit_status", case_pty_interactive_and_exit_status, strict=True),
        _run_case("shell", "ephemeral_cleanup_and_output", case_ephemeral_cleanup_and_output, strict=True),
    ]
    summary["ok"] = all(r.status != "fail" for r in results)
    return results, summary


