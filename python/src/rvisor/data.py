"""Modal-style Python SDK data primitives over binary `RVDT` v2.

Primitives:
- `Ring`: bounded append-log ring buffer with per-reader cursors & lag detection.
- `Queue`: work queue with single-reader fast path or competing-consumer ack/nack.
- `Dict`: key-value store with regional (CRDT) or global (serializable) consistency,
  batch ops, CAS, prefix key listing, and optimistic versioned transactions.
- `Counter`: regional CRDT or global bounded/CAS counter.
- `Lock`, `RLock`, `RWLock`: distributed lease-backed locks with monotonic fencing tokens
  and `check()` -> `LockExpiredError` / `LockTakenError`.
- `Future`: write-once distributed promise returning `(FutureHandle, FutureControl)` with
  sync `get()`, non-blocking `poll()`, native `asyncio` `await handle`, serialization, and
  at-least-once fanout `subscribe()` / `ack()`.
"""

from __future__ import annotations

from collections.abc import Mapping as _AbcMapping
from dataclasses import dataclass
import math
import os
import pickle
import secrets
import threading
import time
from typing import Any, Callable, Generator, Iterator, Mapping, Sequence

from .data_client import (
    BufReader,
    BufWriter,
    Consistency,
    DICT_TX_OP_DELETE,
    DICT_TX_OP_PUT,
    DataClient,
    DictKeysPage,
    LockMode,
    MAX_LONG_POLL_WAIT_MS,
    OBJ_FLAG_SINGLE_READER,
    ObjectKind,
    QueuePutResult,
    QueueStats,
    RING_FROM_CURSOR,
    RING_SEEK_EARLIEST,
    RING_SEEK_TAIL,
    RingAppendResult,
    RingSeekResult,
    RingStats,
    _parse_data_endpoint,
    async_future_await,
    resolve_data_url,
)
from .errors import (
    DataError,
    FutureError,
    LockContendedError,
    LockExpiredError,
    LockNotHeldError,
    LockTakenError,
    RvisorError,
    RvisorTimeoutError,
    TransportError,
    TxConflictError,
)


# ---------------------------------------------------------------------------
# Active App.run() Frame Hook & Default DataClient Cache
# ---------------------------------------------------------------------------

_ACTIVE_FRAME_GETTER: Callable[[], Any] | None = None


def _register_active_frame_getter(getter: Callable[[], Any]) -> None:
    global _ACTIVE_FRAME_GETTER
    _ACTIVE_FRAME_GETTER = getter


def _get_active_frame() -> Any:
    return _ACTIVE_FRAME_GETTER() if _ACTIVE_FRAME_GETTER is not None else None


_DEFAULT_DATA_CLIENT_LOCK = threading.Lock()
_DEFAULT_DATA_CLIENTS: dict[str, DataClient] = {}


def _get_cached_data_client(data_url: str | None = None) -> DataClient:
    resolved = resolve_data_url(data_url)
    canonical = _parse_data_endpoint(resolved).canonical
    with _DEFAULT_DATA_CLIENT_LOCK:
        existing = _DEFAULT_DATA_CLIENTS.get(canonical)
        if existing is not None and not existing.closed:
            return existing
        new_client = DataClient(url=canonical)
        _DEFAULT_DATA_CLIENTS[canonical] = new_client
        return new_client


def get_default_data_client(
    *,
    data_client: DataClient | None = None,
    data_url: str | None = None,
    app: Any = None,
    _use_active_frame: bool = True,
) -> DataClient:
    """Return an explicit, active-frame, or lazily-cached process-wide `DataClient`."""
    if data_client is not None:
        return data_client

    if _use_active_frame and data_url is None:
        frame = _get_active_frame()
        if frame is not None and (app is None or frame.app is app):
            return frame.get_data_client()

    explicit_url = data_url if data_url is not None else (app._data_url if app is not None else None)
    return _get_cached_data_client(explicit_url)


def reset_default_data_client() -> None:
    """Close and clear all cached process-wide default `DataClient` instances."""
    with _DEFAULT_DATA_CLIENT_LOCK:
        clients = list(_DEFAULT_DATA_CLIENTS.values())
        _DEFAULT_DATA_CLIENTS.clear()
    for client in clients:
        client.close()


def _resolve_context(
    *,
    name: str | None,
    namespace: str | None,
    app: Any,
    data_client: DataClient | None,
    data_url: str | None,
) -> tuple[DataClient, str, str, int]:
    """Resolve `(client, namespace, wire_name, session_id)` for constructing a data primitive."""
    wire_name = "" if name is None else str(name)
    ephemeral = wire_name == ""

    frame = _get_active_frame()
    matching_frame = frame if (frame is not None and (app is None or frame.app is app)) else None

    if namespace is not None:
        resolved_ns = str(namespace)
    elif app is not None:
        resolved_ns = str(app.name)
    elif matching_frame is not None:
        resolved_ns = str(matching_frame.app.name)
    else:
        resolved_ns = "default"

    if matching_frame is not None:
        if data_client is None and data_url is None:
            client, session_id = matching_frame.get_data_client_and_session(
                need_session=ephemeral,
            )
            return client, resolved_ns, wire_name, session_id
        client = get_default_data_client(
            data_client=data_client,
            data_url=data_url,
            app=app,
        )
        session_id = matching_frame.get_session_for_client(client) if ephemeral else 0
        return client, resolved_ns, wire_name, session_id

    client = get_default_data_client(
        data_client=data_client,
        data_url=data_url,
        app=app,
    )
    return client, resolved_ns, wire_name, 0


# ---------------------------------------------------------------------------
# Codecs & Helpers
# ---------------------------------------------------------------------------


class _AbsentSentinel:
    def __repr__(self) -> str:
        return "ABSENT"


ABSENT = _AbsentSentinel()


def _validate_codec(codec: str) -> str:
    norm = str(codec).strip().lower()
    if norm not in ("pickle", "bytes"):
        raise ValueError(f"unsupported codec {codec!r} (expected 'pickle' or 'bytes')")
    return norm


def _encode_value(value: Any, codec: str) -> bytes:
    if codec == "bytes":
        if isinstance(value, bytes):
            return value
        if isinstance(value, bytearray):
            return bytes(value)
        if isinstance(value, memoryview):
            return value.tobytes()
        raise TypeError(
            f"codec='bytes' requires bytes, bytearray, or memoryview, got {type(value).__name__}"
        )
    return pickle.dumps(value, protocol=pickle.HIGHEST_PROTOCOL)


def _decode_value(raw: bytes, codec: str) -> Any:
    if codec == "bytes":
        return raw
    return pickle.loads(raw)


def _encode_key(key: bytes | bytearray | memoryview | str) -> bytes:
    if isinstance(key, bytes):
        return key
    if isinstance(key, str):
        return key.encode("utf-8")
    if isinstance(key, bytearray):
        return bytes(key)
    if isinstance(key, memoryview):
        return key.tobytes()
    raise TypeError(f"Dict key must be str or bytes-like, got {type(key).__name__}")


def _decode_key(raw: bytes | str) -> str | bytes:
    if isinstance(raw, str):
        return raw
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw


def _seconds_to_ms(value: float, *, allow_zero: bool = False, label: str = "duration") -> int:
    if isinstance(value, bool):
        raise ValueError(f"{label} must be a finite number, got {value!r}")
    secs = float(value)
    if not math.isfinite(secs):
        raise ValueError(f"{label} must be finite, got {value!r}")
    if allow_zero:
        if secs < 0.0:
            raise ValueError(f"{label} must be >= 0, got {value!r}")
        if secs == 0.0:
            return 0
    else:
        if secs <= 0.0:
            raise ValueError(f"{label} must be > 0, got {value!r}")
    return max(1, int(round(secs * 1000.0)))


def _make_unique_id(prefix: str) -> str:
    return f"{prefix}-{os.getpid()}-{secrets.token_hex(8)}"


# ---------------------------------------------------------------------------
# Shared Base Class
# ---------------------------------------------------------------------------


class _DataObject:
    """Common handle metadata and lifecycle methods for server-backed data objects."""

    def __init__(
        self,
        *,
        client: DataClient,
        object_id: int,
        kind: ObjectKind,
        namespace: str,
        name: str | None,
        consistency: Consistency,
        durable: bool,
        codec: str = "pickle",
    ) -> None:
        self._client = client
        self._object_id = int(object_id)
        self._kind = kind
        self._namespace = namespace
        self._name = name if name else None
        self._ephemeral = self._name is None
        self._consistency = consistency
        self._durable = bool(durable)
        self._codec = codec

    @property
    def object_id(self) -> int:
        return self._object_id

    @property
    def name(self) -> str | None:
        return self._name

    @property
    def namespace(self) -> str:
        return self._namespace

    @property
    def ephemeral(self) -> bool:
        return self._ephemeral

    @property
    def consistency(self) -> str:
        return self._consistency.label

    @property
    def durable(self) -> bool:
        return self._durable

    @property
    def codec(self) -> str:
        return self._codec

    def _effective_durable(self, durable: bool | None) -> bool:
        return self._durable if durable is None else bool(durable)

    def destroy(self) -> bool:
        """Delete this object on the data server."""
        return self._client.delete_object(self._object_id)

    def delete(self) -> bool:
        """Delete this object on the data server."""
        return self.destroy()

    def __enter__(self) -> Any:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if not self._ephemeral:
            return
        try:
            self.destroy()
        except DataError as err:
            # Already reaped (NotFound = 3) is harmless.
            if err.status_code != 3 and exc_type is None:
                raise
        except RvisorError:
            if exc_type is None:
                raise


# ---------------------------------------------------------------------------
# 1. Ring
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class RingEntry:
    """Single sequenced entry fetched from a `Ring`."""

    seq: int
    value: Any
    raw: bytes


class Ring(_DataObject):
    """Bounded append-log ring buffer with independent per-reader cursors."""

    def __init__(
        self,
        name: str | None = None,
        *,
        namespace: str | None = None,
        capacity: int = 0,
        max_bytes: int = 0,
        durable: bool = False,
        consistency: str | Consistency = "regional",
        home_region: str = "",
        codec: str = "pickle",
        reader: str | None = None,
        app: Any = None,
        data_client: DataClient | None = None,
        data_url: str | None = None,
    ) -> None:
        validated_codec = _validate_codec(codec)
        cons = Consistency.coerce(consistency)
        client, ns, wire_name, session_id = _resolve_context(
            name=name,
            namespace=namespace,
            app=app,
            data_client=data_client,
            data_url=data_url,
        )
        desc = client.create_or_open_object(
            ObjectKind.RING,
            namespace=ns,
            name=wire_name,
            session_id=session_id,
            consistency=cons,
            durable_default=durable,
            capacity=int(capacity),
            max_bytes=int(max_bytes),
            home_region=home_region,
        )
        super().__init__(
            client=client,
            object_id=desc.object_id,
            kind=ObjectKind.RING,
            namespace=ns,
            name=wire_name or None,
            consistency=desc.consistency,
            durable=durable,
            codec=validated_codec,
        )
        self._default_reader = reader if reader is not None else _make_unique_id("reader")

    @property
    def default_reader(self) -> str:
        return self._default_reader

    def append(self, item: Any, *, durable: bool | None = None) -> int:
        """Append a single item and return its assigned sequence number."""
        payload = _encode_value(item, self._codec)
        res = self._client.ring_append(
            self._object_id,
            [payload],
            durable=self._effective_durable(durable),
        )
        return res.first_seq

    def append_many(
        self,
        items: Sequence[Any],
        *,
        durable: bool | None = None,
    ) -> RingAppendResult:
        """Append a batch of items in one RPC and return `(first_seq, last_seq, tail_seq)`."""
        payloads = [_encode_value(item, self._codec) for item in items]
        return self._client.ring_append(
            self._object_id,
            payloads,
            durable=self._effective_durable(durable),
        )

    def read(
        self,
        *,
        reader: str | None = None,
        from_seq: int | None = None,
        max_items: int = 0,
        max_bytes: int = 0,
        timeout: float | None = 0.0,
    ) -> list[RingEntry]:
        """Fetch entries from `from_seq` (or server-stored `reader` cursor) up to tail.

        Supports immediate (`timeout=0.0`), bounded (`timeout > 0`), or indefinite
        blocking (`timeout=None`), chunking waits against `MAX_LONG_POLL_WAIT_MS`.
        Raises `RingLaggedError` if the requested cursor fell behind `earliest_seq`.
        """
        reader_id = self._default_reader if reader is None else str(reader)
        wire_from = RING_FROM_CURSOR if from_seq is None else int(from_seq)

        deadline: float | None = None
        if timeout is not None:
            total_ms = _seconds_to_ms(timeout, allow_zero=True, label="timeout")
            if total_ms == 0:
                fetched = self._client.ring_fetch(
                    self._object_id,
                    reader_id,
                    from_seq=wire_from,
                    max_items=int(max_items),
                    max_bytes=int(max_bytes),
                    wait_ms=0,
                )
                return [
                    RingEntry(
                        seq=seq,
                        value=_decode_value(raw, self._codec),
                        raw=raw,
                    )
                    for seq, raw in fetched.entries
                ]
            deadline = time.monotonic() + (total_ms / 1000.0)

        while True:
            if deadline is None:
                chunk_ms = MAX_LONG_POLL_WAIT_MS
            else:
                rem_s = deadline - time.monotonic()
                if rem_s <= 0.0:
                    return []
                chunk_ms = min(
                    MAX_LONG_POLL_WAIT_MS,
                    max(1, int(math.ceil(rem_s * 1000.0))),
                )
            fetched = self._client.ring_fetch(
                self._object_id,
                reader_id,
                from_seq=wire_from,
                max_items=int(max_items),
                max_bytes=int(max_bytes),
                wait_ms=chunk_ms,
            )
            if fetched.entries or (deadline is not None and time.monotonic() >= deadline):
                return [
                    RingEntry(
                        seq=seq,
                        value=_decode_value(raw, self._codec),
                        raw=raw,
                    )
                    for seq, raw in fetched.entries
                ]

    def seek(self, seq: int, *, reader: str | None = None) -> RingSeekResult:
        """Move `reader`'s cursor to `seq`."""
        reader_id = self._default_reader if reader is None else str(reader)
        return self._client.ring_seek(self._object_id, reader_id, int(seq))

    def seek_tail(self, *, reader: str | None = None) -> RingSeekResult:
        """Move `reader`'s cursor to the current tail."""
        reader_id = self._default_reader if reader is None else str(reader)
        return self._client.ring_seek(self._object_id, reader_id, RING_SEEK_TAIL)

    def seek_earliest(self, *, reader: str | None = None) -> RingSeekResult:
        """Move `reader`'s cursor to the earliest retained entry."""
        reader_id = self._default_reader if reader is None else str(reader)
        return self._client.ring_seek(self._object_id, reader_id, RING_SEEK_EARLIEST)

    def stats(self) -> RingStats:
        """Return retention and length statistics for this ring."""
        return self._client.ring_stats(self._object_id)

    def __len__(self) -> int:
        return self.stats().length

    def __repr__(self) -> str:
        return f"Ring(object_id={self._object_id}, name={self._name!r}, namespace={self._namespace!r})"


# ---------------------------------------------------------------------------
# 2. Queue
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class QueueMessage:
    """Message delivered by `Queue.get()` or `Queue.get_many()`."""

    delivery_id: int
    seq: int
    attempts: int
    value: Any
    raw: bytes
    _queue: Queue | None = None

    def ack(self) -> int:
        """Acknowledge this delivery."""
        if self._queue is None:
            raise ValueError("QueueMessage is detached from its Queue")
        return self._queue.ack(self.delivery_id)

    def nack(self) -> int:
        """Negatively acknowledge (requeue) this delivery."""
        if self._queue is None:
            raise ValueError("QueueMessage is detached from its Queue")
        return self._queue.nack(self.delivery_id)


class Queue(_DataObject):
    """High-throughput work queue with single-reader fast path or competing-consumer ack/nack."""

    def __init__(
        self,
        name: str | None = None,
        *,
        namespace: str | None = None,
        capacity: int = 0,
        max_bytes: int = 0,
        visibility_timeout: float = 30.0,
        single_reader: bool = False,
        auto_ack: bool = False,
        durable: bool = False,
        consistency: str | Consistency = "regional",
        home_region: str = "",
        codec: str = "pickle",
        consumer: str | None = None,
        app: Any = None,
        data_client: DataClient | None = None,
        data_url: str | None = None,
    ) -> None:
        validated_codec = _validate_codec(codec)
        cons = Consistency.coerce(consistency)
        ttl_ms = _seconds_to_ms(visibility_timeout, allow_zero=True, label="visibility_timeout")
        obj_flags = OBJ_FLAG_SINGLE_READER if single_reader else 0

        client, ns, wire_name, session_id = _resolve_context(
            name=name,
            namespace=namespace,
            app=app,
            data_client=data_client,
            data_url=data_url,
        )
        desc = client.create_or_open_object(
            ObjectKind.QUEUE,
            namespace=ns,
            name=wire_name,
            session_id=session_id,
            consistency=cons,
            durable_default=durable,
            capacity=int(capacity),
            max_bytes=int(max_bytes),
            ttl_ms=ttl_ms,
            obj_flags=obj_flags,
            home_region=home_region,
        )
        super().__init__(
            client=client,
            object_id=desc.object_id,
            kind=ObjectKind.QUEUE,
            namespace=ns,
            name=wire_name or None,
            consistency=desc.consistency,
            durable=durable,
            codec=validated_codec,
        )
        self._single_reader = bool(single_reader)
        self._auto_ack = bool(auto_ack)
        self._default_consumer = consumer if consumer is not None else _make_unique_id("consumer")

    @property
    def single_reader(self) -> bool:
        return self._single_reader

    def put(self, item: Any, *, durable: bool | None = None) -> int:
        """Enqueue a single item and return its sequence number."""
        payload = _encode_value(item, self._codec)
        res = self._client.queue_put(
            self._object_id,
            [payload],
            durable=self._effective_durable(durable),
        )
        return res.first_seq

    def put_many(
        self,
        items: Sequence[Any],
        *,
        durable: bool | None = None,
    ) -> QueuePutResult:
        """Enqueue a batch of items in one RPC."""
        payloads = [_encode_value(item, self._codec) for item in items]
        return self._client.queue_put(
            self._object_id,
            payloads,
            durable=self._effective_durable(durable),
        )

    def get(
        self,
        *,
        block: bool = True,
        timeout: float | None = None,
        visibility_timeout: float | None = None,
        auto_ack: bool | None = None,
        consumer: str | None = None,
    ) -> QueueMessage | None:
        """Claim a single item from the queue.

        Blocks by default (`block=True, timeout=None`). Pass `block=False` (or call
        `get_nowait()`) for an immediate non-blocking poll, or `timeout=<seconds>` for a
        bounded wait. Returns `None` if empty (when non-blocking) or timed out.
        """
        eff_timeout = 0.0 if not block else timeout
        msgs = self.get_many(
            1,
            timeout=eff_timeout,
            visibility_timeout=visibility_timeout,
            auto_ack=auto_ack,
            consumer=consumer,
        )
        return msgs[0] if msgs else None

    def get_nowait(
        self,
        *,
        visibility_timeout: float | None = None,
        auto_ack: bool | None = None,
        consumer: str | None = None,
    ) -> QueueMessage | None:
        """Immediately claim a single item from the queue without blocking, or return `None`."""
        return self.get(
            block=False,
            visibility_timeout=visibility_timeout,
            auto_ack=auto_ack,
            consumer=consumer,
        )

    def get_many(
        self,
        max_items: int = 64,
        *,
        timeout: float | None = 0.0,
        visibility_timeout: float | None = None,
        auto_ack: bool | None = None,
        consumer: str | None = None,
    ) -> list[QueueMessage]:
        """Claim up to `max_items` messages from the queue.

        Supports immediate (`timeout=0.0`), bounded (`timeout > 0`), or indefinite
        blocking (`timeout=None`), chunking waits against `MAX_LONG_POLL_WAIT_MS`.
        """
        consumer_id = self._default_consumer if consumer is None else str(consumer)
        vis_ms = (
            0
            if visibility_timeout is None
            else _seconds_to_ms(visibility_timeout, allow_zero=True, label="visibility_timeout")
        )
        eff_auto_ack = self._auto_ack if auto_ack is None else bool(auto_ack)

        deadline: float | None = None
        if timeout is not None:
            total_ms = _seconds_to_ms(timeout, allow_zero=True, label="timeout")
            if total_ms == 0:
                raw_msgs = self._client.queue_get(
                    self._object_id,
                    consumer_id,
                    max_items=int(max_items),
                    wait_ms=0,
                    visibility_timeout_ms=vis_ms,
                    auto_ack=eff_auto_ack,
                )
                return [
                    QueueMessage(
                        delivery_id=m.delivery_id,
                        seq=m.seq,
                        attempts=m.attempts,
                        value=_decode_value(m.payload, self._codec),
                        raw=m.payload,
                        _queue=self,
                    )
                    for m in raw_msgs
                ]
            deadline = time.monotonic() + (total_ms / 1000.0)

        while True:
            if deadline is None:
                chunk_ms = MAX_LONG_POLL_WAIT_MS
            else:
                rem_s = deadline - time.monotonic()
                if rem_s <= 0.0:
                    return []
                chunk_ms = min(
                    MAX_LONG_POLL_WAIT_MS,
                    max(1, int(math.ceil(rem_s * 1000.0))),
                )
            raw_msgs = self._client.queue_get(
                self._object_id,
                consumer_id,
                max_items=int(max_items),
                wait_ms=chunk_ms,
                visibility_timeout_ms=vis_ms,
                auto_ack=eff_auto_ack,
            )
            if raw_msgs or (deadline is not None and time.monotonic() >= deadline):
                return [
                    QueueMessage(
                        delivery_id=m.delivery_id,
                        seq=m.seq,
                        attempts=m.attempts,
                        value=_decode_value(m.payload, self._codec),
                        raw=m.payload,
                        _queue=self,
                    )
                    for m in raw_msgs
                ]

    def ack(self, *delivery_ids: int | QueueMessage) -> int:
        """Acknowledge one or more claimed delivery IDs (or `QueueMessage` objects)."""
        ids = [
            d.delivery_id if isinstance(d, QueueMessage) else int(d)
            for d in delivery_ids
        ]
        if not ids:
            return 0
        return self._client.queue_ack(self._object_id, ids)

    def nack(self, *delivery_ids: int | QueueMessage) -> int:
        """Negatively acknowledge (immediately requeue) one or more delivery IDs."""
        ids = [
            d.delivery_id if isinstance(d, QueueMessage) else int(d)
            for d in delivery_ids
        ]
        if not ids:
            return 0
        return self._client.queue_nack(self._object_id, ids)

    def stats(self) -> QueueStats:
        """Return queue depth and delivery statistics."""
        return self._client.queue_stats(self._object_id)

    def backlog(self) -> int:
        """Return total pending items (`queued + in_flight`)."""
        st = self.stats()
        return st.queued + st.in_flight

    def len(self) -> int:
        """Return total pending items (`queued + in_flight`)."""
        return self.backlog()

    def __len__(self) -> int:
        return self.backlog()

    def __repr__(self) -> str:
        return (
            f"Queue(object_id={self._object_id}, name={self._name!r}, "
            f"single_reader={self._single_reader})"
        )


# ---------------------------------------------------------------------------
# 3. Dict
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class DictEntry:
    """Versioned entry read from a `Dict`."""

    key: Any
    value: Any
    version: int
    raw: bytes


@dataclass(frozen=True)
class CasResult:
    """Result of `Dict.cas(...)`. Truthy iff `swapped` is True."""

    swapped: bool
    version: int
    current: Any = None
    present: bool = False

    def __bool__(self) -> bool:
        return self.swapped


@dataclass(frozen=True)
class DictTxPut:
    """Explicit put operation for `Dict.transaction(...)`."""

    key: bytes | str
    value: Any


@dataclass(frozen=True)
class DictTxDelete:
    """Explicit delete operation for `Dict.transaction(...)`."""

    key: bytes | str


class Dict(_DataObject):
    """Distributed key-value map supporting regional CRDT or global serializable consistency."""

    def __init__(
        self,
        name: str | None = None,
        *,
        namespace: str | None = None,
        consistency: str | Consistency = "regional",
        durable: bool = False,
        home_region: str = "",
        codec: str = "pickle",
        app: Any = None,
        data_client: DataClient | None = None,
        data_url: str | None = None,
    ) -> None:
        validated_codec = _validate_codec(codec)
        cons = Consistency.coerce(consistency)
        client, ns, wire_name, session_id = _resolve_context(
            name=name,
            namespace=namespace,
            app=app,
            data_client=data_client,
            data_url=data_url,
        )
        desc = client.create_or_open_object(
            ObjectKind.DICT,
            namespace=ns,
            name=wire_name,
            session_id=session_id,
            consistency=cons,
            durable_default=durable,
            home_region=home_region,
        )
        super().__init__(
            client=client,
            object_id=desc.object_id,
            kind=ObjectKind.DICT,
            namespace=ns,
            name=wire_name or None,
            consistency=desc.consistency,
            durable=durable,
            codec=validated_codec,
        )

    def get_entry(
        self,
        key: bytes | str,
        *,
        stale_ok: bool = False,
    ) -> DictEntry | None:
        """Fetch `(value, version)` for `key`, or `None` if absent."""
        entries = self._client.dict_get(
            self._object_id,
            [_encode_key(key)],
            stale_ok=stale_ok,
        )
        if not entries or not entries[0].present:
            return None
        e = entries[0]
        return DictEntry(
            key=key,
            value=_decode_value(e.value, self._codec),
            version=e.version,
            raw=e.value,
        )

    def version(self, key: bytes | str, *, stale_ok: bool = False) -> int:
        """Return the current version of `key`, or `0` if absent (matches `DictTx` semantics)."""
        entry = self.get_entry(key, stale_ok=stale_ok)
        return entry.version if entry is not None else 0

    def get(
        self,
        key: bytes | str,
        default: Any = None,
        *,
        stale_ok: bool = False,
    ) -> Any:
        """Return value for `key` if present, else `default`."""
        entry = self.get_entry(key, stale_ok=stale_ok)
        return entry.value if entry is not None else default

    def put(
        self,
        key: bytes | str,
        val: Any,
        *,
        durable: bool | None = None,
    ) -> int:
        """Set `key` to `val` and return the resulting version."""
        res = self._client.dict_put(
            self._object_id,
            [(_encode_key(key), _encode_value(val, self._codec))],
            durable=self._effective_durable(durable),
        )
        return res.version

    def get_many(
        self,
        keys: Sequence[bytes | bytearray | memoryview | str],
        *,
        stale_ok: bool = False,
    ) -> dict[Any, Any]:
        """Batch fetch multiple keys, returning a dict of present keys -> decoded values."""
        key_list = list(keys)
        if not key_list:
            return {}
        raw_keys = [_encode_key(k) for k in key_list]
        entries = self._client.dict_get(
            self._object_id,
            raw_keys,
            stale_ok=stale_ok,
        )
        if len(entries) != len(key_list):
            raise TransportError(
                f"RVDT DictGet response length mismatch: requested {len(key_list)} keys, "
                f"got {len(entries)} entries"
            )
        out: dict[Any, Any] = {}
        for orig_key, entry in zip(key_list, entries):
            if entry.present:
                if isinstance(orig_key, bytearray):
                    out_key: Any = bytes(orig_key)
                elif isinstance(orig_key, memoryview):
                    out_key = orig_key.tobytes()
                else:
                    out_key = orig_key
                out[out_key] = _decode_value(entry.value, self._codec)
        return out

    def put_many(
        self,
        mapping: Mapping[bytes | str, Any],
        *,
        durable: bool | None = None,
    ) -> int:
        """Batch write a mapping of key-value pairs and return the resulting version."""
        pairs = [
            (_encode_key(k), _encode_value(v, self._codec))
            for k, v in mapping.items()
        ]
        res = self._client.dict_put(
            self._object_id,
            pairs,
            durable=self._effective_durable(durable),
        )
        return res.version

    def delete_key(self, key: bytes | str, *, durable: bool | None = None) -> bool:
        """Delete a single key. Returns `True` if it existed."""
        res = self._client.dict_delete(
            self._object_id,
            [_encode_key(key)],
            durable=self._effective_durable(durable),
        )
        return res.deleted > 0

    def delete_many(
        self,
        keys: Sequence[bytes | str],
        *,
        durable: bool | None = None,
    ) -> int:
        """Delete multiple keys in one RPC and return the count deleted."""
        raw_keys = [_encode_key(k) for k in keys]
        if not raw_keys:
            return 0
        res = self._client.dict_delete(
            self._object_id,
            raw_keys,
            durable=self._effective_durable(durable),
        )
        return res.deleted

    def cas(
        self,
        key: bytes | str,
        expected: Any,
        new_value: Any,
        *,
        durable: bool | None = None,
    ) -> CasResult:
        """Compare-and-set `key`.

        Passing `expected=ABSENT` requires `key` to be absent.
        Passing `new_value=ABSENT` deletes `key` if `expected` matches.
        With `codec="pickle"`, `None` is a valid pickled Python value distinct from
        `ABSENT`. With `codec="bytes"`, `None` is accepted as an alias for `ABSENT`.
        """
        if self._codec == "bytes":
            exp_bytes = (
                None
                if (expected is ABSENT or expected is None)
                else _encode_value(expected, self._codec)
            )
            new_bytes = (
                None
                if (new_value is ABSENT or new_value is None)
                else _encode_value(new_value, self._codec)
            )
        else:
            exp_bytes = (
                None
                if expected is ABSENT
                else _encode_value(expected, self._codec)
            )
            new_bytes = (
                None
                if new_value is ABSENT
                else _encode_value(new_value, self._codec)
            )
        raw = self._client.dict_cas(
            self._object_id,
            _encode_key(key),
            exp_bytes,
            new_bytes,
            durable=self._effective_durable(durable),
        )
        if raw.current is not None:
            current_val = _decode_value(raw.current, self._codec)
            present = True
        else:
            current_val = None
            present = False
        return CasResult(
            swapped=raw.swapped,
            version=raw.version,
            current=current_val,
            present=present,
        )

    def keys_page(
        self,
        prefix: bytes | str = b"",
        limit: int = 1000,
        *,
        cursor: int = 0,
    ) -> DictKeysPage:
        """Fetch one paginated page of keys matching `prefix` (decoding UTF-8 keys to `str`)."""
        raw = self._client.dict_keys(
            self._object_id,
            prefix=_encode_key(prefix),
            cursor=int(cursor),
            limit=int(limit),
        )
        return DictKeysPage(
            keys=[_decode_key(k) for k in raw.keys],  # type: ignore[arg-type]
            next_cursor=raw.next_cursor,
            total_len=raw.total_len,
            done=raw.done,
        )

    def keys(
        self,
        prefix: bytes | str = b"",
        limit: int = 1000,
        *,
        cursor: int = 0,
    ) -> list[str | bytes]:
        """List keys matching `prefix` (up to `limit` keys), decoding UTF-8 keys to `str`."""
        return list(self.keys_page(prefix=prefix, limit=limit, cursor=cursor).keys)

    def __iter__(self) -> Iterator[str | bytes]:
        cursor = 0
        while True:
            page = self.keys_page(cursor=cursor, limit=1000)
            for raw_k in page.keys:
                yield _decode_key(raw_k)
            if page.done or not page.keys:
                break
            cursor = page.next_cursor

    def items(
        self,
        prefix: bytes | str = b"",
        limit: int = 1000,
        *,
        stale_ok: bool = False,
    ) -> list[tuple[str | bytes, Any]]:
        """Return `(key, value)` pairs matching `prefix` (up to `limit`)."""
        ks = self.keys(prefix=prefix, limit=limit)
        if not ks:
            return []
        fetched = self.get_many(ks, stale_ok=stale_ok)
        return [(k, fetched[k]) for k in ks if k in fetched]

    def values(
        self,
        prefix: bytes | str = b"",
        limit: int = 1000,
        *,
        stale_ok: bool = False,
    ) -> list[Any]:
        """Return values for keys matching `prefix` (up to `limit`)."""
        return [v for _, v in self.items(prefix=prefix, limit=limit, stale_ok=stale_ok)]

    def pop(
        self,
        key: bytes | str,
        *default: Any,
        durable: bool | None = None,
    ) -> Any:
        """Remove `key` and return its value; return `default` if absent, else raise `KeyError`."""
        if len(default) > 1:
            raise TypeError(f"pop expected at most 2 arguments, got {1 + len(default)}")
        entry = self.get_entry(key)
        if entry is None:
            if default:
                return default[0]
            raise KeyError(key)
        self.delete_key(key, durable=durable)
        return entry.value

    @classmethod
    def delete(  # type: ignore[override]
        cls,
        name: str,
        *,
        namespace: str | None = None,
        app: Any = None,
        data_client: DataClient | None = None,
        data_url: str | None = None,
    ) -> bool:
        """Delete a named `Dict` store on the data server (`Dict.delete(name)`)."""
        if not name or not str(name).strip():
            raise ValueError("Dict.delete requires a non-empty store name")
        client, ns, wire_name, _ = _resolve_context(
            name=name,
            namespace=namespace,
            app=app,
            data_client=data_client,
            data_url=data_url,
        )
        desc = client.create_or_open_object(
            ObjectKind.DICT,
            namespace=ns,
            name=wire_name,
            session_id=0,
            consistency=Consistency.REGIONAL,
            durable_default=False,
        )
        return client.delete_object(desc.object_id)

    def clear(self, *, durable: bool | None = None) -> int:
        """Remove all keys from this `Dict` and return the count cleared."""
        res = self._client.dict_clear(
            self._object_id,
            durable=self._effective_durable(durable),
        )
        return res.cleared

    def transaction(
        self,
        read_versions: Mapping[bytes | str, int] | Sequence[tuple[bytes | str, int]],
        writes: (
            Mapping[bytes | str, Any]
            | Sequence[DictTxPut | DictTxDelete | tuple[Any, ...]]
        ),
        *,
        durable: bool | None = None,
    ) -> int:
        """Execute an optimistic versioned transaction (`DictTx`).

        `read_versions`: mapping `{key: expected_version}` or sequence of `(key, expected_version)`
        (where `0` asserts the key must currently be absent).
        `writes`: mapping `{key: value}` (all puts), or sequence of `DictTxPut`, `DictTxDelete`,
        `("put", key, value)`, `(DICT_TX_OP_PUT, key, value)`,
        `("del"|"delete"|DICT_TX_OP_DELETE, key, None|ABSENT)`,
        `(DICT_TX_OP_DELETE, key)`, or `(key, value)` (always treated as a put, even
        when `key` is `"del"` or `"delete"`).

        Returns the committed `new_version`, or raises `TxConflictError` on version mismatch.
        """
        if isinstance(read_versions, Mapping):
            checks = [(_encode_key(k), int(v)) for k, v in read_versions.items()]
        else:
            checks = [(_encode_key(k), int(v)) for k, v in read_versions]

        wire_writes: list[tuple[int, bytes, bytes | None]] = []
        if isinstance(writes, Mapping):
            for k, v in writes.items():
                wire_writes.append(
                    (DICT_TX_OP_PUT, _encode_key(k), _encode_value(v, self._codec))
                )
        else:
            for op in writes:
                if isinstance(op, DictTxPut):
                    wire_writes.append(
                        (
                            DICT_TX_OP_PUT,
                            _encode_key(op.key),
                            _encode_value(op.value, self._codec),
                        )
                    )
                elif isinstance(op, DictTxDelete):
                    wire_writes.append((DICT_TX_OP_DELETE, _encode_key(op.key), None))
                elif isinstance(op, tuple):
                    if len(op) == 3 and (
                        op[0] == "put"
                        or (not isinstance(op[0], bool) and op[0] == DICT_TX_OP_PUT)
                    ):
                        wire_writes.append(
                            (
                                DICT_TX_OP_PUT,
                                _encode_key(op[1]),
                                _encode_value(op[2], self._codec),
                            )
                        )
                    elif (
                        len(op) == 3
                        and (
                            op[0] in ("del", "delete")
                            or (not isinstance(op[0], bool) and op[0] == DICT_TX_OP_DELETE)
                        )
                        and (op[2] is None or op[2] is ABSENT)
                    ):
                        wire_writes.append((DICT_TX_OP_DELETE, _encode_key(op[1]), None))
                    elif (
                        len(op) == 2
                        and not isinstance(op[0], bool)
                        and op[0] == DICT_TX_OP_DELETE
                    ):
                        wire_writes.append((DICT_TX_OP_DELETE, _encode_key(op[1]), None))
                    elif len(op) == 2:
                        wire_writes.append(
                            (
                                DICT_TX_OP_PUT,
                                _encode_key(op[0]),
                                _encode_value(op[1], self._codec),
                            )
                        )
                    else:
                        raise ValueError(f"invalid Dict transaction write tuple: {op!r}")
                else:
                    raise TypeError(f"invalid Dict transaction write entry: {op!r}")

        res = self._client.dict_tx(
            self._object_id,
            checks,
            wire_writes,
            durable=self._effective_durable(durable),
        )
        if not res.committed:
            raise TxConflictError("Dict transaction aborted due to version conflict")
        return res.new_version

    def __getitem__(self, key: bytes | str) -> Any:
        entry = self.get_entry(key)
        if entry is None:
            raise KeyError(key)
        return entry.value

    def __setitem__(self, key: bytes | str, val: Any) -> None:
        self.put(key, val)

    def __delitem__(self, key: bytes | str) -> None:
        if not self.delete_key(key):
            raise KeyError(key)

    def __contains__(self, key: object) -> bool:
        if not isinstance(key, (bytes, bytearray, memoryview, str)):
            return False
        return self.get_entry(key) is not None

    def __len__(self) -> int:
        return self._client.dict_len(self._object_id)

    def __repr__(self) -> str:
        return (
            f"Dict(object_id={self._object_id}, name={self._name!r}, "
            f"consistency={self.consistency!r})"
        )


_AbcMapping.register(Dict)


# ---------------------------------------------------------------------------
# 4. Counter
# ---------------------------------------------------------------------------


class Counter(_DataObject):
    """Distributed regional (CRDT) or global (bounded / CAS) 64-bit integer counter."""

    def __init__(
        self,
        name: str | None = None,
        *,
        namespace: str | None = None,
        consistency: str | Consistency = "regional",
        durable: bool = False,
        min_value: int | None = None,
        max_value: int | None = None,
        home_region: str = "",
        app: Any = None,
        data_client: DataClient | None = None,
        data_url: str | None = None,
    ) -> None:
        cons = Consistency.coerce(consistency)
        if min_value is not None and max_value is not None and int(min_value) > int(max_value):
            raise ValueError(f"min_value ({min_value}) must be <= max_value ({max_value})")
        client, ns, wire_name, session_id = _resolve_context(
            name=name,
            namespace=namespace,
            app=app,
            data_client=data_client,
            data_url=data_url,
        )
        desc = client.create_or_open_object(
            ObjectKind.COUNTER,
            namespace=ns,
            name=wire_name,
            session_id=session_id,
            consistency=cons,
            durable_default=durable,
            min_val=None if min_value is None else int(min_value),
            max_val=None if max_value is None else int(max_value),
            home_region=home_region,
        )
        super().__init__(
            client=client,
            object_id=desc.object_id,
            kind=ObjectKind.COUNTER,
            namespace=ns,
            name=wire_name or None,
            consistency=desc.consistency,
            durable=durable,
        )
        self._min_value = min_value
        self._max_value = max_value

    @property
    def min_value(self) -> int | None:
        return self._min_value

    @property
    def max_value(self) -> int | None:
        return self._max_value

    def inc(self, delta: int = 1, *, durable: bool | None = None) -> int:
        """Increment the counter by `delta` and return the updated value."""
        return self.add(int(delta), durable=durable)

    def dec(self, delta: int = 1, *, durable: bool | None = None) -> int:
        """Decrement the counter by `delta` and return the updated value."""
        return self.add(-int(delta), durable=durable)

    def add(self, delta: int, *, durable: bool | None = None) -> int:
        """Add signed `delta` to the counter (may raise `BoundViolationError`)."""
        return self._client.counter_add(
            self._object_id,
            int(delta),
            durable=self._effective_durable(durable),
        )

    def get(self, *, stale_ok: bool = False) -> int:
        """Read the current counter value."""
        return self._client.counter_get(self._object_id, stale_ok=stale_ok)

    def set(self, value: int, *, durable: bool | None = None) -> int:
        """Set the counter to `value` and return the resulting value."""
        res = self._client.counter_set(
            self._object_id,
            int(value),
            durable=self._effective_durable(durable),
        )
        return res.value

    def cas(
        self,
        expected: int,
        new_value: int,
        *,
        durable: bool | None = None,
    ) -> bool:
        """Compare-and-set the counter from `expected` to `new_value`. Returns `True` if swapped."""
        res = self._client.counter_cas(
            self._object_id,
            int(expected),
            int(new_value),
            durable=self._effective_durable(durable),
        )
        return res.swapped

    def __repr__(self) -> str:
        return (
            f"Counter(object_id={self._object_id}, name={self._name!r}, "
            f"consistency={self.consistency!r})"
        )


# ---------------------------------------------------------------------------
# 5. Lock, RLock, and RWLock
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class LeaseInfo:
    """Lease status returned by `Lock.check()` / `LeaseHandle.check()`."""

    fence: int
    expires_at_ms: int
    depth: int
    recall_pending: bool


class LeaseHandle:
    """Active lease returned by acquiring a `Lock`, `RLock`, or `RWLock`."""

    def __init__(
        self,
        *,
        client: DataClient,
        object_id: int,
        holder_id: str,
        mode: LockMode,
        fence: int,
        expires_at_ms: int,
        depth: int,
        default_ttl_ms: int,
        on_release: Callable[[int, int], None] | None = None,
        on_renew: Callable[[int, int, int], None] | None = None,
    ) -> None:
        self._lock = threading.Lock()
        self._client = client
        self._object_id = object_id
        self._holder_id = holder_id
        self._mode = mode
        self._fence = int(fence)
        self._expires_at_ms = int(expires_at_ms)
        self._depth = int(depth)
        self._default_ttl_ms = int(default_ttl_ms)
        self._on_release = on_release
        self._on_renew = on_renew
        self._released = False

    @property
    def fence(self) -> int:
        with self._lock:
            return self._fence

    @property
    def expires_at_ms(self) -> int:
        with self._lock:
            return self._expires_at_ms

    @property
    def depth(self) -> int:
        with self._lock:
            return self._depth

    @property
    def holder_id(self) -> str:
        return self._holder_id

    @property
    def mode(self) -> LockMode:
        return self._mode

    def renew(self, ttl: float | None = None) -> LeaseHandle:
        """Renew this lease on the server."""
        ttl_ms = (
            self._default_ttl_ms
            if ttl is None
            else _seconds_to_ms(ttl, allow_zero=False, label="ttl")
        )
        with self._lock:
            if self._released:
                raise LockNotHeldError("lease handle has already been released")
            old_fence = self._fence
        res = self._client.lock_renew(
            self._object_id,
            self._holder_id,
            old_fence,
            ttl_ms=ttl_ms,
        )
        with self._lock:
            if not self._released and self._fence == old_fence:
                self._fence = res.fencing_token
                self._expires_at_ms = res.expires_at_ms
        if self._on_renew is not None:
            self._on_renew(old_fence, res.fencing_token, res.expires_at_ms)
        return self

    def check(self) -> LeaseInfo:
        """Verify this lease is still valid; raises `LockExpiredError` or `LockTakenError`."""
        with self._lock:
            if self._released:
                raise LockNotHeldError("lease handle has already been released")
            fence = self._fence
        res = self._client.lock_check(
            self._object_id,
            self._holder_id,
            fence,
        )
        return LeaseInfo(
            fence=res.fencing_token,
            expires_at_ms=res.expires_at_ms,
            depth=res.reentrant_depth,
            recall_pending=res.recall_pending,
        )

    def release(self) -> int:
        """Release this lease on the server and return `remaining_depth`.

        Each `LeaseHandle` represents one acquire frame; once released, subsequent
        `release()` or `__exit__` calls on the same handle will not double-release.
        """
        with self._lock:
            if self._released:
                raise LockNotHeldError("lease handle has already been released")
            fence = self._fence
            rem = self._client.lock_release(
                self._object_id,
                self._holder_id,
                fence,
            )
            self._depth = rem
            self._released = True
        if self._on_release is not None:
            self._on_release(fence, rem)
        return rem

    def __enter__(self) -> LeaseHandle:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        with self._lock:
            if self._released:
                return
        try:
            self.release()
        except (LockNotHeldError, LockExpiredError, LockTakenError):
            if exc_type is None:
                raise
        except RvisorError:
            if exc_type is None:
                raise

    def __repr__(self) -> str:
        with self._lock:
            fence = self._fence
            depth = self._depth
            exp = self._expires_at_ms
        return (
            f"LeaseHandle(holder_id={self._holder_id!r}, fence={fence}, "
            f"depth={depth}, expires_at_ms={exp})"
        )


def _acquire_with_timeout(
    client: DataClient,
    object_id: int,
    holder_id: str,
    mode: LockMode,
    ttl_ms: int,
    timeout: float | None,
) -> tuple[int, int, int]:
    """Acquire a lock respecting blocking (`timeout=None`), immediate (`0`), or bounded timeout."""
    deadline: float | None = None
    if timeout is not None:
        total_ms = _seconds_to_ms(timeout, allow_zero=True, label="timeout")
        if total_ms == 0:
            res = client.lock_acquire(
                object_id,
                holder_id,
                mode,
                ttl_ms=ttl_ms,
                wait_ms=0,
            )
            return res.fencing_token, res.expires_at_ms, res.reentrant_depth
        deadline = time.monotonic() + (total_ms / 1000.0)

    while True:
        if deadline is None:
            chunk_ms = MAX_LONG_POLL_WAIT_MS
        else:
            rem_s = deadline - time.monotonic()
            chunk_ms = min(MAX_LONG_POLL_WAIT_MS, max(0, int(math.ceil(rem_s * 1000.0))))
        try:
            res = client.lock_acquire(
                object_id,
                holder_id,
                mode,
                ttl_ms=ttl_ms,
                wait_ms=chunk_ms,
            )
            return res.fencing_token, res.expires_at_ms, res.reentrant_depth
        except LockContendedError:
            # A server that answers before the wait is over must not make this a busy loop,
            # and no request is started once the deadline has passed.
            pause_s = 0.005 if deadline is None else min(0.005, deadline - time.monotonic())
            if pause_s <= 0.0:
                raise
            time.sleep(pause_s)
            if deadline is not None and time.monotonic() >= deadline:
                raise


class _LockLeaseState:
    """Mutable holder identity and active lease tracking (per-thread or explicit shared)."""

    __slots__ = ("holder_id", "fence", "expires_at_ms", "depth")

    def __init__(self, holder_id: str) -> None:
        self.holder_id: str = holder_id
        self.fence: int | None = None
        self.expires_at_ms: int = 0
        self.depth: int = 0


class Lock(_DataObject):
    """Distributed exclusive lease-backed lock with monotonic fencing tokens.

    When `holder_id` is omitted (`None`), holder identity and active lease tracking are
    scoped per-thread via `threading.local()`, so multiple threads sharing one `Lock` or
    `RLock` instance receive distinct holder IDs and enforce strict mutual exclusion.
    """

    _OBJECT_KIND: ObjectKind = ObjectKind.LOCK
    _LOCK_MODE: LockMode = LockMode.EXCLUSIVE

    def __init__(
        self,
        name: str | None = None,
        *,
        ttl: float = 30.0,
        consistency: str | Consistency = "regional",
        namespace: str | None = None,
        home_region: str = "",
        holder_id: str | None = None,
        app: Any = None,
        data_client: DataClient | None = None,
        data_url: str | None = None,
    ) -> None:
        cons = Consistency.coerce(consistency)
        ttl_ms = _seconds_to_ms(ttl, allow_zero=False, label="ttl")
        client, ns, wire_name, session_id = _resolve_context(
            name=name,
            namespace=namespace,
            app=app,
            data_client=data_client,
            data_url=data_url,
        )
        desc = client.create_or_open_object(
            self._OBJECT_KIND,
            namespace=ns,
            name=wire_name,
            session_id=session_id,
            consistency=cons,
            durable_default=True,
            ttl_ms=ttl_ms,
            home_region=home_region,
        )
        super().__init__(
            client=client,
            object_id=desc.object_id,
            kind=self._OBJECT_KIND,
            namespace=ns,
            name=wire_name or None,
            consistency=desc.consistency,
            durable=True,
        )
        self._ttl_ms = ttl_ms
        self._state_lock = threading.Lock()
        if holder_id is not None:
            self._shared_state: _LockLeaseState | None = _LockLeaseState(str(holder_id))
            self._local: threading.local | None = None
        else:
            self._shared_state = None
            self._local = threading.local()

    def _get_state(self) -> _LockLeaseState:
        if self._shared_state is not None:
            return self._shared_state
        assert self._local is not None
        st = getattr(self._local, "state", None)
        if st is None:
            st = _LockLeaseState(_make_unique_id("holder"))
            self._local.state = st
        return st

    @property
    def holder_id(self) -> str:
        return self._get_state().holder_id

    @property
    def fence(self) -> int | None:
        st = self._get_state()
        with self._state_lock:
            return st.fence

    @property
    def expires_at_ms(self) -> int:
        st = self._get_state()
        with self._state_lock:
            return st.expires_at_ms

    @property
    def depth(self) -> int:
        st = self._get_state()
        with self._state_lock:
            return st.depth

    def _on_handle_release(
        self,
        fence: int,
        remaining_depth: int,
        *,
        state: _LockLeaseState | None = None,
    ) -> None:
        target = self._get_state() if state is None else state
        with self._state_lock:
            if target.fence == fence:
                target.depth = remaining_depth
                if remaining_depth == 0:
                    target.fence = None

    def _on_handle_renew(
        self,
        old_fence: int,
        fence: int,
        expires_at_ms: int,
        *,
        state: _LockLeaseState | None = None,
    ) -> None:
        target = self._get_state() if state is None else state
        with self._state_lock:
            if target.fence == old_fence:
                target.fence = fence
                target.expires_at_ms = expires_at_ms

    def _make_handle(
        self,
        state: _LockLeaseState,
        fence: int,
        expires_at_ms: int,
        depth: int,
    ) -> LeaseHandle:
        with self._state_lock:
            state.fence = fence
            state.expires_at_ms = expires_at_ms
            state.depth = depth
        return LeaseHandle(
            client=self._client,
            object_id=self._object_id,
            holder_id=state.holder_id,
            mode=self._LOCK_MODE,
            fence=fence,
            expires_at_ms=expires_at_ms,
            depth=depth,
            default_ttl_ms=self._ttl_ms,
            on_release=lambda tok, rem, st=state: self._on_handle_release(
                tok, rem, state=st
            ),
            on_renew=lambda old_tok, new_tok, exp, st=state: self._on_handle_renew(
                old_tok, new_tok, exp, state=st
            ),
        )

    def acquire(
        self,
        timeout: float | None = None,
        ttl: float | None = None,
    ) -> LeaseHandle:
        """Acquire the lock, returning a `LeaseHandle` with a monotonic `fencing_token`.

        `timeout=None` waits until the lock is granted, `0` does not wait, a positive
        `timeout` waits that many seconds.

        `LockContendedError`: the lock was not acquired. It carries the `current_token` and
        `expires_at_ms` of the grant in the way; with a `timeout` it is raised when the wait
        runs out.

        `DataTimeoutError`: the outcome is unknown. The lock may have been granted to this
        holder although no handle was returned; do not enter the protected section on the
        strength of this call. Such a grant is not renewed and ends `ttl` after it was made,
        by the clocks of the service's members, which can differ, unless this holder acquires
        the lock again while it lasts:

        - `Lock`: acquiring again is refused with `LockContendedError`, for this holder like
          any other, until the unknown grant has ended.
        - `RLock`: the same holder is let in again, one level deeper, and the grant then
          lasts until the later of the two expiries. A handle's `release` gives up one level
          and cannot be called twice; when `reentrant_depth` on a handle is higher than this
          holder's own acquires account for, call `release` on the lock itself until it
          returns 0. The same applies when the call that failed was nested inside a handle
          this holder still has.
        """
        ttl_ms = (
            self._ttl_ms
            if ttl is None
            else _seconds_to_ms(ttl, allow_zero=False, label="ttl")
        )
        state = self._get_state()
        token, exp_ms, depth = _acquire_with_timeout(
            self._client,
            self._object_id,
            state.holder_id,
            self._LOCK_MODE,
            ttl_ms,
            timeout,
        )
        return self._make_handle(state, token, exp_ms, depth)

    def try_acquire(self, ttl: float | None = None) -> LeaseHandle | None:
        """Attempt an immediate non-blocking acquire; return `None` if contended.

        `DataTimeoutError` (outcome unknown, see `acquire`) is raised, not turned into `None`.
        """
        ttl_ms = (
            self._ttl_ms
            if ttl is None
            else _seconds_to_ms(ttl, allow_zero=False, label="ttl")
        )
        state = self._get_state()
        try:
            res = self._client.lock_acquire(
                self._object_id,
                state.holder_id,
                self._LOCK_MODE,
                ttl_ms=ttl_ms,
                wait_ms=0,
            )
        except LockContendedError:
            return None
        return self._make_handle(
            state, res.fencing_token, res.expires_at_ms, res.reentrant_depth
        )

    def release(self) -> int:
        """Release the lock and return `remaining_depth`."""
        state = self._get_state()
        with self._state_lock:
            fence = state.fence
        if fence is None:
            raise LockNotHeldError("lock is not currently held")
        rem = self._client.lock_release(
            self._object_id,
            state.holder_id,
            fence,
        )
        self._on_handle_release(fence, rem, state=state)
        return rem

    def renew(self, ttl: float | None = None) -> LeaseHandle:
        """Renew the active lease TTL."""
        state = self._get_state()
        with self._state_lock:
            fence = state.fence
        if fence is None:
            raise LockNotHeldError("lock is not currently held")
        ttl_ms = (
            self._ttl_ms
            if ttl is None
            else _seconds_to_ms(ttl, allow_zero=False, label="ttl")
        )
        res = self._client.lock_renew(
            self._object_id,
            state.holder_id,
            fence,
            ttl_ms=ttl_ms,
        )
        with self._state_lock:
            depth = state.depth
            if state.fence == fence:
                state.fence = res.fencing_token
                state.expires_at_ms = res.expires_at_ms
        return LeaseHandle(
            client=self._client,
            object_id=self._object_id,
            holder_id=state.holder_id,
            mode=self._LOCK_MODE,
            fence=res.fencing_token,
            expires_at_ms=res.expires_at_ms,
            depth=depth,
            default_ttl_ms=self._ttl_ms,
            on_release=lambda tok, rem, st=state: self._on_handle_release(
                tok, rem, state=st
            ),
            on_renew=lambda old_tok, new_tok, exp, st=state: self._on_handle_renew(
                old_tok, new_tok, exp, state=st
            ),
        )

    def check(self) -> LeaseInfo:
        """Check whether the held lease is still valid.

        Raises `LockExpiredError` if the lease expired, `LockTakenError` if another
        holder acquired it, or `LockNotHeldError` if never acquired/already released.
        """
        state = self._get_state()
        with self._state_lock:
            fence = state.fence
        if fence is None:
            raise LockNotHeldError("lock is not currently held")
        res = self._client.lock_check(
            self._object_id,
            state.holder_id,
            fence,
        )
        with self._state_lock:
            if state.fence == fence:
                state.expires_at_ms = res.expires_at_ms
                state.depth = res.reentrant_depth
        return LeaseInfo(
            fence=res.fencing_token,
            expires_at_ms=res.expires_at_ms,
            depth=res.reentrant_depth,
            recall_pending=res.recall_pending,
        )

    def __enter__(self) -> Lock:
        self.acquire()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self.fence is None:
            return
        try:
            self.release()
        except (LockNotHeldError, LockExpiredError, LockTakenError):
            if exc_type is None:
                raise
        except RvisorError:
            if exc_type is None:
                raise

    def __repr__(self) -> str:
        return (
            f"{type(self).__name__}(object_id={self._object_id}, name={self._name!r}, "
            f"holder_id={self.holder_id!r}, fence={self.fence})"
        )


class RLock(Lock):
    """Distributed reentrant lock (nested acquires by the same holder increment depth)."""

    _OBJECT_KIND: ObjectKind = ObjectKind.RLOCK
    _LOCK_MODE: LockMode = LockMode.REENTRANT


class _RWLockContext:
    """Context manager returned by `RWLock.read_lock()` and `RWLock.write_lock()`."""

    def __init__(
        self,
        rwlock: RWLock,
        mode: LockMode,
        *,
        timeout: float | None = None,
        ttl: float | None = None,
    ) -> None:
        self._rwlock = rwlock
        self._mode = mode
        self._timeout = timeout
        self._ttl = ttl
        self._handle: LeaseHandle | None = None

    def __enter__(self) -> LeaseHandle:
        if self._mode == LockMode.SHARED:
            self._handle = self._rwlock.acquire_read(timeout=self._timeout, ttl=self._ttl)
        else:
            self._handle = self._rwlock.acquire_write(timeout=self._timeout, ttl=self._ttl)
        return self._handle

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self._handle is not None:
            self._handle.__exit__(exc_type, exc, tb)
            self._handle = None


class _RWThreadState:
    __slots__ = ("last_handle",)

    def __init__(self) -> None:
        self.last_handle: LeaseHandle | None = None


class RWLock(_DataObject):
    """Distributed reader-writer lock supporting concurrent shared readers and exclusive writers."""

    def __init__(
        self,
        name: str | None = None,
        *,
        ttl: float = 30.0,
        consistency: str | Consistency = "regional",
        namespace: str | None = None,
        home_region: str = "",
        holder_prefix: str | None = None,
        app: Any = None,
        data_client: DataClient | None = None,
        data_url: str | None = None,
    ) -> None:
        cons = Consistency.coerce(consistency)
        ttl_ms = _seconds_to_ms(ttl, allow_zero=False, label="ttl")
        client, ns, wire_name, session_id = _resolve_context(
            name=name,
            namespace=namespace,
            app=app,
            data_client=data_client,
            data_url=data_url,
        )
        desc = client.create_or_open_object(
            ObjectKind.RWLOCK,
            namespace=ns,
            name=wire_name,
            session_id=session_id,
            consistency=cons,
            durable_default=True,
            ttl_ms=ttl_ms,
            home_region=home_region,
        )
        super().__init__(
            client=client,
            object_id=desc.object_id,
            kind=ObjectKind.RWLOCK,
            namespace=ns,
            name=wire_name or None,
            consistency=desc.consistency,
            durable=True,
        )
        self._ttl_ms = ttl_ms
        self._holder_prefix = (
            holder_prefix if holder_prefix is not None else _make_unique_id("rw")
        )
        self._seq_lock = threading.Lock()
        self._holder_seq = 0
        self._handle_lock = threading.Lock()
        self._local = threading.local()

    def _get_thread_state(self) -> _RWThreadState:
        st = getattr(self._local, "state", None)
        if st is None:
            st = _RWThreadState()
            self._local.state = st
        return st

    def _next_holder_id(self, tag: str) -> str:
        with self._seq_lock:
            self._holder_seq += 1
            n = self._holder_seq
        return f"{self._holder_prefix}-{tag}-{n}"

    @property
    def fence(self) -> int | None:
        """Fencing token of this thread's most recent active lease handle, or `None`."""
        st = self._get_thread_state()
        with self._handle_lock:
            h = st.last_handle
        return h.fence if h is not None else None

    @property
    def depth(self) -> int:
        """Hold depth of this thread's most recent active lease handle, or `0`."""
        st = self._get_thread_state()
        with self._handle_lock:
            h = st.last_handle
        return h.depth if h is not None else 0

    def _make_rw_handle(
        self,
        *,
        holder_id: str,
        mode: LockMode,
        fence: int,
        expires_at_ms: int,
        depth: int,
    ) -> LeaseHandle:
        st = self._get_thread_state()
        holder_ref: list[LeaseHandle] = []

        def _clear_on_release(_token: int, _remaining_depth: int) -> None:
            if holder_ref:
                with self._handle_lock:
                    if st.last_handle is holder_ref[0]:
                        st.last_handle = None

        handle = LeaseHandle(
            client=self._client,
            object_id=self._object_id,
            holder_id=holder_id,
            mode=mode,
            fence=fence,
            expires_at_ms=expires_at_ms,
            depth=depth,
            default_ttl_ms=self._ttl_ms,
            on_release=_clear_on_release,
        )
        holder_ref.append(handle)
        with self._handle_lock:
            st.last_handle = handle
        return handle

    def _acquire_mode(
        self,
        mode: LockMode,
        *,
        timeout: float | None = None,
        ttl: float | None = None,
        holder_id: str | None = None,
    ) -> LeaseHandle:
        ttl_ms = (
            self._ttl_ms
            if ttl is None
            else _seconds_to_ms(ttl, allow_zero=False, label="ttl")
        )
        hid = (
            holder_id
            if holder_id is not None
            else self._next_holder_id("r" if mode == LockMode.SHARED else "w")
        )
        token, exp_ms, depth = _acquire_with_timeout(
            self._client,
            self._object_id,
            hid,
            mode,
            ttl_ms,
            timeout,
        )
        return self._make_rw_handle(
            holder_id=hid,
            mode=mode,
            fence=token,
            expires_at_ms=exp_ms,
            depth=depth,
        )

    def _try_acquire_mode(
        self,
        mode: LockMode,
        *,
        ttl: float | None = None,
        holder_id: str | None = None,
    ) -> LeaseHandle | None:
        ttl_ms = (
            self._ttl_ms
            if ttl is None
            else _seconds_to_ms(ttl, allow_zero=False, label="ttl")
        )
        hid = (
            holder_id
            if holder_id is not None
            else self._next_holder_id("r" if mode == LockMode.SHARED else "w")
        )
        try:
            res = self._client.lock_acquire(
                self._object_id,
                hid,
                mode,
                ttl_ms=ttl_ms,
                wait_ms=0,
            )
        except LockContendedError:
            return None
        return self._make_rw_handle(
            holder_id=hid,
            mode=mode,
            fence=res.fencing_token,
            expires_at_ms=res.expires_at_ms,
            depth=res.reentrant_depth,
        )

    def acquire_read(
        self,
        timeout: float | None = None,
        ttl: float | None = None,
        *,
        holder_id: str | None = None,
    ) -> LeaseHandle:
        """Acquire a shared read lock.

        `timeout`, `LockContendedError` (not acquired) and `DataTimeoutError` (outcome unknown)
        as for `Lock.acquire`. After `DataTimeoutError` a read grant may exist with no handle;
        it keeps writers out until it ends. Without `holder_id` every call uses a new holder,
        so acquiring again is a separate grant. With `holder_id`, acquiring again while the
        unknown grant lasts goes one level deeper into it and extends it (or is refused while
        a writer waits), and a handle gives up one level only: use another `holder_id`, or
        wait for the grant to end, rather than acquire again with the same one.
        """
        return self._acquire_mode(
            LockMode.SHARED, timeout=timeout, ttl=ttl, holder_id=holder_id
        )

    def try_acquire_read(
        self,
        ttl: float | None = None,
        *,
        holder_id: str | None = None,
    ) -> LeaseHandle | None:
        """Attempt an immediate non-blocking shared read lock acquire; `None` if contended.

        `DataTimeoutError` (outcome unknown) is raised, not turned into `None`.
        """
        return self._try_acquire_mode(LockMode.SHARED, ttl=ttl, holder_id=holder_id)

    def acquire_write(
        self,
        timeout: float | None = None,
        ttl: float | None = None,
        *,
        holder_id: str | None = None,
    ) -> LeaseHandle:
        """Acquire an exclusive write lock.

        `timeout`, `LockContendedError` (not acquired) and `DataTimeoutError` (outcome unknown)
        as for `Lock.acquire`. After `DataTimeoutError` a write grant may exist with no handle;
        it keeps everyone out until its `ttl` ends, and acquiring again is refused until then,
        with the same `holder_id` too.
        """
        return self._acquire_mode(
            LockMode.EXCLUSIVE, timeout=timeout, ttl=ttl, holder_id=holder_id
        )

    def try_acquire_write(
        self,
        ttl: float | None = None,
        *,
        holder_id: str | None = None,
    ) -> LeaseHandle | None:
        """Attempt an immediate non-blocking exclusive write lock acquire; `None` if contended.

        `DataTimeoutError` (outcome unknown) is raised, not turned into `None`.
        """
        return self._try_acquire_mode(LockMode.EXCLUSIVE, ttl=ttl, holder_id=holder_id)

    def read_lock(
        self,
        timeout: float | None = None,
        ttl: float | None = None,
    ) -> _RWLockContext:
        """Context manager acquiring a shared read lock."""
        return _RWLockContext(self, LockMode.SHARED, timeout=timeout, ttl=ttl)

    def write_lock(
        self,
        timeout: float | None = None,
        ttl: float | None = None,
    ) -> _RWLockContext:
        """Context manager acquiring an exclusive write lock."""
        return _RWLockContext(self, LockMode.EXCLUSIVE, timeout=timeout, ttl=ttl)

    def _resolve_handle(self, handle: LeaseHandle | None) -> LeaseHandle:
        if handle is not None:
            return handle
        st = self._get_thread_state()
        with self._handle_lock:
            target = st.last_handle
        if target is None:
            raise LockNotHeldError("RWLock has no active lease handle")
        return target

    def release(self, handle: LeaseHandle | None = None) -> int:
        """Release a previously acquired `LeaseHandle`."""
        return self._resolve_handle(handle).release()

    def renew(
        self,
        handle: LeaseHandle | None = None,
        *,
        ttl: float | None = None,
    ) -> LeaseHandle:
        """Renew a previously acquired `LeaseHandle`."""
        return self._resolve_handle(handle).renew(ttl=ttl)

    def check(self, handle: LeaseHandle | None = None) -> LeaseInfo:
        """Check validity of a previously acquired `LeaseHandle`."""
        return self._resolve_handle(handle).check()

    def __repr__(self) -> str:
        return f"RWLock(object_id={self._object_id}, name={self._name!r})"


# ---------------------------------------------------------------------------
# 6. Future (FutureHandle, FutureControl, FutureNotification)
# ---------------------------------------------------------------------------

_FUTURE_HANDLE_MAGIC = b"RVFH"
_FUTURE_HANDLE_VERSION = 1


@dataclass(frozen=True)
class FutureNotification:
    """At-least-once fanout delivery from `FutureHandle.subscribe(...)`."""

    delivery_id: int
    is_error: bool
    error_code: int
    value: Any
    error_message: str | None
    raw: bytes
    _handle: FutureHandle | None = None

    def ack(self) -> bool:
        """Acknowledge receipt of this fanout notification."""
        if self._handle is None:
            raise ValueError("FutureNotification is detached from its FutureHandle")
        return self._handle.ack(self.delivery_id)


def _decode_future_result(
    *,
    is_error: bool,
    error_code: int,
    payload: bytes,
    codec: str,
) -> Any:
    if is_error:
        msg = payload.decode("utf-8", errors="replace")
        raise FutureError(msg, error_code=error_code, payload=payload)
    return _decode_value(payload, codec)


class FutureHandle:
    """Read capability for a distributed write-once `Future`.

    Supports synchronous `get(timeout=...)`, non-blocking `poll()` / `done()`,
    native `asyncio` `await handle`, binary `serialize()` / `deserialize()`,
    pickle transfer, and at-least-once fanout via `subscribe()` + `ack()`.
    """

    def __init__(
        self,
        *,
        object_id: int,
        read_token: int,
        codec: str = "pickle",
        default_timeout: float | None = 30.0,
        data_client: DataClient | None = None,
        data_url: str | None = None,
        name: str | None = None,
        namespace: str = "default",
        ephemeral: bool = True,
    ) -> None:
        self._object_id = int(object_id)
        self._read_token = int(read_token)
        self._codec = _validate_codec(codec)
        if default_timeout is None:
            self._default_timeout: float | None = None
        else:
            _seconds_to_ms(default_timeout, allow_zero=True, label="default_timeout")
            self._default_timeout = float(default_timeout)
        self._client = data_client
        self._data_url = data_url if data_url is not None else (
            data_client.url if data_client is not None else None
        )
        self._name = name
        self._namespace = namespace
        self._ephemeral = ephemeral

    @property
    def object_id(self) -> int:
        return self._object_id

    @property
    def read_token(self) -> int:
        return self._read_token

    @property
    def codec(self) -> str:
        return self._codec

    @property
    def name(self) -> str | None:
        return self._name

    @property
    def namespace(self) -> str:
        return self._namespace

    @property
    def ephemeral(self) -> bool:
        return self._ephemeral

    def _get_client(self) -> DataClient:
        if self._client is not None:
            return self._client
        return get_default_data_client(data_url=self._data_url)

    def get(self, timeout: float | None = 30.0) -> Any:
        """Block until the future resolves and return its value (or raise `FutureError`)."""
        client = self._get_client()
        deadline: float | None = None
        if timeout is not None:
            total_ms = _seconds_to_ms(timeout, allow_zero=True, label="timeout")
            if total_ms == 0:
                res = client.future_await(self._object_id, self._read_token, wait_ms=0)
                if not res.resolved:
                    raise RvisorTimeoutError(f"future {self._object_id} is not yet resolved")
                return _decode_future_result(
                    is_error=res.is_error,
                    error_code=res.error_code,
                    payload=res.payload,
                    codec=self._codec,
                )
            deadline = time.monotonic() + (total_ms / 1000.0)

        while True:
            if deadline is None:
                chunk_ms = MAX_LONG_POLL_WAIT_MS
            else:
                rem_s = deadline - time.monotonic()
                if rem_s <= 0.0:
                    raise RvisorTimeoutError(
                        f"timed out after {timeout}s waiting for future {self._object_id}"
                    )
                chunk_ms = min(
                    MAX_LONG_POLL_WAIT_MS,
                    max(1, int(math.ceil(rem_s * 1000.0))),
                )

            res = client.future_await(
                self._object_id,
                self._read_token,
                wait_ms=chunk_ms,
            )
            if res.resolved:
                return _decode_future_result(
                    is_error=res.is_error,
                    error_code=res.error_code,
                    payload=res.payload,
                    codec=self._codec,
                )
            if deadline is not None and time.monotonic() >= deadline:
                raise RvisorTimeoutError(
                    f"timed out after {timeout}s waiting for future {self._object_id}"
                )

    def poll(self) -> Any | None:
        """Non-blocking poll: return value if resolved, `None` if pending, or raise `FutureError`."""
        res = self._get_client().future_await(self._object_id, self._read_token, wait_ms=0)
        if not res.resolved:
            return None
        return _decode_future_result(
            is_error=res.is_error,
            error_code=res.error_code,
            payload=res.payload,
            codec=self._codec,
        )

    def done(self) -> bool:
        """Non-blocking check returning `True` iff the future has resolved (value or error)."""
        res = self._get_client().future_await(self._object_id, self._read_token, wait_ms=0)
        return res.resolved

    async def _await_async(self) -> Any:
        if self._client is not None:
            if self._client.closed:
                raise TransportError("RVDT data client is closed")
            endpoint = self._client._endpoint
            client_name = self._client._client_name
            io_timeout = self._client._timeout
        elif self._data_url is not None:
            endpoint = _parse_data_endpoint(resolve_data_url(self._data_url))
            client_name = "rvisor-python-sdk/0.1.0"
            io_timeout = 30.0
        else:
            client = self._get_client()
            if client.closed:
                raise TransportError("RVDT data client is closed")
            endpoint = client._endpoint
            client_name = client._client_name
            io_timeout = client._timeout

        res = await async_future_await(
            endpoint,
            self._object_id,
            self._read_token,
            timeout=self._default_timeout,
            client_name=client_name,
            io_timeout=io_timeout,
        )
        return _decode_future_result(
            is_error=res.is_error,
            error_code=res.error_code,
            payload=res.payload,
            codec=self._codec,
        )

    def __await__(self) -> Generator[Any, None, Any]:
        """Support native cancellable `await handle` in `asyncio` (zero threads)."""
        return self._await_async().__await__()

    def subscribe(
        self,
        subscriber_id: str,
        timeout: float | None = 30.0,
    ) -> FutureNotification | None:
        """Subscribe for at-least-once fanout notification when this future resolves."""
        client = self._get_client()
        sub_id = str(subscriber_id)

        deadline: float | None = None
        non_blocking = False
        if timeout is not None:
            total_ms = _seconds_to_ms(timeout, allow_zero=True, label="timeout")
            if total_ms == 0:
                non_blocking = True
            else:
                deadline = time.monotonic() + (total_ms / 1000.0)

        if non_blocking:
            res = client.future_subscribe(
                self._object_id,
                self._read_token,
                sub_id,
                wait_ms=0,
            )
        else:
            while True:
                if deadline is None:
                    chunk_ms = MAX_LONG_POLL_WAIT_MS
                else:
                    rem_s = deadline - time.monotonic()
                    if rem_s <= 0.0:
                        return None
                    chunk_ms = min(
                        MAX_LONG_POLL_WAIT_MS,
                        max(1, int(math.ceil(rem_s * 1000.0))),
                    )
                res = client.future_subscribe(
                    self._object_id,
                    self._read_token,
                    sub_id,
                    wait_ms=chunk_ms,
                )
                if res.delivered:
                    break
                if deadline is not None and time.monotonic() >= deadline:
                    break
                # If the future is already resolved and `delivered` was False, this
                # subscriber already acked — perform one non-blocking retry to close
                # any resolve-vs-timeout race, then return None immediately instead
                # of tight-spinning until `timeout` (or forever on `timeout=None`).
                if client.future_await(self._object_id, self._read_token, wait_ms=0).resolved:
                    res = client.future_subscribe(
                        self._object_id,
                        self._read_token,
                        sub_id,
                        wait_ms=0,
                    )
                    break

        if not res.delivered:
            return None
        if res.is_error:
            val: Any = None
            err_msg: str | None = res.payload.decode("utf-8", errors="replace")
        else:
            val = _decode_value(res.payload, self._codec)
            err_msg = None
        return FutureNotification(
            delivery_id=res.delivery_id,
            is_error=res.is_error,
            error_code=res.error_code,
            value=val,
            error_message=err_msg,
            raw=res.payload,
            _handle=self,
        )

    def ack(self, delivery_id: int | FutureNotification) -> bool:
        """Acknowledge a fanout notification returned by `subscribe(...)`."""
        did = (
            delivery_id.delivery_id
            if isinstance(delivery_id, FutureNotification)
            else int(delivery_id)
        )
        return self._get_client().future_ack_notification(self._object_id, did)

    def serialize(self) -> bytes:
        """Encode this handle into a compact binary capability token (zero JSON)."""
        w = BufWriter()
        w.write_u8(_FUTURE_HANDLE_VERSION)
        w.write_u64(self._object_id)
        w.write_u128(self._read_token)
        w.write_str(self._codec)
        w.write_str(self._data_url or "")
        return _FUTURE_HANDLE_MAGIC + w.to_bytes()

    @classmethod
    def deserialize(
        cls,
        blob: bytes | bytearray | memoryview,
        *,
        timeout: float | None = 30.0,
        data_client: DataClient | None = None,
        data_url: str | None = None,
    ) -> FutureHandle:
        """Reconstruct a `FutureHandle` from bytes produced by `serialize()`."""
        raw = bytes(blob)
        if len(raw) < 4 or raw[:4] != _FUTURE_HANDLE_MAGIC:
            raise ValueError("invalid serialized FutureHandle (bad magic)")
        r = BufReader(raw[4:])
        try:
            ver = r.read_u8()
            if ver != _FUTURE_HANDLE_VERSION:
                raise ValueError(f"unsupported serialized FutureHandle version {ver}")
            object_id = r.read_u64()
            read_token = r.read_u128()
            codec = r.read_str()
            embedded_url = r.read_str()
        except TransportError as exc:
            raise ValueError(f"truncated or malformed serialized FutureHandle: {exc}") from exc
        if r.remaining != 0:
            raise ValueError(
                f"invalid serialized FutureHandle: {r.remaining} unexpected trailing bytes"
            )
        resolved_url = data_url if data_url is not None else (embedded_url or None)
        return cls(
            object_id=object_id,
            read_token=read_token,
            codec=codec,
            default_timeout=timeout,
            data_client=data_client,
            data_url=resolved_url,
        )

    def __reduce__(self) -> tuple[Any, ...]:
        return (FutureHandle.deserialize, (self.serialize(),))

    def delete(self) -> bool:
        """Delete the underlying future object on the server."""
        return self._get_client().delete_object(self._object_id)

    def __repr__(self) -> str:
        return f"FutureHandle(object_id={self._object_id}, codec={self._codec!r})"


class FutureControl:
    """Write capability for resolving a distributed write-once `Future`."""

    def __init__(
        self,
        *,
        client: DataClient,
        object_id: int,
        write_token: int,
        codec: str = "pickle",
        name: str | None = None,
        namespace: str = "default",
        ephemeral: bool = True,
    ) -> None:
        self._client = client
        self._object_id = int(object_id)
        self._write_token = int(write_token)
        self._codec = _validate_codec(codec)
        self._name = name
        self._namespace = namespace
        self._ephemeral = ephemeral

    @property
    def object_id(self) -> int:
        return self._object_id

    @property
    def write_token(self) -> int:
        return self._write_token

    @property
    def codec(self) -> str:
        return self._codec

    def result(self, value: Any) -> int:
        """Resolve the future with `value` and return `resolved_at_ms`.

        Raises `FutureResolvedError` if the future was already resolved.
        """
        payload = _encode_value(value, self._codec)
        return self._client.future_resolve(
            self._object_id,
            self._write_token,
            payload,
            is_error=False,
            error_code=0,
        )

    def set_result(self, value: Any) -> int:
        """Alias for `result(value)`."""
        return self.result(value)

    def err(self, error: BaseException | str, *, error_code: int = 1) -> int:
        """Resolve the future with an error (`Exception` or `str`) and return `resolved_at_ms`.

        Raises `FutureResolvedError` if the future was already resolved.
        """
        if isinstance(error, BaseException):
            text = f"{type(error).__name__}: {error}"
        elif isinstance(error, str):
            text = error
        else:
            raise TypeError(
                f"FutureControl.err expects an Exception or str, got {type(error).__name__}"
            )
        return self._client.future_resolve(
            self._object_id,
            self._write_token,
            text.encode("utf-8"),
            is_error=True,
            error_code=int(error_code),
        )

    def set_exception(self, error: BaseException | str, *, error_code: int = 1) -> int:
        """Alias for `err(error)`."""
        return self.err(error, error_code=error_code)

    def delete(self) -> bool:
        """Delete the underlying future object on the server."""
        return self._client.delete_object(self._object_id)

    def __repr__(self) -> str:
        return f"FutureControl(object_id={self._object_id}, codec={self._codec!r})"


class Future:
    """Distributed write-once future with read + write methods and `.read_handle()` capability."""

    def __init__(
        self,
        name: str | None = None,
        *,
        namespace: str | None = None,
        consistency: str | Consistency = "regional",
        home_region: str = "",
        codec: str = "pickle",
        timeout: float | None = 30.0,
        app: Any = None,
        data_client: DataClient | None = None,
        data_url: str | None = None,
    ) -> None:
        validated_codec = _validate_codec(codec)
        cons = Consistency.coerce(consistency)
        client, ns, wire_name, session_id = _resolve_context(
            name=name,
            namespace=namespace,
            app=app,
            data_client=data_client,
            data_url=data_url,
        )
        desc = client.create_or_open_object(
            ObjectKind.FUTURE,
            namespace=ns,
            name=wire_name,
            session_id=session_id,
            consistency=cons,
            durable_default=True,
            home_region=home_region,
        )
        ephemeral = not bool(wire_name)
        self._handle = FutureHandle(
            object_id=desc.object_id,
            read_token=desc.read_token,
            codec=validated_codec,
            default_timeout=timeout,
            data_client=client,
            data_url=client.url,
            name=wire_name or None,
            namespace=ns,
            ephemeral=ephemeral,
        )
        self._control = FutureControl(
            client=client,
            object_id=desc.object_id,
            write_token=desc.write_token,
            codec=validated_codec,
            name=wire_name or None,
            namespace=ns,
            ephemeral=ephemeral,
        )

    @property
    def object_id(self) -> int:
        return self._handle.object_id

    @property
    def read_token(self) -> int:
        return self._handle.read_token

    @property
    def write_token(self) -> int:
        return self._control.write_token

    @property
    def codec(self) -> str:
        return self._handle.codec

    @property
    def name(self) -> str | None:
        return self._handle.name

    @property
    def namespace(self) -> str:
        return self._handle.namespace

    @property
    def ephemeral(self) -> bool:
        return self._handle.ephemeral

    def read_handle(self) -> FutureHandle:
        """Return a read-only `FutureHandle` suitable for sharing or serialization."""
        return self._handle

    def get(self, timeout: float | None = 30.0) -> Any:
        """Block until the future resolves and return its value (or raise `FutureError`)."""
        return self._handle.get(timeout=timeout)

    def poll(self) -> Any | None:
        """Non-blocking poll: return value if resolved, `None` if pending, or raise `FutureError`."""
        return self._handle.poll()

    def done(self) -> bool:
        """Non-blocking check returning `True` iff the future has resolved."""
        return self._handle.done()

    def __await__(self) -> Generator[Any, None, Any]:
        return self._handle.__await__()

    def subscribe(
        self,
        subscriber_id: str,
        timeout: float | None = 30.0,
    ) -> FutureNotification | None:
        """Subscribe for at-least-once fanout notification when this future resolves."""
        return self._handle.subscribe(subscriber_id, timeout=timeout)

    def ack(self, delivery_id: int | FutureNotification) -> bool:
        """Acknowledge a fanout notification returned by `subscribe(...)`."""
        return self._handle.ack(delivery_id)

    def serialize(self) -> bytes:
        """Encode the read handle into a compact binary capability token."""
        return self._handle.serialize()

    def result(self, value: Any) -> int:
        """Resolve the future with `value` and return `resolved_at_ms`."""
        return self._control.result(value)

    def set_result(self, value: Any) -> int:
        """Alias for `result(value)`."""
        return self._control.set_result(value)

    def err(self, error: BaseException | str, *, error_code: int = 1) -> int:
        """Resolve the future with an error (`Exception` or `str`) and return `resolved_at_ms`."""
        return self._control.err(error, error_code=error_code)

    def set_exception(self, error: BaseException | str, *, error_code: int = 1) -> int:
        """Alias for `err(error)`."""
        return self._control.set_exception(error, error_code=error_code)

    def destroy(self) -> bool:
        """Delete the underlying future object on the server."""
        return self._handle.delete()

    def delete(self) -> bool:
        """Delete the underlying future object on the server."""
        return self.destroy()

    def __enter__(self) -> Future:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if not self.ephemeral:
            return
        try:
            self.destroy()
        except DataError as err:
            if err.status_code != 3 and exc_type is None:
                raise
        except RvisorError:
            if exc_type is None:
                raise

    def __repr__(self) -> str:
        return f"Future(object_id={self.object_id}, name={self.name!r}, codec={self.codec!r})"

    @staticmethod
    def from_handle(
        handle_or_id: Future | FutureHandle | bytes | bytearray | memoryview | int,
        read_token: int | None = None,
        *,
        codec: str = "pickle",
        timeout: float | None = 30.0,
        data_client: DataClient | None = None,
        data_url: str | None = None,
    ) -> FutureHandle:
        """Reconstitute a `FutureHandle` from serialized bytes, `(object_id, read_token)`, or a handle."""
        if isinstance(handle_or_id, Future):
            handle_or_id = handle_or_id.read_handle()
        if isinstance(handle_or_id, (bytes, bytearray, memoryview)):
            return FutureHandle.deserialize(
                handle_or_id,
                timeout=timeout,
                data_client=data_client,
                data_url=data_url,
            )
        if isinstance(handle_or_id, FutureHandle):
            return FutureHandle(
                object_id=handle_or_id.object_id,
                read_token=handle_or_id.read_token,
                codec=handle_or_id.codec,
                default_timeout=timeout,
                data_client=data_client if data_client is not None else handle_or_id._client,
                data_url=data_url if data_url is not None else handle_or_id._data_url,
                name=handle_or_id.name,
                namespace=handle_or_id.namespace,
                ephemeral=handle_or_id.ephemeral,
            )
        if isinstance(handle_or_id, int) and not isinstance(handle_or_id, bool):
            if read_token is None:
                raise ValueError(
                    "read_token is required when calling Future.from_handle(object_id, read_token)"
                )
            return FutureHandle(
                object_id=handle_or_id,
                read_token=int(read_token),
                codec=codec,
                default_timeout=timeout,
                data_client=data_client,
                data_url=data_url,
            )
        raise TypeError(
            "Future.from_handle expects serialized bytes, (object_id, read_token), or a Future/FutureHandle"
        )
