"""Deterministic synthetic dataset for `dashboard/dev_server.py`."""

from __future__ import annotations

import hashlib
import json
import random
import threading
import time
from typing import Callable

EXIT_REASONS = ("exited", "signaled", "moved", "killed", "failed")
RUNTIMES = ("rvisor", "vivid", "bare")
TIERS = ("on-demand", "spot", "batch")
PREEMPTION_OUTCOMES = ("move", "stop", "terminate")

_JOB_ID_PREFIX = "job-"
_JOB_ID_TEXT_LEN = 20
_JOB_ID_ALPHABET = "0123456789abcdefghjkmnpqrstvwxyz"
_JOB_ID_DECODE = {c: i for i, c in enumerate(_JOB_ID_ALPHABET)}


def _json_bytes(obj: object) -> bytes:
    return json.dumps(obj, separators=(",", ":")).encode("utf-8")


def _error_json(code: str, message: str) -> bytes:
    return _json_bytes({"error": code, "message": message})


def _format_job_id(shard: int, seq: int) -> str:
    """Text form of a job id, as `rvisor-protocol` writes it: `job-` and 16 base32 characters."""
    value = (shard << 64) | seq
    return _JOB_ID_PREFIX + "".join(
        _JOB_ID_ALPHABET[(value >> (5 * i)) & 31] for i in range(15, -1, -1)
    )


def _format_worker_id(worker_id: int) -> str:
    """Text form of a worker id, as `rvisor-protocol` writes it: `worker-` and 13 base32 characters."""
    return "worker-" + "".join(
        _JOB_ID_ALPHABET[(worker_id >> (5 * i)) & 31] for i in range(12, -1, -1)
    )


def _parse_job_id(raw: str) -> tuple[int, int] | None:
    """Strict inverse of `_format_job_id`; `None` for anything else, the old colon form included."""
    data = raw.encode("utf-8")
    if not raw.startswith(_JOB_ID_PREFIX) or len(data) != _JOB_ID_TEXT_LEN:
        return None
    value = 0
    for byte in data[len(_JOB_ID_PREFIX) :]:
        digit = _JOB_ID_DECODE.get(chr(byte))
        if digit is None:
            return None
        value = (value << 5) | digit
    return value >> 64, value & ((1 << 64) - 1)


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
        self.job_id = _format_job_id(shard, seq)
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
        """Build summary JSON fragment matching `/v1/sandboxes`."""
        obj: dict[str, object] = {
            "job_id": self.job_id,
            "state": self.state_label,
            "runtime": self.runtime,
        }
        if self.worker_id != 0:
            obj["worker_id"] = _format_worker_id(self.worker_id)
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
                "exited_at_unix_ms": self.exited_at_unix_ms,
                "exit_count": self.exit_count,
            }
        obj["tenant_id"] = self.tenant_id
        self.json_frag = json.dumps(obj, separators=(",", ":"))

    def to_detail_dict(self) -> dict[str, object]:
        """Build detail JSON object matching `GET /v1/sandboxes/<job_id>`."""
        obj: dict[str, object] = {
            "job_id": self.job_id,
            "state": self.state_label,
            "runtime": self.runtime,
        }
        if self.worker_id != 0:
            obj["worker_id"] = _format_worker_id(self.worker_id)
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
        obj["tenant_id"] = self.tenant_id
        obj["cpu_millis"] = self.cpu_millis
        obj["memory_mib"] = self.memory_mib
        return obj


class SyntheticDataset:
    """Deterministic synthetic dataset matching `/v1/*` API shapes."""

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
                    "worker_id": _format_worker_id(wid),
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
                    "active_jobs": 0,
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
        runtime_roll = rng.randrange(100)
        if runtime_roll < 4:
            runtime = "bare"
        elif runtime_roll < 20:
            runtime = "vivid"
        else:
            runtime = "rvisor"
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

        trans_idx = rng.randrange(len(self._items))
        self._transition_sandbox(self._items[trans_idx], step)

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
        max_catchup = max(10_000, int(self.churn_rate * 30))
        applied = 0
        while self._steps_applied < target_steps and applied < max_catchup:
            self._steps_applied += 1
            self._apply_one_churn_step(self._steps_applied)
            applied += 1
        if self._steps_applied < target_steps:
            self._steps_applied = target_steps
        return applied

    def render_sandboxes_json(
        self,
        *,
        limit: int | None = None,
        cursor: str | None = None,
        state_filter: str | None = None,
    ) -> bytes:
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
            items = self._items
            if state_filter:
                items = [sb for sb in items if sb.state_label == state_filter]
            start = 0
            if cursor:
                try:
                    start = max(0, int(cursor))
                except ValueError:
                    start = 0
            next_cursor: str | None = None
            if limit is not None and limit > 0:
                end = start + limit
                page = items[start:end]
                if end < len(items):
                    next_cursor = str(end)
            else:
                page = items[start:]
            items_joined = ",".join(sb.json_frag for sb in page)
            summary_json = json.dumps(summary, separators=(",", ":"))
            cursor_part = (
                f',"next_cursor":{json.dumps(next_cursor)}'
                if next_cursor is not None
                else ""
            )
            payload = (
                f'{{"sandboxes":[{items_joined}],'
                f'"summary":{summary_json}{cursor_part}}}'
            )
            return payload.encode("utf-8")

    def render_sandbox_detail_json(self, id_str: str) -> tuple[int, bytes]:
        if _parse_job_id(id_str) is None:
            return (
                400,
                _error_json(
                    "invalid_job_id",
                    "invalid job_id: expected `job-` and 16 characters",
                ),
            )
        with self._lock:
            self.advance()
            idx = self._index_by_id.get(id_str.strip())
            if idx is None:
                return 404, _error_json("not_found", f"sandbox {id_str} not found")
            return 200, _json_bytes(self._items[idx].to_detail_dict())

    def render_workers_json(self) -> bytes:
        with self._lock:
            self.advance()
            active_total = self._state_counts["placed"] + self._state_counts["running"]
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
                w["active_jobs"] = assigned
                used_cpu = min(int(w["cpu_millis_total"]), assigned * 250)
                used_mem = min(int(w["memory_mib_total"]), assigned * 128)
                w["cpu_millis_available"] = max(0, int(w["cpu_millis_total"]) - used_cpu)
                w["memory_mib_available"] = max(0, int(w["memory_mib_total"]) - used_mem)
                workers_out.append(w)

            return _json_bytes(
                {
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

                def build_tier(
                    tier_name: str, max_jobs: int, max_rate: int, max_mem: int
                ) -> dict[str, object]:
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

            return 200, _json_bytes({"quotas": quotas_list})
