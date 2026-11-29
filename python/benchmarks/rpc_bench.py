#!/usr/bin/env python3
"""Same-run benchmark of Python SDK sandbox lifecycle calls over HTTP/1.1 vs `RVRP` v2.

Both arms drive one real `rvisor-infra-api --rpc-listen` process (release build, state-dir
backend, API key) through `rvisor.Client`:
- `http`: `Client(http_url)` (pooled `http.client` keep-alive, pool_size=16).
- `rvrp`: `Client(rvrp_url)` (one multiplexed `RvrpClientConn` shared by every thread).

    cargo build --release --bin rvisor-infra-api && \\
      PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=python/src python3 python/benchmarks/rpc_bench.py
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Callable

from rvisor.client import Client

_REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
_KEY = "rvk_py_bench_rpc_key"


def start_api(tmp: str) -> tuple[subprocess.Popen[str], str, str]:
    binary = os.path.join(_REPO, "target", "release", "rvisor-infra-api")
    if not os.access(binary, os.X_OK):
        sys.exit("build first: cargo build --release --bin rvisor-infra-api")
    proc = subprocess.Popen(
        [binary, "--listen", "127.0.0.1:0", "--rpc-listen", "127.0.0.1:0",
         "--state-dir", os.path.join(tmp, "state"), "--api-key", _KEY],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        start_new_session=True,
    )
    http = rpc = None
    assert proc.stdout is not None
    while http is None or rpc is None:
        line = proc.stdout.readline()
        if not line:
            proc.kill()
            sys.exit("rvisor-infra-api exited before reporting its addresses")
        if line.startswith("listening="):
            http = "http://" + line.split("=", 1)[1].strip()
        elif line.startswith("rpc_listen="):
            rpc = "rvrp://" + line.split("=", 1)[1].strip()
    return proc, http, rpc


def run(threads: int, iters: int, op: Callable[[], object]) -> dict[str, float]:
    def batch(n: int) -> list[float]:
        out = []
        for _ in range(n):
            t0 = time.perf_counter_ns()
            op()
            out.append((time.perf_counter_ns() - t0) / 1000.0)
        return out

    with ThreadPoolExecutor(threads) as pool:
        list(pool.map(batch, [20] * threads))
        t0 = time.perf_counter()
        lats = sorted(x for part in pool.map(batch, [iters // threads] * threads) for x in part)
        elapsed = time.perf_counter() - t0
    pick = lambda q: lats[int((len(lats) - 1) * q)]  # noqa: E731
    return {
        "rps": len(lats) / elapsed,
        "mean": sum(lats) / len(lats),
        "p50": pick(0.50),
        "p95": pick(0.95),
        "p99": pick(0.99),
    }


def row(workload: str, arm: str, s: dict[str, float]) -> None:
    print(
        f"{workload:<20} | {arm:<4} | {s['rps']:>8.0f} req/s | mean {s['mean']:>8.1f} us | "
        f"p50 {s['p50']:>8.1f} us | p95 {s['p95']:>8.1f} us | p99 {s['p99']:>8.1f} us",
        flush=True,
    )


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--iters", type=int, default=4000)
    ap.add_argument("--create-iters", type=int, default=400)
    ap.add_argument("--threads", type=int, default=16)
    args = ap.parse_args()

    tmp = tempfile.mkdtemp(prefix=f"rvisor-py-rpc-bench-{os.getpid()}-")
    proc, http_url, rpc_url = start_api(tmp)
    try:
        arms = {
            "http": Client(http_url, api_key=_KEY),
            "rvrp": Client(rpc_url, api_key=_KEY),
        }
        jid = arms["rvrp"].create_sandbox(wait_ready=False).id
        print(
            f"python={platform.python_version()} iters={args.iters} create_iters={args.create_iters} "
            f"threads={args.threads} server=rvisor-infra-api (release, state-dir backend, api key)"
        )
        for n in (1, args.threads):
            for arm, c in arms.items():
                row(f"{n}T GetSandbox", arm, run(n, args.iters, lambda c=c: c.get_sandbox(jid)))
        for n in (1, args.threads):
            for arm, c in arms.items():
                row(
                    f"{n}T CreateSandbox",
                    arm,
                    run(n, args.create_iters, lambda c=c: c.create_sandbox(wait_ready=False)),
                )
        for c in arms.values():
            c.close()
    finally:
        proc.kill()
        proc.wait(timeout=10)
        if proc.stdout is not None:
            proc.stdout.close()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
