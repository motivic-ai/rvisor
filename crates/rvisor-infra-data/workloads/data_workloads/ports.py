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
    {CAP_DICT, CAP_DICT_CAS, CAP_QUEUE, CAP_COUNTER, CAP_LOCK, CAP_RING, CAP_FUTURE}
)

COMPARABLE_CAPABILITIES: frozenset[str] = frozenset({CAP_DICT, CAP_QUEUE})


class Rejected(Exception):
    """The operation definitely did not apply and is safe to retry.

    Examples: `NotLeader`, `Draining`, connection refused before any request
    bytes were sent, or an explicit server-side rejection that mutated nothing.
    """


class Ambiguous(Exception):
    """The operation may or may not have applied; callers must not blindly retry.

    For queue `get` / `get_many` implementations that separate claim and ack,
    `items` may carry the claimed payloads whose removal is ambiguous (`[]` when
    failure occurred before any removal could commit, or `None` when unknown).
    """

    def __init__(self, message: str = "", *, items: Sequence[bytes] | None = None) -> None:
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

    def put(self, key: str, value: bytes) -> None: ...
    def get(self, key: str) -> bytes | None: ...


@runtime_checkable
class VersionedDictPort(DictPort, Protocol):
    """Extension of `DictPort` advertised via capability `dict_cas`."""

    def get_versioned(self, key: str) -> tuple[bytes, int] | None: ...
    def cas(self, key: str, expected_version: int, value: bytes) -> tuple[bool, int]: ...


@runtime_checkable
class QueuePort(Protocol):
    """Comparable FIFO-like work queue port where returned items are removed."""

    def put(self, item: bytes) -> None: ...
    def put_many(self, items: Sequence[bytes]) -> None: ...
    def get(self, timeout: float = 0.0) -> bytes | None: ...
    def get_many(self, n: int, timeout: float = 0.0) -> list[bytes]: ...


@runtime_checkable
class CounterPort(Protocol):
    """Atomic integer counter port (rvisor-only)."""

    def add(self, delta: int) -> int: ...
    def get(self) -> int: ...


@runtime_checkable
class LockPort(Protocol):
    """Lease-backed distributed lock handle with monotonic fencing tokens (rvisor-only).

    Each `Adapter.open_lock(name)` call returns an independent holder handle so
    concurrent callers contend with distinct holder identities.
    """

    def acquire(self, ttl: float, timeout: float) -> int | None: ...
    def check(self) -> bool: ...
    def release(self) -> None: ...


@runtime_checkable
class RingPort(Protocol):
    """Bounded append-log ring buffer with per-reader cursors (rvisor-only).

    Drivers using `RingReaderClient` should end every ring reader with `drain()`
    after all appenders have stopped so the checker can verify `ring_dropped_append`;
    a reader stopped without draining is simply not checked for dropped appends.
    """

    def append(self, item: bytes) -> int: ...

    def read(
        self,
        reader: str,
        max_items: int,
        timeout: float = 0.0,
        *,
        server_cursor: bool = False,
    ) -> list[tuple[int, bytes]]: ...

    def seek_earliest(self, reader: str) -> int: ...


@runtime_checkable
class Adapter(Protocol):
    """Comparable factory protocol (`dict` + `queue`) and metadata labels."""

    name: str

    def capabilities(self) -> frozenset[str]: ...
    def labels(self) -> dict[str, str]: ...
    def open_dict(self, name: str) -> DictPort: ...
    def open_queue(self, name: str) -> QueuePort: ...
    def close(self) -> None: ...


@runtime_checkable
class CounterAdapter(Adapter, Protocol):
    """Adapter extension advertising the `counter` capability."""

    def open_counter(self, name: str) -> CounterPort: ...


@runtime_checkable
class LockAdapter(Adapter, Protocol):
    """Adapter extension advertising the `lock` capability."""

    def open_lock(self, name: str) -> LockPort: ...


@runtime_checkable
class RingAdapter(Adapter, Protocol):
    """Adapter extension advertising the `ring` capability."""

    def open_ring(self, name: str) -> RingPort: ...


class FutureControlPort(Protocol):
    def resolve(self, value: bytes) -> None: ...


class FutureWaitPort(Protocol):
    """None means the wait timed out. Only a zero-timeout read confirms service-side pending."""

    def wait(self, timeout: float) -> bytes | None: ...


@runtime_checkable
class FutureAdapter(Adapter, Protocol):
    """The resolver exports only the read handle to other processes."""

    def create_future(self) -> tuple[bytes, FutureControlPort]: ...
    def open_future(self, handle: bytes) -> FutureWaitPort: ...


@runtime_checkable
class FullAdapter(CounterAdapter, LockAdapter, RingAdapter, FutureAdapter, Protocol):
    """Adapter implementing both comparable and rvisor-only primitive ports."""
