"""Workload definitions over the thin `ports.Adapter` interface.

Each workload provides:
1. Stateful per-client classes with `.step(recorder)` (and `.final_read` / `.drain`
   where applicable) so an external open-loop driver can schedule individual
   operations at its own arrival rate.
2. Plain per-client functions (`run_*_client`) that run a single client loop so a
   driver can execute clients across threads, processes, or remote sandboxes.
"""

from __future__ import annotations

from dataclasses import dataclass
import random
import struct
import threading
import time
from typing import Any, Callable, Mapping

from .history import OUTCOME_AMBIGUOUS, OUTCOME_OK, OUTCOME_REJECTED
from .ports import (
    Adapter,
    Ambiguous,
    CAP_COUNTER,
    CAP_DICT,
    CAP_DICT_CAS,
    CAP_LOCK,
    CAP_QUEUE,
    CAP_RING,
    CounterPort,
    DictPort,
    LockPort,
    QueuePort,
    Rejected,
    RingLagged,
    RingPort,
    VersionedDictPort,
)

WORKLOAD_DICT_RW = "dict_rw"
WORKLOAD_QUEUE_MPMC = "queue_mpmc"
WORKLOAD_COUNTER_CONTEND = "counter_contend"
WORKLOAD_LOCK_FENCING = "lock_fencing"
WORKLOAD_RING_FANOUT = "ring_fanout"

ALL_WORKLOADS: tuple[str, ...] = (
    WORKLOAD_DICT_RW,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_COUNTER_CONTEND,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_RING_FANOUT,
)

COMPARABLE_WORKLOADS: tuple[str, ...] = (
    WORKLOAD_DICT_RW,
    WORKLOAD_QUEUE_MPMC,
)

WORKLOAD_CAPABILITIES: dict[str, frozenset[str]] = {
    WORKLOAD_DICT_RW: frozenset({CAP_DICT}),
    WORKLOAD_QUEUE_MPMC: frozenset({CAP_QUEUE}),
    WORKLOAD_COUNTER_CONTEND: frozenset({CAP_COUNTER}),
    WORKLOAD_LOCK_FENCING: frozenset({CAP_LOCK, CAP_DICT_CAS}),
    WORKLOAD_RING_FANOUT: frozenset({CAP_RING}),
}


@dataclass(frozen=True)
class WorkloadConfig:
    """Configuration shared across workload clients."""

    name_prefix: str = "wl"
    num_clients: int = 2
    ops_per_client: int | None = 50
    duration_s: float | None = None
    payload_bytes: int = 64
    seed: int = 1
    # dict_rw
    keys_per_client: int = 4
    write_ratio: float = 0.5
    # queue_mpmc
    queue_batch_size: int = 1
    queue_mixed_batch: bool = True
    queue_get_timeout_s: float = 0.05
    drain_idle_rounds: int = 3
    drain_timeout_s: float = 20.0
    # counter_contend
    counter_delta: int = 1
    # lock_fencing
    lock_ttl_s: float = 0.2
    lock_acquire_timeout_s: float = 1.5
    stall_prob: float = 0.35
    stall_multiplier: float = 1.6
    # ring_fanout
    ring_read_batch: int = 16
    # retry/finalization bounds
    retry_backoff_s: float = 0.02
    max_retry_backoff_s: float = 0.1
    final_read_timeout_s: float = 30.0
    max_wall_s: float = 120.0


# ---------------------------------------------------------------------------
# Payload Encoding Helpers (pure `bytes`, runtime-agnostic)
# ---------------------------------------------------------------------------


def encode_versioned_value(version: int, payload_bytes: int) -> bytes:
    """Encode an integer version into a fixed-size `bytes` payload (>= 8 bytes)."""
    size = max(8, int(payload_bytes))
    head = struct.pack("<Q", int(version))
    if size == 8:
        return head
    return head + (b"d" * (size - 8))


def decode_versioned_value(raw: bytes) -> int:
    """Decode the integer version written by `encode_versioned_value`."""
    if len(raw) < 8:
        raise ValueError(f"versioned value too short: {len(raw)} bytes")
    return int(struct.unpack_from("<Q", raw, 0)[0])


def encode_item_payload(item_id: str, payload_bytes: int) -> bytes:
    """Encode a unique UTF-8 `item_id` into a padded `bytes` payload."""
    id_bytes = item_id.encode("utf-8")
    if len(id_bytes) > 65535:
        raise ValueError("item_id exceeds 65535 UTF-8 bytes")
    head = struct.pack("<H", len(id_bytes)) + id_bytes
    pad = max(0, int(payload_bytes) - len(head))
    return head + (b"p" * pad) if pad else head


def decode_item_payload(raw: bytes) -> str:
    """Decode the `item_id` written by `encode_item_payload`."""
    if len(raw) < 2:
        raise ValueError(f"item payload too short: {len(raw)} bytes")
    length = int(struct.unpack_from("<H", raw, 0)[0])
    if len(raw) < 2 + length:
        raise ValueError(
            f"truncated item payload: expected {2 + length} bytes, got {len(raw)}"
        )
    return raw[2 : 2 + length].decode("utf-8")


def encode_fenced_value(token: int, client_id: str, payload_bytes: int) -> bytes:
    """Encode `(token, client_id)` into a padded `bytes` payload for `lock_fencing`."""
    cid_bytes = client_id.encode("utf-8")
    head = struct.pack("<QH", int(token), len(cid_bytes)) + cid_bytes
    pad = max(0, int(payload_bytes) - len(head))
    return head + (b"f" * pad) if pad else head


def decode_fenced_token(raw: bytes) -> int:
    """Decode the fencing token written by `encode_fenced_value`."""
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


def _loop_deadline(config: WorkloadConfig) -> float | None:
    if config.duration_s is not None:
        return time.monotonic() + max(0.001, float(config.duration_s))
    if config.max_wall_s > 0:
        return time.monotonic() + float(config.max_wall_s)
    return None


def _should_stop(
    *,
    completed_steps: int,
    config: WorkloadConfig,
    deadline: float | None,
    stop_event: threading.Event | None,
) -> bool:
    if stop_event is not None and stop_event.is_set():
        return True
    if config.ops_per_client is not None and completed_steps >= config.ops_per_client:
        return True
    if deadline is not None and time.monotonic() >= deadline:
        return True
    return False


def _backoff_sleep(
    backoff: float,
    config: WorkloadConfig,
    deadline: float | None,
) -> float:
    sleep_s = backoff
    if deadline is not None:
        rem = deadline - time.monotonic()
        if rem <= 0.0:
            return backoff
        sleep_s = min(sleep_s, rem)
    if sleep_s > 0.0:
        time.sleep(sleep_s)
    return min(config.max_retry_backoff_s, max(config.retry_backoff_s, backoff * 1.5))


# ---------------------------------------------------------------------------
# 1. dict_rw (comparable)
# ---------------------------------------------------------------------------


class DictRwClient:
    """Per-operation client for `dict_rw`."""

    def __init__(
        self,
        adapter: Adapter,
        config: WorkloadConfig,
        client_id: str,
        client_index: int,
    ) -> None:
        self._config = config
        self._client_id = client_id
        self._client_index = int(client_index)
        self._dict: DictPort = adapter.open_dict(f"{config.name_prefix}:dict_rw")
        self._rng = random.Random((config.seed * 10007) ^ (client_index + 17))
        self._keys_per_client = max(1, int(config.keys_per_client))
        self._owned_keys = [
            f"k:{self._client_index}:{slot}" for slot in range(self._keys_per_client)
        ]
        self._next_version: dict[str, int] = {k: 1 for k in self._owned_keys}
        if config.num_clients > 1:
            self._read_keys = [
                f"k:{other}:{slot}"
                for other in range(config.num_clients)
                if other != self._client_index
                for slot in range(self._keys_per_client)
            ]
        else:
            self._read_keys = list(self._owned_keys)

    @property
    def owned_keys(self) -> list[str]:
        return list(self._owned_keys)

    def step(self, recorder: Any) -> str:
        """Execute one `put` or `get` and return its recorded outcome."""
        if self._rng.random() < self._config.write_ratio:
            return self._step_put(recorder)
        return self._step_get(recorder)

    def _step_put(self, recorder: Any) -> str:
        key = self._rng.choice(self._owned_keys)
        ver = self._next_version[key]
        self._next_version[key] = ver + 1
        payload = encode_versioned_value(ver, self._config.payload_bytes)
        t0 = time.monotonic_ns()
        outcome = OUTCOME_OK
        meta: dict[str, Any] | None = None
        try:
            self._dict.put(key, payload)
        except Rejected as exc:
            outcome = OUTCOME_REJECTED
            meta = {"error": str(exc)}
        except Ambiguous as exc:
            outcome = OUTCOME_AMBIGUOUS
            meta = {"error": str(exc)}
        t1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_DICT_RW,
            client=self._client_id,
            op="put",
            key=key,
            value=ver,
            outcome=outcome,
            start_ns=t0,
            end_ns=t1,
            meta=meta,
        )
        return outcome

    def _step_get(self, recorder: Any) -> str:
        key = self._rng.choice(self._read_keys)
        t0 = time.monotonic_ns()
        outcome = OUTCOME_OK
        val: int | None = None
        meta: dict[str, Any] | None = None
        try:
            raw = self._dict.get(key)
            val = None if raw is None else decode_versioned_value(raw)
        except Rejected as exc:
            outcome = OUTCOME_REJECTED
            meta = {"error": str(exc)}
        except Ambiguous as exc:
            outcome = OUTCOME_AMBIGUOUS
            meta = {"error": str(exc)}
        t1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_DICT_RW,
            client=self._client_id,
            op="get",
            key=key,
            value=val,
            outcome=outcome,
            start_ns=t0,
            end_ns=t1,
            meta=meta,
        )
        return outcome

    def final_read(self, recorder: Any) -> None:
        """Read every owned key until acknowledged (called after all writers finish)."""
        deadline = time.monotonic() + self._config.final_read_timeout_s
        for key in self._owned_keys:
            backoff = self._config.retry_backoff_s
            while True:
                t0 = time.monotonic_ns()
                outcome = OUTCOME_OK
                val: int | None = None
                meta: dict[str, Any] | None = None
                try:
                    raw = self._dict.get(key)
                    val = None if raw is None else decode_versioned_value(raw)
                except Rejected as exc:
                    outcome = OUTCOME_REJECTED
                    meta = {"error": str(exc)}
                except Ambiguous as exc:
                    outcome = OUTCOME_AMBIGUOUS
                    meta = {"error": str(exc)}
                t1 = time.monotonic_ns()
                recorder.record(
                    workload=WORKLOAD_DICT_RW,
                    client=self._client_id,
                    op="final_get",
                    key=key,
                    value=val,
                    outcome=outcome,
                    start_ns=t0,
                    end_ns=t1,
                    meta=meta,
                )
                if outcome == OUTCOME_OK:
                    break
                if time.monotonic() >= deadline:
                    raise TimeoutError(
                        f"dict_rw final_read timed out for key {key!r} (last={meta})"
                    )
                backoff = _backoff_sleep(backoff, self._config, deadline)


def run_dict_rw_client(
    adapter: Adapter,
    config: WorkloadConfig,
    client_id: str,
    client_index: int,
    recorder: Any,
    *,
    stop_event: threading.Event | None = None,
    run_final_read: bool = False,
) -> DictRwClient:
    """Run one `dict_rw` client loop and return the client handle."""
    client = DictRwClient(adapter, config, client_id, client_index)
    deadline = _loop_deadline(config)
    completed = 0
    backoff = config.retry_backoff_s
    while not _should_stop(
        completed_steps=completed,
        config=config,
        deadline=deadline,
        stop_event=stop_event,
    ):
        outcome = client.step(recorder)
        if outcome == OUTCOME_REJECTED:
            backoff = _backoff_sleep(backoff, config, deadline)
        else:
            completed += 1
            backoff = config.retry_backoff_s
    if run_final_read:
        client.final_read(recorder)
    return client


# ---------------------------------------------------------------------------
# 2. queue_mpmc (comparable)
# ---------------------------------------------------------------------------


class QueueProducerClient:
    """Per-operation producer client for `queue_mpmc`."""

    def __init__(
        self,
        adapter: Adapter,
        config: WorkloadConfig,
        client_id: str,
        client_index: int,
    ) -> None:
        self._config = config
        self._client_id = client_id
        self._client_index = int(client_index)
        self._queue: QueuePort = adapter.open_queue(f"{config.name_prefix}:queue_mpmc")
        self._seq = 0
        self._steps = 0

    def step(self, recorder: Any) -> str:
        """Enqueue one item (or small batch) and return the recorded outcome."""
        self._steps += 1
        batch_n = max(1, int(self._config.queue_batch_size))
        if batch_n == 1 and self._config.queue_mixed_batch and (self._steps % 4 == 0):
            batch_n = 2

        if batch_n == 1:
            item_id = f"{self._client_id}:{self._seq}"
            self._seq += 1
            payload = encode_item_payload(item_id, self._config.payload_bytes)
            t0 = time.monotonic_ns()
            outcome = OUTCOME_OK
            meta: dict[str, Any] | None = None
            try:
                self._queue.put(payload)
            except Rejected as exc:
                outcome = OUTCOME_REJECTED
                meta = {"error": str(exc)}
            except Ambiguous as exc:
                outcome = OUTCOME_AMBIGUOUS
                meta = {"error": str(exc)}
            t1 = time.monotonic_ns()
            recorder.record(
                workload=WORKLOAD_QUEUE_MPMC,
                client=self._client_id,
                op="put",
                key=item_id,
                value=item_id,
                outcome=outcome,
                start_ns=t0,
                end_ns=t1,
                meta=meta,
            )
            return outcome

        item_ids = [f"{self._client_id}:{self._seq + i}" for i in range(batch_n)]
        self._seq += batch_n
        payloads = [encode_item_payload(iid, self._config.payload_bytes) for iid in item_ids]
        t0 = time.monotonic_ns()
        outcome = OUTCOME_OK
        meta = None
        try:
            self._queue.put_many(payloads)
        except Rejected as exc:
            outcome = OUTCOME_REJECTED
            meta = {"error": str(exc)}
        except Ambiguous as exc:
            outcome = OUTCOME_AMBIGUOUS
            meta = {"error": str(exc)}
        t1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_QUEUE_MPMC,
            client=self._client_id,
            op="put_many",
            key=item_ids[0],
            value=item_ids,
            outcome=outcome,
            start_ns=t0,
            end_ns=t1,
            meta=meta,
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
    ) -> None:
        self._config = config
        self._client_id = client_id
        self._client_index = int(client_index)
        self._queue: QueuePort = adapter.open_queue(f"{config.name_prefix}:queue_mpmc")
        self._steps = 0

    def step(self, recorder: Any, *, timeout: float | None = None) -> tuple[str, int]:
        """Execute one `get` or `get_many`. Returns `(outcome, delivered_count)`."""
        self._steps += 1
        eff_timeout = (
            self._config.queue_get_timeout_s if timeout is None else float(timeout)
        )
        batch_n = max(1, int(self._config.queue_batch_size))
        if batch_n == 1 and self._config.queue_mixed_batch and (self._steps % 4 == 0):
            batch_n = 2

        if batch_n == 1:
            t0 = time.monotonic_ns()
            outcome = OUTCOME_OK
            item_id: str | None = None
            meta: dict[str, Any] | None = None
            try:
                raw = self._queue.get(timeout=eff_timeout)
                item_id = None if raw is None else decode_item_payload(raw)
            except Rejected as exc:
                outcome = OUTCOME_REJECTED
                meta = {"error": str(exc)}
            except Ambiguous as exc:
                outcome = OUTCOME_AMBIGUOUS
                meta = {
                    "error": str(exc),
                    "claimed_items": _decode_ambig_items(exc.items),
                    "max_items": 1,
                }
            t1 = time.monotonic_ns()
            recorder.record(
                workload=WORKLOAD_QUEUE_MPMC,
                client=self._client_id,
                op="get",
                key=item_id,
                value=item_id,
                outcome=outcome,
                start_ns=t0,
                end_ns=t1,
                meta=meta,
            )
            return outcome, (1 if outcome == OUTCOME_OK and item_id is not None else 0)

        t0 = time.monotonic_ns()
        outcome = OUTCOME_OK
        item_ids: list[str] = []
        meta = None
        try:
            raws = self._queue.get_many(batch_n, timeout=eff_timeout)
            item_ids = [decode_item_payload(r) for r in raws]
        except Rejected as exc:
            outcome = OUTCOME_REJECTED
            meta = {"error": str(exc)}
        except Ambiguous as exc:
            outcome = OUTCOME_AMBIGUOUS
            meta = {
                "error": str(exc),
                "claimed_items": _decode_ambig_items(exc.items),
                "max_items": batch_n,
            }
        t1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_QUEUE_MPMC,
            client=self._client_id,
            op="get_many",
            key=item_ids[0] if item_ids else None,
            value=item_ids,
            outcome=outcome,
            start_ns=t0,
            end_ns=t1,
            meta=meta,
        )
        return outcome, (len(item_ids) if outcome == OUTCOME_OK else 0)

    def drain(self, recorder: Any) -> None:
        """Drain remaining items after all producers have stopped."""
        deadline = time.monotonic() + self._config.drain_timeout_s
        idle = 0
        backoff = self._config.retry_backoff_s
        drain_get_timeout = max(0.05, min(0.25, self._config.queue_get_timeout_s * 2.0))
        while idle < self._config.drain_idle_rounds:
            if time.monotonic() >= deadline:
                raise TimeoutError(
                    f"queue_mpmc drain timed out after {self._config.drain_timeout_s}s"
                )
            outcome, count = self.step(recorder, timeout=drain_get_timeout)
            if outcome == OUTCOME_OK:
                backoff = self._config.retry_backoff_s
                if count == 0:
                    idle += 1
                else:
                    idle = 0
            else:
                idle = 0
                backoff = _backoff_sleep(backoff, self._config, deadline)


def run_queue_producer_client(
    adapter: Adapter,
    config: WorkloadConfig,
    client_id: str,
    client_index: int,
    recorder: Any,
    *,
    stop_event: threading.Event | None = None,
) -> QueueProducerClient:
    """Run one `queue_mpmc` producer loop."""
    client = QueueProducerClient(adapter, config, client_id, client_index)
    deadline = _loop_deadline(config)
    completed = 0
    backoff = config.retry_backoff_s
    while not _should_stop(
        completed_steps=completed,
        config=config,
        deadline=deadline,
        stop_event=stop_event,
    ):
        outcome = client.step(recorder)
        if outcome == OUTCOME_REJECTED:
            backoff = _backoff_sleep(backoff, config, deadline)
        else:
            completed += 1
            backoff = config.retry_backoff_s
    return client


def run_queue_consumer_client(
    adapter: Adapter,
    config: WorkloadConfig,
    client_id: str,
    client_index: int,
    recorder: Any,
    *,
    producers_done: threading.Event | None = None,
    stop_event: threading.Event | None = None,
) -> QueueConsumerClient:
    """Run one `queue_mpmc` consumer until `producers_done` is set, then drain."""
    client = QueueConsumerClient(adapter, config, client_id, client_index)
    deadline = _loop_deadline(config)
    backoff = config.retry_backoff_s
    while True:
        if producers_done is not None and producers_done.is_set():
            break
        if stop_event is not None and stop_event.is_set():
            break
        if producers_done is None and deadline is not None and time.monotonic() >= deadline:
            break
        outcome, _count = client.step(recorder)
        if outcome == OUTCOME_REJECTED:
            backoff = _backoff_sleep(backoff, config, deadline)
        else:
            backoff = config.retry_backoff_s
    client.drain(recorder)
    return client


# ---------------------------------------------------------------------------
# 3. counter_contend (rvisor-only)
# ---------------------------------------------------------------------------


class CounterClient:
    """Per-operation client for `counter_contend`."""

    def __init__(
        self,
        adapter: Adapter,
        config: WorkloadConfig,
        client_id: str,
        client_index: int,
    ) -> None:
        self._config = config
        self._client_id = client_id
        self._client_index = int(client_index)
        self._counter_name = f"{config.name_prefix}:counter_contend"
        self._counter: CounterPort = adapter.open_counter(self._counter_name)

    def step(self, recorder: Any) -> str:
        """Execute one `add(delta)` and return its recorded outcome."""
        delta = int(self._config.counter_delta)
        t0 = time.monotonic_ns()
        outcome = OUTCOME_OK
        val: int | None = None
        meta: dict[str, Any] = {"delta": delta}
        try:
            val = int(self._counter.add(delta))
        except Rejected as exc:
            outcome = OUTCOME_REJECTED
            meta["error"] = str(exc)
        except Ambiguous as exc:
            outcome = OUTCOME_AMBIGUOUS
            meta["error"] = str(exc)
        t1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_COUNTER_CONTEND,
            client=self._client_id,
            op="add",
            key=self._counter_name,
            value=val,
            outcome=outcome,
            start_ns=t0,
            end_ns=t1,
            meta=meta,
        )
        return outcome

    def final_read(self, recorder: Any) -> int:
        """Read final counter value (retrying on transient errors) after all writers stop."""
        deadline = time.monotonic() + self._config.final_read_timeout_s
        backoff = self._config.retry_backoff_s
        while True:
            t0 = time.monotonic_ns()
            outcome = OUTCOME_OK
            val: int | None = None
            meta: dict[str, Any] | None = None
            try:
                val = int(self._counter.get())
            except Rejected as exc:
                outcome = OUTCOME_REJECTED
                meta = {"error": str(exc)}
            except Ambiguous as exc:
                outcome = OUTCOME_AMBIGUOUS
                meta = {"error": str(exc)}
            t1 = time.monotonic_ns()
            recorder.record(
                workload=WORKLOAD_COUNTER_CONTEND,
                client=self._client_id,
                op="final_get",
                key=self._counter_name,
                value=val,
                outcome=outcome,
                start_ns=t0,
                end_ns=t1,
                meta=meta,
            )
            if outcome == OUTCOME_OK and val is not None:
                return val
            if time.monotonic() >= deadline:
                raise TimeoutError(
                    f"counter_contend final_read timed out (last={meta})"
                )
            backoff = _backoff_sleep(backoff, self._config, deadline)


def run_counter_client(
    adapter: Adapter,
    config: WorkloadConfig,
    client_id: str,
    client_index: int,
    recorder: Any,
    *,
    stop_event: threading.Event | None = None,
    run_final_read: bool = False,
) -> CounterClient:
    """Run one `counter_contend` client loop."""
    client = CounterClient(adapter, config, client_id, client_index)
    deadline = _loop_deadline(config)
    completed = 0
    backoff = config.retry_backoff_s
    while not _should_stop(
        completed_steps=completed,
        config=config,
        deadline=deadline,
        stop_event=stop_event,
    ):
        outcome = client.step(recorder)
        if outcome == OUTCOME_REJECTED:
            backoff = _backoff_sleep(backoff, config, deadline)
        else:
            completed += 1
            backoff = config.retry_backoff_s
    if run_final_read:
        client.final_read(recorder)
    return client


# ---------------------------------------------------------------------------
# 4. lock_fencing (rvisor-only)
# ---------------------------------------------------------------------------


class LockFencingClient:
    """Per-operation client for `lock_fencing`."""

    def __init__(
        self,
        adapter: Adapter,
        config: WorkloadConfig,
        client_id: str,
        client_index: int,
    ) -> None:
        self._config = config
        self._client_id = client_id
        self._client_index = int(client_index)
        self._lock_name = f"{config.name_prefix}:lock_fencing"
        self._reg_dict_name = f"{config.name_prefix}:lock_fencing_reg"
        self._reg_key = "register"
        self._lock_port: LockPort = adapter.open_lock(self._lock_name)
        dict_port = adapter.open_dict(self._reg_dict_name)
        if not isinstance(dict_port, VersionedDictPort):
            raise TypeError(
                f"adapter {adapter.name!r} Dict does not implement VersionedDictPort"
            )
        self._reg: VersionedDictPort = dict_port
        self._rng = random.Random((config.seed * 31337) ^ (client_index + 97))

    def _read_register(self, recorder: Any) -> tuple[str, int, int]:
        """Read register -> `(outcome, current_token_or_0, current_version_or_0)`."""
        t0 = time.monotonic_ns()
        outcome = OUTCOME_OK
        val: dict[str, int] | None = None
        cur_tok = 0
        cur_ver = 0
        meta: dict[str, Any] | None = None
        try:
            entry = self._reg.get_versioned(self._reg_key)
            if entry is not None:
                cur_tok = decode_fenced_token(entry[0])
                cur_ver = int(entry[1])
                val = {"token": cur_tok, "version": cur_ver}
        except Rejected as exc:
            outcome = OUTCOME_REJECTED
            meta = {"error": str(exc)}
        except Ambiguous as exc:
            outcome = OUTCOME_AMBIGUOUS
            meta = {"error": str(exc)}
        t1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_LOCK_FENCING,
            client=self._client_id,
            op="reg_read",
            key=self._reg_key,
            value=val,
            outcome=outcome,
            start_ns=t0,
            end_ns=t1,
            meta=meta,
        )
        return outcome, cur_tok, cur_ver

    def step(self, recorder: Any) -> str:
        """Execute one acquire -> optional stall -> fenced CAS -> check -> release cycle."""
        # 1. Acquire lock
        t0 = time.monotonic_ns()
        acq_outcome = OUTCOME_OK
        token: int | None = None
        meta: dict[str, Any] | None = None
        try:
            token = self._lock_port.acquire(
                self._config.lock_ttl_s,
                self._config.lock_acquire_timeout_s,
            )
        except Rejected as exc:
            acq_outcome = OUTCOME_REJECTED
            meta = {"error": str(exc)}
        except Ambiguous as exc:
            acq_outcome = OUTCOME_AMBIGUOUS
            meta = {"error": str(exc)}
        t1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_LOCK_FENCING,
            client=self._client_id,
            op="acquire",
            key=self._lock_name,
            value=token,
            outcome=acq_outcome,
            start_ns=t0,
            end_ns=t1,
            meta=meta,
        )
        if acq_outcome != OUTCOME_OK or token is None:
            return acq_outcome

        # 2. Read register before optional stall so a stall between read and CAS
        #    also exercises version-checked CAS rejection on the server.
        read_outcome = OUTCOME_REJECTED
        cur_tok = 0
        cur_ver = 0
        for _ in range(4):
            read_outcome, cur_tok, cur_ver = self._read_register(recorder)
            if read_outcome == OUTCOME_OK:
                break
            time.sleep(self._config.retry_backoff_s)

        # 3. With configured probability, stall past TTL so expiry & takeover occur.
        if self._rng.random() < self._config.stall_prob:
            time.sleep(self._config.lock_ttl_s * self._config.stall_multiplier)

        # 4. Fenced register write (versioned read + CAS; refuse if register >= token).
        if read_outcome == OUTCOME_OK:
            payload = encode_fenced_value(
                token, self._client_id, self._config.payload_bytes
            )
            for _attempt in range(6):
                if cur_tok >= token:
                    now_ns = time.monotonic_ns()
                    recorder.record(
                        workload=WORKLOAD_LOCK_FENCING,
                        client=self._client_id,
                        op="reg_refused",
                        key=self._reg_key,
                        value={
                            "token": token,
                            "register_token": cur_tok,
                            "register_version": cur_ver,
                        },
                        outcome=OUTCOME_OK,
                        start_ns=now_ns,
                        end_ns=now_ns,
                    )
                    break

                c0 = time.monotonic_ns()
                cas_outcome = OUTCOME_OK
                swapped = False
                new_ver = 0
                cas_meta: dict[str, Any] | None = None
                try:
                    swapped, new_ver = self._reg.cas(self._reg_key, cur_ver, payload)
                except Rejected as exc:
                    cas_outcome = OUTCOME_REJECTED
                    cas_meta = {"error": str(exc)}
                except Ambiguous as exc:
                    cas_outcome = OUTCOME_AMBIGUOUS
                    cas_meta = {"error": str(exc)}
                c1 = time.monotonic_ns()
                recorder.record(
                    workload=WORKLOAD_LOCK_FENCING,
                    client=self._client_id,
                    op="reg_cas",
                    key=self._reg_key,
                    value={
                        "token": token,
                        "expected_version": cur_ver,
                        "swapped": swapped,
                        "new_version": new_ver,
                    },
                    outcome=cas_outcome,
                    start_ns=c0,
                    end_ns=c1,
                    meta=cas_meta,
                )
                if cas_outcome == OUTCOME_OK and swapped:
                    break
                if cas_outcome == OUTCOME_AMBIGUOUS:
                    break
                if cas_outcome == OUTCOME_REJECTED:
                    time.sleep(self._config.retry_backoff_s)
                read_outcome, cur_tok, cur_ver = self._read_register(recorder)
                if read_outcome != OUTCOME_OK:
                    break

        # 5. Check whether the lease is still valid.
        k0 = time.monotonic_ns()
        chk_outcome = OUTCOME_OK
        valid: bool | None = None
        chk_meta: dict[str, Any] | None = None
        try:
            valid = bool(self._lock_port.check())
        except Rejected as exc:
            chk_outcome = OUTCOME_REJECTED
            chk_meta = {"error": str(exc)}
        except Ambiguous as exc:
            chk_outcome = OUTCOME_AMBIGUOUS
            chk_meta = {"error": str(exc)}
        k1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_LOCK_FENCING,
            client=self._client_id,
            op="check",
            key=self._lock_name,
            value={"token": token, "valid": valid},
            outcome=chk_outcome,
            start_ns=k0,
            end_ns=k1,
            meta=chk_meta,
        )

        # 6. Release lock.
        r0 = time.monotonic_ns()
        rel_outcome = OUTCOME_OK
        rel_meta: dict[str, Any] | None = None
        try:
            self._lock_port.release()
        except Rejected as exc:
            rel_outcome = OUTCOME_REJECTED
            rel_meta = {"error": str(exc)}
        except Ambiguous as exc:
            rel_outcome = OUTCOME_AMBIGUOUS
            rel_meta = {"error": str(exc)}
        r1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_LOCK_FENCING,
            client=self._client_id,
            op="release",
            key=self._lock_name,
            value={"token": token},
            outcome=rel_outcome,
            start_ns=r0,
            end_ns=r1,
            meta=rel_meta,
        )
        return OUTCOME_OK


def run_lock_fencing_client(
    adapter: Adapter,
    config: WorkloadConfig,
    client_id: str,
    client_index: int,
    recorder: Any,
    *,
    stop_event: threading.Event | None = None,
) -> LockFencingClient:
    """Run one `lock_fencing` client loop."""
    client = LockFencingClient(adapter, config, client_id, client_index)
    deadline = _loop_deadline(config)
    completed = 0
    backoff = config.retry_backoff_s
    while not _should_stop(
        completed_steps=completed,
        config=config,
        deadline=deadline,
        stop_event=stop_event,
    ):
        outcome = client.step(recorder)
        if outcome == OUTCOME_REJECTED:
            backoff = _backoff_sleep(backoff, config, deadline)
        else:
            completed += 1
            backoff = config.retry_backoff_s
    return client


# ---------------------------------------------------------------------------
# 5. ring_fanout (rvisor-only)
# ---------------------------------------------------------------------------


class RingAppenderClient:
    """Per-operation appender client for `ring_fanout`."""

    def __init__(
        self,
        adapter: Adapter,
        config: WorkloadConfig,
        client_id: str,
        client_index: int,
    ) -> None:
        self._config = config
        self._client_id = client_id
        self._client_index = int(client_index)
        self._ring: RingPort = adapter.open_ring(f"{config.name_prefix}:ring_fanout")
        self._seq = 0

    def step(self, recorder: Any) -> str:
        """Append one unique item and return its recorded outcome."""
        item_id = f"{self._client_id}:{self._seq}"
        self._seq += 1
        payload = encode_item_payload(item_id, self._config.payload_bytes)
        t0 = time.monotonic_ns()
        outcome = OUTCOME_OK
        assigned_seq: int | None = None
        meta: dict[str, Any] | None = None
        try:
            assigned_seq = int(self._ring.append(payload))
        except Rejected as exc:
            outcome = OUTCOME_REJECTED
            meta = {"error": str(exc)}
        except Ambiguous as exc:
            outcome = OUTCOME_AMBIGUOUS
            meta = {"error": str(exc)}
        t1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_RING_FANOUT,
            client=self._client_id,
            op="append",
            key=item_id,
            value=assigned_seq,
            outcome=outcome,
            start_ns=t0,
            end_ns=t1,
            meta=meta,
        )
        return outcome


class RingReaderClient:
    """Per-operation reader client for `ring_fanout`."""

    def __init__(
        self,
        adapter: Adapter,
        config: WorkloadConfig,
        client_id: str,
        client_index: int,
    ) -> None:
        self._config = config
        self._client_id = client_id
        self._client_index = int(client_index)
        self._ring: RingPort = adapter.open_ring(f"{config.name_prefix}:ring_fanout")

    def step(self, recorder: Any) -> tuple[str, int]:
        """Execute one `read` (and `seek_earliest` if lagged). Returns `(outcome, count)`."""
        t0 = time.monotonic_ns()
        outcome = OUTCOME_OK
        value: Any = []
        meta: dict[str, Any] | None = None
        lagged = False
        count = 0
        try:
            entries = self._ring.read(self._client_id, self._config.ring_read_batch)
            value = [[int(seq), decode_item_payload(raw)] for seq, raw in entries]
            count = len(value)
        except RingLagged as exc:
            lagged = True
            value = {
                "lagged": True,
                "requested_seq": exc.requested_seq,
                "earliest_seq": exc.earliest_seq,
                "tail_seq": exc.tail_seq,
            }
        except Rejected as exc:
            outcome = OUTCOME_REJECTED
            meta = {"error": str(exc)}
        except Ambiguous as exc:
            outcome = OUTCOME_AMBIGUOUS
            meta = {"error": str(exc)}
        t1 = time.monotonic_ns()
        recorder.record(
            workload=WORKLOAD_RING_FANOUT,
            client=self._client_id,
            op="read",
            key=self._client_id,
            value=value,
            outcome=outcome,
            start_ns=t0,
            end_ns=t1,
            meta=meta,
        )

        if lagged:
            s0 = time.monotonic_ns()
            seek_outcome = OUTCOME_OK
            new_cur: int | None = None
            seek_meta: dict[str, Any] | None = None
            try:
                new_cur = int(self._ring.seek_earliest(self._client_id))
            except Rejected as exc:
                seek_outcome = OUTCOME_REJECTED
                seek_meta = {"error": str(exc)}
            except Ambiguous as exc:
                seek_outcome = OUTCOME_AMBIGUOUS
                seek_meta = {"error": str(exc)}
            s1 = time.monotonic_ns()
            recorder.record(
                workload=WORKLOAD_RING_FANOUT,
                client=self._client_id,
                op="seek_earliest",
                key=self._client_id,
                value=new_cur,
                outcome=seek_outcome,
                start_ns=s0,
                end_ns=s1,
                meta=seek_meta,
            )
            return seek_outcome, 0

        return outcome, count

    def drain(self, recorder: Any) -> None:
        """Read remaining retained ring entries after appenders finish."""
        deadline = time.monotonic() + self._config.drain_timeout_s
        idle = 0
        backoff = self._config.retry_backoff_s
        while idle < self._config.drain_idle_rounds:
            if time.monotonic() >= deadline:
                raise TimeoutError(
                    f"ring_fanout drain timed out after {self._config.drain_timeout_s}s"
                )
            outcome, count = self.step(recorder)
            if outcome == OUTCOME_OK:
                backoff = self._config.retry_backoff_s
                if count == 0:
                    idle += 1
                    time.sleep(0.01)
                else:
                    idle = 0
            else:
                idle = 0
                backoff = _backoff_sleep(backoff, self._config, deadline)


def run_ring_appender_client(
    adapter: Adapter,
    config: WorkloadConfig,
    client_id: str,
    client_index: int,
    recorder: Any,
    *,
    stop_event: threading.Event | None = None,
) -> RingAppenderClient:
    """Run one `ring_fanout` appender loop."""
    client = RingAppenderClient(adapter, config, client_id, client_index)
    deadline = _loop_deadline(config)
    completed = 0
    backoff = config.retry_backoff_s
    while not _should_stop(
        completed_steps=completed,
        config=config,
        deadline=deadline,
        stop_event=stop_event,
    ):
        outcome = client.step(recorder)
        if outcome == OUTCOME_REJECTED:
            backoff = _backoff_sleep(backoff, config, deadline)
        else:
            completed += 1
            backoff = config.retry_backoff_s
    return client


def run_ring_reader_client(
    adapter: Adapter,
    config: WorkloadConfig,
    client_id: str,
    client_index: int,
    recorder: Any,
    *,
    appenders_done: threading.Event | None = None,
    stop_event: threading.Event | None = None,
) -> RingReaderClient:
    """Run one `ring_fanout` reader loop until `appenders_done` is set, then drain."""
    client = RingReaderClient(adapter, config, client_id, client_index)
    deadline = _loop_deadline(config)
    backoff = config.retry_backoff_s
    while True:
        if appenders_done is not None and appenders_done.is_set():
            break
        if stop_event is not None and stop_event.is_set():
            break
        if appenders_done is None and deadline is not None and time.monotonic() >= deadline:
            break
        outcome, count = client.step(recorder)
        if outcome == OUTCOME_REJECTED:
            backoff = _backoff_sleep(backoff, config, deadline)
        else:
            backoff = config.retry_backoff_s
            if count == 0:
                time.sleep(0.005)
    client.drain(recorder)
    return client


# ---------------------------------------------------------------------------
# Local Multi-Thread Orchestrator (single adapter, all 5 workloads)
# ---------------------------------------------------------------------------


def validate_capabilities(adapter: Adapter, workload: str) -> None:
    """Raise `ValueError` if `adapter` does not support `workload`."""
    if workload not in WORKLOAD_CAPABILITIES:
        raise ValueError(
            f"unknown workload {workload!r} (expected one of {ALL_WORKLOADS})"
        )
    missing = WORKLOAD_CAPABILITIES[workload] - adapter.capabilities()
    if missing:
        raise ValueError(
            f"adapter {adapter.name!r} missing capabilities {sorted(missing)} "
            f"required by workload {workload!r}"
        )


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
    errors: list[BaseException] = []
    err_lock = threading.Lock()

    def _guard(fn: Callable[[], Any]) -> None:
        try:
            fn()
        except BaseException as exc:
            with err_lock:
                errors.append(exc)

    if workload == WORKLOAD_DICT_RW:
        clients: list[DictRwClient | None] = [None] * n

        def _worker(idx: int) -> None:
            clients[idx] = run_dict_rw_client(
                adapter,
                config,
                f"dict-c{idx}",
                idx,
                recorder,
                stop_event=stop_event,
                run_final_read=False,
            )

        threads = [
            threading.Thread(target=_guard, args=(lambda i=i: _worker(i),), name=f"dict-c{i}")
            for i in range(n)
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        if errors:
            raise errors[0]
        # Final read phase after all writers have stopped.
        for c in clients:
            if c is not None:
                c.final_read(recorder)
        return

    if workload == WORKLOAD_QUEUE_MPMC:
        n_prod = max(1, n // 2)
        n_cons = max(1, n - n_prod)
        producers_done = threading.Event()
        prod_threads = [
            threading.Thread(
                target=_guard,
                args=(
                    lambda i=i: run_queue_producer_client(
                        adapter, config, f"q-p{i}", i, recorder, stop_event=stop_event
                    ),
                ),
                name=f"q-p{i}",
            )
            for i in range(n_prod)
        ]
        cons_threads = [
            threading.Thread(
                target=_guard,
                args=(
                    lambda i=i: run_queue_consumer_client(
                        adapter,
                        config,
                        f"q-c{i}",
                        i,
                        recorder,
                        producers_done=producers_done,
                        stop_event=stop_event,
                    ),
                ),
                name=f"q-c{i}",
            )
            for i in range(n_cons)
        ]
        for t in cons_threads:
            t.start()
        for t in prod_threads:
            t.start()
        for t in prod_threads:
            t.join()
        producers_done.set()
        for t in cons_threads:
            t.join()
        if errors:
            raise errors[0]
        return

    if workload == WORKLOAD_COUNTER_CONTEND:
        ctr_clients: list[CounterClient | None] = [None] * n

        def _ctr_worker(idx: int) -> None:
            ctr_clients[idx] = run_counter_client(
                adapter,
                config,
                f"ctr-c{idx}",
                idx,
                recorder,
                stop_event=stop_event,
                run_final_read=False,
            )

        threads = [
            threading.Thread(
                target=_guard, args=(lambda i=i: _ctr_worker(i),), name=f"ctr-c{i}"
            )
            for i in range(n)
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        if errors:
            raise errors[0]
        if ctr_clients[0] is not None:
            ctr_clients[0].final_read(recorder)
        return

    if workload == WORKLOAD_LOCK_FENCING:
        # Need at least 2 contenders so lock takeover/expiry can be observed.
        eff_n = max(2, n)
        threads = [
            threading.Thread(
                target=_guard,
                args=(
                    lambda i=i: run_lock_fencing_client(
                        adapter, config, f"lock-c{i}", i, recorder, stop_event=stop_event
                    ),
                ),
                name=f"lock-c{i}",
            )
            for i in range(eff_n)
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        if errors:
            raise errors[0]
        return

    if workload == WORKLOAD_RING_FANOUT:
        n_app = max(1, n // 2)
        n_read = max(1, n - n_app)
        appenders_done = threading.Event()
        app_threads = [
            threading.Thread(
                target=_guard,
                args=(
                    lambda i=i: run_ring_appender_client(
                        adapter, config, f"ring-a{i}", i, recorder, stop_event=stop_event
                    ),
                ),
                name=f"ring-a{i}",
            )
            for i in range(n_app)
        ]
        read_threads = [
            threading.Thread(
                target=_guard,
                args=(
                    lambda i=i: run_ring_reader_client(
                        adapter,
                        config,
                        f"ring-r{i}",
                        i,
                        recorder,
                        appenders_done=appenders_done,
                        stop_event=stop_event,
                    ),
                ),
                name=f"ring-r{i}",
            )
            for i in range(n_read)
        ]
        for t in read_threads:
            t.start()
        for t in app_threads:
            t.start()
        for t in app_threads:
            t.join()
        appenders_done.set()
        for t in read_threads:
            t.join()
        if errors:
            raise errors[0]
        return

    raise ValueError(f"unsupported workload {workload!r}")
