#!/usr/bin/env python3
"""eval_arena: Multi-sandbox speculative branching + distributed data arena.

Demonstrates end-to-end across a real rvisor stack:
  1. Control-plane health, binary version check, and worker inventory.
  2. Cold-booting a warm template sandbox (auto-detecting Ubuntu or BusyBox fixture).
  3. Seeding a multi-file workspace inside the guest via `sb.exec()` + reading `sb.output()`.
  4. Taking a live `fork` snapshot of the warmed workspace.
  5. Speculative parallel branching:
       - `sb.fork(tier="spot", request_id=...)` with idempotent retry verification.
       - `Sandbox.clone(snapshot, tier="on-demand")` across parallel contestant sandboxes.
       - Proving strict filesystem/state isolation across CoW siblings.
  6. Stop -> Resume lifecycle (`sb.pause()` -> `Sandbox.resume(job_id)` keeping same job ID).
  7. Job-scoped tunnel (`sb.tunnel(8080)`), token rotation (`tunnel.rotate()`), and alias binding.
  8. All six `rvisor-infra-data` primitives when `RVISOR_DATA_URL` is configured:
       Lock (fencing lease), Queue (dispatch + ack + stats), Dict (CAS + atomic tx),
       Counter (atomic inc + CAS), Ring (structured audit stream), and Future (barrier).

Usage:
  source /path/to/local-stack.env
  PYTHONPATH=python/src python3 examples/eval_arena/app.py [--branches 3] [--json]
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import os
import sys
import threading
import time
import uuid
from typing import Any

# Allow running directly from a repo checkout without `pip install -e python`.
_REPO_PY = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", "python", "src"))
if os.path.isdir(_REPO_PY) and _REPO_PY not in sys.path:
    sys.path.insert(0, _REPO_PY)

from rvisor import (  # noqa: E402
    Counter,
    Dict,
    Future,
    Lock,
    Queue,
    Ring,
    Sandbox,
)
from rvisor.admin import AdminClient  # noqa: E402
from rvisor.client import generate_request_id  # noqa: E402
from rvisor.data import ABSENT, DictTxPut  # noqa: E402


def _ms(t0: float) -> float:
    return round((time.perf_counter() - t0) * 1000.0, 2)


def _pick_spec_or_image() -> dict[str, Any]:
    """Pick the best guest launch parameters from the active environment."""
    shell_spec = os.environ.get("RVISOR_SHELL_SPEC_DIGEST", "").strip()
    if shell_spec:
        return {"spec_digest": shell_spec}
    spec_digest = os.environ.get("RVISOR_SPEC_DIGEST", "").strip()
    if spec_digest:
        return {"spec_digest": spec_digest}
    ubuntu_img = os.environ.get("RVISOR_UBUNTU_IMAGE_ID", "").strip()
    if ubuntu_img:
        return {
            "image": ubuntu_img,
            "argv": ["/bin/sh", "-c", "echo arena-ready; exec sleep 600"],
        }
    return {}


def _run_data_coordination(run_tag: str, branch_results: list[dict[str, Any]]) -> dict[str, Any]:
    """Exercise Lock, Queue, Dict (CAS + tx), Counter, Ring, and Future."""
    ns = f"demo-arena-{run_tag}"
    t0 = time.perf_counter()
    summary: dict[str, Any] = {"namespace": ns}

    lock = Lock(f"leader-{run_tag}", namespace=ns, ttl=15.0)
    queue = Queue(f"jobs-{run_tag}", namespace=ns)
    board = Dict(f"leaderboard-{run_tag}", namespace=ns)
    passed_counter = Counter(f"passed-{run_tag}", namespace=ns)
    audit_ring = Ring(f"events-{run_tag}", namespace=ns)
    done = Future(f"done-{run_tag}", namespace=ns)

    try:
        # 1. Distributed lock + fencing token
        lease = lock.acquire(timeout=5.0, ttl=15.0)
        info = lock.check()
        assert info.fence == lease.fence, "expected lock fencing token match"
        summary["lock_fencing_token"] = lease.fence

        # 2. Queue dispatch + consumer ack + stats
        for res in branch_results:
            queue.put(res)
        q_stats_before = queue.stats()
        assert q_stats_before.queued >= len(branch_results)

        consumed: list[dict[str, Any]] = []
        for _ in branch_results:
            msg = queue.get(timeout=5.0)
            assert msg is not None, "expected queued eval result"
            consumed.append(msg.value)
            queue.ack(msg)
        q_stats_after = queue.stats()
        summary["queue_dispatched"] = len(consumed)
        summary["queue_remaining"] = q_stats_after.queued

        # 3. Counter atomic increments + CAS
        for item in consumed:
            if item["passed"]:
                passed_counter.inc(1)
        total_passed = passed_counter.get()
        assert total_passed == sum(1 for r in consumed if r["passed"])
        cas_ok = passed_counter.cas(total_passed, total_passed)
        assert cas_ok, "expected counter CAS match"
        summary["counter_passed"] = total_passed

        # 4. Dict CAS + multi-key atomic transaction
        winner = min(consumed, key=lambda r: r["exec_ms"])
        cas_res = board.cas("status", ABSENT, {"phase": "scoring", "run": run_tag})
        assert cas_res.swapped, f"expected initial Dict CAS swap, got {cas_res}"
        status_ver = board.version("status")
        board.transaction(
            read_versions=[("status", status_ver)],
            writes=[
                DictTxPut("status", {"phase": "complete", "run": run_tag}),
                DictTxPut("winner", winner),
                DictTxPut("scores", {r["branch"]: r["exec_ms"] for r in consumed}),
            ],
        )
        got_winner = board.get("winner")
        assert got_winner["branch"] == winner["branch"]
        summary["dict_winner"] = got_winner["branch"]

        # 5. Ring append-only audit stream
        audit_ring.append({"event": "arena_started", "run": run_tag, "branches": len(consumed)})
        for item in consumed:
            audit_ring.append({"event": "branch_scored", **item})
        audit_ring.append({"event": "winner_selected", "branch": winner["branch"]})
        entries = audit_ring.read(from_seq=0, max_items=32)
        ring_stats = audit_ring.stats()
        assert len(entries) == len(consumed) + 2
        summary["ring_events"] = len(entries)
        summary["ring_tail_seq"] = ring_stats.tail_seq

        # 6. Future barrier resolved asynchronously and awaited by main thread
        def _resolve_barrier() -> None:
            time.sleep(0.02)
            done.result({"run": run_tag, "winner": winner["branch"], "passed": total_passed})

        resolver = threading.Thread(target=_resolve_barrier, daemon=True)
        resolver.start()
        barrier_val = done.get(timeout=5.0)
        resolver.join(timeout=2.0)
        assert barrier_val["winner"] == winner["branch"]
        summary["future_resolved"] = barrier_val["winner"]
        summary["data_total_ms"] = _ms(t0)
    finally:
        for obj in (lock, queue, board, passed_counter, audit_ring, done):
            try:
                if obj is lock:
                    lock.release()
            except Exception:
                pass
            try:
                obj.destroy()
            except Exception:
                pass

    return summary


def run_arena(branches: int, require_data: bool) -> dict[str, Any]:
    run_tag = uuid.uuid4().hex[:8]
    client = AdminClient()
    timings: dict[str, float] = {}
    sandboxes_lock = threading.Lock()
    sandboxes_to_clean: list[Sandbox] = []
    aliases_to_clean: list[str] = []
    snapshots_to_clean: list[str] = []
    report: dict[str, Any] = {"run_tag": run_tag, "branches": branches}

    try:
        # ── Step 1: Health, binary version & fleet workers ──────────────────
        t0 = time.perf_counter()
        health = client.health()
        version = client.version()
        workers = client.list_workers()
        timings["control_plane_probe_ms"] = _ms(t0)
        report["api_ok"] = health.status == "ok"
        report["api_version"] = version.binary_version_tag
        report["workers_online"] = len(workers)
        assert health.status == "ok", f"API unhealthy: {health}"
        assert workers, "no workers joined to control plane"

        # ── Step 2: Cold-boot warm template sandbox + seed workspace ────────
        launch_kwargs = _pick_spec_or_image()
        t0 = time.perf_counter()
        template = Sandbox.create(
            tier="on-demand",
            wait=True,
            client=client,
            **launch_kwargs,
        )
        with sandboxes_lock:
            sandboxes_to_clean.append(template)
        timings["template_cold_boot_ms"] = _ms(t0)
        report["template_job_id"] = template.id

        t0 = time.perf_counter()
        seed = template.exec(
            "/bin/sh",
            "-c",
            (
                "mkdir -p /tmp/arena && "
                f"printf 'dataset=v1 run={run_tag}\\n' > /tmp/arena/dataset.txt && "
                "printf '10 20 30 40 50\\n' > /tmp/arena/numbers.txt && "
                "cat /tmp/arena/dataset.txt"
            ),
            timeout=15.0,
        )
        timings["seed_exec_ms"] = _ms(t0)
        assert seed.exit_code == 0, f"seed exec failed: {seed}"
        assert f"run={run_tag}" in seed.stdout

        # Read console output buffer (non-blocking)
        out = template.logs()
        report["template_output_bytes"] = len(out.data)

        # ── Step 3: Live fork snapshot of warmed workspace ──────────────────
        t0 = time.perf_counter()
        warm_snap = template.snapshot(mode="fork")
        timings["fork_snapshot_ms"] = _ms(t0)
        snapshots_to_clean.append(warm_snap.id)
        report["template_snapshot_digest"] = warm_snap.id

        # ── Step 4: Live fork() with idempotency check (spot tier) ──────────
        fork_req_id = generate_request_id()
        t0 = time.perf_counter()
        forked = template.fork(
            tier="spot",
            request_id=fork_req_id,
            wait=True,
        )
        with sandboxes_lock:
            sandboxes_to_clean.append(forked)
        timings["live_fork_ms"] = _ms(t0)

        forked_retry = template.fork(
            tier="spot",
            request_id=fork_req_id,
            wait=True,
        )
        assert forked_retry.id == forked.id, (
            f"idempotent fork returned different job IDs: {forked.id} vs {forked_retry.id}"
        )
        report["fork_job_id"] = forked.id
        report["fork_idempotency_verified"] = True

        # ── Step 5: Parallel Sandbox.clone() speculative eval branches ──────
        def _run_branch(idx: int, sb: Sandbox | None = None) -> dict[str, Any]:
            t_clone = time.perf_counter()
            if sb is None:
                sb = Sandbox.clone(
                    warm_snap,
                    tier="spot" if idx % 2 == 1 else "on-demand",
                    wait=True,
                    client=client,
                )
                with sandboxes_lock:
                    sandboxes_to_clean.append(sb)
                clone_ms = _ms(t_clone)
                origin = "clone"
            else:
                clone_ms = timings["live_fork_ms"]
                origin = "fork"

            marker = f"branch-{idx}-{run_tag}"
            t_exec = time.perf_counter()
            res = sb.exec(
                "/bin/sh",
                "-c",
                (
                    "set -e; "
                    "ds=$(cat /tmp/arena/dataset.txt); "
                    f"echo '{marker}' > /tmp/arena/branch.id; "
                    "sum=0; for n in $(cat /tmp/arena/numbers.txt); do sum=$((sum + n)); done; "
                    f"expected=$((sum * {idx + 1})); "
                    "printf 'ds=%s marker=%s score=%d\\n' \"$ds\" \"$(cat /tmp/arena/branch.id)\" \"$expected\""
                ),
                timeout=15.0,
            )
            exec_ms = _ms(t_exec)
            assert res.exit_code == 0, f"branch {idx} exec failed: {res}"
            assert marker in res.stdout and f"score={150 * (idx + 1)}" in res.stdout
            return {
                "branch": f"contestant-{idx}",
                "origin": origin,
                "job_id": sb.id,
                "tier": sb.info.tier.value if sb.info.tier is not None else "on-demand",
                "clone_ms": clone_ms,
                "exec_ms": exec_ms,
                "passed": True,
                "marker": marker,
                "sandbox": sb,
            }

        branch_records: list[dict[str, Any]] = []
        t_par = time.perf_counter()
        with ThreadPoolExecutor(max_workers=max(1, branches)) as pool:
            futs = [pool.submit(_run_branch, 0, forked)]
            for idx in range(1, branches):
                futs.append(pool.submit(_run_branch, idx, None))
            for fut in as_completed(futs):
                branch_records.append(fut.result())
        branch_records.sort(key=lambda r: r["branch"])
        timings["parallel_branches_total_ms"] = _ms(t_par)

        # Verify strict CoW isolation: template must NOT see any branch.id file.
        iso = template.exec("/bin/sh", "-c", "test ! -e /tmp/arena/branch.id && echo isolated")
        assert iso.exit_code == 0 and "isolated" in iso.stdout, f"isolation check failed: {iso}"
        report["cow_isolation_verified"] = True

        # ── Step 6: Stop -> Resume keeping exact same job_id ────────────────
        winner_rec = min(branch_records, key=lambda r: r["exec_ms"])
        winner_sb: Sandbox = winner_rec["sandbox"]
        winner_id = winner_sb.id
        winner_marker = winner_rec["marker"]

        t0 = time.perf_counter()
        stop_snap = winner_sb.pause()
        timings["stop_snapshot_ms"] = _ms(t0)
        snapshots_to_clean.append(stop_snap.id)

        stopped_info = winner_sb.status()
        assert stopped_info.state == "stopped", f"expected stopped, got {stopped_info.state}"
        assert stopped_info.last_snapshot == stop_snap.id

        t0 = time.perf_counter()
        resumed = Sandbox.resume(
            winner_id,
            tier="on-demand",
            wait=True,
            client=client,
        )
        timings["resume_ms"] = _ms(t0)
        assert resumed.id == winner_id, f"resume changed job_id: {winner_id} -> {resumed.id}"

        check_resume = resumed.exec("/bin/sh", "-c", "cat /tmp/arena/branch.id")
        assert check_resume.exit_code == 0 and winner_marker in check_resume.stdout
        report["stop_resume_verified"] = True
        report["winner_job_id"] = winner_id

        # ── Step 7: Job-scoped Tunnel + Token Rotation + Alias ──────────────
        t0 = time.perf_counter()
        tun = resumed.tunnel(8080)
        assert tun.generation == 1 and tun.token and tun.token.startswith("rvst_")
        first_token = tun.token
        listed = resumed.tunnels()
        assert any(t.tunnel_id == tun.tunnel_id for t in listed)

        tun.rotate()
        assert tun.generation == 2 and tun.token != first_token
        timings["tunnel_create_rotate_ms"] = _ms(t0)

        alias_name = f"arena-winner-{run_tag}"
        binding = resumed.bind_alias(alias_name)
        aliases_to_clean.append(alias_name)
        assert binding.job_id == resumed.id
        report["tunnel"] = {
            "url": tun.url,
            "hostname": tun.hostname,
            "generation_after_rotate": tun.generation,
            "auth": tun.auth.value,
        }
        report["alias"] = binding.alias

        assert tun.stop(), "expected tunnel.stop() to remove live tunnel"

        # ── Step 8: Distributed Data Primitives (when RVISOR_DATA_URL set) ──
        public_results = [
            {k: v for k, v in r.items() if k != "sandbox"} for r in branch_records
        ]
        report["branch_results"] = public_results

        if os.environ.get("RVISOR_DATA_URL", "").strip():
            report["data_coordination"] = _run_data_coordination(run_tag, public_results)
        elif require_data:
            raise RuntimeError("RVISOR_DATA_URL is not set (--require-data was passed)")
        else:
            report["data_coordination"] = {"skipped": "RVISOR_DATA_URL not set"}

        report["timings_ms"] = timings
        return report
    finally:
        for alias in aliases_to_clean:
            try:
                client.delete_alias(alias)
            except Exception:
                pass
        seen_ids: set[str] = set()
        for sb in sandboxes_to_clean:
            if sb.id in seen_ids:
                continue
            seen_ids.add(sb.id)
            try:
                sb.terminate()
            except Exception:
                pass
        for digest in snapshots_to_clean:
            try:
                client.delete_snapshot(digest)
            except Exception:
                pass
        client.close()


def _print_report(report: dict[str, Any]) -> None:
    t = report["timings_ms"]
    print(f"\n=== rvisor eval_arena (run={report['run_tag']}) ===")
    print(
        f"API: ok={report['api_ok']} ({report['api_version']}) | "
        f"workers={report['workers_online']} | template={report['template_job_id']}"
    )
    print("\nBranch results:")
    print(f"  {'BRANCH':<14} {'ORIGIN':<6} {'TIER':<10} {'CLONE/FORK':>11} {'EXEC':>9}  JOB_ID")
    for r in report["branch_results"]:
        print(
            f"  {r['branch']:<14} {r['origin']:<6} {r['tier']:<10} "
            f"{r['clone_ms']:>8.1f} ms {r['exec_ms']:>6.1f} ms  {r['job_id']}"
        )
    print("\nLifecycle timings:")
    for key in (
        "template_cold_boot_ms",
        "seed_exec_ms",
        "fork_snapshot_ms",
        "live_fork_ms",
        "parallel_branches_total_ms",
        "stop_snapshot_ms",
        "resume_ms",
        "tunnel_create_rotate_ms",
    ):
        print(f"  {key:<28} {t[key]:>8.2f} ms")
    tun = report["tunnel"]
    print(
        f"\nTunnel & Alias: {tun['url']} (gen={tun['generation_after_rotate']}, auth={tun['auth']}) "
        f"| alias={report['alias']} -> {report['winner_job_id']}"
    )
    dc = report["data_coordination"]
    if "skipped" in dc:
        print(f"Data primitives: skipped ({dc['skipped']})")
    else:
        print(
            f"Data primitives ({dc['data_total_ms']:.1f} ms): "
            f"lock_fence={dc['lock_fencing_token']} queue={dc['queue_dispatched']} "
            f"counter={dc['counter_passed']} dict_winner={dc['dict_winner']} "
            f"ring_events={dc['ring_events']} future={dc['future_resolved']}"
        )
    print("\nPASS: all sandbox, snapshot, fork/clone, stop/resume, tunnel, alias, and data checks succeeded.")


def main() -> int:
    parser = argparse.ArgumentParser(description="rvisor eval_arena end-to-end demo")
    parser.add_argument("--branches", type=int, default=3, help="Number of parallel eval branches (default: 3)")
    parser.add_argument(
        "--require-data",
        action="store_true",
        help="Fail if RVISOR_DATA_URL is not configured",
    )
    parser.add_argument("--json", action="store_true", help="Emit JSON summary")
    args = parser.parse_args()
    if args.branches < 1:
        parser.error("--branches must be >= 1")

    report = run_arena(branches=args.branches, require_data=args.require_data)
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        _print_report(report)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
