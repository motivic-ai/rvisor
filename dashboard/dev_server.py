#!/usr/bin/env python3
"""Static server + read-only API proxy / synthetic data server for the rvisor dashboard.

Standard library only (Python 3.10+). Serves the built app from `dashboard/dist/` and either:
  (a) forwards GET/HEAD `/v1/*` to `RVISOR_API_URL` with `Authorization: Bearer`
      from `RVISOR_API_KEY` or `RVISOR_API_KEY_FILE`, or
  (b) with `--synthetic N --churn R` serves deterministic generated responses in
      the exact JSON shapes emitted by `rvisor-infra-api`'s `/v1/frontend/*` routes.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import math
import os
import random
import sys
import threading
import time
import urllib.parse
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Callable

SURFACE_NAME = "frontend_readonly_v1"
DASHBOARD_DIR = Path(__file__).resolve().parent
DIST_DIR = DASHBOARD_DIR / "dist"
DEFAULT_MAX_UPSTREAM_BYTES = 64 * 1024 * 1024
DEFAULT_UPSTREAM_DEADLINE_SECONDS = 30.0
UPSTREAM_READ_CHUNK_BYTES = 65536

ALLOWED_STATIC_EXTENSIONS = {
    ".html": "text/html; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".js": "application/javascript; charset=utf-8",
    ".mjs": "application/javascript; charset=utf-8",
    ".json": "application/json; charset=utf-8",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".ico": "image/x-icon",
    ".woff2": "font/woff2",
    ".txt": "text/plain; charset=utf-8",
}

DISALLOWED_FILENAMES = frozenset(
    {
        "package.json",
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "tsconfig.json",
        "vite.config.ts",
        "dev_server.py",
        "test_dev_server.py",
    }
)

MISSING_DIST_MESSAGE = (
    b"Dashboard build directory (dashboard/dist) is missing. "
    b"Run `npm run build` in dashboard/ first.\n"
)

EXIT_REASONS = ("exited", "signaled", "moved", "killed", "failed")
RUNTIMES = ("rvisor", "bare")
TIERS = ("on-demand", "spot", "batch")
PREEMPTION_OUTCOMES = ("move", "stop", "terminate")
MAX_METRIC_POINTS = 720
MAX_METRICS_TIME_MS = (1 << 53) - 1
MAX_METRICS_ATTEMPT = (1 << 32) - 1
METRIC_INTERVAL_CHOICES_MS = (10_000, 30_000, 60_000, 120_000, 300_000, 600_000)
DEFAULT_METRICS_WINDOW_MS = 3_600_000


def _json_bytes(obj: object) -> bytes:
    return json.dumps(obj, separators=(",", ":")).encode("utf-8")


def _error_json(code: str, message: str) -> bytes:
    return _json_bytes({"error": code, "message": message})


def load_api_key(
    env_key: str | None = None,
    key_file: str | None = None,
) -> str | None:
    """Resolve bearer key from explicit arg / env var or key file; never logs it."""
    if env_key is None:
        env_key = os.environ.get("RVISOR_API_KEY")
    if env_key is not None and env_key.strip():
        return env_key.strip()

    if key_file is None:
        key_file = os.environ.get("RVISOR_API_KEY_FILE")
    if key_file:
        text = Path(key_file).read_text(encoding="utf-8").strip()
        if text:
            return text
    return None


def _parse_job_id(raw: str) -> tuple[int, int] | None:
    parts = raw.strip().split(":")
    if len(parts) != 2:
        return None
    try:
        shard = int(parts[0])
        seq = int(parts[1])
    except ValueError:
        return None
    if shard < 0 or shard > 65535 or seq < 0:
        return None
    return shard, seq


def _sandbox_summary_state(raw_state: str, exit_reason: str | None) -> str:
    if raw_state == "exited" and exit_reason == "moved":
        return "stopped"
    return raw_state


class _SyntheticSandbox:
    __slots__ = (
        "job_id",
        "shard",
        "seq",
        "raw_state",
        "runtime",
        "tenant_id",
        "worker_id",
        "attempt",
        "epoch",
        "control_endpoint",
        "exit_reason",
        "exit_code",
        "exited_at_unix_ms",
        "exit_count",
        "tier",
        "preemption_outcome",
        "cpu_millis",
        "memory_mib",
        "spec_digest",
        "last_snapshot",
        "json_frag",
    )

    def __init__(
        self,
        *,
        shard: int,
        seq: int,
        raw_state: str,
        runtime: str,
        tenant_id: int,
        worker_id: int,
        attempt: int,
        epoch: int,
        control_endpoint: str,
        exit_reason: str | None,
        exit_code: int | None,
        exited_at_unix_ms: int,
        exit_count: int,
        tier: str,
        preemption_outcome: str,
        cpu_millis: int,
        memory_mib: int,
        spec_digest: str,
        last_snapshot: str | None,
    ) -> None:
        self.shard = shard
        self.seq = seq
        self.job_id = f"{shard}:{seq}"
        self.raw_state = raw_state
        self.runtime = runtime
        self.tenant_id = tenant_id
        self.worker_id = worker_id
        self.attempt = attempt
        self.epoch = epoch
        self.control_endpoint = control_endpoint
        self.exit_reason = exit_reason
        self.exit_code = exit_code
        self.exited_at_unix_ms = exited_at_unix_ms
        self.exit_count = exit_count
        self.tier = tier
        self.preemption_outcome = preemption_outcome
        self.cpu_millis = cpu_millis
        self.memory_mib = memory_mib
        self.spec_digest = spec_digest
        self.last_snapshot = last_snapshot
        self.json_frag = ""
        self.rebuild_list_json()

    @property
    def state_label(self) -> str:
        return _sandbox_summary_state(self.raw_state, self.exit_reason)

    def rebuild_list_json(self) -> None:
        """Build exact `job_summary_to_json` + `tenant_id` JSON fragment."""
        obj: dict[str, object] = {
            "job_id": self.job_id,
            "state": self.state_label,
            "runtime": self.runtime,
        }
        if self.worker_id != 0:
            obj["worker_id"] = self.worker_id
        if self.attempt != 0:
            obj["attempt"] = self.attempt
        if self.epoch != 0:
            obj["epoch"] = self.epoch
        if self.control_endpoint:
            obj["control_endpoint"] = self.control_endpoint
        if self.exit_code is not None:
            obj["exit"] = {
                "reason": self.exit_reason or "exited",
                "exit_code": self.exit_code,
                "exited_at_unix_ms": 0,
                "exit_count": 1,
            }
        obj["tenant_id"] = self.tenant_id
        self.json_frag = json.dumps(obj, separators=(",", ":"))

    def to_detail_dict(self) -> dict[str, object]:
        """Build exact `handle_frontend_get_sandbox` (`SandboxView` + extras) JSON object."""
        obj: dict[str, object] = {
            "job_id": self.job_id,
            "state": self.state_label,
            "runtime": self.runtime,
        }
        if self.worker_id != 0:
            obj["worker_id"] = self.worker_id
        if self.attempt != 0:
            obj["attempt"] = self.attempt
        if self.epoch != 0:
            obj["epoch"] = self.epoch
        if self.control_endpoint:
            obj["control_endpoint"] = self.control_endpoint
        obj["tier"] = self.tier
        obj["preemption_outcome"] = self.preemption_outcome
        if self.spec_digest:
            obj["spec_digest"] = self.spec_digest
        if self.last_snapshot:
            obj["last_snapshot"] = self.last_snapshot
        if self.exit_code is not None:
            obj["exit"] = {
                "reason": self.exit_reason or "exited",
                "exit_code": self.exit_code,
                "exited_at_unix_ms": self.exited_at_unix_ms,
                "exit_count": self.exit_count,
            }
        obj["surface"] = SURFACE_NAME
        obj["tenant_id"] = self.tenant_id
        obj["cpu_millis"] = self.cpu_millis
        obj["memory_mib"] = self.memory_mib
        return obj


class SyntheticDataset:
    """Deterministic synthetic dataset matching `/v1/frontend/*` API shapes."""

    def __init__(
        self,
        count: int,
        churn_rate: float = 0.0,
        *,
        seed: int = 1,
        shard_count: int = 4,
        worker_count: int = 16,
        tenant_count: int = 4,
        clock: Callable[[], float] | None = None,
        base_unix_ms: int = 1_764_580_800_000,
    ) -> None:
        if count < 0:
            raise ValueError("count must be >= 0")
        if churn_rate < 0:
            raise ValueError("churn_rate must be >= 0")
        if shard_count < 1:
            raise ValueError("shard_count must be >= 1")

        self.target_count = count
        self.churn_rate = float(churn_rate)
        self.seed = seed
        self.shard_count = shard_count
        self.worker_count = max(1, worker_count)
        self.tenant_count = max(1, tenant_count)
        self._clock = clock or time.monotonic
        self._t0 = self._clock()
        self._base_unix_ms = base_unix_ms
        self._lock = threading.Lock()

        self._init_rng = random.Random(seed)
        self._churn_rng = random.Random(seed ^ 0x9E3779B97F4A7C15)
        self._steps_applied = 0
        self._next_seq = [1] * self.shard_count

        # Maintain dense list + O(1) id->index map for fast churn & serialization.
        self._items: list[_SyntheticSandbox] = []
        self._index_by_id: dict[str, int] = {}
        self._state_counts = {
            "pending": 0,
            "placed": 0,
            "running": 0,
            "exited": 0,
        }

        self._workers = self._build_workers()
        self._populate_initial(count)

    def _build_workers(self) -> list[dict[str, object]]:
        rng = random.Random(self.seed ^ 0x517CC1B727220A95)
        workers: list[dict[str, object]] = []
        for idx in range(self.worker_count):
            wid = idx + 1
            arch = "arm64" if idx % 2 == 0 else "x86_64"
            draining = idx == self.worker_count - 1 and self.worker_count >= 4
            reclaimable = (idx % 3 == 2)
            cpus = 64 if arch == "arm64" else 32
            mem_mb = cpus * 2048
            total_cpu_millis = cpus * 1000
            total_mem_mib = mem_mb
            workers.append(
                {
                    "worker_id": wid,
                    "state": "draining" if draining else "ready",
                    "endpoint": f"127.0.0.1:{4100 + wid}",
                    "arch": arch,
                    "lease_term": 1 + rng.randrange(4),
                    "draining": draining,
                    "reclaimable": reclaimable,
                    "region_id": "us-east-1",
                    "az_id": f"us-east-1{chr(ord('a') + (idx % 3))}",
                    "vpc_id": "vpc-synthetic-0",
                    "cpus": cpus,
                    "mem_mb": mem_mb,
                    "cpu_millis_total": total_cpu_millis,
                    "cpu_millis_available": total_cpu_millis // 2,
                    "memory_mib_total": total_mem_mib,
                    "memory_mib_available": total_mem_mib // 2,
                    "active_sandboxes": 0,
                }
            )
        return workers

    def _make_digest(self, shard: int, seq: int, salt: str) -> str:
        return hashlib.sha256(f"{self.seed}:{shard}:{seq}:{salt}".encode("ascii")).hexdigest()

    def _make_sandbox(
        self,
        rng: random.Random,
        raw_state: str,
        step_offset_ms: int = 0,
    ) -> _SyntheticSandbox:
        shard = rng.randrange(self.shard_count)
        seq = self._next_seq[shard]
        self._next_seq[shard] = seq + 1

        tenant_id = 1 + rng.randrange(self.tenant_count)
        runtime = "bare" if rng.randrange(25) == 0 else "rvisor"
        tier_roll = rng.randrange(10)
        tier = "on-demand" if tier_roll < 6 else ("spot" if tier_roll < 9 else "batch")
        preemption = PREEMPTION_OUTCOMES[rng.randrange(len(PREEMPTION_OUTCOMES))]
        cpu_millis = (1 + rng.randrange(4)) * 500
        memory_mib = 256 << rng.randrange(4)

        if raw_state == "pending":
            worker_id = 0
            attempt = 0
            epoch = 0
            endpoint = ""
            exit_reason = None
            exit_code = None
            exited_at = 0
            exit_count = 0
            last_snapshot = None
        else:
            worker_id = 1 + rng.randrange(self.worker_count)
            attempt = 1 + (1 if rng.randrange(12) == 0 else 0)
            epoch = 1 + (1 if rng.randrange(16) == 0 else 0)
            endpoint = f"127.0.0.1:{4100 + worker_id}" if raw_state == "running" else ""
            if raw_state == "exited":
                r_roll = rng.randrange(10)
                if r_roll < 5:
                    exit_reason = "exited"
                    exit_code = 0
                elif r_roll < 7:
                    exit_reason = "moved"
                    exit_code = 0
                elif r_roll == 7:
                    exit_reason = "signaled"
                    exit_code = 143
                elif r_roll == 8:
                    exit_reason = "killed"
                    exit_code = 137
                else:
                    exit_reason = "failed"
                    exit_code = 1
                exited_at = self._base_unix_ms + step_offset_ms
                exit_count = 1
                last_snapshot = (
                    self._make_digest(shard, seq, "snap")
                    if exit_reason == "moved"
                    else None
                )
            else:
                exit_reason = None
                exit_code = None
                exited_at = 0
                exit_count = 0
                last_snapshot = None

        return _SyntheticSandbox(
            shard=shard,
            seq=seq,
            raw_state=raw_state,
            runtime=runtime,
            tenant_id=tenant_id,
            worker_id=worker_id,
            attempt=attempt,
            epoch=epoch,
            control_endpoint=endpoint,
            exit_reason=exit_reason,
            exit_code=exit_code,
            exited_at_unix_ms=exited_at,
            exit_count=exit_count,
            tier=tier,
            preemption_outcome=preemption,
            cpu_millis=cpu_millis,
            memory_mib=memory_mib,
            spec_digest=self._make_digest(shard, seq, "spec"),
            last_snapshot=last_snapshot,
        )

    def _populate_initial(self, count: int) -> None:
        rng = self._init_rng
        for _ in range(count):
            roll = rng.randrange(100)
            if roll < 4:
                raw_state = "pending"
            elif roll < 10:
                raw_state = "placed"
            elif roll < 82:
                raw_state = "running"
            else:
                raw_state = "exited"
            sb = self._make_sandbox(rng, raw_state)
            self._append_sandbox(sb)

    def _append_sandbox(self, sb: _SyntheticSandbox) -> None:
        idx = len(self._items)
        self._items.append(sb)
        self._index_by_id[sb.job_id] = idx
        self._state_counts[sb.raw_state] += 1

    def _remove_at(self, idx: int) -> None:
        last_idx = len(self._items) - 1
        victim = self._items[idx]
        self._state_counts[victim.raw_state] -= 1
        del self._index_by_id[victim.job_id]
        if idx != last_idx:
            moved = self._items[last_idx]
            self._items[idx] = moved
            self._index_by_id[moved.job_id] = idx
        self._items.pop()

    def _transition_sandbox(self, sb: _SyntheticSandbox, step: int) -> None:
        rng = self._churn_rng
        old_state = sb.raw_state
        if old_state == "pending":
            sb.raw_state = "placed"
            sb.worker_id = 1 + rng.randrange(self.worker_count)
            sb.attempt = 1
            sb.epoch = 1
        elif old_state == "placed":
            sb.raw_state = "running"
            if sb.worker_id == 0:
                sb.worker_id = 1 + rng.randrange(self.worker_count)
            sb.control_endpoint = f"127.0.0.1:{4100 + sb.worker_id}"
        elif old_state == "running":
            sb.raw_state = "exited"
            sb.control_endpoint = ""
            if rng.randrange(4) == 0:
                sb.exit_reason = "moved"
                sb.exit_code = 0
                sb.last_snapshot = self._make_digest(sb.shard, sb.seq, f"snap-{step}")
            else:
                sb.exit_reason = "exited" if rng.randrange(4) < 3 else "killed"
                sb.exit_code = 0 if sb.exit_reason == "exited" else 137
            sb.exited_at_unix_ms = self._base_unix_ms + step * 10
            sb.exit_count += 1
        else:
            # Stopped/exited -> resume as placed on next attempt.
            sb.raw_state = "placed"
            sb.worker_id = 1 + rng.randrange(self.worker_count)
            sb.attempt += 1
            sb.epoch += 1
            sb.exit_reason = None
            sb.exit_code = None
            sb.control_endpoint = ""

        self._state_counts[old_state] -= 1
        self._state_counts[sb.raw_state] += 1
        sb.rebuild_list_json()

    def _apply_one_churn_step(self, step: int) -> None:
        rng = self._churn_rng
        if not self._items:
            if self.target_count > 0:
                self._append_sandbox(self._make_sandbox(rng, "pending", step * 10))
            return

        # 1. Transition one existing sandbox so state diffs & row flashes happen visibly.
        trans_idx = rng.randrange(len(self._items))
        self._transition_sandbox(self._items[trans_idx], step)

        # 2. Replace one existing entry with a newly created sandbox so creations & exits
        #    keep the total steady at target_count while IDs continually turn over.
        if self.target_count > 0:
            evict_idx = rng.randrange(len(self._items))
            self._remove_at(evict_idx)
            new_state = "pending" if rng.randrange(3) == 0 else "running"
            self._append_sandbox(self._make_sandbox(rng, new_state, step * 10))

    def advance(self) -> int:
        """Advance churn according to elapsed time on the configured clock."""
        if self.churn_rate <= 0.0:
            return 0
        elapsed = max(0.0, self._clock() - self._t0)
        target_steps = int(elapsed * self.churn_rate)
        # Bound single-tick catchup to avoid pathological stalls after long pauses.
        max_catchup = max(10_000, int(self.churn_rate * 30))
        applied = 0
        while self._steps_applied < target_steps and applied < max_catchup:
            self._steps_applied += 1
            self._apply_one_churn_step(self._steps_applied)
            applied += 1
        if self._steps_applied < target_steps:
            self._steps_applied = target_steps
        return applied

    def render_sandboxes_json(self) -> bytes:
        with self._lock:
            self.advance()
            summary = {
                "total": len(self._items),
                "pending": self._state_counts["pending"],
                "placed": self._state_counts["placed"],
                "running": self._state_counts["running"],
                "exited": self._state_counts["exited"],
                "shard_count": self.shard_count,
            }
            items_joined = ",".join(sb.json_frag for sb in self._items)
            summary_json = json.dumps(summary, separators=(",", ":"))
            payload = (
                f'{{"surface":"{SURFACE_NAME}",'
                f'"sandboxes":[{items_joined}],'
                f'"summary":{summary_json}}}'
            )
            return payload.encode("utf-8")

    def render_sandbox_detail_json(self, id_str: str) -> tuple[int, bytes]:
        if _parse_job_id(id_str) is None:
            return (
                400,
                _error_json(
                    "invalid_job_id",
                    f"invalid job_id `{id_str}`: expected `<shard>:<sequence>`",
                ),
            )
        with self._lock:
            self.advance()
            idx = self._index_by_id.get(id_str.strip())
            if idx is None:
                return 404, _error_json("not_found", f"sandbox {id_str} not found")
            return 200, _json_bytes(self._items[idx].to_detail_dict())

    def render_sandbox_metrics_json(
        self,
        id_str: str,
        *,
        t0_param: str | None = None,
        t1_param: str | None = None,
        attempt_param: str | None = None,
    ) -> tuple[int, bytes]:
        if _parse_job_id(id_str) is None:
            return (
                400,
                _error_json(
                    "invalid_job_id",
                    f"invalid job_id `{id_str}`: expected `<shard>:<sequence>`",
                ),
            )

        t0_ms: int | None = None
        t1_ms: int | None = None
        attempt_override: int | None = None

        if t0_param is not None:
            try:
                t0_ms = int(t0_param.strip())
            except ValueError:
                return 400, _error_json("invalid_request", "invalid t0 query parameter")
            if t0_ms < 0 or t0_ms > MAX_METRICS_TIME_MS:
                return 400, _error_json("invalid_request", "t0 out of range")
        if t1_param is not None:
            try:
                t1_ms = int(t1_param.strip())
            except ValueError:
                return 400, _error_json("invalid_request", "invalid t1 query parameter")
            if t1_ms < 0 or t1_ms > MAX_METRICS_TIME_MS:
                return 400, _error_json("invalid_request", "t1 out of range")
        if attempt_param is not None:
            try:
                attempt_override = int(attempt_param.strip())
            except ValueError:
                return 400, _error_json("invalid_request", "invalid attempt query parameter")
            if attempt_override < 0 or attempt_override > MAX_METRICS_ATTEMPT:
                return 400, _error_json("invalid_request", "attempt out of range")

        if t0_ms is None and t1_ms is None:
            t1_ms = self._base_unix_ms + DEFAULT_METRICS_WINDOW_MS
            t0_ms = self._base_unix_ms
        elif t0_ms is None:
            assert t1_ms is not None
            t0_ms = t1_ms - DEFAULT_METRICS_WINDOW_MS
        elif t1_ms is None:
            t1_ms = t0_ms + DEFAULT_METRICS_WINDOW_MS

        if t1_ms < t0_ms or t0_ms < 0 or t1_ms > MAX_METRICS_TIME_MS:
            return 400, _error_json("invalid_request", "invalid time range")

        with self._lock:
            self.advance()
            idx = self._index_by_id.get(id_str.strip())
            if idx is None:
                return 404, _error_json("not_found", f"sandbox {id_str} not found")
            sb = self._items[idx]
            shard = sb.shard
            seq = sb.seq
            runtime = sb.runtime
            raw_state = sb.raw_state
            attempt_val = attempt_override if attempt_override is not None else sb.attempt
            cpu_millis = sb.cpu_millis
            memory_mib = sb.memory_mib

        span_ms = t1_ms - t0_ms
        interval_ms = METRIC_INTERVAL_CHOICES_MS[-1]
        for cand in METRIC_INTERVAL_CHOICES_MS:
            if span_ms // cand + 1 <= MAX_METRIC_POINTS:
                interval_ms = cand
                break
        else:
            interval_ms = max(600_000, ((span_ms // (MAX_METRIC_POINTS - 1)) // 1000 + 1) * 1000)

        requested = {"cpu_millis": cpu_millis, "memory_mib": memory_mib}

        # Deterministic scenario assignment so small synthetic clusters cover every state.
        slot = (seq - 1) * self.shard_count + shard
        mod = slot % 16
        no_samples: str | None = None
        has_gap_and_reset = False

        if mod == 1:
            has_gap_and_reset = True
        elif mod == 2:
            no_samples = "never_sampled"
        elif mod == 3:
            no_samples = "expired"
        elif mod == 4:
            no_samples = "runtime_has_no_cgroup"
        elif mod == 5:
            no_samples = "worker_gone"
        elif runtime == "bare":
            no_samples = "runtime_has_no_cgroup"
        elif raw_state == "pending":
            no_samples = "never_sampled"

        if no_samples is not None:
            return 200, _json_bytes(
                {
                    "attempt": attempt_val,
                    "interval_ms": interval_ms,
                    "points": [],
                    "requested": requested,
                    "no_samples": no_samples,
                }
            )

        first_t = ((t0_ms + interval_ms - 1) // interval_ms) * interval_ms
        if first_t > t1_ms:
            timestamps = [t1_ms]
        else:
            n_pts = min(MAX_METRIC_POINTS, (t1_ms - first_t) // interval_ms + 1)
            timestamps = [first_t + i * interval_ms for i in range(n_pts)]

        digest = hashlib.sha256(
            f"{self.seed}:metrics:{shard}:{seq}:{attempt_val}".encode("ascii")
        ).digest()
        phase = (digest[0] / 255.0) * math.tau
        cpu_base_frac = 0.20 + (digest[1] / 255.0) * 0.55
        cpu_amp_frac = 0.10 + (digest[2] / 255.0) * 0.30
        mem_base_frac = 0.30 + (digest[3] / 255.0) * 0.45
        mem_amp_frac = 0.05 + (digest[4] / 255.0) * 0.15

        req_cores = max(0.1, cpu_millis / 1000.0)
        req_bytes = max(64 * 1024 * 1024, memory_mib * 1024 * 1024)

        gap_start = -1
        gap_end = -1
        reset_idx = -1
        if has_gap_and_reset and len(timestamps) >= 12:
            gap_start = len(timestamps) // 3
            gap_len = min(4, max(2, len(timestamps) // 12))
            gap_end = gap_start + gap_len
            reset_idx = max(gap_end + 2, (len(timestamps) * 2) // 3)
            if reset_idx >= len(timestamps) - 1:
                reset_idx = len(timestamps) - 2

        cpu_usec_total = int(digest[5]) * 100_000
        running_peak = 0
        prev_t: int | None = None
        points: list[dict[str, int]] = []
        n_total = max(1, len(timestamps))

        for i, ts in enumerate(timestamps):
            if gap_start <= i < gap_end:
                continue

            wave = 0.65 * math.sin(phase + i * 0.21) + 0.35 * math.cos(phase * 1.7 + i * 0.07)
            cpu_cores = max(0.02, req_cores * (cpu_base_frac + cpu_amp_frac * wave))
            prev_cpu = cpu_usec_total
            if prev_t is not None:
                dt_ms = ts - prev_t
                cpu_usec_total += int(round(cpu_cores * dt_ms * 1000.0))

            if i == reset_idx and prev_cpu > 0:
                cpu_usec_total = prev_cpu // 10

            mem_wave = math.sin(phase * 0.9 + i * 0.13)
            mem_frac = min(1.08, max(0.1, mem_base_frac + mem_amp_frac * mem_wave + 0.04 * (i / n_total)))
            mem_bytes = max(1024 * 1024, int(round(req_bytes * mem_frac)))
            running_peak = max(running_peak, mem_bytes, int(round(mem_bytes * 1.08)))

            points.append(
                {
                    "t_unix_ms": ts,
                    "cpu_usec_total": cpu_usec_total,
                    "memory_bytes": mem_bytes,
                    "memory_peak_bytes": running_peak,
                }
            )
            prev_t = ts

        return 200, _json_bytes(
            {
                "attempt": attempt_val,
                "interval_ms": interval_ms,
                "points": points,
                "requested": requested,
                "no_samples": None,
            }
        )

    def render_workers_json(self) -> bytes:
        with self._lock:
            self.advance()
            # Distribute active sandbox counts proportionally across workers.
            active_total = (
                self._state_counts["placed"] + self._state_counts["running"]
            )
            workers_out: list[dict[str, object]] = []
            ready = 0
            draining = 0
            reclaimable = 0
            n_workers = len(self._workers)
            for i, base in enumerate(self._workers):
                w = dict(base)
                if w["draining"]:
                    draining += 1
                    assigned = 0
                else:
                    ready += 1
                    assigned = active_total // max(1, n_workers - (1 if n_workers >= 4 else 0))
                    if i == 0:
                        assigned += active_total % max(1, n_workers - (1 if n_workers >= 4 else 0))
                if w["reclaimable"]:
                    reclaimable += 1
                w["active_sandboxes"] = assigned
                used_cpu = min(int(w["cpu_millis_total"]), assigned * 250)
                used_mem = min(int(w["memory_mib_total"]), assigned * 128)
                w["cpu_millis_available"] = max(0, int(w["cpu_millis_total"]) - used_cpu)
                w["memory_mib_available"] = max(0, int(w["memory_mib_total"]) - used_mem)
                workers_out.append(w)

            return _json_bytes(
                {
                    "surface": SURFACE_NAME,
                    "workers": workers_out,
                    "summary": {
                        "total": len(workers_out),
                        "ready": ready,
                        "draining": draining,
                        "reclaimable": reclaimable,
                    },
                }
            )

    def render_quotas_json(self, tenant_id_filter: str | None = None) -> tuple[int, bytes]:
        with self._lock:
            self.advance()
            filter_tid: int | None = None
            if tenant_id_filter is not None:
                try:
                    filter_tid = int(tenant_id_filter.strip())
                except ValueError:
                    return 400, _error_json("invalid_request", "invalid tenant_id query parameter")

            # Aggregate active counts per tenant/tier/shard using a fast sample when huge.
            # Keep exact counts for <= 10,000 items, proportional scaling above that so
            # `/v1/frontend/quotas` responds in < 5ms even at 100,000 rows.
            total_items = len(self._items)
            stride = 1 if total_items <= 10_000 else max(1, total_items // 5_000)

            counts: dict[tuple[int, str, int], list[int]] = {}
            for i in range(0, total_items, stride):
                sb = self._items[i]
                if sb.raw_state == "exited":
                    continue
                key = (sb.tenant_id, sb.tier, sb.shard)
                bucket = counts.get(key)
                if bucket is None:
                    counts[key] = [stride, sb.memory_mib * stride]
                else:
                    bucket[0] += stride
                    bucket[1] += sb.memory_mib * stride

            quotas_list: list[dict[str, object]] = []
            for tid in range(1, self.tenant_count + 1):
                if filter_tid is not None and tid != filter_tid:
                    continue
                is_split = (tid % 2 == 0)
                quota_mode = "split_across_shards" if is_split else "home_shard"
                home_shard = None if is_split else ((tid - 1) % self.shard_count)

                def build_tier(tier_name: str, max_jobs: int, max_rate: int, max_mem: int) -> dict[str, object]:
                    per_shard: dict[str, dict[str, int]] = {}
                    total_jobs = 0
                    total_mem = 0
                    for sid in range(self.shard_count):
                        aj, am = counts.get((tid, tier_name, sid), [0, 0])
                        total_jobs += aj
                        total_mem += am
                        per_shard[str(sid)] = {
                            "active_jobs": aj,
                            "active_memory_mib": am,
                        }
                    div = self.shard_count if is_split else 1
                    return {
                        "configured": {
                            "max_concurrent_jobs": max_jobs,
                            "max_create_rate_per_sec": max_rate,
                            "burst": max_rate * 2,
                            "max_memory_mib": max_mem,
                        },
                        "per_shard_max_concurrent_jobs": max(1, max_jobs // div),
                        "per_shard_max_memory_mib": max(256, max_mem // div),
                        "active_jobs": total_jobs,
                        "active_memory_mib": total_mem,
                        "per_shard": per_shard,
                    }

                scale = max(1, self.target_count // max(1, self.tenant_count * 100))
                snap: dict[str, object] = {
                    "tenant_id": tid,
                    "name": f"tenant-{tid}",
                    "quota_mode": quota_mode,
                    "enabled": True,
                    "shard_count": self.shard_count,
                    "on_demand": build_tier("on-demand", 200 * scale, 100, 131_072 * scale),
                    "spot": build_tier("spot", 400 * scale, 200, 262_144 * scale),
                    "batch": build_tier("batch", 100 * scale, 50, 65_536 * scale),
                }
                if home_shard is not None:
                    snap["home_shard"] = home_shard
                quotas_list.append(snap)

            if filter_tid is not None and not quotas_list:
                return 404, _error_json("not_found", f"tenant {filter_tid} not found")

            return 200, _json_bytes({"surface": SURFACE_NAME, "quotas": quotas_list})


class _UpstreamTooLargeError(Exception):
    pass


class _UpstreamTimeoutError(Exception):
    pass


def parse_api_url(api_url: str) -> urllib.parse.SplitResult:
    raw = api_url.strip()
    if not raw:
        raise ValueError("RVISOR_API_URL is empty")
    parsed = urllib.parse.urlsplit(raw)
    if parsed.scheme.lower() not in ("http", "https"):
        raise ValueError(f"unsupported RVISOR_API_URL scheme: {parsed.scheme or '(none)'}")
    if not parsed.hostname:
        raise ValueError("RVISOR_API_URL must include a host")
    try:
        _ = parsed.port
    except ValueError as exc:
        raise ValueError("RVISOR_API_URL has an invalid port") from exc
    if parsed.query or parsed.fragment:
        raise ValueError("RVISOR_API_URL must not include a query or fragment")
    return parsed


def _read_bounded_body(
    conn: http.client.HTTPConnection,
    resp: http.client.HTTPResponse,
    *,
    max_bytes: int,
    deadline: float,
) -> bytes:
    content_length = resp.getheader("Content-Length")
    if content_length is not None:
        try:
            if int(content_length) > max_bytes:
                raise _UpstreamTooLargeError()
        except ValueError:
            pass

    chunks: list[bytes] = []
    total = 0
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise _UpstreamTimeoutError()
        if conn.sock is not None:
            conn.sock.settimeout(remaining)
        to_read = min(UPSTREAM_READ_CHUNK_BYTES, max_bytes - total + 1)
        try:
            # read1 performs at most one underlying read so trickled responses hit the total deadline.
            chunk = resp.read1(to_read)
        except TimeoutError as exc:
            raise _UpstreamTimeoutError() from exc
        if not chunk:
            break
        total += len(chunk)
        if total > max_bytes:
            raise _UpstreamTooLargeError()
        chunks.append(chunk)
    return b"".join(chunks)


def _has_control_chars(value: str) -> bool:
    return any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value)


class DashboardServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(
        self,
        server_address: tuple[str, int],
        *,
        static_dir: Path = DIST_DIR,
        api_url: str | None = None,
        api_key: str | None = None,
        synthetic: SyntheticDataset | None = None,
        quiet: bool = False,
        max_upstream_bytes: int = DEFAULT_MAX_UPSTREAM_BYTES,
        upstream_deadline_seconds: float = DEFAULT_UPSTREAM_DEADLINE_SECONDS,
    ) -> None:
        if max_upstream_bytes <= 0:
            raise ValueError("max_upstream_bytes must be > 0")
        if upstream_deadline_seconds <= 0:
            raise ValueError("upstream_deadline_seconds must be > 0")
        self.static_dir = static_dir.resolve()
        self.api_parsed = parse_api_url(api_url) if api_url is not None else None
        self.api_url = api_url.strip().rstrip("/") if api_url is not None else None
        self.api_key = api_key
        self.synthetic = synthetic
        self.quiet = quiet
        self.max_upstream_bytes = max_upstream_bytes
        self.upstream_deadline_seconds = float(upstream_deadline_seconds)
        super().__init__(server_address, DashboardRequestHandler)


class DashboardRequestHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server: DashboardServer

    def log_message(self, format: str, *args: object) -> None:
        if self.server.quiet:
            return
        # Never log headers or API keys; emit minimal request summary to stderr.
        sys.stderr.write(f"[dashboard] {self.command} {self.path.split('?', 1)[0]}\n")

    def _send_bytes(
        self,
        status: int,
        content_type: str,
        body: bytes,
        *,
        head_only: bool = False,
        extra_headers: dict[str, str] | None = None,
    ) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        if extra_headers:
            for k, v in extra_headers.items():
                self.send_header(k, v)
        self.end_headers()
        if not head_only and body:
            self.wfile.write(body)

    def _reject_method(self) -> None:
        self.close_connection = True
        body = _error_json("method_not_allowed", "dashboard server is read-only; use GET or HEAD")
        self._send_bytes(
            HTTPStatus.METHOD_NOT_ALLOWED,
            "application/json",
            body,
            extra_headers={"Allow": "GET, HEAD", "Connection": "close"},
        )

    def __getattr__(self, name: str) -> object:
        if name.startswith("do_"):
            return self._reject_method
        raise AttributeError(name)

    def do_HEAD(self) -> None:
        self._handle_read(head_only=True)

    def do_GET(self) -> None:
        self._handle_read(head_only=False)

    @staticmethod
    def _is_valid_api_path(raw_path: str, decoded_path: str) -> bool:
        if "\\" in decoded_path:
            return False
        if "%2f" in raw_path.lower() or "%2f" in decoded_path.lower():
            return False
        if any(seg in (".", "..") for seg in decoded_path.split("/")):
            return False
        return True

    def _handle_read(self, *, head_only: bool) -> None:
        parsed = urllib.parse.urlsplit(self.path)
        raw_path = parsed.path
        decoded_path = urllib.parse.unquote(raw_path)
        is_api = decoded_path == "/v1" or decoded_path.startswith("/v1/")

        if _has_control_chars(decoded_path) or _has_control_chars(parsed.query):
            if is_api:
                self._send_bytes(
                    400,
                    "application/json",
                    _error_json("bad_request", "invalid request path"),
                    head_only=head_only,
                )
            else:
                self._send_bytes(
                    400,
                    "text/plain; charset=utf-8",
                    b"bad path",
                    head_only=head_only,
                )
            return

        if is_api:
            if not self._is_valid_api_path(raw_path, decoded_path):
                self._send_bytes(
                    400,
                    "application/json",
                    _error_json("bad_request", "invalid API request path"),
                    head_only=head_only,
                )
                return
            if self.server.synthetic is not None:
                self._handle_synthetic_api(decoded_path, parsed.query, head_only=head_only)
            else:
                self._handle_proxy_api(decoded_path, parsed.query, head_only=head_only)
            return
        self._handle_static(decoded_path, head_only=head_only)

    def _handle_synthetic_api(self, path: str, query: str, *, head_only: bool) -> None:
        ds = self.server.synthetic
        assert ds is not None
        if path == "/v1/frontend/sandboxes":
            body = ds.render_sandboxes_json()
            self._send_bytes(200, "application/json", body, head_only=head_only)
            return
        if path.startswith("/v1/frontend/sandboxes/"):
            rest = path[len("/v1/frontend/sandboxes/") :]
            if rest.endswith("/metrics"):
                id_str = rest[: -len("/metrics")]
                if not id_str or "/" in id_str:
                    self._send_bytes(
                        404,
                        "application/json",
                        _error_json("not_found", "unknown route"),
                        head_only=head_only,
                    )
                    return
                params = urllib.parse.parse_qs(query, keep_blank_values=False)
                status, body = ds.render_sandbox_metrics_json(
                    id_str,
                    t0_param=params.get("t0", [None])[0],
                    t1_param=params.get("t1", [None])[0],
                    attempt_param=params.get("attempt", [None])[0],
                )
                self._send_bytes(status, "application/json", body, head_only=head_only)
                return
            if not rest or "/" in rest:
                self._send_bytes(
                    404,
                    "application/json",
                    _error_json("not_found", "unknown route"),
                    head_only=head_only,
                )
                return
            status, body = ds.render_sandbox_detail_json(rest)
            self._send_bytes(status, "application/json", body, head_only=head_only)
            return
        if path == "/v1/frontend/workers":
            body = ds.render_workers_json()
            self._send_bytes(200, "application/json", body, head_only=head_only)
            return
        if path == "/v1/frontend/quotas":
            params = urllib.parse.parse_qs(query, keep_blank_values=False)
            tid_param = params.get("tenant_id", [None])[0]
            status, body = ds.render_quotas_json(tid_param)
            self._send_bytes(status, "application/json", body, head_only=head_only)
            return
        self._send_bytes(
            404,
            "application/json",
            _error_json("not_found", "unknown frontend route"),
            head_only=head_only,
        )

    def _handle_proxy_api(self, path: str, query: str, *, head_only: bool) -> None:
        api_parsed = self.server.api_parsed
        if api_parsed is None or api_parsed.hostname is None:
            self._send_bytes(
                503,
                "application/json",
                _error_json("upstream_unconfigured", "RVISOR_API_URL is not set"),
                head_only=head_only,
            )
            return

        base_path = api_parsed.path.rstrip("/")
        safe_path = urllib.parse.quote(path, safe="/:@!$&'()*+,;=-._~")
        target_path = f"{base_path}{safe_path}"
        if query:
            target_path = f"{target_path}?{query}"

        headers = {"Accept": "application/json", "Connection": "close"}
        if self.server.api_key:
            headers["Authorization"] = f"Bearer {self.server.api_key}"

        method = "HEAD" if head_only else "GET"
        deadline = time.monotonic() + self.server.upstream_deadline_seconds
        remaining = deadline - time.monotonic()
        conn: http.client.HTTPConnection
        if api_parsed.scheme.lower() == "https":
            conn = http.client.HTTPSConnection(
                api_parsed.hostname, api_parsed.port, timeout=max(0.001, remaining)
            )
        else:
            conn = http.client.HTTPConnection(
                api_parsed.hostname, api_parsed.port, timeout=max(0.001, remaining)
            )

        try:
            conn.request(method, target_path, headers=headers)
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise _UpstreamTimeoutError()
            if conn.sock is not None:
                conn.sock.settimeout(remaining)
            resp = conn.getresponse()
            status = resp.status
            if 300 <= status < 400:
                self._send_bytes(
                    502,
                    "application/json",
                    _json_bytes({"error": "upstream_redirect"}),
                    head_only=head_only,
                )
                return

            ctype = resp.getheader("Content-Type", "application/json")
            body = (
                b""
                if head_only
                else _read_bounded_body(
                    conn,
                    resp,
                    max_bytes=self.server.max_upstream_bytes,
                    deadline=deadline,
                )
            )
            if self.server.api_key and body:
                key_bytes = self.server.api_key.encode("utf-8")
                if key_bytes in body:
                    body = body.replace(key_bytes, b"[redacted]")
            self._send_bytes(status, ctype, body, head_only=head_only)
        except _UpstreamTooLargeError:
            self._send_bytes(
                502,
                "application/json",
                _json_bytes({"error": "upstream_too_large"}),
                head_only=head_only,
            )
        except (_UpstreamTimeoutError, TimeoutError):
            self._send_bytes(
                504,
                "application/json",
                _json_bytes({"error": "upstream_timeout"}),
                head_only=head_only,
            )
        except (http.client.HTTPException, OSError):
            self._send_bytes(
                502,
                "application/json",
                _error_json("bad_gateway", "upstream API request failed"),
                head_only=head_only,
            )
        finally:
            conn.close()

    def _is_navigation_request(self, rel: str) -> bool:
        """True only for browser HTML navigation requests to non-asset SPA paths."""
        normalized = rel.lstrip("/")
        if normalized == "assets" or normalized.startswith("assets/"):
            return False
        leaf = normalized.rsplit("/", 1)[-1]
        if "." in leaf:
            return False
        sec_fetch_mode = (self.headers.get("Sec-Fetch-Mode") or "").strip().lower()
        if sec_fetch_mode and sec_fetch_mode != "navigate":
            return False
        accept = (self.headers.get("Accept") or "").lower()
        return "text/html" in accept

    def _handle_static(self, decoded: str, *, head_only: bool) -> None:
        if not self.server.static_dir.is_dir():
            self._send_bytes(
                503,
                "text/plain; charset=utf-8",
                MISSING_DIST_MESSAGE,
                head_only=head_only,
            )
            return

        if "\\" in decoded:
            self._send_bytes(400, "text/plain; charset=utf-8", b"bad path", head_only=head_only)
            return

        rel = "index.html" if decoded in ("", "/") else decoded.lstrip("/")
        candidate = (self.server.static_dir / rel).resolve()
        try:
            rel_resolved = candidate.relative_to(self.server.static_dir)
        except ValueError:
            self._send_bytes(403, "text/plain; charset=utf-8", b"forbidden", head_only=head_only)
            return

        resolved_parts = rel_resolved.parts
        if any(p.startswith(".") for p in resolved_parts):
            self._send_bytes(404, "text/plain; charset=utf-8", b"not found", head_only=head_only)
            return
        if resolved_parts and resolved_parts[-1].lower() in DISALLOWED_FILENAMES:
            self._send_bytes(404, "text/plain; charset=utf-8", b"not found", head_only=head_only)
            return

        if candidate.is_file():
            ext = candidate.suffix.lower()
            ctype = ALLOWED_STATIC_EXTENSIONS.get(ext)
            if ctype is None:
                self._send_bytes(404, "text/plain; charset=utf-8", b"not found", head_only=head_only)
                return
            data = candidate.read_bytes()
            self._send_bytes(200, ctype, data, head_only=head_only)
            return

        index_path = self.server.static_dir / "index.html"
        rel_posix = rel_resolved.as_posix()
        if rel_posix == "index.html":
            self._send_bytes(
                503,
                "text/plain; charset=utf-8",
                MISSING_DIST_MESSAGE,
                head_only=head_only,
            )
            return

        if self._is_navigation_request(rel_posix):
            if not index_path.is_file():
                self._send_bytes(
                    503,
                    "text/plain; charset=utf-8",
                    MISSING_DIST_MESSAGE,
                    head_only=head_only,
                )
                return
            self._send_bytes(
                200,
                "text/html; charset=utf-8",
                index_path.read_bytes(),
                head_only=head_only,
            )
            return

        self._send_bytes(404, "text/plain; charset=utf-8", b"not found", head_only=head_only)


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Serve the static rvisor dashboard and read-only /v1/* proxy or synthetic data."
    )
    p.add_argument("--host", default="127.0.0.1", help="Bind address (default: 127.0.0.1)")
    p.add_argument("--port", type=int, default=0, help="Bind port (default: 0 for ephemeral)")
    p.add_argument(
        "--synthetic",
        type=int,
        default=None,
        metavar="N",
        help="Serve N synthetic sandboxes instead of proxying RVISOR_API_URL",
    )
    p.add_argument(
        "--churn",
        type=float,
        default=0.0,
        metavar="R",
        help="Synthetic churn rate in sandbox events per second (default: 0)",
    )
    p.add_argument(
        "--seed",
        type=int,
        default=1,
        help="RNG seed for synthetic mode (default: 1)",
    )
    p.add_argument(
        "--shards",
        type=int,
        default=4,
        help="Shard count for synthetic mode (default: 4)",
    )
    p.add_argument(
        "--max-upstream-bytes",
        type=int,
        default=DEFAULT_MAX_UPSTREAM_BYTES,
        metavar="BYTES",
        help=f"Maximum upstream response body size in bytes (default: {DEFAULT_MAX_UPSTREAM_BYTES})",
    )
    p.add_argument(
        "--upstream-deadline-seconds",
        type=float,
        default=DEFAULT_UPSTREAM_DEADLINE_SECONDS,
        metavar="SECONDS",
        help=f"Total upstream request deadline in seconds (default: {DEFAULT_UPSTREAM_DEADLINE_SECONDS:g})",
    )
    p.add_argument(
        "--quiet",
        action="store_true",
        help="Suppress per-request stderr logs",
    )
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_arg_parser().parse_args(argv)

    if args.max_upstream_bytes <= 0:
        sys.stderr.write("error: --max-upstream-bytes must be > 0\n")
        return 2
    if args.upstream_deadline_seconds <= 0:
        sys.stderr.write("error: --upstream-deadline-seconds must be > 0\n")
        return 2

    synthetic: SyntheticDataset | None = None
    api_url: str | None = None
    api_key: str | None = None

    if args.synthetic is not None:
        synthetic = SyntheticDataset(
            args.synthetic,
            args.churn,
            seed=args.seed,
            shard_count=args.shards,
        )
    else:
        raw_api_url = os.environ.get("RVISOR_API_URL")
        if not raw_api_url:
            sys.stderr.write(
                "error: RVISOR_API_URL must be set to an http:// or https:// URL with a host\n"
            )
            return 2
        try:
            parse_api_url(raw_api_url)
        except ValueError as exc:
            sys.stderr.write(f"error: {exc}\n")
            return 2
        api_url = raw_api_url
        api_key = load_api_key()

    if not args.quiet and (not DIST_DIR.is_dir() or not (DIST_DIR / "index.html").is_file()):
        sys.stderr.write(
            "[dashboard] warning: dashboard/dist is missing; "
            "run `npm run build` in dashboard/ to build the UI (/v1/* routes remain active).\n"
        )

    server = DashboardServer(
        (args.host, args.port),
        static_dir=DIST_DIR,
        api_url=api_url,
        api_key=api_key,
        synthetic=synthetic,
        quiet=args.quiet,
        max_upstream_bytes=args.max_upstream_bytes,
        upstream_deadline_seconds=args.upstream_deadline_seconds,
    )
    host, port = server.server_address[:2]
    print(f"http://{host}:{port}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
