"""Thin adapter protocols and outcome exceptions for data-primitive workloads.

Workload bodies depend only on these protocols so the same workload definitions
and correctness checker run against in-process reference adapters, `rvisor`,
and external comparators such as Modal.
"""

from __future__ import annotations

from typing import Protocol, Sequence, runtime_checkable

CAP_DICT = "dict"
CAP_DICT_CAS = "dict_cas"
CAP_QUEUE = "queue"
CAP_COUNTER = "counter"
CAP_LOCK = "lock"
CAP_RING = "ring"
CAP_FUTURE = "future"

ALL_CAPABILITIES: frozenset[str] = frozenset(
    {
        CAP_DICT,
        CAP_DICT_CAS,
        CAP_QUEUE,
        CAP_COUNTER,
        CAP_LOCK,
        CAP_RING,
        CAP_FUTURE,
    }
)

COMPARABLE_CAPABILITIES: frozenset[str] = frozenset({CAP_DICT, CAP_QUEUE})


class Rejected(Exception):
    """The operation definitely did not apply and is safe to retry.

    Examples: `NotLeader`, `Draining`, connection refused before any request
    bytes were sent, or an explicit server-side rejection that mutated nothing.
    """


class Ambiguous(Exception):
    """The operation may or may not have applied; callers must not blindly retry.

    Examples: timeout or connection loss after a request may have been sent.
    For queue `get` / `get_many` implementations that separate claim and ack,
    `items` may carry the claimed payloads whose removal is ambiguous (`[]` when
    the failure occurred before any removal could commit, or `None` when the
    potentially removed item(s) are unknown).
    """

    def __init__(
        self,
        message: str = "",
        *,
        items: Sequence[bytes] | None = None,
    ) -> None:
        super().__init__(message)
        self.items: list[bytes] | None = None if items is None else [bytes(x) for x in items]


class RingLagged(Exception):
    """A ring reader's cursor fell behind the earliest retained sequence number."""

    def __init__(
        self,
        message: str = "ring reader lagged behind earliest retained sequence",
        *,
        requested_seq: int | None = None,
        earliest_seq: int | None = None,
        tail_seq: int | None = None,
    ) -> None:
        super().__init__(message)
        self.requested_seq = requested_seq
        self.earliest_seq = earliest_seq
        self.tail_seq = tail_seq


@runtime_checkable
class DictPort(Protocol):
    """Comparable minimal key-value store port (1 call per method on Modal/rvisor)."""

    def put(self, key: str, value: bytes) -> None:
        """Write `value` at `key`."""
        ...

    def get(self, key: str) -> bytes | None:
        """Return current value at `key`, or `None` if absent."""
        ...


@runtime_checkable
class VersionedDictPort(DictPort, Protocol):
    """Extension of `DictPort` advertised via capability `dict_cas`."""

    def get_versioned(self, key: str) -> tuple[bytes, int] | None:
        """Return `(value, version)` for `key` (positive `version`), or `None` if absent."""
        ...

    def cas(self, key: str, expected_version: int, value: bytes) -> tuple[bool, int]:
        """Atomically write `value` iff `key`'s current version equals `expected_version`.

        `expected_version == 0` requires `key` to be absent.
        Returns `(True, new_version)` on swap, or `(False, current_version_or_0)` on mismatch.
        """
        ...


@runtime_checkable
class QueuePort(Protocol):
    """Comparable FIFO-like work queue port where returned items are removed."""

    def put(self, item: bytes) -> None:
        """Enqueue a single item."""
        ...

    def put_many(self, items: Sequence[bytes]) -> None:
        """Enqueue a batch of items."""
        ...

    def get(self, timeout: float = 0.0) -> bytes | None:
        """Remove and return one item, or `None` if empty after `timeout` seconds."""
        ...

    def get_many(self, n: int, timeout: float = 0.0) -> list[bytes]:
        """Remove and return up to `n` items, waiting up to `timeout` seconds."""
        ...


@runtime_checkable
class CounterPort(Protocol):
    """Atomic integer counter port (rvisor-only)."""

    def add(self, delta: int) -> int:
        """Add `delta` and return the resulting counter value."""
        ...

    def get(self) -> int:
        """Return the current counter value."""
        ...


@runtime_checkable
class LockPort(Protocol):
    """Lease-backed distributed lock handle with monotonic fencing tokens (rvisor-only).

    Each `Adapter.open_lock(name)` call returns an independent holder handle so
    concurrent callers contend with distinct holder identities.
    """

    def acquire(self, ttl: float, timeout: float) -> int | None:
        """Acquire the lock for `ttl` seconds, waiting up to `timeout` seconds.

        Returns the granted monotonic fencing token (`int`), or `None` if the lock
        remained contended past `timeout`.
        """
        ...

    def check(self) -> bool:
        """Return `True` if this handle's active lease is still held, else `False`."""
        ...

    def release(self) -> None:
        """Release this handle's active lease (no-op if already expired or taken)."""
        ...


@runtime_checkable
class RingPort(Protocol):
    """Bounded append-log ring buffer with per-reader cursors (rvisor-only)."""

    def append(self, item: bytes) -> int:
        """Append `item` and return its assigned sequence number."""
        ...

    def read(self, reader: str, max_items: int) -> list[tuple[int, bytes]]:
        """Read up to `max_items` `(seq, payload)` pairs for `reader`.

        Raises `RingLagged` if `reader`'s cursor fell behind `earliest_seq`.
        """
        ...

    def seek_earliest(self, reader: str) -> int:
        """Advance `reader`'s cursor to the earliest retained sequence and return it."""
        ...


@runtime_checkable
class Adapter(Protocol):
    """Factory for data primitive ports and metadata labels."""

    name: str

    def capabilities(self) -> frozenset[str]:
        """Return the subset of capabilities supported by this adapter."""
        ...

    def labels(self) -> dict[str, str]:
        """Return key/value labels (`runtime`, `consistency`, `durability`, ...)."""
        ...

    def open_dict(self, name: str) -> DictPort:
        """Open or create a named Dict.

        Adapters advertising `dict_cas` must return an object implementing
        `VersionedDictPort`.
        """
        ...

    def open_queue(self, name: str) -> QueuePort:
        """Open or create a named Queue."""
        ...

    def open_counter(self, name: str) -> CounterPort:
        """Open or create a named Counter."""
        ...

    def open_lock(self, name: str) -> LockPort:
        """Open or create a named Lock handle with a distinct holder identity."""
        ...

    def open_ring(self, name: str) -> RingPort:
        """Open or create a named Ring."""
        ...

    def close(self) -> None:
        """Release any underlying network or client resources."""
        ...
