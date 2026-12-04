"""Workload definitions over the thin `ports.Adapter` interface.

Each workload exposes stateful per-client classes with `.step(recorder, ...)`
(and `.final_read` / `.drain` where applicable) so an external open-loop driver
can schedule operations at its own arrival rate without any step waiting on
another client. `run_workload_threaded` runs all clients locally.
"""

from __future__ import annotations

from dataclasses import dataclass
import math
import os
import random
import secrets
import struct
import threading
import time
from typing import Any, Callable, Mapping, TypeVar

from .history import OUTCOME_AMBIGUOUS, OUTCOME_OK, OUTCOME_REJECTED
from .ports import (
    Adapter,
    Ambiguous,
    CAP_COUNTER,
    CAP_DICT,
    CAP_DICT_CAS,
    CAP_FUTURE,
    CAP_LOCK,
    CAP_QUEUE,
    CAP_RING,
    CounterAdapter,
    CounterPort,
    DictPort,
    FutureAdapter,
    FutureControlPort,
    LockAdapter,
    LockPort,
    QueuePort,
    Rejected,
    RingAdapter,
    RingLagged,
    RingPort,
    VersionedDictPort,
)

T = TypeVar("T")

WORKLOAD_DICT_RW = "dict_rw"
WORKLOAD_DICT_HOT = "dict_hot"
WORKLOAD_QUEUE_MPMC = "queue_mpmc"
WORKLOAD_QUEUE_REVISIONS = "queue_revisions"
WORKLOAD_COUNTER_CONTEND = "counter_contend"
WORKLOAD_LOCK_FENCING = "lock_fencing"
WORKLOAD_RING_FANOUT = "ring_fanout"
WORKLOAD_FUTURE_WAKEUP = "future_wakeup"

ALL_WORKLOADS: tuple[str, ...] = (
    WORKLOAD_DICT_RW,
    WORKLOAD_DICT_HOT,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_QUEUE_REVISIONS,
    WORKLOAD_COUNTER_CONTEND,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_RING_FANOUT,
    WORKLOAD_FUTURE_WAKEUP,
)
COMPARABLE_WORKLOADS: tuple[str, ...] = (
    WORKLOAD_DICT_RW,
    WORKLOAD_DICT_HOT,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_QUEUE_REVISIONS,
)
WORKLOAD_CAPABILITIES: dict[str, frozenset[str]] = {
    WORKLOAD_DICT_RW: frozenset({CAP_DICT}),
    WORKLOAD_DICT_HOT: frozenset({CAP_DICT}),
    WORKLOAD_QUEUE_MPMC: frozenset({CAP_QUEUE}),
    WORKLOAD_QUEUE_REVISIONS: frozenset({CAP_QUEUE}),
    WORKLOAD_COUNTER_CONTEND: frozenset({CAP_COUNTER}),
    WORKLOAD_LOCK_FENCING: frozenset({CAP_LOCK, CAP_DICT_CAS}),
    WORKLOAD_RING_FANOUT: frozenset({CAP_RING}),
    WORKLOAD_FUTURE_WAKEUP: frozenset({CAP_FUTURE}),
}


class WorkloadIncomplete(TimeoutError):
    """A drain or final read gave up, so the history is not checkable for lost writes."""


_DRAIN_STALE = "stale"
_RING_REPLAYS_PER_DRAIN = 3


@dataclass(frozen=True)
class WorkloadConfig:
    """Configuration shared across workload clients."""

    name_prefix: str = "wl"
    num_clients: int = 2
    ops_per_client: int | None = 50
    duration_s: float | None = None
    post_mark_duration_s: float | None = None
    payload_bytes: int = 64
    seed: int = 1
    keys_per_client: int = 4
    hot_keys: int = 1
    write_ratio: float = 0.5
    queue_batch_size: int = 1
    queue_get_timeout_s: float = 0.05
    queue_visibility_timeout_s: float = 0.0
    revision_switch_fraction: float = 0.5
    drain_idle_rounds: int = 3
    drain_timeout_s: float = 20.0
    drain_cap_s: float = 1800.0
    counter_delta: int = 1
    lock_ttl_s: float = 0.2
    lock_acquire_timeout_s: float = 1.5
    stall_prob: float = 0.35
    stall_multiplier: float = 1.6
    ring_read_batch: int = 16
    ring_read_timeout_s: float = 0.0
    ring_cursor_mode: str = "client"  # "client" | "server" | "both"
    retry_backoff_s: float = 0.02
    max_retry_backoff_s: float = 0.1
    final_read_timeout_s: float = 30.0
    waiter_counts: tuple[int, ...] = (1,)
    future_wait_timeout_s: float = 5.0
    future_clock_domain: str | None = None


# ---------------------------------------------------------------------------
# Payload Encoding Helpers (pure `bytes`, runtime-agnostic)
# ---------------------------------------------------------------------------


def encode_versioned_value(version: int, payload_bytes: int) -> bytes:
    head = struct.pack("<Q", int(version))
    pad = max(0, int(payload_bytes) - 8)
    return head + (b"d" * pad) if pad else head


def decode_versioned_value(raw: bytes) -> int:
    if len(raw) < 8:
        raise ValueError(f"versioned value too short: {len(raw)} bytes")
    return int(struct.unpack_from("<Q", raw, 0)[0])


def encode_item_payload(item_id: str, payload_bytes: int) -> bytes:
    id_bytes = item_id.encode("utf-8")
    if len(id_bytes) > 65535:
        raise ValueError("item_id exceeds 65535 UTF-8 bytes")
    head = struct.pack("<H", len(id_bytes)) + id_bytes
    pad = max(0, int(payload_bytes) - len(head))
    return head + (b"p" * pad) if pad else head


def decode_item_payload(raw: bytes) -> str:
    if len(raw) < 2:
        raise ValueError(f"item payload too short: {len(raw)} bytes")
    length = int(struct.unpack_from("<H", raw, 0)[0])
    if len(raw) < 2 + length:
        raise ValueError(f"truncated item payload: expected {2 + length}, got {len(raw)}")
    return raw[2 : 2 + length].decode("utf-8")


def encode_fenced_value(token: int, payload_bytes: int) -> bytes:
    head = struct.pack("<Q", int(token))
    pad = max(0, int(payload_bytes) - len(head))
    return head + (b"f" * pad) if pad else head


def decode_fenced_token(raw: bytes) -> int:
    if len(raw) < 8:
        raise ValueError(f"fenced register value too short: {len(raw)} bytes")
    return int(struct.unpack_from("<Q", raw, 0)[0])


def _decode_ambig_items(items: list[bytes] | None) -> list[str] | None:
    if items is None:
        return None
    out: list[str] = []
    for raw in items:
        try:
            out.append(decode_item_payload(raw))
        except ValueError:
            out.append(raw.hex())
    return out


# ---------------------------------------------------------------------------
# Crash-safe recording and loop helpers
# ---------------------------------------------------------------------------


def _recorded_op(
    recorder: Any,
    workload: str,
    client: str,
    op: str,
    key: str | None,
    start_value: Any,
    fn: Callable[[], T],
    *,
    intended_ns: int | None = None,
    start_meta: Mapping[str, Any] | None = None,
    end_key: Callable[[T], str | None] | None = None,
    end_value: Callable[[T], Any] | None = None,
    ambig_meta: Callable[[Ambiguous], dict[str, Any]] | None = None,
) -> tuple[str, T | None]:
    """Write flushed start record, invoke `fn`, then write flushed end record."""
    seq = recorder.start_op(
        workload=workload, client=client, op=op, key=key, value=start_value,
        start_ns=time.monotonic_ns(), intended_ns=intended_ns, meta=start_meta,
    )
    outcome = OUTCOME_OK
    result: T | None = None
    emeta: dict[str, Any] | None = None
    try:
        result = fn()
    except Rejected as exc:
        outcome, emeta = OUTCOME_REJECTED, {"error": str(exc)}
    except Ambiguous as exc:
        outcome = OUTCOME_AMBIGUOUS
        emeta = ambig_meta(exc) if ambig_meta is not None else {"error": str(exc)}
    t1 = time.monotonic_ns()
    end_kw: dict[str, Any] = {}
    if outcome == OUTCOME_OK:
        if end_key is not None:
            end_kw["key"] = end_key(result)  # type: ignore[arg-type]
        if end_value is not None:
            end_kw["value"] = end_value(result)  # type: ignore[arg-type]
    recorder.end_op(
        workload=workload, client=client, seq=seq, outcome=outcome, end_ns=t1, meta=emeta, **end_kw
    )
    return outcome, result


def _mark_seen_at(recorder: Any) -> float | None:
    mark_fn = getattr(recorder, "mark_seen_at", None)
    return mark_fn() if callable(mark_fn) else None


def _effective_deadline(
    started_at: float, config: WorkloadConfig, recorder: Any
) -> float | None:
    cap = (
        started_at + max(0.001, float(config.duration_s))
        if config.duration_s is not None
        else started_at + 120.0
    )
    if config.post_mark_duration_s is not None:
        marked_at = _mark_seen_at(recorder)
        if marked_at is not None:
            return min(cap, marked_at + max(0.001, float(config.post_mark_duration_s)))
    return cap


def _backoff_sleep(backoff: float, config: WorkloadConfig, deadline: float | None) -> float:
    sleep_s = backoff if deadline is None else min(backoff, max(0.0, deadline - time.monotonic()))
    if sleep_s > 0.0:
        time.sleep(sleep_s)
    return min(config.max_retry_backoff_s, max(config.retry_backoff_s, backoff * 1.5))


class _AmbiguousClaimState:
    """Shared tracker for ambiguous queue claims so drain waits past visibility timeout."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._last_claim_s: float | None = None

    @property
    def seen(self) -> bool:
        with self._lock:
            return self._last_claim_s is not None

    def record(self, now: float | None = None) -> None:
        t = time.monotonic() if now is None else float(now)
        with self._lock:
            if self._last_claim_s is None or t > self._last_claim_s:
                self._last_claim_s = t

    def min_drain_until(self, visibility_timeout_s: float) -> float | None:
        if visibility_timeout_s <= 0.0:
            return None
        with self._lock:
            if self._last_claim_s is None:
                return None
            return self._last_claim_s + visibility_timeout_s + 0.5


def _queue_visibility_timeout_s(queue: QueuePort, config: WorkloadConfig) -> float:
    port_val = getattr(queue, "visibility_timeout_s", None)
    if port_val is not None:
        return max(0.0, float(port_val))
    return max(0.0, float(config.queue_visibility_timeout_s))


def _drain_until_idle(
    step_fn: Callable[[], tuple[str, int]],
    config: WorkloadConfig,
    label: str,
    *,
    idle_sleep_s: float = 0.0,
    min_wait_until_fn: Callable[[], float | None] | None = None,
    max_extension_s: float = 0.0,
) -> None:
    """Step until `drain_idle_rounds` empty steps in a row.

    `step_fn` returns `(OUTCOME_OK, n)` for `n` new items; any other outcome, `_DRAIN_STALE`
    for a step that was neither empty nor new included, is retried after a backoff. Only new
    items are progress. Gives up after `drain_timeout_s` without progress (plus at most
    `max_extension_s` and a margin while `min_wait_until_fn` asks to wait), and after
    `drain_cap_s` in any case.
    """
    cap = time.monotonic() + config.drain_cap_s
    stalled_at = time.monotonic() + config.drain_timeout_s
    idle = 0
    backoff = config.retry_backoff_s
    while True:
        min_until = min_wait_until_fn() if min_wait_until_fn is not None else None
        deadline = stalled_at
        if min_until is not None:
            margin = max(5.0, config.drain_timeout_s * 0.5)
            deadline = max(deadline, min(min_until, stalled_at + max_extension_s) + margin)
        now = time.monotonic()
        if idle >= config.drain_idle_rounds and (min_until is None or now >= min_until):
            return
        if now >= deadline:
            raise WorkloadIncomplete(
                f"{label} drain made no progress for {config.drain_timeout_s}s"
            )
        if now >= cap:
            raise WorkloadIncomplete(f"{label} drain still running after {config.drain_cap_s}s")
        outcome, count = step_fn()
        if outcome == OUTCOME_OK:
            backoff = config.retry_backoff_s
            if count == 0:
                if min_until is not None and time.monotonic() < min_until:
                    idle = 0
                else:
                    idle += 1
                if idle_sleep_s > 0.0:
                    time.sleep(idle_sleep_s)
            else:
                idle = 0
                stalled_at = time.monotonic() + config.drain_timeout_s
        else:
            idle = 0
            backoff = _backoff_sleep(backoff, config, deadline)


def _run_step_loop(
    client: Any, recorder: Any, config: WorkloadConfig, stop_event: threading.Event | None = None
) -> None:
    started_at = time.monotonic()
    completed = 0
    backoff = config.retry_backoff_s
    while True:
        if stop_event is not None and stop_event.is_set():
            break
        if config.ops_per_client is not None and completed >= config.ops_per_client:
            break
        deadline = _effective_deadline(started_at, config, recorder)
        if deadline is not None and time.monotonic() >= deadline:
            break
        if client.step(recorder) == OUTCOME_REJECTED:
            backoff = _backoff_sleep(backoff, config, deadline)
        else:
            completed += 1
            backoff = config.retry_backoff_s


def _run_drain_loop(
    client: Any,
    recorder: Any,
    config: WorkloadConfig,
    done_event: threading.Event,
    stop_event: threading.Event | None = None,
    *,
    idle_sleep_s: float = 0.0,
) -> None:
    started_at = time.monotonic()
    backoff = config.retry_backoff_s
    while not done_event.is_set() and (stop_event is None or not stop_event.is_set()):
        deadline = _effective_deadline(started_at, config, recorder)
        outcome, count = client.step(recorder)
        if outcome == OUTCOME_REJECTED:
            backoff = _backoff_sleep(backoff, config, deadline)
        else:
            backoff = config.retry_backoff_s
            if count == 0 and idle_sleep_s > 0.0:
                time.sleep(idle_sleep_s)
    client.drain(recorder)


# ---------------------------------------------------------------------------
# 1. dict_rw (comparable)
# ---------------------------------------------------------------------------


class DictRwClient:
    """Per-operation client for `dict_rw`."""

    def __init__(self, adapter: Adapter, config: WorkloadConfig, client_id: str, client_index: int) -> None:
        self._config = config
        self._client_id = client_id
        self._dict: DictPort = adapter.open_dict(f"{config.name_prefix}:dict_rw")
        self._rng = random.Random((config.seed * 10007) ^ (client_index + 17))
        kpc = max(1, int(config.keys_per_client))
        self._owned_keys = [f"k:{int(client_index)}:{slot}" for slot in range(kpc)]
        self._next_version: dict[str, int] = {k: 1 for k in self._owned_keys}
        self._read_keys = (
            [
                f"k:{other}:{slot}"
                for other in range(config.num_clients)
                if other != int(client_index)
                for slot in range(kpc)
            ]
            if config.num_clients > 1
            else list(self._owned_keys)
        )

    def step(self, recorder: Any, *, intended_ns: int | None = None) -> str:
        """Execute one `put` or `get` and return its recorded outcome."""
        if self._rng.random() < self._config.write_ratio:
            key = self._rng.choice(self._owned_keys)
            ver = self._next_version[key]
            self._next_version[key] = ver + 1
            payload = encode_versioned_value(ver, self._config.payload_bytes)
            outcome, _ = _recorded_op(
                recorder, WORKLOAD_DICT_RW, self._client_id, "put", key, ver,
                lambda: self._dict.put(key, payload), intended_ns=intended_ns,
            )
            return outcome

        key = self._rng.choice(self._read_keys)
        outcome, _ = _recorded_op(
            recorder, WORKLOAD_DICT_RW, self._client_id, "get", key, None,
            lambda: None if (raw := self._dict.get(key)) is None else decode_versioned_value(raw),
            intended_ns=intended_ns, end_value=lambda v: v,
        )
        return outcome

    def final_read(self, recorder: Any) -> None:
        """Read every owned key until acknowledged (called after all writers finish)."""
        deadline = time.monotonic() + self._config.final_read_timeout_s
        for key in self._owned_keys:
            backoff = self._config.retry_backoff_s
            while True:
                outcome, _ = _recorded_op(
                    recorder, WORKLOAD_DICT_RW, self._client_id, "final_get", key, None,
                    lambda k=key: None if (raw := self._dict.get(k)) is None else decode_versioned_value(raw),
                    end_value=lambda v: v,
                )
                if outcome == OUTCOME_OK:
                    break
                if time.monotonic() >= deadline:
                    raise WorkloadIncomplete(f"dict_rw final_read timed out for key {key!r}")
                backoff = _backoff_sleep(backoff, self._config, deadline)


# ---------------------------------------------------------------------------
# 1b. dict_hot (comparable, contending writers on shared hot keys)
# ---------------------------------------------------------------------------


class DictHotClient:
    """Per-operation client for `dict_hot`: every client puts and gets the same hot keys."""

    def __init__(self, adapter: Adapter, config: WorkloadConfig, client_id: str, client_index: int) -> None:
        self._config = config
        self._client_id = client_id
        self._dict: DictPort = adapter.open_dict(f"{config.name_prefix}:dict_hot")
        self._rng = random.Random((config.seed * 10007) ^ (client_index + 31))
        n_keys = max(1, int(config.hot_keys))
        self._keys = [f"hk:{slot}" for slot in range(n_keys)]
        self._next_seq: dict[str, int] = {k: 1 for k in self._keys}

    def step(self, recorder: Any, *, intended_ns: int | None = None) -> str:
        """Execute one `put` or `get` on a hot key and return its recorded outcome."""
        key = self._rng.choice(self._keys)
        if self._rng.random() < self._config.write_ratio:
            kseq = self._next_seq[key]
            self._next_seq[key] = kseq + 1
            val_id = f"{self._client_id}:{key}:{kseq}"
            payload = encode_item_payload(val_id, self._config.payload_bytes)
            outcome, _ = _recorded_op(
                recorder, WORKLOAD_DICT_HOT, self._client_id, "put", key, val_id,
                lambda: self._dict.put(key, payload), intended_ns=intended_ns,
            )
            return outcome

        outcome, _ = _recorded_op(
            recorder, WORKLOAD_DICT_HOT, self._client_id, "get", key, None,
            lambda: None if (raw := self._dict.get(key)) is None else decode_item_payload(raw),
            intended_ns=intended_ns, end_value=lambda v: v,
        )
        return outcome

    def final_read(self, recorder: Any) -> None:
        """Read every hot key until acknowledged (called after all writers finish)."""
        deadline = time.monotonic() + self._config.final_read_timeout_s
        for key in self._keys:
            backoff = self._config.retry_backoff_s
            while True:
                outcome, _ = _recorded_op(
                    recorder, WORKLOAD_DICT_HOT, self._client_id, "final_get", key, None,
                    lambda k=key: None if (raw := self._dict.get(k)) is None else decode_item_payload(raw),
                    end_value=lambda v: v,
                )
                if outcome == OUTCOME_OK:
                    break
                if time.monotonic() >= deadline:
                    raise WorkloadIncomplete(f"dict_hot final_read timed out for key {key!r}")
                backoff = _backoff_sleep(backoff, self._config, deadline)


# ---------------------------------------------------------------------------
# 2. queue_mpmc & 3. queue_revisions (comparable)
# ---------------------------------------------------------------------------


def _batch_size(config: WorkloadConfig, step_num: int) -> int:
    n = max(1, int(config.queue_batch_size))
    return 2 if (n == 1 and step_num % 4 == 0) else n


def _queue_put_step(
    recorder: Any,
    workload: str,
    client_id: str,
    queue: QueuePort,
    config: WorkloadConfig,
    batch_n: int,
    next_seq: int,
    intended_ns: int | None,
    start_meta: dict[str, Any] | None = None,
) -> tuple[str, int]:
    if batch_n == 1:
        item_id = f"{client_id}:{next_seq}"
        payload = encode_item_payload(item_id, config.payload_bytes)
        outcome, _ = _recorded_op(
            recorder, workload, client_id, "put", item_id, item_id,
            lambda: queue.put(payload), intended_ns=intended_ns, start_meta=start_meta,
        )
        return outcome, next_seq + 1
    item_ids = [f"{client_id}:{next_seq + i}" for i in range(batch_n)]
    payloads = [encode_item_payload(iid, config.payload_bytes) for iid in item_ids]
    outcome, _ = _recorded_op(
        recorder, workload, client_id, "put_many", item_ids[0], item_ids,
        lambda: queue.put_many(payloads), intended_ns=intended_ns, start_meta=start_meta,
    )
    return outcome, next_seq + batch_n


def _queue_get_step(
    recorder: Any,
    workload: str,
    client_id: str,
    queue: QueuePort,
    batch_n: int,
    timeout: float,
    intended_ns: int | None,
    extra_meta: dict[str, Any] | None = None,
    ambig_claim_state: _AmbiguousClaimState | None = None,
    seen: set[str] | None = None,
) -> tuple[str, int]:
    """With `seen` (a drain), a delivery of only already-seen items is `_DRAIN_STALE`."""
    start_meta: dict[str, Any] = {"max_items": batch_n, **(extra_meta or {})}

    def _result(outcome: str, ids: list[str]) -> tuple[str, int]:
        if outcome != OUTCOME_OK or not ids:
            return outcome, 0
        if seen is not None:
            fresh = [i for i in ids if i not in seen]
            seen.update(fresh)
            if not fresh:
                return _DRAIN_STALE, 0
        return outcome, len(ids)

    def _ambig(exc: Ambiguous) -> dict[str, Any]:
        decoded = _decode_ambig_items(exc.items)
        if decoded == [] and ambig_claim_state is not None:
            ambig_claim_state.record()
        return {"error": str(exc), "claimed_items": decoded}

    if batch_n == 1:
        outcome, item_id = _recorded_op(
            recorder, workload, client_id, "get", None, None,
            lambda: None if (raw := queue.get(timeout=timeout)) is None else decode_item_payload(raw),
            intended_ns=intended_ns, start_meta=start_meta,
            end_key=lambda iid: iid, end_value=lambda iid: iid, ambig_meta=_ambig,
        )
        return _result(outcome, [] if item_id is None else [item_id])
    outcome, item_ids = _recorded_op(
        recorder, workload, client_id, "get_many", None, None,
        lambda: [decode_item_payload(r) for r in queue.get_many(batch_n, timeout=timeout)],
        intended_ns=intended_ns, start_meta=start_meta,
        end_key=lambda iids: iids[0] if iids else None, end_value=lambda iids: iids, ambig_meta=_ambig,
    )
    return _result(outcome, item_ids or [])


class QueueProducerClient:
    """Per-operation producer client for `queue_mpmc`."""

    def __init__(self, adapter: Adapter, config: WorkloadConfig, client_id: str, client_index: int) -> None:
        self._config = config
        self._client_id = client_id
        self._queue: QueuePort = adapter.open_queue(f"{config.name_prefix}:queue_mpmc")
        self._seq = 0
        self._steps = 0

    def step(self, recorder: Any, *, intended_ns: int | None = None) -> str:
        self._steps += 1
        outcome, self._seq = _queue_put_step(
            recorder, WORKLOAD_QUEUE_MPMC, self._client_id, self._queue, self._config,
            _batch_size(self._config, self._steps), self._seq, intended_ns,
        )
        return outcome


class QueueConsumerClient:
    """Per-operation consumer client for `queue_mpmc`."""

    def __init__(
        self,
        adapter: Adapter,
        config: WorkloadConfig,
        client_id: str,
        client_index: int,
        *,
        ambig_claim_state: _AmbiguousClaimState | None = None,
    ) -> None:
        self._config = config
        self._client_id = client_id
        self._queue: QueuePort = adapter.open_queue(f"{config.name_prefix}:queue_mpmc")
        self._ambig_claim_state = ambig_claim_state if ambig_claim_state is not None else _AmbiguousClaimState()
        self._steps = 0

    @property
    def saw_ambiguous_claim(self) -> bool:
        return self._ambig_claim_state.seen

    def _step(
        self, recorder: Any, timeout: float, intended_ns: int | None, seen: set[str] | None = None
    ) -> tuple[str, int]:
        self._steps += 1
        return _queue_get_step(
            recorder, WORKLOAD_QUEUE_MPMC, self._client_id, self._queue,
            _batch_size(self._config, self._steps), timeout, intended_ns,
            ambig_claim_state=self._ambig_claim_state, seen=seen,
        )

    def step(
        self, recorder: Any, *, timeout: float | None = None, intended_ns: int | None = None
    ) -> tuple[str, int]:
        eff_t = self._config.queue_get_timeout_s if timeout is None else float(timeout)
        return self._step(recorder, eff_t, intended_ns)

    def drain(self, recorder: Any) -> None:
        drain_t = max(0.05, min(0.25, self._config.queue_get_timeout_s * 2.0))
        vis_s = _queue_visibility_timeout_s(self._queue, self._config)
        seen: set[str] = set()
        _drain_until_idle(
            lambda: self._step(recorder, drain_t, None, seen),
            self._config,
            "queue_mpmc",
            min_wait_until_fn=lambda: self._ambig_claim_state.min_drain_until(vis_s),
            max_extension_s=vis_s + 0.5,
        )


class QueueRevisionsProducerClient:
    """Per-operation producer for `queue_revisions` (`fnq:<name>@1` -> `fnq:<name>@2`)."""

    def __init__(
        self,
        adapter: Adapter,
        config: WorkloadConfig,
        client_id: str,
        client_index: int,
        *,
        switch_event: threading.Event | None = None,
        switch_after_steps: int | None = None,
        switch_after_mark_s: float | None = None,
    ) -> None:
        self._config = config
        self._client_id = client_id
        self._q1 = (f"fnq:{config.name_prefix}@1", adapter.open_queue(f"fnq:{config.name_prefix}@1"))
        self._q2 = (f"fnq:{config.name_prefix}@2", adapter.open_queue(f"fnq:{config.name_prefix}@2"))
        self._switch_event = switch_event
        self._switch_after_steps = switch_after_steps
        self._switch_after_mark_s = switch_after_mark_s
        self._revision = 1
        self._seq = 0
        self._steps = 0

    def select_revision(self, revision: int) -> None:
        if revision not in (1, 2):
            raise ValueError(f"revision must be 1 or 2, got {revision!r}")
        self._revision = revision

    def _active_queue(self, recorder: Any = None) -> tuple[str, QueuePort]:
        if self._revision == 1:
            if self._switch_event is not None and self._switch_event.is_set():
                self._revision = 2
            elif self._switch_after_steps is not None and self._steps >= self._switch_after_steps:
                self._revision = 2
                if self._switch_event is not None:
                    self._switch_event.set()
            elif self._switch_after_mark_s is not None and recorder is not None:
                marked_at = _mark_seen_at(recorder)
                if marked_at is not None and time.monotonic() >= marked_at + self._switch_after_mark_s:
                    self._revision = 2
                    if self._switch_event is not None:
                        self._switch_event.set()
        return self._q1 if self._revision == 1 else self._q2

    def step(self, recorder: Any, *, intended_ns: int | None = None) -> str:
        qname, queue = self._active_queue(recorder)
        self._steps += 1
        outcome, self._seq = _queue_put_step(
            recorder, WORKLOAD_QUEUE_REVISIONS, self._client_id, queue, self._config,
            _batch_size(self._config, self._steps), self._seq, intended_ns,
            start_meta={"queue": qname},
        )
        return outcome


class QueueRevisionsConsumerClient:
    """Per-operation consumer for `queue_revisions`, draining both `@1` and `@2`."""

    def __init__(
        self,
        adapter: Adapter,
        config: WorkloadConfig,
        client_id: str,
        client_index: int,
        *,
        ambig_claim_state: _AmbiguousClaimState | None = None,
    ) -> None:
        self._config = config
        self._client_id = client_id
        self._queues = [
            (f"fnq:{config.name_prefix}@1", adapter.open_queue(f"fnq:{config.name_prefix}@1")),
            (f"fnq:{config.name_prefix}@2", adapter.open_queue(f"fnq:{config.name_prefix}@2")),
        ]
        self._ambig_claim_state = ambig_claim_state if ambig_claim_state is not None else _AmbiguousClaimState()
        self._steps = 0
        self._q_idx = 0

    def _step_q(
        self,
        recorder: Any,
        q_idx: int,
        timeout: float,
        intended_ns: int | None,
        seen: set[str] | None = None,
    ) -> tuple[str, int]:
        self._steps += 1
        qname, queue = self._queues[q_idx]
        return _queue_get_step(
            recorder, WORKLOAD_QUEUE_REVISIONS, self._client_id, queue,
            _batch_size(self._config, self._steps), timeout, intended_ns,
            extra_meta={"queue": qname}, ambig_claim_state=self._ambig_claim_state, seen=seen,
        )

    def step(
        self, recorder: Any, *, timeout: float | None = None, intended_ns: int | None = None
    ) -> tuple[str, int]:
        eff_t = self._config.queue_get_timeout_s if timeout is None else float(timeout)
        outcome, count = self._step_q(recorder, self._q_idx, eff_t, intended_ns)
        if outcome == OUTCOME_OK and count == 0:
            self._q_idx ^= 1
        return outcome, count

    def drain(self, recorder: Any) -> None:
        drain_t = max(0.05, min(0.25, self._config.queue_get_timeout_s * 2.0))
        seen: set[str] = set()
        for q_idx in (0, 1):
            vis_s = _queue_visibility_timeout_s(self._queues[q_idx][1], self._config)
            _drain_until_idle(
                lambda i=q_idx: self._step_q(recorder, i, drain_t, None, seen),
                self._config,
                "queue_revisions",
                min_wait_until_fn=lambda v=vis_s: self._ambig_claim_state.min_drain_until(v),
                max_extension_s=vis_s + 0.5,
            )


# ---------------------------------------------------------------------------
# 4. counter_contend (rvisor-only)
# ---------------------------------------------------------------------------


class CounterClient:
    """Per-operation client for `counter_contend`."""

    def __init__(self, adapter: CounterAdapter, config: WorkloadConfig, client_id: str, client_index: int) -> None:
        self._config = config
        self._client_id = client_id
        self._counter_name = f"{config.name_prefix}:counter_contend"
        self._counter: CounterPort = adapter.open_counter(self._counter_name)

    def step(self, recorder: Any, *, intended_ns: int | None = None) -> str:
        delta = int(self._config.counter_delta)
        outcome, _ = _recorded_op(
            recorder, WORKLOAD_COUNTER_CONTEND, self._client_id, "add", self._counter_name, delta,
            lambda: int(self._counter.add(delta)),
            intended_ns=intended_ns, start_meta={"delta": delta}, end_value=lambda v: v,
        )
        return outcome

    def final_read(self, recorder: Any) -> int:
        deadline = time.monotonic() + self._config.final_read_timeout_s
        backoff = self._config.retry_backoff_s
        while True:
            outcome, val = _recorded_op(
                recorder, WORKLOAD_COUNTER_CONTEND, self._client_id, "final_get",
                self._counter_name, None, lambda: int(self._counter.get()), end_value=lambda v: v,
            )
            if outcome == OUTCOME_OK and val is not None:
                return val
            if time.monotonic() >= deadline:
                raise WorkloadIncomplete("counter_contend final_read timed out")
            backoff = _backoff_sleep(backoff, self._config, deadline)


# ---------------------------------------------------------------------------
# 5. lock_fencing (rvisor-only)
# ---------------------------------------------------------------------------


class LockFencingClient:
    """Per-operation client for `lock_fencing`."""

    def __init__(self, adapter: LockAdapter, config: WorkloadConfig, client_id: str, client_index: int) -> None:
        self._config = config
        self._client_id = client_id
        self._lock_name = f"{config.name_prefix}:lock_fencing"
        self._reg_key = "register"
        self._lock_port: LockPort = adapter.open_lock(self._lock_name)
        dict_port = adapter.open_dict(f"{config.name_prefix}:lock_fencing_reg")
        if not isinstance(dict_port, VersionedDictPort):
            raise TypeError(f"adapter {adapter.name!r} Dict does not implement VersionedDictPort")
        self._reg: VersionedDictPort = dict_port
        self._rng = random.Random((config.seed * 31337) ^ (client_index + 97))

    def _read_register(self, recorder: Any) -> tuple[str, int, int]:
        def _do() -> dict[str, int] | None:
            entry = self._reg.get_versioned(self._reg_key)
            return None if entry is None else {"token": decode_fenced_token(entry[0]), "version": int(entry[1])}

        outcome, val = _recorded_op(
            recorder, WORKLOAD_LOCK_FENCING, self._client_id, "reg_read", self._reg_key, None,
            _do, end_value=lambda v: v,
        )
        if outcome == OUTCOME_OK and val is not None:
            return outcome, val["token"], val["version"]
        return outcome, 0, 0

    def step(
        self, recorder: Any, *, timeout: float | None = None, intended_ns: int | None = None
    ) -> str:
        eff_t = self._config.lock_acquire_timeout_s if timeout is None else float(timeout)
        acq_outcome, token = _recorded_op(
            recorder, WORKLOAD_LOCK_FENCING, self._client_id, "acquire", self._lock_name, None,
            lambda: self._lock_port.acquire(self._config.lock_ttl_s, eff_t),
            intended_ns=intended_ns, end_value=lambda v: v,
        )
        if acq_outcome != OUTCOME_OK or token is None:
            return acq_outcome

        read_outcome, cur_tok, cur_ver = OUTCOME_REJECTED, 0, 0
        for _ in range(4):
            read_outcome, cur_tok, cur_ver = self._read_register(recorder)
            if read_outcome == OUTCOME_OK:
                break
            time.sleep(self._config.retry_backoff_s)

        if self._rng.random() < self._config.stall_prob:
            time.sleep(self._config.lock_ttl_s * self._config.stall_multiplier)

        if read_outcome == OUTCOME_OK:
            payload = encode_fenced_value(token, self._config.payload_bytes)
            for _ in range(6):
                if cur_tok >= token:
                    _recorded_op(
                        recorder, WORKLOAD_LOCK_FENCING, self._client_id, "reg_refused",
                        self._reg_key,
                        {"token": token, "register_token": cur_tok, "register_version": cur_ver},
                        lambda: None,
                    )
                    break
                cas_outcome, cas_res = _recorded_op(
                    recorder, WORKLOAD_LOCK_FENCING, self._client_id, "reg_cas", self._reg_key,
                    {"token": token, "expected_version": cur_ver},
                    lambda v=cur_ver: self._reg.cas(self._reg_key, v, payload),
                    end_value=lambda r, v=cur_ver: {
                        "token": token, "expected_version": v,
                        "swapped": bool(r[0]), "new_version": int(r[1]),
                    },
                )
                if (cas_outcome == OUTCOME_OK and cas_res and cas_res[0]) or cas_outcome == OUTCOME_AMBIGUOUS:
                    break
                if cas_outcome == OUTCOME_REJECTED:
                    time.sleep(self._config.retry_backoff_s)
                read_outcome, cur_tok, cur_ver = self._read_register(recorder)
                if read_outcome != OUTCOME_OK:
                    break

        _recorded_op(
            recorder, WORKLOAD_LOCK_FENCING, self._client_id, "check", self._lock_name,
            {"token": token}, lambda: bool(self._lock_port.check()),
            end_value=lambda valid: {"token": token, "valid": valid},
        )
        _recorded_op(
            recorder, WORKLOAD_LOCK_FENCING, self._client_id, "release", self._lock_name,
            {"token": token}, lambda: self._lock_port.release(),
        )
        return OUTCOME_OK

    def final_read(self, recorder: Any) -> None:
        """Read the register until acknowledged (called after all writers finish)."""
        deadline = time.monotonic() + self._config.final_read_timeout_s
        backoff = self._config.retry_backoff_s
        while True:
            outcome, _, _ = self._read_register(recorder)
            if outcome == OUTCOME_OK:
                break
            if time.monotonic() >= deadline:
                raise WorkloadIncomplete("lock_fencing final_read timed out")
            backoff = _backoff_sleep(backoff, self._config, deadline)


# ---------------------------------------------------------------------------
# 6. ring_fanout (rvisor-only)
# ---------------------------------------------------------------------------


class RingAppenderClient:
    """Per-operation appender client for `ring_fanout`."""

    def __init__(self, adapter: RingAdapter, config: WorkloadConfig, client_id: str, client_index: int) -> None:
        self._config = config
        self._client_id = client_id
        self._ring: RingPort = adapter.open_ring(f"{config.name_prefix}:ring_fanout")
        self._seq = 0

    def step(self, recorder: Any, *, intended_ns: int | None = None) -> str:
        item_id = f"{self._client_id}:{self._seq}"
        self._seq += 1
        payload = encode_item_payload(item_id, self._config.payload_bytes)
        outcome, _ = _recorded_op(
            recorder, WORKLOAD_RING_FANOUT, self._client_id, "append", item_id, item_id,
            lambda: int(self._ring.append(payload)),
            intended_ns=intended_ns, end_value=lambda s: s,
        )
        return outcome


class RingReaderClient:
    """Per-operation reader client for `ring_fanout` (`cursor_mode`: 'client' or 'server')."""

    def __init__(
        self,
        adapter: RingAdapter,
        config: WorkloadConfig,
        client_id: str,
        client_index: int,
        *,
        cursor_mode: str | None = None,
    ) -> None:
        self._config = config
        self._client_id = client_id
        mode = config.ring_cursor_mode if cursor_mode is None else cursor_mode
        if mode not in ("client", "server"):
            raise ValueError(f"ring reader cursor_mode must be 'client' or 'server', got {mode!r}")
        self._cursor_mode = mode
        self._ring: RingPort = adapter.open_ring(f"{config.name_prefix}:ring_fanout")

    def _step(
        self,
        recorder: Any,
        *,
        timeout: float | None = None,
        intended_ns: int | None = None,
        drain: bool = False,
    ) -> tuple[str, int, bool, int]:
        """Returns `(outcome, entries read, sought after a lag report, highest seq read or -1)`."""
        eff_t = self._config.ring_read_timeout_s if timeout is None else float(timeout)
        use_server = self._cursor_mode == "server"

        def _do_read() -> tuple[bool, Any]:
            try:
                entries = self._ring.read(
                    self._client_id, self._config.ring_read_batch,
                    timeout=eff_t, server_cursor=use_server,
                )
                return False, [[int(seq), decode_item_payload(raw)] for seq, raw in entries]
            except RingLagged as exc:
                return True, {
                    "lagged": True,
                    "requested_seq": exc.requested_seq,
                    "earliest_seq": exc.earliest_seq,
                    "tail_seq": exc.tail_seq,
                }

        start_meta: dict[str, Any] = {
            "cursor_mode": self._cursor_mode,
            "max_items": int(self._config.ring_read_batch),
        }
        if drain:
            start_meta["drain"] = True
        outcome, res = _recorded_op(
            recorder, WORKLOAD_RING_FANOUT, self._client_id, "read", self._client_id, None,
            _do_read, intended_ns=intended_ns, start_meta=start_meta,
            end_value=lambda r: r[1],
        )
        if outcome == OUTCOME_OK and res is not None and res[0]:
            seek_outcome, _ = _recorded_op(
                recorder, WORKLOAD_RING_FANOUT, self._client_id, "seek_earliest", self._client_id,
                None, lambda: int(self._ring.seek_earliest(self._client_id)), end_value=lambda c: c,
            )
            return seek_outcome, 0, True, -1
        entries = res[1] if outcome == OUTCOME_OK and res is not None else []
        return outcome, len(entries), False, max((e[0] for e in entries), default=-1)

    def step(
        self, recorder: Any, *, timeout: float | None = None, intended_ns: int | None = None
    ) -> tuple[str, int]:
        outcome, count, _, _ = self._step(recorder, timeout=timeout, intended_ns=intended_ns)
        return outcome, count

    def drain(self, recorder: Any) -> None:
        high = prev = -1
        replays = 0

        def drain_step() -> tuple[str, int]:
            # Progress is a read past the highest sequence number this drain has seen. A leader
            # change resets a server-stored cursor to the earliest retained entry, so there a
            # read that only moves on from the previous one is progress too, for a few such
            # resets. A lag report, or anything else already seen, is not.
            nonlocal high, prev, replays
            outcome, count, sought, top = self._step(recorder, drain=True)
            if outcome != OUTCOME_OK or count == 0:
                return (_DRAIN_STALE if outcome == OUTCOME_OK and sought else outcome), 0
            went_back, prev = top <= prev, top
            replays += went_back
            replaying = self._cursor_mode == "server" and replays <= _RING_REPLAYS_PER_DRAIN
            if top > high or (replaying and not went_back):
                high = max(high, top)
                return outcome, count
            return _DRAIN_STALE, 0

        _drain_until_idle(drain_step, self._config, "ring_fanout", idle_sleep_s=0.01)


# A fork inherits the nonce but gets a different pid. Independent hosts need no shared clock.
_PROCESS_NONCE = secrets.token_hex(16)


def future_labels(adapter: Adapter) -> dict[str, str]:
    labels = adapter.labels()
    if labels.get("runtime") == "rvisor" and labels["durability"] == "memory":
        return {**labels, "durability": "durable"}
    return labels


def _future_meta(config: WorkloadConfig, waiter_count: int) -> dict[str, Any]:
    if waiter_count < 1:
        raise ValueError("waiter_count must be positive")
    return {
        "waiter_count": waiter_count,
        "clock_domain": config.future_clock_domain or f"{_PROCESS_NONCE}-{os.getpid()}",
    }


class FutureResolverClient:
    """Own the control half for one round. Only the bytes returned by create travel."""

    def __init__(self, adapter: FutureAdapter, config: WorkloadConfig, client_id: str,
                 round_index: int, waiter_count: int) -> None:
        self.key = f"{config.name_prefix}:{client_id}:{round_index}:{waiter_count}"
        self._adapter = adapter
        self._meta = _future_meta(config, waiter_count)
        self._client_id = client_id
        self._value = encode_item_payload(self.key, config.payload_bytes)
        self._control: FutureControlPort | None = None

    def create(self, recorder: Any, *, intended_ns: int | None = None) -> bytes | None:
        if self._control is not None:
            raise ValueError("this round already has a future")
        _, pair = _recorded_op(
            recorder, WORKLOAD_FUTURE_WAKEUP, self._client_id, "create", self.key, None,
            self._adapter.create_future, intended_ns=intended_ns, start_meta=self._meta,
        )
        if pair is None:
            return None
        handle, self._control = pair
        return handle

    def step(self, recorder: Any, *, intended_ns: int | None = None) -> str:
        control = self._control
        if control is None:
            raise ValueError("create a future before resolving it")
        outcome, _ = _recorded_op(
            recorder, WORKLOAD_FUTURE_WAKEUP, self._client_id, "resolve", self.key, self._value.hex(),
            lambda: control.resolve(self._value), intended_ns=intended_ns, start_meta=self._meta,
        )
        return outcome


class FutureWaiterClient:
    def __init__(self, adapter: FutureAdapter, config: WorkloadConfig, client_id: str,
                 key: str, waiter_count: int, handle: bytes) -> None:
        self._reader = adapter.open_future(handle)
        self._key = key
        self._client_id = client_id
        self.timed_out = False
        self._timeout = config.future_wait_timeout_s
        self._meta = _future_meta(config, waiter_count)

    def step(self, recorder: Any, *, timeout: float | None = None, intended_ns: int | None = None,
             started: Callable[[], None] | None = None) -> tuple[str, bytes | None]:
        seconds = self._timeout if timeout is None else timeout
        if not math.isfinite(seconds) or seconds < 0:
            raise ValueError("future wait timeout must be finite and non-negative")

        def wait() -> bytes | None:
            if started is not None:
                started()
            return self._reader.wait(seconds)

        outcome, value = _recorded_op(
            recorder, WORKLOAD_FUTURE_WAKEUP, self._client_id, "wait", self._key, None, wait,
            start_meta={**self._meta, "timeout_s": seconds}, intended_ns=intended_ns,
            end_value=lambda v: None if v is None else v.hex(),
        )
        self.timed_out = outcome == OUTCOME_OK and value is None
        return outcome, value

    def final_read(self, recorder: Any, *, intended_ns: int | None = None) -> None:
        """After the resolver and all primary waits finish, read the future once without blocking."""
        _recorded_op(
            recorder, WORKLOAD_FUTURE_WAKEUP, self._client_id, "final_read", self._key, None,
            lambda: self._reader.wait(0.0), intended_ns=intended_ns, start_meta=self._meta,
            end_value=lambda v: None if v is None else v.hex(),
        )


def run_future_wakeup(adapter: FutureAdapter, config: WorkloadConfig, recorder: Any, *,
                      stop_event: threading.Event | None = None) -> None:
    if not config.waiter_counts or min(config.waiter_counts) < 1:
        raise ValueError("supply positive waiter counts")
    started_at = time.monotonic()
    round_index = 0
    while config.ops_per_client is None or round_index < config.ops_per_client:
        for i, count in enumerate(config.waiter_counts):
            deadline = _effective_deadline(started_at, config, recorder)
            if (stop_event is not None and stop_event.is_set()) or (
                deadline is not None and time.monotonic() >= deadline
            ):
                return
            index = round_index * len(config.waiter_counts) + i
            resolver = FutureResolverClient(adapter, config, "future-resolver", index, count)
            handle = resolver.create(recorder)
            if handle is None:
                _backoff_sleep(config.retry_backoff_s, config, deadline)
                continue
            ready = threading.Semaphore(0)
            waiters = [
                FutureWaiterClient(adapter, config, f"future-w{j}", resolver.key, count, handle)
                for j in range(count)
            ]

            def resolve() -> None:
                until = time.monotonic() + config.final_read_timeout_s
                for _ in waiters:
                    if not ready.acquire(timeout=max(0.0, until - time.monotonic())):
                        raise WorkloadIncomplete("future waiter did not start")
                resolver.step(recorder)

            _run_parallel([lambda w=w: w.step(recorder, started=ready.release) for w in waiters] + [resolve])
            for waiter in waiters:
                if waiter.timed_out:
                    waiter.final_read(recorder)
        round_index += 1


# ---------------------------------------------------------------------------
# Local Multi-Thread Orchestrator
# ---------------------------------------------------------------------------


def validate_capabilities(adapter: Adapter, workload: str) -> None:
    if workload not in WORKLOAD_CAPABILITIES:
        raise ValueError(f"unknown workload {workload!r} (expected one of {ALL_WORKLOADS})")
    missing = WORKLOAD_CAPABILITIES[workload] - adapter.capabilities()
    if missing:
        raise ValueError(
            f"adapter {adapter.name!r} missing capabilities {sorted(missing)} for {workload!r}"
        )


def _spawn_guarded(
    tasks: list[Callable[[], Any]],
    errors: list[BaseException],
    err_lock: threading.Lock,
) -> list[threading.Thread]:
    def _guard(fn: Callable[[], Any]) -> None:
        try:
            fn()
        except BaseException as exc:
            with err_lock:
                errors.append(exc)

    threads = [threading.Thread(target=_guard, args=(fn,)) for fn in tasks]
    for t in threads:
        t.start()
    return threads


def _raise_first(errors: list[BaseException]) -> None:
    if errors:
        raise next((e for e in errors if not isinstance(e, WorkloadIncomplete)), errors[0])


def _run_parallel(tasks: list[Callable[[], Any]]) -> None:
    errors: list[BaseException] = []
    for t in _spawn_guarded(tasks, errors, threading.Lock()):
        t.join()
    _raise_first(errors)


def _run_producer_consumer(
    producers: list[Any],
    consumers: list[Any],
    recorder: Any,
    config: WorkloadConfig,
    stop_event: threading.Event | None,
    *,
    idle_sleep_s: float = 0.0,
) -> None:
    done = threading.Event()
    errors: list[BaseException] = []
    err_lock = threading.Lock()
    cons_threads = _spawn_guarded(
        [lambda c=c: _run_drain_loop(c, recorder, config, done, stop_event, idle_sleep_s=idle_sleep_s) for c in consumers],
        errors, err_lock,
    )
    prod_threads = _spawn_guarded(
        [lambda p=p: _run_step_loop(p, recorder, config, stop_event) for p in producers],
        errors, err_lock,
    )
    for t in prod_threads:
        t.join()
    done.set()
    for t in cons_threads:
        t.join()
    _raise_first(errors)


def run_workload_threaded(
    workload: str,
    adapter: Adapter,
    config: WorkloadConfig,
    recorder: Any,
    *,
    stop_event: threading.Event | None = None,
) -> None:
    """Run all clients of `workload` locally in threads against `adapter`."""
    validate_capabilities(adapter, workload)
    n = max(1, int(config.num_clients))

    if workload == WORKLOAD_FUTURE_WAKEUP:
        run_future_wakeup(adapter, config, recorder, stop_event=stop_event)  # type: ignore[arg-type]
        return

    if workload == WORKLOAD_DICT_RW:
        clients = [DictRwClient(adapter, config, f"dict-c{i}", i) for i in range(n)]
        _run_parallel([lambda c=c: _run_step_loop(c, recorder, config, stop_event) for c in clients])
        for c in clients:
            c.final_read(recorder)
        return

    if workload == WORKLOAD_DICT_HOT:
        clients = [DictHotClient(adapter, config, f"hot-c{i}", i) for i in range(n)]
        _run_parallel([lambda c=c: _run_step_loop(c, recorder, config, stop_event) for c in clients])
        for c in clients:
            c.final_read(recorder)
        return

    if workload == WORKLOAD_QUEUE_MPMC:
        n_prod = max(1, n // 2)
        ambig_state = _AmbiguousClaimState()
        prods = [QueueProducerClient(adapter, config, f"q-p{i}", i) for i in range(n_prod)]
        cons = [
            QueueConsumerClient(adapter, config, f"q-c{i}", i, ambig_claim_state=ambig_state)
            for i in range(max(1, n - n_prod))
        ]
        _run_producer_consumer(prods, cons, recorder, config, stop_event)
        return

    if workload == WORKLOAD_QUEUE_REVISIONS:
        n_prod = max(1, n // 2)
        ambig_state = _AmbiguousClaimState()
        switch_ev = threading.Event()
        timer: threading.Timer | None = None
        switch_steps: int | None = None
        switch_after_mark_s: float | None = None
        if config.post_mark_duration_s is not None:
            switch_after_mark_s = max(
                0.01, float(config.post_mark_duration_s) * float(config.revision_switch_fraction)
            )
        if config.duration_s is not None:
            timer = threading.Timer(
                max(0.01, float(config.duration_s) * float(config.revision_switch_fraction)),
                switch_ev.set,
            )
            timer.daemon = True
            timer.start()
        elif switch_after_mark_s is None and config.ops_per_client is not None:
            switch_steps = max(1, int(config.ops_per_client * float(config.revision_switch_fraction)))
        prods = [
            QueueRevisionsProducerClient(
                adapter, config, f"qrev-p{i}", i,
                switch_event=switch_ev,
                switch_after_steps=switch_steps,
                switch_after_mark_s=switch_after_mark_s,
            )
            for i in range(n_prod)
        ]
        cons = [
            QueueRevisionsConsumerClient(adapter, config, f"qrev-c{i}", i, ambig_claim_state=ambig_state)
            for i in range(max(1, n - n_prod))
        ]
        try:
            _run_producer_consumer(prods, cons, recorder, config, stop_event)
        finally:
            if timer is not None:
                timer.cancel()
        return

    if workload == WORKLOAD_COUNTER_CONTEND:
        clients = [CounterClient(adapter, config, f"ctr-c{i}", i) for i in range(n)]  # type: ignore[arg-type]
        _run_parallel([lambda c=c: _run_step_loop(c, recorder, config, stop_event) for c in clients])
        clients[0].final_read(recorder)
        return

    if workload == WORKLOAD_LOCK_FENCING:
        clients = [LockFencingClient(adapter, config, f"lock-c{i}", i) for i in range(max(2, n))]  # type: ignore[arg-type]
        _run_parallel([lambda c=c: _run_step_loop(c, recorder, config, stop_event) for c in clients])
        for c in clients:
            c.final_read(recorder)
        return

    if workload == WORKLOAD_RING_FANOUT:
        n_app = max(1, n // 2)
        n_read = max(2, n - n_app) if config.ring_cursor_mode == "both" else max(1, n - n_app)
        apps = [RingAppenderClient(adapter, config, f"ring-a{i}", i) for i in range(n_app)]  # type: ignore[arg-type]
        readers = [
            RingReaderClient(
                adapter, config, f"ring-r{i}", i,  # type: ignore[arg-type]
                cursor_mode=("client" if i == 0 else "server") if config.ring_cursor_mode == "both" else config.ring_cursor_mode,
            )
            for i in range(n_read)
        ]
        _run_producer_consumer(apps, readers, recorder, config, stop_event, idle_sleep_s=0.005)
        return

    raise ValueError(f"unsupported workload {workload!r}")
