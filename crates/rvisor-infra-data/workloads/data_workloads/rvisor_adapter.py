"""Adapter over the `rvisor` Python SDK (`RVDT`) supporting multi-node Raft failover.

Maps `NotLeaderError`, `DrainingError`, and pre-send connect refusals onto `Rejected`
(updating the active target endpoint to the hinted leader or next member) and maps
post-send timeouts and connection drops onto `Ambiguous` without blindly resending
non-idempotent requests.
"""

from __future__ import annotations

import math
import os
import secrets
import threading
import time
from typing import Any, Callable, Sequence, TypeVar
import urllib.parse

from .ports import (
    Ambiguous,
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

T = TypeVar("T")

_SHUN_DRAINING_S = 1.0
_SHUN_DISCONNECT_S = 0.5


def _seconds_to_ms(value: float, *, allow_zero: bool = False) -> int:
    secs = float(value)
    if secs <= 0.0:
        if allow_zero:
            return 0
        raise ValueError(f"duration must be > 0, got {value!r}")
    return max(1, int(round(secs * 1000.0)))


def _canonicalize_endpoint(raw_url: str) -> str | None:
    """Normalize a data endpoint (`rvdt://`, `tcp://`, `unix://`, `file://`, `host:port`)."""
    raw = raw_url.strip()
    if not raw:
        return None
    low = raw.lower()
    try:
        if low.startswith("unix://"):
            parsed = urllib.parse.urlsplit(raw)
            return f"unix://{parsed.path}" if (not parsed.netloc and parsed.path) else None
        if low.startswith("file://"):
            parsed = urllib.parse.urlsplit(raw)
            return f"file://{parsed.path}" if parsed.path else None
        if "://" in raw:
            parsed = urllib.parse.urlsplit(raw)
            if parsed.scheme.lower() not in ("tcp", "rvdt"):
                return None
        else:
            parsed = urllib.parse.urlsplit(f"rvdt://{raw}")
        host = parsed.hostname
        port = parsed.port
    except ValueError:
        return None
    if not host or port is None or port < 1 or port > 65535:
        return None
    canon_host = f"[{host}]" if ":" in host else host
    return f"rvdt://{canon_host}:{port}"


class RvisorAdapter:
    """`Adapter` implementation over `python/src/rvisor` (`DataClient` + SDK primitives)."""

    def __init__(
        self,
        urls: Sequence[str] | str,
        *,
        name: str = "rvisor",
        namespace: str = "workloads",
        consistency: str = "regional",
        durable: bool = True,
        stale_ok: bool = False,
        timeout: float = 10.0,
        open_timeout: float = 30.0,
        queue_visibility_timeout: float = 15.0,
        queue_ack: str = "explicit",
        ring_capacity: int = 65536,
        sdk: Any = None,
    ) -> None:
        if sdk is None:
            import rvisor as sdk  # type: ignore[import-not-found]
            import rvisor.data_client  # type: ignore[import-not-found]
            import rvisor.errors  # type: ignore[import-not-found]

        norm_queue_ack = str(queue_ack).strip().lower()
        if norm_queue_ack not in ("explicit", "auto"):
            raise ValueError(f"queue_ack must be 'explicit' or 'auto', got {queue_ack!r}")

        self._rvisor = sdk
        self._errors = getattr(sdk, "errors", sdk)
        self._data_client = getattr(sdk, "data_client", sdk)
        self.name = name
        self._namespace = str(namespace)
        self._consistency = str(consistency).strip().lower()
        self._durable = bool(durable)
        self._stale_ok = bool(stale_ok)
        self._open_timeout = float(open_timeout)
        self._queue_visibility_timeout = float(queue_visibility_timeout)
        self._queue_ack = norm_queue_ack
        self._ring_capacity = int(ring_capacity)

        parts = urls.split(",") if isinstance(urls, str) else urls
        raw_urls = [str(u).strip() for u in parts if str(u).strip()]
        if not raw_urls:
            raise ValueError("RvisorAdapter requires at least one data URL")

        self._clients: list[Any] = []
        self._url_to_idx: dict[str, int] = {}
        for idx, raw_url in enumerate(raw_urls):
            client = sdk.DataClient(url=raw_url, timeout=float(timeout), max_retries=0)
            self._clients.append(client)
            self._url_to_idx[client.url] = idx
            for candidate in (raw_url, str(client.url)):
                canon = _canonicalize_endpoint(candidate)
                if canon is not None:
                    self._url_to_idx.setdefault(canon, idx)

        self._durability_label = (
            "raft" if len(self._clients) > 1 else ("durable" if self._durable else "memory")
        )
        self._lock = threading.Lock()
        self._target = 0
        self._shunned: dict[int, float] = {}
        self._sdk_cache: dict[tuple[str, str, int], Any] = {}

    def capabilities(self) -> frozenset[str]:
        return frozenset({CAP_DICT, CAP_DICT_CAS, CAP_QUEUE, CAP_COUNTER, CAP_LOCK, CAP_RING, CAP_FUTURE})

    def labels(self) -> dict[str, str]:
        return {
            "runtime": "rvisor",
            "consistency": "stale_ok" if self._stale_ok else "linearizable",
            "durability": self._durability_label,
            "rvisor_consistency": self._consistency,
            "queue_removal": "one_call" if self._queue_ack == "auto" else "claim_ack",
        }

    def close(self) -> None:
        with self._lock:
            clients = list(self._clients)
            self._sdk_cache.clear()
        for client in clients:
            try:
                client.close()
            except Exception:
                pass

    # ------------------------------------------------------------------
    # Endpoint selection & error translation
    # ------------------------------------------------------------------

    def _rotate_locked(self, from_idx: int, now: float) -> None:
        n = len(self._clients)
        if n <= 1:
            return
        for step in range(1, n + 1):
            cand = (from_idx + step) % n
            if now >= self._shunned.get(cand, 0.0):
                self._target = cand
                return
        self._target = (from_idx + 1) % n

    def _current_target(self) -> tuple[int, Any]:
        with self._lock:
            return self._target, self._clients[self._target]

    def _retire_target(self, used_idx: int, *, shun_s: float = 0.0, hint_addr: str = "") -> None:
        canon: str | None = None
        addr = (hint_addr or "").strip()
        if addr and not addr.startswith("node-"):
            canon = _canonicalize_endpoint(addr) or addr
        with self._lock:
            now = time.monotonic()
            if shun_s > 0.0:
                self._shunned[used_idx] = now + shun_s
            hint = self._url_to_idx.get(canon) if canon is not None else None
            if hint is not None and hint != used_idx and now >= self._shunned.get(hint, 0.0):
                self._target = hint
            elif self._target == used_idx:
                self._rotate_locked(used_idx, now)

    def _translate_error(
        self,
        exc: Exception,
        *,
        used_idx: int,
        sdk_may_retry_on_reused: bool,
        ambig_items: Sequence[bytes] | None = None,
    ) -> Exception:
        rv = self._rvisor
        errs = self._errors
        if isinstance(exc, errs.NotLeaderError):
            self._retire_target(used_idx, hint_addr=exc.leader_addr)
            return Rejected(f"not leader: {exc}")
        if isinstance(exc, errs.DrainingError):
            self._retire_target(used_idx, shun_s=_SHUN_DRAINING_S)
            return Rejected(f"draining: {exc}")
        if isinstance(exc, errs.RingLaggedError):
            return RingLagged(
                str(exc),
                requested_seq=exc.requested_seq,
                earliest_seq=exc.earliest_seq,
                tail_seq=exc.tail_seq,
            )
        if isinstance(exc, errs.DataTimeoutError):
            self._retire_target(used_idx)
            return Ambiguous(f"data timeout: {exc}", items=ambig_items)
        if isinstance(exc, rv.TransportError):
            msg = str(exc)
            # Non-idempotent SDK calls fail connect strictly before sending request bytes.
            if (not sdk_may_retry_on_reused) and msg.startswith("failed to connect to RVDT server"):
                self._retire_target(used_idx, shun_s=_SHUN_DRAINING_S)
                return Rejected(f"connect failed: {msg}")
            self._retire_target(used_idx, shun_s=_SHUN_DISCONNECT_S)
            return Ambiguous(f"transport error: {msg}", items=ambig_items)
        if isinstance(exc, rv.DataError):
            return Rejected(f"data error: {exc}")
        return exc

    def _call_translated(
        self,
        used_idx: int,
        fn: Callable[[], T],
        *,
        idempotent: bool = False,
        ambig_items: Sequence[bytes] | None = None,
    ) -> T:
        try:
            return fn()
        except Exception as exc:
            raise self._translate_error(
                exc, used_idx=used_idx, sdk_may_retry_on_reused=idempotent, ambig_items=ambig_items
            ) from exc

    def _open_sdk_with_retry(self, builder: Callable[[Any], T]) -> tuple[int, T]:
        deadline = time.monotonic() + self._open_timeout
        backoff = 0.02
        while True:
            idx, client = self._current_target()
            try:
                return idx, builder(client)
            except Exception as exc:
                translated = self._translate_error(exc, used_idx=idx, sdk_may_retry_on_reused=False)
                if not isinstance(translated, (Rejected, Ambiguous)):
                    raise
                if time.monotonic() >= deadline:
                    raise translated from exc
                time.sleep(backoff)
                backoff = min(0.1, backoff * 1.5)

    def _open_port(self, kind: str, name: str, build: Callable[[Any], Any], cls: type[T]) -> T:
        idx, obj = self._open_sdk_with_retry(build)
        with self._lock:
            self._sdk_cache[(kind, name, idx)] = obj
        return cls(self, kind, name, build)  # type: ignore[call-arg]

    def _get_or_open_cached(
        self, kind: str, name: str, target_idx: int, builder: Callable[[Any], T]
    ) -> T:
        cache_key = (kind, name, target_idx)
        with self._lock:
            existing = self._sdk_cache.get(cache_key)
            if existing is not None:
                return existing  # type: ignore[return-value]
            client = self._clients[target_idx]
        try:
            obj = builder(client)
        except Exception as exc:
            translated = self._translate_error(exc, used_idx=target_idx, sdk_may_retry_on_reused=False)
            if isinstance(translated, (Rejected, Ambiguous)):
                raise Rejected(f"open {kind} {name!r} before op failed: {translated}") from exc
            raise
        with self._lock:
            self._sdk_cache[cache_key] = obj
        return obj

    # ------------------------------------------------------------------
    # Port factories
    # ------------------------------------------------------------------

    def open_dict(self, name: str) -> _RvisorDict:
        rv = self._rvisor
        return self._open_port(
            "dict",
            name,
            lambda c: rv.Dict(
                name, namespace=self._namespace, consistency=self._consistency,
                durable=self._durable, codec="bytes", data_client=c,
            ),
            _RvisorDict,
        )

    def open_queue(self, name: str) -> _RvisorQueue:
        rv = self._rvisor
        return self._open_port(
            "queue",
            name,
            lambda c: rv.Queue(
                name, namespace=self._namespace, visibility_timeout=self._queue_visibility_timeout,
                durable=self._durable, consistency=self._consistency, codec="bytes", data_client=c,
            ),
            _RvisorQueue,
        )

    def open_counter(self, name: str) -> _RvisorCounter:
        rv = self._rvisor
        return self._open_port(
            "counter",
            name,
            lambda c: rv.Counter(
                name, namespace=self._namespace, consistency=self._consistency,
                durable=self._durable, data_client=c,
            ),
            _RvisorCounter,
        )

    def create_future(self) -> tuple[bytes, _RvisorFutureControl]:
        idx, client = self._current_target()
        future = self._call_translated(idx, lambda: self._rvisor.Future(
            namespace=self._namespace, consistency=self._consistency, codec="bytes", data_client=client,
        ))
        return future.serialize(), _RvisorFutureControl(self, idx, future)

    def open_future(self, handle: bytes) -> _RvisorFutureWait:
        return _RvisorFutureWait(self, handle)

    def open_lock(self, name: str) -> _RvisorLock:
        rv = self._rvisor
        holder_id = f"rvisor-holder-{os.getpid()}-{secrets.token_hex(8)}"
        _idx, obj = self._open_sdk_with_retry(
            lambda c: rv.Lock(
                name, namespace=self._namespace, consistency=self._consistency,
                holder_id=holder_id, data_client=c,
            )
        )
        return _RvisorLock(self, name, int(obj.object_id), holder_id)

    def open_ring(self, name: str) -> _RvisorRing:
        rv = self._rvisor
        return self._open_port(
            "ring",
            name,
            lambda c: rv.Ring(
                name, namespace=self._namespace, capacity=self._ring_capacity,
                durable=self._durable, consistency=self._consistency, codec="bytes", data_client=c,
            ),
            _RvisorRing,
        )


class _RvisorPort:
    def __init__(
        self, adapter: RvisorAdapter, kind: str, name: str, builder: Callable[[Any], Any]
    ) -> None:
        self._adapter = adapter
        self._kind = kind
        self._name = name
        self._builder = builder

    def _sdk(self) -> tuple[int, Any]:
        idx, _ = self._adapter._current_target()
        return idx, self._adapter._get_or_open_cached(self._kind, self._name, idx, self._builder)

    def _call(
        self,
        fn: Callable[[Any], T],
        *,
        idempotent: bool = False,
        ambig_items: Sequence[bytes] | None = None,
    ) -> T:
        idx, obj = self._sdk()
        return self._adapter._call_translated(
            idx, lambda: fn(obj), idempotent=idempotent, ambig_items=ambig_items
        )


class _RvisorFutureControl:
    def __init__(self, adapter: RvisorAdapter, idx: int, control: Any) -> None:
        self._adapter = adapter
        self._idx = idx
        self._control = control

    def resolve(self, value: bytes) -> None:
        self._adapter._call_translated(self._idx, lambda: self._control.result(value))


class _RvisorFutureWait:
    def __init__(self, adapter: RvisorAdapter, handle: bytes) -> None:
        self._adapter = adapter
        self._handle = handle

    def wait(self, timeout: float) -> bytes | None:
        idx, client = self._adapter._current_target()
        rv = self._adapter._rvisor
        errs = self._adapter._errors
        try:
            reader = rv.Future.from_handle(self._handle, data_client=client)
        except ValueError as exc:
            raise Rejected(str(exc)) from exc

        def get() -> bytes | None:
            try:
                return reader.get(timeout=timeout)
            except errs.DataTimeoutError:
                raise  # RPC failure, including an I/O timeout.
            except rv.RvisorTimeoutError:
                return None  # A positive SDK deadline can expire before the first await.

        return self._adapter._call_translated(idx, get, idempotent=True)


class _RvisorDict(_RvisorPort):
    def put(self, key: str, value: bytes) -> None:
        raw = bytes(value)
        self._call(lambda obj: obj.put(key, raw, durable=self._adapter._durable))

    def get(self, key: str) -> bytes | None:
        val = self._call(lambda obj: obj.get(key, stale_ok=self._adapter._stale_ok), idempotent=True)
        return None if val is None else bytes(val)

    def get_versioned(self, key: str) -> tuple[bytes, int] | None:
        entry = self._call(
            lambda obj: obj.get_entry(key, stale_ok=self._adapter._stale_ok), idempotent=True
        )
        return None if entry is None else (bytes(entry.raw), int(entry.version))

    def cas(self, key: str, expected_version: int, value: bytes) -> tuple[bool, int]:
        errs = self._adapter._errors
        raw = bytes(value)

        def _do(obj: Any) -> tuple[bool, int]:
            try:
                return True, int(
                    obj.transaction({key: int(expected_version)}, {key: raw}, durable=self._adapter._durable)
                )
            except errs.TxConflictError:
                return False, 0

        return self._call(_do)


class _RvisorQueue(_RvisorPort):
    def __init__(self, adapter: RvisorAdapter, kind: str, name: str, builder: Callable[[Any], Any]) -> None:
        super().__init__(adapter, kind, name, builder)
        self._consumer_id = f"rvisor-consumer-{os.getpid()}-{secrets.token_hex(8)}"

    @property
    def visibility_timeout_s(self) -> float:
        if self._adapter._queue_ack == "auto":
            return 0.0
        return self._adapter._queue_visibility_timeout

    def put(self, item: bytes) -> None:
        raw = bytes(item)
        self._call(lambda obj: obj.put(raw, durable=self._adapter._durable))

    def put_many(self, items: Sequence[bytes]) -> None:
        raw_items = [bytes(x) for x in items]
        if raw_items:
            self._call(lambda obj: obj.put_many(raw_items, durable=self._adapter._durable))

    def get(self, timeout: float = 0.0) -> bytes | None:
        items = self.get_many(1, timeout=timeout)
        return items[0] if items else None

    def get_many(self, n: int, timeout: float = 0.0) -> list[bytes]:
        if n <= 0:
            return []
        idx, obj = self._sdk()
        if self._adapter._queue_ack == "auto":
            # One-call removal (`auto_ack=True`): server pops and commits removal before
            # replying. A post-send timeout or disconnect may have removed up to `n` unknown
            # items, so map to `Ambiguous(..., items=None)`.
            msgs = self._adapter._call_translated(
                idx,
                lambda: obj.get_many(
                    int(n), timeout=max(0.0, float(timeout)), auto_ack=True, consumer=self._consumer_id
                ),
                idempotent=False,
                ambig_items=None,
            )
            return [bytes(m.raw) for m in msgs]
        # Claim (`auto_ack=False`) stays in leader memory; failure before ack removes nothing,
        # though a still-alive leader may hold the claim until `visibility_timeout_s` expires.
        msgs = self._adapter._call_translated(
            idx,
            lambda: obj.get_many(
                int(n), timeout=max(0.0, float(timeout)), auto_ack=False, consumer=self._consumer_id
            ),
            idempotent=False,
            ambig_items=[],
        )
        if not msgs:
            return []
        payloads = [bytes(m.raw) for m in msgs]
        dids = [int(m.delivery_id) for m in msgs]
        # Ack on same endpoint `idx`; `queue_ack` is `idempotent=True` in `DataClient`.
        acked = int(
            self._adapter._call_translated(
                idx, lambda: obj.ack(*dids), idempotent=True, ambig_items=payloads
            )
        )
        if acked == len(msgs):
            return payloads
        raise Ambiguous(
            f"queue ack returned {acked}/{len(msgs)} (claim expired, leader stepped down, or retried after applied ack)",
            items=payloads,
        )


class _RvisorCounter(_RvisorPort):
    def add(self, delta: int) -> int:
        return int(self._call(lambda obj: obj.add(int(delta), durable=self._adapter._durable)))

    def get(self) -> int:
        return int(self._call(lambda obj: obj.get(stale_ok=self._adapter._stale_ok), idempotent=True))


class _RvisorLock:
    def __init__(self, adapter: RvisorAdapter, name: str, object_id: int, holder_id: str) -> None:
        self._adapter = adapter
        self._name = name
        self._object_id = int(object_id)
        self._holder_id = str(holder_id)
        self._lock = threading.Lock()
        self._token: int | None = None

    def acquire(self, ttl: float, timeout: float) -> int | None:
        rv = self._adapter._rvisor
        errs = self._adapter._errors
        dc = self._adapter._data_client
        lock_mode = getattr(dc, "LockMode", getattr(rv, "LockMode", None))
        ttl_ms = _seconds_to_ms(ttl, allow_zero=False)
        timeout_ms = _seconds_to_ms(timeout, allow_zero=True)
        deadline = None if timeout_ms == 0 else (time.monotonic() + timeout_ms / 1000.0)
        max_wait_ms = int(getattr(dc, "MAX_LONG_POLL_WAIT_MS", 60_000))

        while True:
            if deadline is None:
                wait_ms = 0
            else:
                rem_s = deadline - time.monotonic()
                if rem_s <= 0.0:
                    return None
                wait_ms = min(max_wait_ms, max(1, int(math.ceil(rem_s * 1000.0))))

            idx, client = self._adapter._current_target()
            t0 = time.monotonic()
            try:
                res = client.lock_acquire(
                    self._object_id, self._holder_id, lock_mode.EXCLUSIVE,
                    ttl_ms=ttl_ms, wait_ms=wait_ms,
                )
                tok = int(res.fencing_token)
                with self._lock:
                    self._token = tok
                return tok
            except errs.LockContendedError:
                now = time.monotonic()
                if deadline is None or now >= deadline:
                    return None
                if (now - t0) < (wait_ms / 1000.0) - 1e-6:
                    time.sleep(min(0.005, max(0.0, deadline - now)))
            except Exception as exc:
                raise self._adapter._translate_error(
                    exc, used_idx=idx, sdk_may_retry_on_reused=False
                ) from exc

    def _lease_op(self, method: str, tok: int, *, idempotent: bool) -> bool:
        errs = self._adapter._errors
        idx, client = self._adapter._current_target()

        def _do() -> bool:
            try:
                getattr(client, method)(self._object_id, self._holder_id, tok)
                return True
            except (errs.LockExpiredError, errs.LockTakenError, errs.LockNotHeldError):
                return False

        return self._adapter._call_translated(idx, _do, idempotent=idempotent)

    def check(self) -> bool:
        with self._lock:
            tok = self._token
        return False if tok is None else self._lease_op("lock_check", tok, idempotent=True)

    def release(self) -> None:
        with self._lock:
            tok = self._token
            self._token = None
        if tok is not None:
            self._lease_op("lock_release", tok, idempotent=False)


class _RvisorRing(_RvisorPort):
    """`RingPort` backed by `rvisor.Ring` (client-side cursor by default across failover)."""

    def __init__(self, adapter: RvisorAdapter, kind: str, name: str, builder: Callable[[Any], Any]) -> None:
        super().__init__(adapter, kind, name, builder)
        self._cursor_lock = threading.Lock()
        self._cursors: dict[str, int] = {}

    def append(self, item: bytes) -> int:
        raw = bytes(item)
        return int(self._call(lambda obj: obj.append(raw, durable=self._adapter._durable)))

    def read(
        self,
        reader: str,
        max_items: int,
        timeout: float = 0.0,
        *,
        server_cursor: bool = False,
    ) -> list[tuple[int, bytes]]:
        # A client-side cursor always sends an explicit position. `None` would read from the
        # server-stored cursor, which a lost reply leaves ahead of what this client received.
        from_seq: int | None = None
        if not server_cursor:
            with self._cursor_lock:
                from_seq = self._cursors.get(reader, 0)
        entries = self._call(
            lambda obj: obj.read(
                reader=reader,
                from_seq=from_seq,
                max_items=int(max_items),
                timeout=max(0.0, float(timeout)),
            )
        )
        if not entries:
            return []
        out = [(int(e.seq), bytes(e.raw)) for e in entries]
        if not server_cursor:
            with self._cursor_lock:
                self._cursors[reader] = out[-1][0] + 1
        return out

    def seek_earliest(self, reader: str) -> int:
        res = self._call(lambda obj: obj.seek_earliest(reader=reader), idempotent=True)
        new_cur = int(res.new_cursor)
        with self._cursor_lock:
            self._cursors[reader] = new_cur
        return new_cur
