"""M2 tier: sb.exec(...) and sb.exec(..., snapshot=True)."""

from __future__ import annotations

from harness import CaseResult, _run_case, rvisor
from rvisor.errors import ExecTimeoutError

def run_m2_tier(*, strict: bool, ubuntu: bool = False) -> list[CaseResult]:
    results: list[CaseResult] = []

    def start() -> rvisor.Sandbox:
        if ubuntu:
            return rvisor.Sandbox(image="ubuntu", argv=["/bin/sleep", "120"], env={"BASE": "inherited"})
        return rvisor.Sandbox()

    def case_exec_basic() -> str:
        with start() as sb:
            res = sb.exec("echo", "rvisor-m2-ok", env={"E2E_ENV": "1"}, workdir="/tmp")
            if res.exit_code != 0:
                raise AssertionError(f"exec failed with exit_code={res.exit_code}: {res.stderr}")
            if "rvisor-m2-ok" not in res.stdout:
                raise AssertionError(f"unexpected stdout: {res.stdout!r}")
            return f"stdout={res.stdout.strip()!r}"

    def case_exec_with_snapshot() -> str:
        with start() as sb:
            if ubuntu:
                res = sb.exec("/bin/sh", "-c", "echo saved > /tmp/checkpoint", snapshot=True)
            else:
                res = sb.exec("echo", "snap-step", snapshot=True)
            if res.exit_code != 0:
                raise AssertionError(f"exec snapshot failed: {res}")
            if not res.snapshot_id:
                raise AssertionError("exec(..., snapshot=True) returned empty snapshot_id")
            if ubuntu:
                with rvisor.Sandbox(image=rvisor.Image.from_snapshot(res.snapshot_id), wait=True) as clone:
                    restored = clone.exec("/bin/sh", "-c", 'printf "%s:" "$BASE"; cat /tmp/checkpoint', timeout=10)
                    if (restored.exit_code, restored.stdout) != (0, "inherited:saved\n"):
                        raise AssertionError(f"restored exec lost environment or checkpointed file: {restored}")
            return f"snapshot_id={res.snapshot_id}"

    def case_guest_exec() -> str:
        with start() as sb:
            result = sb.exec(
                "/bin/sh", "-c",
                'printf "%s|%s|%s" "$BASE" "$KEY" "$PWD" > marker; cat marker; echo error >&2; exit 23',
                env={"KEY": "two words"}, workdir="/tmp", timeout=10,
            )
            expected = "inherited|two words|/tmp"
            if (result.exit_code, result.stdout, result.stderr) != (23, expected, "error\n"):
                raise AssertionError(f"unexpected guest result: {result}")
            read = sb.exec("cat", "/tmp/marker", timeout=10)
            if read.exit_code != 0 or read.stdout != expected:
                raise AssertionError(f"second exec lost sandbox state: {read}")
            return f"exit=23, separate streams, shared state on {sb.id}"

    def case_exec_timeout() -> str:
        with start() as sb:
            short_timeout_ms = 300
            try:
                sb.exec("/bin/sleep", "10", timeout_ms=short_timeout_ms)
            except ExecTimeoutError as exc:
                if not isinstance(exc, rvisor.ApiError) or not isinstance(exc, rvisor.RvisorTimeoutError):
                    raise AssertionError(f"ExecTimeoutError has wrong base classes: {type(exc).__mro__}")
                if exc.status != 408 or exc.code != "exec_timeout":
                    raise AssertionError(
                        f"unexpected ExecTimeoutError status/code: status={exc.status} code={exc.code!r}"
                    )
                if exc.timeout_ms != short_timeout_ms:
                    raise AssertionError(
                        f"expected echoed timeout_ms={short_timeout_ms}, got {exc.timeout_ms!r}"
                    )
            else:
                raise AssertionError("expected ExecTimeoutError for sleep past timeout_ms")

            followup = sb.exec("/bin/echo", "after-timeout", timeout_ms=10_000)
            if followup.exit_code != 0 or followup.stdout != "after-timeout\n":
                raise AssertionError(f"follow-up exec after timeout failed: {followup}")
            if followup.timeout_ms != 10_000:
                raise AssertionError(
                    f"expected follow-up timeout_ms=10000, got {followup.timeout_ms!r}"
                )
            return f"timed out at {short_timeout_ms}ms and follow-up exec succeeded on {sb.id}"

    if ubuntu:
        results.append(_run_case("m2", "exec_guest_process", case_guest_exec, strict=strict))
        results.append(_run_case("m2", "exec_timeout_and_recovery", case_exec_timeout, strict=strict))

    for name, fn in [
        ("exec_basic", case_exec_basic),
        ("exec_with_snapshot", case_exec_with_snapshot),
    ]:
        results.append(_run_case("m2", name, fn, strict=strict))
    return results


