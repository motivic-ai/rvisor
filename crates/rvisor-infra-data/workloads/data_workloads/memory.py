"""Thread-safe in-process reference adapter and fault-injecting variants.

`MemoryAdapter` implements every port in `ports.py` with linearizable semantics.
`FaultyMemoryAdapter` injects one targeted correctness violation at a time for
checker self-tests.
"""

from __future__ import annotations

from collections import deque
import secrets
import struct
import threading
import time
from typing import Sequence

from .ports import (
    CAP_COUNTER,
    CAP_DICT,
    CAP_DICT_CAS,
    CAP_FUTURE,
    CAP_LOCK,
    CAP_QUEUE,
    CAP_RING,
    Rejected,
    RingLagged,
)

FAULT_DROP_ACKED_QUEUE_ITEM = "drop_acked_queue_item"
FAULT_DUPLICATE_QUEUE_DELIVERY = "duplicate_queue_delivery"
FAULT_QUEUE_WRONG_QUEUE_DELIVERY = "queue_wrong_queue_delivery"
FAULT_LOSE_ACKED_COUNTER_ADD = "lose_acked_counter_add"
FAULT_ACCEPT_STALE_FENCING_TOKEN = "accept_stale_fencing_token"
FAULT_DICT_UNWRITTEN_VALUE = "dict_unwritten_value"
FAULT_DICT_NON_MONOTONIC_READ = "dict_non_monotonic_read"
FAULT_RING_SKIP_SEQ = "ring_skip_seq"
FAULT_RING_REPEAT_SEQ = "ring_repeat_seq"
FAULT_LOCK_DUPLICATE_TOKEN = "lock_duplicate_token"

ALL_FAULTS: frozenset[str] = frozenset(
    {
        FAULT_DROP_ACKED_QUEUE_ITEM,
        FAULT_DUPLICATE_QUEUE_DELIVERY,
        FAULT_QUEUE_WRONG_QUEUE_DELIVERY,
        FAULT_LOSE_ACKED_COUNTER_ADD,
        FAULT_ACCEPT_STALE_FENCING_TOKEN,
        FAULT_DICT_UNWRITTEN_VALUE,
        FAULT_DICT_NON_MONOTONIC_READ,
        FAULT_RING_SKIP_SEQ,
        FAULT_RING_REPEAT_SEQ,
        FAULT_LOCK_DUPLICATE_TOKEN,
    }
)


class _FaultState:
    def __init__(self, fault: str | None) -> None:
        self.fault = fault
        self._lock = threading.Lock()
        self._fired = False
        self._ops = 0

    def should_fire_once(self, target_fault: str, *, after_ops: int = 1) -> bool:
        if self.fault != target_fault:
            return False
        with self._lock:
            self._ops += 1
            if not self._fired and self._ops >= after_ops:
                self._fired = True
                return True
            return False

    def is_active(self, target_fault: str) -> bool:
        return self.fault == target_fault


class _MemoryDict:
    def __init__(self, fault_state: _FaultState) -> None:
        self._lock = threading.Lock()
        self._data: dict[str, tuple[bytes, int]] = {}
        self._history: dict[str, list[bytes]] = {}
        self._next_version = 1
        self._fault = fault_state

    def put(self, key: str, value: bytes) -> None:
        raw = bytes(value)
        with self._lock:
            ver = self._next_version
            self._next_version += 1
            self._data[key] = (raw, ver)
            if self._fault.is_active(FAULT_DICT_NON_MONOTONIC_READ):
                hist = self._history.setdefault(key, [])
                hist.append(raw)
                del hist[:-4]

    def get(self, key: str) -> bytes | None:
        with self._lock:
            entry = self._data.get(key)
            if entry is None:
                return None
            if self._fault.should_fire_once(FAULT_DICT_UNWRITTEN_VALUE, after_ops=2):
                return struct.pack("<Q", 999_999_999) + entry[0][8:]
            if self._fault.is_active(FAULT_DICT_NON_MONOTONIC_READ):
                hist = self._history.get(key)
                if hist and len(hist) >= 2 and self._fault.should_fire_once(
                    FAULT_DICT_NON_MONOTONIC_READ, after_ops=3
                ):
                    return hist[0]
            return entry[0]

    def get_versioned(self, key: str) -> tuple[bytes, int] | None:
        with self._lock:
            return self._data.get(key)

    def cas(self, key: str, expected_version: int, value: bytes) -> tuple[bool, int]:
        raw = bytes(value)
        with self._lock:
            entry = self._data.get(key)
            cur_ver = 0 if entry is None else entry[1]
            if cur_ver != expected_version and not self._fault.is_active(
                FAULT_ACCEPT_STALE_FENCING_TOKEN
            ):
                return False, cur_ver
            ver = self._next_version
            self._next_version += 1
            self._data[key] = (raw, ver)
            return True, ver


class _MemoryQueue:
    def __init__(
        self,
        name: str,
        fault_state: _FaultState,
        sibling_lookup: tuple[threading.Lock, dict[str, _MemoryQueue]],
    ) -> None:
        self._name = name
        self._cond = threading.Condition()
        self._items: deque[bytes] = deque()
        self._fault = fault_state
        self._reg_lock, self._queues = sibling_lookup

    def _other_queue(self) -> _MemoryQueue | None:
        with self._reg_lock:
            for qname, qobj in self._queues.items():
                if qname != self._name:
                    return qobj
        return None

    def put(self, item: bytes) -> None:
        self.put_many([item])

    def put_many(self, items: Sequence[bytes]) -> None:
        raw_items = [bytes(x) for x in items]
        if not raw_items:
            return
        misrouted: list[tuple[_MemoryQueue, bytes]] = []
        keep: list[bytes] = []
        for raw in raw_items:
            if self._fault.is_active(FAULT_QUEUE_WRONG_QUEUE_DELIVERY):
                other = self._other_queue()
                if other is not None and self._fault.should_fire_once(
                    FAULT_QUEUE_WRONG_QUEUE_DELIVERY, after_ops=2
                ):
                    misrouted.append((other, raw))
                    continue
            keep.append(raw)
        for other, raw in misrouted:
            with other._cond:
                other._items.append(raw)
                other._cond.notify()
        if keep:
            with self._cond:
                for raw in keep:
                    if not self._fault.should_fire_once(FAULT_DROP_ACKED_QUEUE_ITEM, after_ops=2):
                        self._items.append(raw)
                self._cond.notify_all()

    def get(self, timeout: float = 0.0) -> bytes | None:
        batch = self.get_many(1, timeout=timeout)
        return batch[0] if batch else None

    def get_many(self, n: int, timeout: float = 0.0) -> list[bytes]:
        if n <= 0:
            return []
        deadline = None if timeout <= 0.0 else (time.monotonic() + timeout)
        with self._cond:
            while not self._items:
                if deadline is None:
                    return []
                rem = deadline - time.monotonic()
                if rem <= 0.0:
                    return []
                self._cond.wait(timeout=rem)
            out: list[bytes] = []
            while self._items and len(out) < n:
                if self._fault.should_fire_once(FAULT_DUPLICATE_QUEUE_DELIVERY, after_ops=2):
                    out.append(self._items[0])
                else:
                    out.append(self._items.popleft())
            return out


class _MemoryFuture:
    def __init__(self) -> None:
        self._cond = threading.Condition()
        self._value: bytes | None = None

    def resolve(self, value: bytes) -> None:
        with self._cond:
            if self._value is not None:
                raise Rejected("future already resolved")
            self._value = bytes(value)
            self._cond.notify_all()

    def wait(self, timeout: float) -> bytes | None:
        with self._cond:
            self._cond.wait_for(lambda: self._value is not None, timeout=timeout)
            return self._value


class _MemoryFutureReader:
    def __init__(self, future: _MemoryFuture) -> None:
        self._future = future

    def wait(self, timeout: float) -> bytes | None:
        return self._future.wait(timeout)


class _MemoryCounter:
    def __init__(self, fault_state: _FaultState) -> None:
        self._lock = threading.Lock()
        self._value = 0
        self._fault = fault_state

    def add(self, delta: int) -> int:
        with self._lock:
            if self._fault.should_fire_once(FAULT_LOSE_ACKED_COUNTER_ADD, after_ops=2):
                return self._value + int(delta)
            self._value += int(delta)
            return self._value

    def get(self) -> int:
        with self._lock:
            return self._value


class _MemoryLockState:
    def __init__(self, fault_state: _FaultState) -> None:
        self._cond = threading.Condition()
        self._holder: str | None = None
        self._token = 0
        self._expires_at = 0.0
        self._next_token = 0
        self._fault = fault_state

    def _clear_if_expired_locked(self, now: float) -> None:
        if self._holder is not None and now >= self._expires_at:
            self._holder = None

    def acquire(self, holder_id: str, ttl: float, timeout: float) -> int | None:
        if ttl <= 0.0:
            raise ValueError("ttl must be > 0")
        deadline = time.monotonic() + max(0.0, timeout)
        with self._cond:
            while True:
                now = time.monotonic()
                self._clear_if_expired_locked(now)
                if self._holder is None:
                    if not (
                        self._next_token >= 1
                        and self._fault.should_fire_once(FAULT_LOCK_DUPLICATE_TOKEN, after_ops=2)
                    ):
                        self._next_token += 1
                    self._holder = holder_id
                    self._token = self._next_token
                    self._expires_at = now + ttl
                    return self._token
                rem = deadline - now
                if rem <= 0.0:
                    return None
                self._cond.wait(timeout=min(rem, max(0.001, self._expires_at - now)))

    def check(self, holder_id: str, token: int) -> bool:
        with self._cond:
            self._clear_if_expired_locked(time.monotonic())
            return self._holder == holder_id and self._token == token

    def release(self, holder_id: str, token: int) -> None:
        with self._cond:
            self._clear_if_expired_locked(time.monotonic())
            if self._holder == holder_id and self._token == token:
                self._holder = None
                self._cond.notify_all()


class _MemoryLockHandle:
    def __init__(self, state: _MemoryLockState, holder_id: str) -> None:
        self._state = state
        self._holder_id = holder_id
        self._lock = threading.Lock()
        self._token: int | None = None

    def acquire(self, ttl: float, timeout: float) -> int | None:
        tok = self._state.acquire(self._holder_id, ttl, timeout)
        if tok is not None:
            with self._lock:
                self._token = tok
        return tok

    def check(self) -> bool:
        with self._lock:
            tok = self._token
        return False if tok is None else self._state.check(self._holder_id, tok)

    def release(self) -> None:
        with self._lock:
            tok = self._token
            self._token = None
        if tok is not None:
            self._state.release(self._holder_id, tok)


class _MemoryRing:
    def __init__(self, capacity: int, fault_state: _FaultState) -> None:
        self._cond = threading.Condition()
        self._capacity = max(1, int(capacity))
        self._entries: deque[tuple[int, bytes]] = deque()
        self._earliest_seq = 0
        self._tail_seq = 0
        self._client_cursors: dict[str, int] = {}
        self._server_cursors: dict[str, int] = {}
        self._fault = fault_state

    def reset_server_cursors(self) -> None:
        with self._cond:
            self._server_cursors.clear()

    def append(self, item: bytes) -> int:
        raw = bytes(item)
        with self._cond:
            if self._tail_seq >= 1 and self._fault.should_fire_once(FAULT_RING_SKIP_SEQ, after_ops=2):
                self._tail_seq += 1
            if self._tail_seq >= 1 and self._fault.should_fire_once(FAULT_RING_REPEAT_SEQ, after_ops=2):
                seq = self._tail_seq - 1
            else:
                seq = self._tail_seq
                self._tail_seq += 1
            self._entries.append((seq, raw))
            while len(self._entries) > self._capacity:
                self._entries.popleft()
            if self._entries:
                self._earliest_seq = self._entries[0][0]
            self._cond.notify_all()
            return seq

    def read(
        self,
        reader: str,
        max_items: int,
        timeout: float = 0.0,
        *,
        server_cursor: bool = False,
    ) -> list[tuple[int, bytes]]:
        deadline = None if timeout <= 0.0 else (time.monotonic() + timeout)
        cursors = self._server_cursors if server_cursor else self._client_cursors
        with self._cond:
            while True:
                limit = max(1, int(max_items)) if max_items > 0 else len(self._entries) or 1
                cur = cursors.get(reader, self._earliest_seq)
                if cur < self._earliest_seq:
                    raise RingLagged(
                        requested_seq=cur, earliest_seq=self._earliest_seq, tail_seq=self._tail_seq
                    )
                out = [(seq, payload) for seq, payload in self._entries if seq >= cur][:limit]
                if out:
                    cursors[reader] = out[-1][0] + 1
                    return out
                if deadline is None:
                    return []
                rem = deadline - time.monotonic()
                if rem <= 0.0:
                    return []
                self._cond.wait(timeout=rem)

    def seek_earliest(self, reader: str) -> int:
        with self._cond:
            self._client_cursors[reader] = self._earliest_seq
            self._server_cursors[reader] = self._earliest_seq
            return self._earliest_seq


class MemoryAdapter:
    """Thread-safe in-process reference `Adapter`."""

    def __init__(
        self,
        *,
        name: str = "memory",
        consistency: str = "linearizable",
        durability: str = "memory",
        ring_capacity: int = 65536,
        _fault_state: _FaultState | None = None,
    ) -> None:
        self.name = name
        self._consistency = consistency
        self._durability = durability
        self._ring_capacity = max(1, int(ring_capacity))
        self._fault = _fault_state if _fault_state is not None else _FaultState(None)
        self._lock = threading.Lock()
        self._dicts: dict[str, _MemoryDict] = {}
        self._queues: dict[str, _MemoryQueue] = {}
        self._counters: dict[str, _MemoryCounter] = {}
        self._locks: dict[str, _MemoryLockState] = {}
        self._futures: dict[bytes, _MemoryFuture] = {}
        self._rings: dict[str, _MemoryRing] = {}

    def capabilities(self) -> frozenset[str]:
        return frozenset({CAP_DICT, CAP_DICT_CAS, CAP_QUEUE, CAP_COUNTER, CAP_LOCK, CAP_RING, CAP_FUTURE})

    def labels(self) -> dict[str, str]:
        return {"runtime": "memory", "consistency": self._consistency, "durability": self._durability}

    def open_dict(self, name: str) -> _MemoryDict:
        with self._lock:
            return self._dicts.setdefault(name, _MemoryDict(self._fault))

    def open_queue(self, name: str) -> _MemoryQueue:
        with self._lock:
            if name not in self._queues:
                self._queues[name] = _MemoryQueue(name, self._fault, (self._lock, self._queues))
            return self._queues[name]

    def open_counter(self, name: str) -> _MemoryCounter:
        with self._lock:
            return self._counters.setdefault(name, _MemoryCounter(self._fault))

    def create_future(self) -> tuple[bytes, _MemoryFuture]:
        with self._lock:
            handle = secrets.token_bytes(16)
            self._futures[handle] = future = _MemoryFuture()
            return handle, future

    def open_future(self, handle: bytes) -> _MemoryFutureReader:
        with self._lock:
            try:
                return _MemoryFutureReader(self._futures[handle])
            except KeyError:
                raise Rejected("unknown future handle") from None

    def open_lock(self, name: str) -> _MemoryLockHandle:
        with self._lock:
            state = self._locks.setdefault(name, _MemoryLockState(self._fault))
        return _MemoryLockHandle(state, f"mem-holder-{secrets.token_hex(8)}")

    def open_ring(self, name: str) -> _MemoryRing:
        with self._lock:
            if name not in self._rings:
                self._rings[name] = _MemoryRing(self._ring_capacity, self._fault)
            return self._rings[name]

    def reset_ring_cursors(self) -> None:
        """Drop server-side ring cursors on all open rings (simulates Raft failover)."""
        with self._lock:
            rings = list(self._rings.values())
        for ring in rings:
            ring.reset_server_cursors()

    def close(self) -> None:
        pass


class FaultyMemoryAdapter(MemoryAdapter):
    """Reference adapter with one targeted fault injected for checker tests."""

    def __init__(self, fault: str, **kwargs: object) -> None:
        if fault not in ALL_FAULTS:
            raise ValueError(f"unknown fault {fault!r} (known: {sorted(ALL_FAULTS)})")
        super().__init__(name=f"memory-fault-{fault}", _fault_state=_FaultState(fault), **kwargs)  # type: ignore[arg-type]
        self.fault = fault
