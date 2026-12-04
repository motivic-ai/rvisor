#!/usr/bin/env python3
"""Unified end-to-end test suite and scoreboard for rvisor, driven via `import rvisor`.

Runs against any live server selected by `RVISOR_API_URL` (local stack or remote
control plane), or self-tests against an ephemeral loopback simulator (`--self-test`).

Tiers:
  - `g1`:       Health, create, cold-boot spec/image digests, spot/on-demand tiers, idempotent
                retry, get, list, workers, terminate + wait (`exit_code == 0`, `exit_count == 1`),
                404 handling, context manager cleanup, and `rvisor.App()` lifecycle.
  - `rpc`:      Binary `RVRP` v2 (`rvisor-rpc`) sandbox lifecycle against `rvisor-infra-api --rpc-listen`
                via `RVISOR_RPC_URL`: `PING`, create/idempotent retry/get/list/terminate/wait over an
                RVRP-only client (no HTTP endpoint), HTTP<->RVRP consistency, `StreamExec`, bearer auth,
                and 16 threads on one multiplexed connection (clean SKIP without `RVISOR_RPC_URL`).
  - `frontend`: Read-only `/v1/frontend/*` JSON display surface (`sandboxes`, `sandbox`,
                `workers`, `quotas`) and `405 Method Not Allowed` write rejection (Issue #98 / M5).
  - `m5`:       M5 multi-tenant control plane: `/v1/aliases*`, `/v1/tenants*` (with fail-closed
                `401` + issued tenant key + `403` admin boundary checks), and `/v1/ingress/*`
                custom domain verification & routing (clean SKIP on HTTP 501 unless `--strict`).
  - `net`:      M6 ingress & networking security surface (#676, #711): ingress routes with
                `auth_mode` (`bearer_token` / `public`) & `/v1/ingress/lookup` propagation,
                service + workspace bearer token lifecycle (mint/list/redaction/revoke), custom
                domain + TLS certificate store/list/get + private-key redaction, ACME HTTP-01
                challenge publish/lookup/revocation fail-closed, and auth/tenant isolation checks.
  - `m2`:       `sb.exec(...)` and `sb.exec(..., snapshot=True)` (clean SKIP on HTTP 501 unless `--strict`).
  - `m3`:       `sb.snapshot(...)`, `rvisor.Sandbox(image=snap)`, `sb.fork()`, and `rvisor.Sandbox.resume(...)`
                (clean SKIP on HTTP 501 unless `--strict`).
  - `data`:     Binary `RVDT` v2 data primitives (`Ring`, `Queue`, `Dict`, `Counter`, `Lock`, `RLock`,
                `RWLock`, `Future`, ephemeral vs named lifetimes) via `from rvisor import rvisor`
                (clean SKIP if neither `RVISOR_DATA_URL` nor a working `rvisor-infra-data` binary is available).
  - `compute`:  Issue #210 / #212 compute primitives (`Function` remote/spawn/map/bytes, `Workflow` +
                `Step` O(1) run resolution/durable replay/retry/fan-out/fork, orthogonal `Cron`
                triggers, `batch` tier + `within`, `ServiceSpec`, and `ImageBuildRecipe`) running live
                on `rvisor-infra-data` (clean SKIP when data service is unavailable unless `--strict`).
  - `perf`:     Create + terminate latency scoreboard (`p50`/`p95`/`p99`/`req/s`) with `--save`/`--compare`
                regression tracking, plus optional 3-column (`native | runsc | rvisor`) runtime comparison
                (`--runtime-bench`) per `AGENTS.md` Benchmarks policy.
  - `fn`:       A deployed Python Function on a real stack (named only): deployed with no replica,
                then a cold call and a warm call from fresh processes answered by the same guest
                job, and a call that outlives its deadline. Needs the `ubuntu` image to hold Python
                and the SDK (`e2e/python_image.py`); clean SKIP without it unless `--strict`.
  - `wf`:       A deployed two-step Python Workflow on a real stack (named only, #1932): Process A
                deploys a runner Function and two step Functions, starts a run, prints `run_id`,
                and exits; step 2 forces one retry; Process B attaches by `run_id` and checks the
                verified output, runner/step `job_id`s, and that step 1 committed once. Needs the
                `ubuntu` image to hold Python and the SDK (`e2e/python_image.py`).
  - `remote`:   Only when named (not in `all`). Against a stack this run did not start (`--client-env`,
                the file `rvisor local up --client-env` writes, or `--api-url`, `--api-key-file`, `--spec-digest`):
                unauthenticated GET -> 401, boot the seeded fixture, SIGTERM it, read exit status,
                with create->ready, terminate->exit and GET round-trip timings in a one-line
                `remote_summary=<json>`. Guest output is not readable through the API yet.
  - `shell`:    Only when named (not in `all`). Drives `rvisor shell` on a real Unix pty against either
                `--local-stack` (sim or `--worker real --shell`) or a running stack (`--client-env` /
                `--api-url` + `--api-key-file` + `--spec-digest`): measures time to first prompt, runs a
                command (`echo` in sim, `cat /etc/os-release` in Ubuntu), verifies `exit 7` propagates,
                verifies ephemeral cleanup (no live sandbox left) and `GET /v1/sandboxes/<id>/output`,
                and emits `shell_summary=<json>`.
"""


from __future__ import annotations

import argparse
from dataclasses import asdict
import json
import os
import platform
import secrets
import shutil
import sys
import time
from typing import Any
from urllib.parse import urlsplit

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

from rvisor.sdk import reset_default_client  # noqa: E402
from harness import (  # noqa: E402, F401
    _BINARY_VERSION,
    _REPO_ROOT,
    _SDK_SRC,
    CaseResult,
    _ManagedDataServer,
    _ManagedLocalStack,
    _SkipCase,
    _find_data_binary,
    _find_workspace_binary,
    _http_request,
    _ms_stats,
    _percentile,
    _run_case,
    _safe_api_url,
    _safe_data_url,
    _terminate_process_group,
    resolve_api_key,
    resolve_api_url,
    resolve_data_url,
    rvisor,
)
from tiers import (  # noqa: E402, F401
    _CLIENT_ENV_KEYS,
    _REMOTE_GUEST_OUTPUT,
    _SANDBOX_STATE_ORDER,
    _assert_monotonic_state_order,
    _collect_runtime_comparison as _perf_collect_runtime_comparison,
    _compare_scoreboards,
    _format_runtime_table,
    _host_reachable_ipv4,
    _measure_command_ms,
    _pty_read_until,
    _read_client_env,
    _shell_spec_digest,
    _summarize_rvisor_bench_column,
    _unauthenticated_status,
    run_compute_tier as _compute_run_compute_tier,
    run_data_tier,
    run_fn_tier,
    run_frontend_tier,
    run_g1_tier,
    run_m2_tier,
    run_m3_tier,
    run_m5_tier,
    run_net_tier,
    run_perf_tier,
    run_remote_tier,
    run_rpc_tier,
    run_shell_tier,
    run_wf_tier,
)


_FUNCTION_CLEANUP_TIMEOUT_SECS = 10.0


def run_compute_tier(*, strict: bool, spec_digest: str | None = None) -> list[CaseResult]:
    return _compute_run_compute_tier(
        strict=strict,
        spec_digest=spec_digest,
        cleanup_timeout_secs=_FUNCTION_CLEANUP_TIMEOUT_SECS,
    )


def _collect_runtime_comparison(*args: Any, **kwargs: Any) -> dict[str, Any]:
    return _perf_collect_runtime_comparison(
        *args,
        _find_bin=_find_workspace_binary,
        _which=shutil.which,
        **kwargs,
    )


_ALL_TIERS = ("g1", "rpc", "frontend", "m2", "m3", "m5", "net", "data", "compute", "perf")
_NAMED_ONLY_TIERS = ("remote", "shell", "fn", "wf")


def _positive_int(raw: str) -> int:
    try:
        val = int(raw)
    except ValueError as exc:
        raise argparse.ArgumentTypeError(f"invalid positive integer: {raw!r}") from exc
    if val < 1:
        raise argparse.ArgumentTypeError(f"must be >= 1, got {val}")
    return val


def _nonempty_str(raw: str) -> str:
    val = raw.strip()
    if not val:
        raise argparse.ArgumentTypeError("must not be empty")
    return val


def _parse_tiers(raw: str) -> list[str]:
    parts = [p.strip().lower() for p in raw.split(",") if p.strip()]
    if not parts or "all" in parts:
        return list(_ALL_TIERS)
    out: list[str] = []
    for p in parts:
        if p not in _ALL_TIERS + _NAMED_ONLY_TIERS:
            raise argparse.ArgumentTypeError(
                f"invalid tier {p!r} (expected one of {', '.join(_ALL_TIERS + _NAMED_ONLY_TIERS)}, all)"
            )
        if p not in out:
            out.append(p)
    return out


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Unified rvisor SDK end-to-end test suite")
    parser.add_argument(
        "--tier",
        "--tiers",
        dest="tiers",
        type=_parse_tiers,
        default=list(_ALL_TIERS),
        help="Milestone tier(s) to execute, comma-separated or 'all' (g1,rpc,frontend,m2,m3,m5,net,data,compute,perf; "
        "default: all), or 'remote'/'shell' (named only)",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="Fail on HTTP 501 or missing data service instead of marking cases as skipped",
    )
    parser.add_argument("--json", action="store_true", help="Emit JSON report to stdout")
    parser.add_argument("--save", metavar="PATH", help="Save perf scoreboard JSON to PATH")
    parser.add_argument("--compare", metavar="PATH", help="Compare perf scoreboard against baseline JSON")
    parser.add_argument(
        "--perf-iters",
        type=int,
        default=50,
        help="Create+terminate iterations for the perf tier (default: 50)",
    )
    parser.add_argument(
        "--runtime-bench",
        action="store_true",
        help="Include 3-column (native | runsc | rvisor) runtime scoreboard in perf tier (via rvisor-bench)",
    )
    parser.add_argument(
        "--warden-bin",
        metavar="PATH",
        help="Optional path to rvisor-warden binary for --runtime-bench (auto-discovered if built)",
    )
    parser.add_argument(
        "--runsc-platform",
        type=_nonempty_str,
        default="systrap",
        help="gVisor runsc --platform value for --runtime-bench (default: systrap)",
    )
    parser.add_argument(
        "--runtime-startup-iters",
        type=_positive_int,
        default=5,
        help="Startup iterations for --runtime-bench (default: 5)",
    )
    parser.add_argument(
        "--runtime-syscall-iters",
        type=_positive_int,
        default=50_000,
        help="Syscall iterations for --runtime-bench (default: 50000)",
    )
    parser.add_argument(
        "--runtime-pagefault-pages",
        type=_positive_int,
        default=512,
        help="4 KiB pages touched for --runtime-bench (default: 512)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Start an ephemeral loopback mock control plane (and built rvisor-infra-data if present) for self-contained verification",
    )
    parser.add_argument(
        "--local-stack",
        action="store_true",
        help="Start an ephemeral `rvisor local up` stack (real Rust control-plane binaries) and run the suite against it",
    )
    parser.add_argument(
        "--local-mode",
        choices=("real", "auto", "sim"),
        default="real",
        help="Backend mode passed to `rvisor local up` when `--local-stack` is set (default: real)",
    )
    parser.add_argument(
        "--worker",
        choices=("null", "real", "warden"),
        default="null",
        help="Worker passed to `rvisor local up` when `--local-stack` is set: `real` (alias `warden`) boots "
        "seeded musl guests on rvisor-worker + rvisor-warden (default: null)",
    )
    parser.add_argument("--api-url", metavar="URL", help="API of a stack this run did not start (sets RVISOR_API_URL)")
    parser.add_argument(
        "--api-key-file",
        metavar="PATH",
        help="File holding that API's key (sets RVISOR_API_KEY_FILE; RVISOR_API_KEY is ignored)",
    )
    parser.add_argument(
        "--rpc-url",
        metavar="URL",
        help="That stack's RVRP endpoint (its RVISOR_RPC_URL, with the address the client reaches): sandbox "
        "lifecycle calls go over RVRP instead of HTTP",
    )
    parser.add_argument(
        "--client-env",
        metavar="PATH",
        help="The file `rvisor local up --client-env` wrote: RVISOR_API_URL, RVISOR_API_KEY, RVISOR_RPC_URL, "
        "RVISOR_SPEC_DIGEST and RVISOR_SHELL_SPEC_DIGEST (--api-url, --api-key-file, --rpc-url and --spec-digest "
        "win over it)",
    )
    parser.add_argument(
        "--spec-digest",
        metavar="HEX",
        help="Cold-boot spec of the guest that stack seeded. The g1, remote and shell tiers use it, and it wins "
        "over --client-env and the environment (default: RVISOR_SPEC_DIGEST from --client-env, then from the "
        "environment; the shell tier tries RVISOR_SHELL_SPEC_DIGEST before RVISOR_SPEC_DIGEST in each)",
    )
    parser.add_argument(
        "--remote-iters",
        type=_positive_int,
        default=5,
        help="Guest boot/SIGTERM/exit iterations for the remote tier (default: 5)",
    )
    parser.add_argument(
        "--shell",
        action="store_true",
        help="Pass `--shell` to `rvisor local up` when `--local-stack` is set (imports Ubuntu rootfs tarball)",
    )
    parser.add_argument(
        "--ubuntu-tarball",
        metavar="PATH",
        help="Pass `--ubuntu-tarball PATH` to `rvisor local up` when `--local-stack` is set",
    )
    parser.add_argument(
        "--rvisor-bin",
        metavar="PATH",
        help="Explicit path to the `rvisor` CLI binary (used by `--local-stack` and `--tier shell`)",
    )
    parser.add_argument(
        "--shell-timeout",
        type=float,
        default=20.0,
        help="Per-step timeout in seconds for `--tier shell` (default: 20.0)",
    )
    args = parser.parse_args(argv)
    if args.self_test and args.local_stack:
        parser.error("--self-test and --local-stack are mutually exclusive")
    remote_flags = args.api_url or args.api_key_file or args.spec_digest or args.client_env or args.rpc_url
    if remote_flags and (args.self_test or args.local_stack):
        parser.error(
            "--api-url/--rpc-url/--api-key-file/--spec-digest/--client-env target an existing stack; "
            "not with --self-test or --local-stack"
        )
    client_env: dict[str, str] = {}
    if args.client_env:
        try:
            client_env = _read_client_env(args.client_env)
        except OSError as exc:
            parser.error(f"cannot read --client-env: {exc}")
    api_url = args.api_url or client_env.get("RVISOR_API_URL")
    if api_url and urlsplit(api_url).hostname in ("0.0.0.0", "::"):
        parser.error(f"the stack listens on every interface ({api_url}); pass --api-url http://<its address>:<port>")
    tiers: list[str] = args.tiers
    if (
        args.local_stack
        and args.local_mode != "sim"
        and args.worker == "null"
        and (args.shell or args.ubuntu_tarball or "shell" in tiers)
    ):
        parser.error(
            "`--tier shell` / `--shell` with `--local-stack` requires `--worker real` or `--local-mode sim`"
        )
    needs_api = any(t in tiers for t in ("g1", "rpc", "frontend", "m2", "m3", "m5", "net", "compute", "perf", "remote", "shell", "fn", "wf"))
    needs_data = any(t in tiers for t in ("data", "compute"))

    mock_srv = None
    data_srv: _ManagedDataServer | None = None
    local_stack: _ManagedLocalStack | None = None
    old_url = os.environ.get("RVISOR_API_URL")
    old_key = os.environ.get("RVISOR_API_KEY")
    old_key_file = os.environ.get("RVISOR_API_KEY_FILE")
    old_data_url = os.environ.get("RVISOR_DATA_URL")
    old_rpc_url = os.environ.get("RVISOR_RPC_URL")
    managed_env = bool(args.self_test or args.local_stack or remote_flags)
    remote_summary: dict[str, Any] | None = None
    shell_summary: dict[str, Any] | None = None

    try:
        if args.self_test or args.local_stack:
            os.environ.pop("RVISOR_API_KEY_FILE", None)
        if api_url:
            os.environ["RVISOR_API_URL"] = api_url
        rpc_url = args.rpc_url or client_env.get("RVISOR_RPC_URL")
        if remote_flags:
            # Propagate explicit --rpc-url or RVISOR_RPC_URL from --client-env.
            os.environ.pop("RVISOR_RPC_URL", None)
            if rpc_url:
                os.environ["RVISOR_RPC_URL"] = rpc_url
        if args.api_key_file:
            os.environ.pop("RVISOR_API_KEY", None)
            os.environ["RVISOR_API_KEY_FILE"] = os.path.abspath(args.api_key_file)
        elif args.client_env:
            # A client file without a key (an `--insecure-no-auth` stack) must not send this shell's key.
            os.environ.pop("RVISOR_API_KEY_FILE", None)
            os.environ.pop("RVISOR_API_KEY", None)
            if "RVISOR_API_KEY" in client_env:
                os.environ["RVISOR_API_KEY"] = client_env["RVISOR_API_KEY"]
        reset_default_client()
        if args.self_test:
            if needs_api:
                sys.path.insert(0, os.path.join(_REPO_ROOT, "python"))
                from tests.test_sdk import _MockControlPlane

                mock_srv = _MockControlPlane()
                os.environ["RVISOR_API_URL"] = mock_srv.url
                os.environ.pop("RVISOR_API_KEY", None)
                os.environ.pop("RVISOR_RPC_URL", None)
            if needs_data:
                # Hermetically isolate RVISOR_DATA_URL in --self-test mode.
                os.environ.pop("RVISOR_DATA_URL", None)
                data_bin = _find_data_binary()
                if data_bin:
                    candidate = _ManagedDataServer(data_bin)
                    if candidate.url:
                        data_srv = candidate
                        os.environ["RVISOR_DATA_URL"] = candidate.url
            reset_default_client()
        elif args.local_stack:
            os.environ.pop("RVISOR_API_KEY", None)
            os.environ.pop("RVISOR_DATA_URL", None)
            os.environ.pop("RVISOR_RPC_URL", None)
            rvisor_bin = args.rvisor_bin or _find_workspace_binary("rvisor")
            if not rvisor_bin:
                raise RuntimeError(
                    "could not find `rvisor` binary for --local-stack (run `cargo build -p rvisor` or use `cargo xtask e2e --local-stack`)"
                )
            local_api_key = (
                f"rvk_e2e_{secrets.token_hex(12)}"
                if ("m5" in tiers or "net" in tiers or "rpc" in tiers or "remote" in tiers or "compute" in tiers or "fn" in tiers or "wf" in tiers)
                else None
            )
            needs_guest_root = "shell" in tiers or ("m2" in tiers and args.worker != "null")
            want_local_shell = bool(args.shell or args.ubuntu_tarball or (needs_guest_root and args.local_mode != "sim"))
            wf_bind_host: str | None = None
            wf_uplink_allow: list[str] | None = None
            if "wf" in tiers and args.local_mode != "sim" and args.worker == "real":
                wf_bind_host = _host_reachable_ipv4()
                if wf_bind_host:
                    wf_uplink_allow = [f"{wf_bind_host}/32"]
            local_stack = _ManagedLocalStack(
                rvisor_bin,
                mode=args.local_mode,
                worker=args.worker,
                capacity=max(256, args.perf_iters + 64),
                strict_g1=False,
                api_key=local_api_key,
                shell=want_local_shell,
                ubuntu_tarball=args.ubuntu_tarball,
                bind_host=wf_bind_host,
                egress_uplink_allow=wf_uplink_allow,
                startup_timeout=45.0 if (want_local_shell and args.worker != "null") else 15.0,
            )
            assert local_stack.api_url is not None
            os.environ["RVISOR_API_URL"] = local_stack.api_url
            if local_stack.api_key:
                os.environ["RVISOR_API_KEY"] = local_stack.api_key
            if local_stack.rpc_url:
                os.environ["RVISOR_RPC_URL"] = local_stack.rpc_url
            if local_stack.data_url:
                os.environ["RVISOR_DATA_URL"] = local_stack.data_url
            reset_default_client()

        all_results: list[CaseResult] = []
        scoreboard: dict[str, Any] | None = None

        spec_digest = args.spec_digest or client_env.get("RVISOR_SPEC_DIGEST") or os.environ.get("RVISOR_SPEC_DIGEST")
        image_digest = os.environ.get("RVISOR_IMAGE_DIGEST")
        if local_stack is not None:
            spec_digest, image_digest = local_stack.spec_digest, local_stack.image_digest
        if args.local_stack and args.worker != "null" and not spec_digest:
            raise RuntimeError("`rvisor local up --worker real` did not report RVISOR_SPEC_DIGEST")
        guest = (
            rvisor.Image.cold_boot(spec_digest=spec_digest, image_digest=image_digest)
            if spec_digest and not args.self_test
            else None
        )

        if "g1" in tiers:
            all_results.extend(run_g1_tier(strict=args.strict, guest=guest))
        if "rpc" in tiers:
            # `rvisor local up --mode real` on Linux always starts the API with `--rpc-listen`.
            direct_real = (
                local_stack is not None and args.local_mode == "real" and sys.platform == "linux"
            )
            all_results.extend(run_rpc_tier(strict=args.strict, require_rpc=direct_real))
        if "frontend" in tiers:
            all_results.extend(run_frontend_tier(strict=args.strict))
        ubuntu = bool(
            (local_stack.ubuntu_image_id if local_stack else None)
            or client_env.get("RVISOR_UBUNTU_IMAGE_ID")
            or (not args.self_test and os.environ.get("RVISOR_UBUNTU_IMAGE_ID"))
        )
        if "m2" in tiers:
            all_results.extend(run_m2_tier(strict=args.strict, ubuntu=ubuntu))
        if "m3" in tiers:
            all_results.extend(run_m3_tier(strict=args.strict, guest=guest, ubuntu=ubuntu))
        if "fn" in tiers:
            # The callers are other processes; they find the stack's data service as this one does.
            data_url = (local_stack.data_url if local_stack else None) or client_env.get("RVISOR_DATA_URL")
            if data_url and not args.self_test:
                os.environ["RVISOR_DATA_URL"] = data_url
            all_results.extend(
                run_fn_tier(strict=args.strict, python_image=ubuntu and not args.self_test)
            )
        if "wf" in tiers:
            data_url = (local_stack.data_url if local_stack else None) or client_env.get("RVISOR_DATA_URL")
            if data_url and not args.self_test:
                os.environ["RVISOR_DATA_URL"] = data_url
            all_results.extend(
                run_wf_tier(strict=args.strict, python_image=ubuntu and not args.self_test)
            )
        if "m5" in tiers:
            all_results.extend(run_m5_tier(strict=args.strict))
        if "net" in tiers:
            all_results.extend(run_net_tier(strict=args.strict))
        if "data" in tiers:
            all_results.extend(run_data_tier(strict=args.strict))
        if "compute" in tiers:
            all_results.extend(run_compute_tier(strict=args.strict, spec_digest=spec_digest))
        if "perf" in tiers:
            perf_res, scoreboard = run_perf_tier(
                iterations=args.perf_iters,
                run_runtime_bench=args.runtime_bench,
                strict=args.strict,
                warden_bin=args.warden_bin,
                runsc_platform=args.runsc_platform,
                runtime_startup_iters=args.runtime_startup_iters,
                runtime_syscall_iters=args.runtime_syscall_iters,
                runtime_pagefault_pages=args.runtime_pagefault_pages,
            )
            all_results.extend(perf_res)
        if "remote" in tiers:
            remote_res, remote_summary = run_remote_tier(guest=guest, iterations=args.remote_iters)
            all_results.extend(remote_res)
        if "shell" in tiers:
            shell_spec_digest = _shell_spec_digest(
                args.spec_digest,
                local_stack.shell_spec_digest if local_stack is not None else None,
                client_env,
                os.environ,
            )
            shell_is_sim = bool(args.local_stack and args.local_mode == "sim")
            shell_res, shell_summary = run_shell_tier(
                rvisor_bin=args.rvisor_bin,
                spec_digest=shell_spec_digest,
                is_sim=shell_is_sim,
                step_timeout=args.shell_timeout,
            )
            all_results.extend(shell_res)

        if args.save and scoreboard is not None:
            with open(args.save, "w", encoding="utf-8") as fh:
                json.dump(scoreboard, fh, indent=2)

        comparison_lines: list[str] = []
        if args.compare and scoreboard is not None:
            with open(args.compare, "r", encoding="utf-8") as fh:
                baseline = json.load(fh)
            comparison_lines = _compare_scoreboards(scoreboard, baseline)

        passed = sum(1 for r in all_results if r.status == "pass")
        skipped = sum(1 for r in all_results if r.status == "skip")
        failed = sum(1 for r in all_results if r.status == "fail")

        report: dict[str, Any] = {
            "binary_version": _BINARY_VERSION,
            "environment": {
                "binary_version": _BINARY_VERSION,
                "python": platform.python_version(),
                "system": platform.system(),
                "release": platform.release(),
                "machine": platform.machine(),
                "cpu_count": os.cpu_count(),
                "self_test": args.self_test,
                "local_stack": args.local_stack,
                "local_mode": args.local_mode if args.local_stack else None,
                "worker": args.worker if args.local_stack else None,
                "api_url": _safe_api_url(),
                "rpc_url": os.environ.get("RVISOR_RPC_URL") or None,
                "data_url": _safe_data_url(),
            },
            "summary": {
                "passed": passed,
                "skipped": skipped,
                "failed": failed,
                "total": len(all_results),
            },
            "cases": [asdict(r) for r in all_results],
        }
        if scoreboard is not None:
            report["scoreboard"] = scoreboard
        if comparison_lines:
            report["comparison"] = comparison_lines
        if remote_summary is not None:
            report["remote"] = remote_summary
        if shell_summary is not None:
            report["shell"] = shell_summary

        if args.json:
            print(json.dumps(report, indent=2))
        else:
            env = report["environment"]
            mode_tag = (
                f"local_stack={args.local_mode}/{args.worker}"
                if args.local_stack
                else f"api_url={env['api_url']}"
                if api_url
                else f"self_test={args.self_test}"
            )
            print(
                f"=== rvisor e2e ({_BINARY_VERSION}, {env['system']} {env['release']} {env['machine']}, "
                f"Python {env['python']}, {mode_tag}) ==="
            )
            for r in all_results:
                tag = r.status.upper()
                print(f"[{tag:<4}] {r.tier}.{r.name:<50} ({r.duration_ms:6.2f} ms)  {r.detail}")
            if scoreboard is not None and scoreboard["runtime_comparison"]["enabled"]:
                print("\n--- Runtime Comparison (native | runsc | rvisor) ---")
                print(_format_runtime_table(scoreboard["runtime_comparison"]))
            if comparison_lines:
                print("\n--- Scoreboard Comparison vs Baseline ---")
                for line in comparison_lines:
                    print(line)
            if remote_summary is not None:
                print(f"remote_summary={json.dumps(remote_summary, sort_keys=True)}")
            if shell_summary is not None:
                print(f"shell_summary={json.dumps(shell_summary, sort_keys=True)}")
            print(f"\nSummary: {passed} passed, {skipped} skipped, {failed} failed ({len(all_results)} total)")

        return 0 if failed == 0 else 1
    finally:
        reset_default_client()
        if local_stack is not None:
            local_stack.close()
        if mock_srv is not None:
            mock_srv.close()
        if data_srv is not None:
            data_srv.close()
        if managed_env:
            if old_url is None:
                os.environ.pop("RVISOR_API_URL", None)
            else:
                os.environ["RVISOR_API_URL"] = old_url
            if old_key is None:
                os.environ.pop("RVISOR_API_KEY", None)
            else:
                os.environ["RVISOR_API_KEY"] = old_key
            if old_key_file is None:
                os.environ.pop("RVISOR_API_KEY_FILE", None)
            else:
                os.environ["RVISOR_API_KEY_FILE"] = old_key_file
            if old_data_url is None:
                os.environ.pop("RVISOR_DATA_URL", None)
            else:
                os.environ["RVISOR_DATA_URL"] = old_data_url
            if old_rpc_url is None:
                os.environ.pop("RVISOR_RPC_URL", None)
            else:
                os.environ["RVISOR_RPC_URL"] = old_rpc_url


if __name__ == "__main__":
    raise SystemExit(main())
