"""Adapter over the `rvisor` Python SDK (`RVDT` v1) supporting multi-node Raft failover.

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

from .ports import (
    Ambiguous,
    CAP_COUNTER,
    CAP_DICT,
    CAP_DICT_CAS,
    CAP_LOCK,
    CAP_QUEUE,
    CAP_RING,
    Rejected,
    RingLagged,
)

T = TypeVar("T")

_SHUN_DRAINING_S = 1.0
_SHUN_DISCONNECT_S = 0.5


def _parse_urls(urls: Sequence[str] | str) -> list[str]:
    if isinstance(urls, str):
        raw = [part.strip() for part in urls.split(",") if part.strip()]
    else:
        raw = [str(u).strip() for u in urls if str(u).strip()]
    if not raw:
        raise ValueError("RvisorAdapter requires at least one data URL")
    return raw


def _seconds_to_ms(value: float, *, allow_zero: bool = False) -> int:
    secs = float(value)
    if allow_zero and secs <= 0.0:
        return 0
    if not allow_zero and secs <= 0.0:
        raise ValueError(f"duration must be > 0, got {value!r}")
    return max(1, int(round(secs * 1000.0)))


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
        durability_label: str | None = None,
        stale_ok: bool = False,
        timeout: float = 10.0,
        open_timeout: float = 30.0,
        queue_visibility_timeout: float = 15.0,
        ring_capacity: int = 65536,
    ) -> None:
        # Import the rvisor SDK lazily so non-rvisor callers (memory/Modal/checker)
        # do not require `rvisor` on PYTHONPATH.
        import rvisor  # type: ignore[import-not-found]
        from rvisor.data_client import _parse_data_endpoint  # type: ignore[import-not-found]

        self._rvisor = rvisor
        self._parse_endpoint = _parse_data_endpoint
        self.name = name
        self._namespace = str(namespace)
        self._consistency = str(consistency).strip().lower()
        self._durable = bool(durable)
        self._stale_ok = bool(stale_ok)
        self._timeout = float(timeout)
        self._open_timeout = float(open_timeout)
        self._queue_visibility_timeout = float(queue_visibility_timeout)
        self._ring_capacity = int(ring_capacity)

        raw_urls = _parse_urls(urls)
        self._clients: list[Any] = []
        self._url_to_idx: dict[str, int] = {}
        for idx, raw_url in enumerate(raw_urls):
            client = rvisor.DataClient(url=raw_url, timeout=self._timeout)
            self._clients.append(client)
            self._url_to_idx[client.url] = idx

        if durability_label is not None:
            self._durability_label = str(durability_label)
        elif len(self._clients) > 1:
            self._durability_label = "raft"
        else:
            self._durability_label = "durable" if self._durable else "memory"

        self._lock = threading.Lock()
        self._target = 0
        self._shunned: dict[int, float] = {}
        self._sdk_cache: dict[tuple[str, str, int], Any] = {}

    def capabilities(self) -> frozenset[str]:
        return frozenset(
            {
                CAP_DICT,
                CAP_DICT_CAS,
                CAP_QUEUE,
                CAP_COUNTER,
                CAP_LOCK,
                CAP_RING,
            }
        )

    def labels(self) -> dict[str, str]:
        return {
            "runtime": "rvisor",
            "consistency": "stale_ok" if self._stale_ok else "linearizable",
            "durability": self._durability_label,
            "rvisor_consistency": self._consistency,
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

    def _canonical_hint(self, leader_addr: str) -> str | None:
        addr = (leader_addr or "").strip()
        if not addr or addr.startswith("node-"):
            return None
        try:
            return str(self._parse_endpoint(addr).canonical)
        except Exception:
            return None

    def _is_shunned_locked(self, idx: int, now: float) -> bool:
        until = self._shunned.get(idx)
        return until is not None and now < until

    def _rotate_locked(self, from_idx: int) -> None:
        n = len(self._clients)
        if n <= 1:
            return
        now = time.monotonic()
        for step in range(1, n + 1):
            cand = (from_idx + step) % n
            if not self._is_shunned_locked(cand, now):
                self._target = cand
                return
        self._target = (from_idx + 1) % n

    def _current_target(self) -> tuple[int, Any]:
        with self._lock:
            idx = self._target
            return idx, self._clients[idx]

    def _handle_not_leader(self, used_idx: int, leader_addr: str) -> None:
        canon = self._canonical_hint(leader_addr)
        with self._lock:
            now = time.monotonic()
            hint = self._url_to_idx.get(canon) if canon is not None else None
            if hint is not None and hint != used_idx and not self._is_shunned_locked(hint, now):
                self._target = hint
            elif self._target == used_idx:
                self._rotate_locked(used_idx)

    def _handle_shun_and_rotate(self, used_idx: int, shun_s: float) -> None:
        with self._lock:
            self._shunned[used_idx] = time.monotonic() + shun_s
            if self._target == used_idx:
                self._rotate_locked(used_idx)

    def _handle_rotate(self, used_idx: int) -> None:
        with self._lock:
            if self._target == used_idx:
                self._rotate_locked(used_idx)

    def _translate_error(
        self,
        exc: Exception,
        *,
        used_idx: int,
        sdk_may_retry_on_reused: bool,
        ambig_items: Sequence[bytes] | None = None,
    ) -> Exception:
        rv = self._rvisor
        if isinstance(exc, rv.NotLeaderError):
            self._handle_not_leader(used_idx, exc.leader_addr)
            return Rejected(f"not leader: {exc}")
        if isinstance(exc, rv.DrainingError):
            self._handle_shun_and_rotate(used_idx, _SHUN_DRAINING_S)
            return Rejected(f"draining: {exc}")
        if isinstance(exc, rv.RingLaggedError):
            return RingLagged(
                str(exc),
                requested_seq=exc.requested_seq,
                earliest_seq=exc.earliest_seq,
                tail_seq=exc.tail_seq,
            )
        if isinstance(exc, rv.DataTimeoutError):
            self._handle_rotate(used_idx)
            return Ambiguous(f"data timeout: {exc}", items=ambig_items)
        if isinstance(exc, rv.TransportError):
            msg = str(exc)
            # For non-idempotent SDK calls (`max_attempts == 1`), `_open_connection`
            # fails with `"failed to connect to RVDT server ..."` strictly BEFORE any
            # request frame is written, so it is a clean `Rejected`.
            # For SDK calls marked `idempotent=True` (such as `queue_ack`), attempt 0
            # may have sent the request on a reused socket before attempt 1 hit connect
            # refusal, so treat all TransportErrors on those as `Ambiguous`.
            if (not sdk_may_retry_on_reused) and msg.startswith("failed to connect to RVDT server"):
                self._handle_shun_and_rotate(used_idx, _SHUN_DRAINING_S)
                return Rejected(f"connect failed: {msg}")
            self._handle_shun_and_rotate(used_idx, _SHUN_DISCONNECT_S)
            return Ambiguous(f"transport error: {msg}", items=ambig_items)
        if isinstance(exc, rv.DataError):
            # Wire protocol Section 3: InternalError / Cancelled / etc. were not applied.
            return Rejected(f"data error: {exc}")
        return exc

    def _open_sdk_with_retry(self, builder: Callable[[Any], T]) -> tuple[int, T]:
        """Open/create a named SDK object, retrying clean cluster failover errors."""
        deadline = time.monotonic() + self._open_timeout
        backoff = 0.02
        last_exc: Exception | None = None
        while True:
            idx, client = self._current_target()
            try:
                return idx, builder(client)
            except Exception as exc:
                translated = self._translate_error(
                    exc,
                    used_idx=idx,
                    sdk_may_retry_on_reused=False,
                )
                if not isinstance(translated, (Rejected, Ambiguous)):
                    raise
                last_exc = translated
                if time.monotonic() >= deadline:
                    raise last_exc from exc
                time.sleep(backoff)
                backoff = min(0.1, backoff * 1.5)

    def _get_or_open_cached(
        self,
        kind: str,
        name: str,
        target_idx: int,
        builder: Callable[[Any], T],
    ) -> T:
        cache_key = (kind, name, target_idx)
        with self._lock:
            existing = self._sdk_cache.get(cache_key)
            if existing is not None:
                return existing  # type: ignore[return-value]
            client = self._clients[target_idx]
        # Lazy open on a failover target happens BEFORE the caller's actual operation is
        # sent, so any failure here means the caller's operation was definitely not sent.
        try:
            obj = builder(client)
        except Exception as exc:
            translated = self._translate_error(
                exc,
                used_idx=target_idx,
                sdk_may_retry_on_reused=False,
            )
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

        def build(client: Any) -> Any:
            return rv.Dict(
                name,
                namespace=self._namespace,
                consistency=self._consistency,
                durable=self._durable,
                codec="bytes",
                data_client=client,
            )

        idx, obj = self._open_sdk_with_retry(build)
        with self._lock:
            self._sdk_cache[("dict", name, idx)] = obj
        return _RvisorDict(self, name, build)

    def open_queue(self, name: str) -> _RvisorQueue:
        rv = self._rvisor

        def build(client: Any) -> Any:
            return rv.Queue(
                name,
                namespace=self._namespace,
                visibility_timeout=self._queue_visibility_timeout,
                durable=self._durable,
                consistency=self._consistency,
                codec="bytes",
                data_client=client,
            )

        idx, obj = self._open_sdk_with_retry(build)
        with self._lock:
            self._sdk_cache[("queue", name, idx)] = obj
        return _RvisorQueue(self, name, build)

    def open_counter(self, name: str) -> _RvisorCounter:
        rv = self._rvisor

        def build(client: Any) -> Any:
            return rv.Counter(
                name,
                namespace=self._namespace,
                consistency=self._consistency,
                durable=self._durable,
                data_client=client,
            )

        idx, obj = self._open_sdk_with_retry(build)
        with self._lock:
            self._sdk_cache[("counter", name, idx)] = obj
        return _RvisorCounter(self, name, build)

    def open_lock(self, name: str) -> _RvisorLock:
        rv = self._rvisor
        holder_id = f"rvisor-holder-{os.getpid()}-{secrets.token_hex(8)}"

        def build(client: Any) -> Any:
            return rv.Lock(
                name,
                namespace=self._namespace,
                consistency=self._consistency,
                holder_id=holder_id,
                data_client=client,
            )

        _idx, obj = self._open_sdk_with_retry(build)
        return _RvisorLock(self, name, int(obj.object_id), holder_id)

    def open_ring(self, name: str) -> _RvisorRing:
        rv = self._rvisor

        def build(client: Any) -> Any:
            return rv.Ring(
                name,
                namespace=self._namespace,
                capacity=self._ring_capacity,
                durable=self._durable,
                consistency=self._consistency,
                codec="bytes",
                data_client=client,
            )

        idx, obj = self._open_sdk_with_retry(build)
        with self._lock:
            self._sdk_cache[("ring", name, idx)] = obj
        return _RvisorRing(self, name, build)


class _RvisorDict:
    """`DictPort` + `VersionedDictPort` backed by `rvisor.Dict`."""

    def __init__(
        self,
        adapter: RvisorAdapter,
        name: str,
        builder: Callable[[Any], Any],
    ) -> None:
        self._adapter = adapter
        self._name = name
        self._builder = builder

    def _sdk(self) -> tuple[int, Any]:
        idx, _ = self._adapter._current_target()
        return idx, self._adapter._get_or_open_cached("dict", self._name, idx, self._builder)

    def put(self, key: str, value: bytes) -> None:
        idx, obj = self._sdk()
        try:
            obj.put(key, bytes(value), durable=self._adapter._durable)
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=False
            ) from exc

    def get(self, key: str) -> bytes | None:
        idx, obj = self._sdk()
        try:
            val = obj.get(key, stale_ok=self._adapter._stale_ok)
            return None if val is None else bytes(val)
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=True
            ) from exc

    def get_versioned(self, key: str) -> tuple[bytes, int] | None:
        idx, obj = self._sdk()
        try:
            entry = obj.get_entry(key, stale_ok=self._adapter._stale_ok)
            if entry is None:
                return None
            return bytes(entry.raw), int(entry.version)
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=True
            ) from exc

    def cas(self, key: str, expected_version: int, value: bytes) -> tuple[bool, int]:
        idx, obj = self._sdk()
        rv = self._adapter._rvisor
        try:
            new_ver = obj.transaction(
                {key: int(expected_version)},
                {key: bytes(value)},
                durable=self._adapter._durable,
            )
            return True, int(new_ver)
        except rv.TxConflictError:
            return False, 0
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=False
            ) from exc


class _RvisorQueue:
    """`QueuePort` backed by `rvisor.Queue` (claims with `auto_ack=False` then acks)."""

    def __init__(
        self,
        adapter: RvisorAdapter,
        name: str,
        builder: Callable[[Any], Any],
    ) -> None:
        self._adapter = adapter
        self._name = name
        self._builder = builder
        self._consumer_id = f"rvisor-consumer-{os.getpid()}-{secrets.token_hex(8)}"

    def _sdk(self) -> tuple[int, Any]:
        idx, _ = self._adapter._current_target()
        return idx, self._adapter._get_or_open_cached("queue", self._name, idx, self._builder)

    def put(self, item: bytes) -> None:
        idx, obj = self._sdk()
        try:
            obj.put(bytes(item), durable=self._adapter._durable)
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=False
            ) from exc

    def put_many(self, items: Sequence[bytes]) -> None:
        raw_items = [bytes(x) for x in items]
        if not raw_items:
            return
        idx, obj = self._sdk()
        try:
            obj.put_many(raw_items, durable=self._adapter._durable)
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=False
            ) from exc

    def get(self, timeout: float = 0.0) -> bytes | None:
        items = self.get_many(1, timeout=timeout)
        return items[0] if items else None

    def get_many(self, n: int, timeout: float = 0.0) -> list[bytes]:
        if n <= 0:
            return []
        idx, obj = self._sdk()
        # Step 1: Claim with `auto_ack=False`. Claim state is in-memory on the leader
        # and not committed to Raft, so failure here removes zero items permanently.
        try:
            msgs = obj.get_many(
                int(n),
                timeout=max(0.0, float(timeout)),
                auto_ack=False,
                consumer=self._consumer_id,
            )
        except Exception as exc:
            raise self._adapter._translate_error(
                exc,
                used_idx=idx,
                sdk_may_retry_on_reused=False,
                ambig_items=[],
            ) from exc

        if not msgs:
            return []

        payloads = [bytes(m.raw) for m in msgs]
        dids = [int(m.delivery_id) for m in msgs]

        # Step 2: Ack the claimed deliveries on the same endpoint `idx`.
        # `queue_ack` is marked `idempotent=True` in `DataClient`, so any TransportError
        # or DataTimeoutError here must be treated as Ambiguous carrying `payloads`.
        try:
            acked = int(obj.ack(*dids))
        except Exception as exc:
            raise self._adapter._translate_error(
                exc,
                used_idx=idx,
                sdk_may_retry_on_reused=True,
                ambig_items=payloads,
            ) from exc

        if acked == len(msgs):
            return payloads
        if acked == 0:
            raise Rejected("queue ack returned 0 (delivery claim expired or leader stepped down)")
        raise Ambiguous(
            f"partial queue ack ({acked}/{len(msgs)})",
            items=payloads,
        )


class _RvisorCounter:
    """`CounterPort` backed by `rvisor.Counter`."""

    def __init__(
        self,
        adapter: RvisorAdapter,
        name: str,
        builder: Callable[[Any], Any],
    ) -> None:
        self._adapter = adapter
        self._name = name
        self._builder = builder

    def _sdk(self) -> tuple[int, Any]:
        idx, _ = self._adapter._current_target()
        return idx, self._adapter._get_or_open_cached("counter", self._name, idx, self._builder)

    def add(self, delta: int) -> int:
        idx, obj = self._sdk()
        try:
            return int(obj.add(int(delta), durable=self._adapter._durable))
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=False
            ) from exc

    def get(self) -> int:
        idx, obj = self._sdk()
        try:
            return int(obj.get(stale_ok=self._adapter._stale_ok))
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=True
            ) from exc


class _RvisorLock:
    """`LockPort` backed by `rvisor.DataClient` lock RPCs so lease state survives leader failover."""

    def __init__(
        self,
        adapter: RvisorAdapter,
        name: str,
        object_id: int,
        holder_id: str,
    ) -> None:
        self._adapter = adapter
        self._name = name
        self._object_id = int(object_id)
        self._holder_id = str(holder_id)
        self._lock = threading.Lock()
        self._token: int | None = None

    def acquire(self, ttl: float, timeout: float) -> int | None:
        rv = self._adapter._rvisor
        ttl_ms = _seconds_to_ms(ttl, allow_zero=False)
        timeout_ms = _seconds_to_ms(timeout, allow_zero=True)
        deadline = None if timeout_ms == 0 else (time.monotonic() + timeout_ms / 1000.0)
        max_wait_ms = int(getattr(rv.data_client, "MAX_LONG_POLL_WAIT_MS", 60_000))

        while True:
            if deadline is None:
                wait_ms = 0
            else:
                rem_s = deadline - time.monotonic()
                if rem_s <= 0.0:
                    return None
                wait_ms = min(max_wait_ms, max(1, int(math.ceil(rem_s * 1000.0))))

            idx, client = self._adapter._current_target()
            try:
                res = client.lock_acquire(
                    self._object_id,
                    self._holder_id,
                    rv.LockMode.EXCLUSIVE,
                    ttl_ms=ttl_ms,
                    wait_ms=wait_ms,
                )
                tok = int(res.fencing_token)
                with self._lock:
                    self._token = tok
                return tok
            except rv.LockContendedError:
                if deadline is None or time.monotonic() >= deadline:
                    return None
                time.sleep(0.005)
            except rv.DataTimeoutError as exc:
                # Per WIRE_PROTOCOL.md section 3: a LockAcquire whose wait_ms ran out
                # granted nothing (server message: "timed out waiting ... to acquire lock ...").
                # Any other Timeout (such as a Raft proposal timeout) is Ambiguous.
                if "to acquire lock" in exc.message:
                    if deadline is None or time.monotonic() >= deadline:
                        return None
                    continue
                raise self._adapter._translate_error(
                    exc, used_idx=idx, sdk_may_retry_on_reused=False
                ) from exc
            except Exception as exc:
                raise self._adapter._translate_error(
                    exc, used_idx=idx, sdk_may_retry_on_reused=False
                ) from exc

    def check(self) -> bool:
        rv = self._adapter._rvisor
        with self._lock:
            tok = self._token
        if tok is None:
            return False
        idx, client = self._adapter._current_target()
        try:
            client.lock_check(self._object_id, self._holder_id, tok)
            return True
        except (rv.LockExpiredError, rv.LockTakenError, rv.LockNotHeldError):
            return False
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=True
            ) from exc

    def release(self) -> None:
        rv = self._adapter._rvisor
        with self._lock:
            tok = self._token
            self._token = None
        if tok is None:
            return
        idx, client = self._adapter._current_target()
        try:
            client.lock_release(self._object_id, self._holder_id, tok)
        except (rv.LockExpiredError, rv.LockTakenError, rv.LockNotHeldError):
            return
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=False
            ) from exc


class _RvisorRing:
    """`RingPort` backed by `rvisor.Ring`, tracking per-reader cursors across failover.

    In `rvisor-infra-data` Raft mode, server-side reader cursors live in leader memory
    only (`RingFetch`/`RingSeek` are reads). Tracking each reader's next expected `seq`
    in the adapter lets readers resume seamlessly across leader failover without
    re-reading old entries.
    """

    def __init__(
        self,
        adapter: RvisorAdapter,
        name: str,
        builder: Callable[[Any], Any],
    ) -> None:
        self._adapter = adapter
        self._name = name
        self._builder = builder
        self._cursor_lock = threading.Lock()
        self._cursors: dict[str, int] = {}

    def _sdk(self) -> tuple[int, Any]:
        idx, _ = self._adapter._current_target()
        return idx, self._adapter._get_or_open_cached("ring", self._name, idx, self._builder)

    def append(self, item: bytes) -> int:
        idx, obj = self._sdk()
        try:
            return int(obj.append(bytes(item), durable=self._adapter._durable))
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=False
            ) from exc

    def read(self, reader: str, max_items: int) -> list[tuple[int, bytes]]:
        idx, obj = self._sdk()
        with self._cursor_lock:
            from_seq = self._cursors.get(reader)
        try:
            entries = obj.read(
                reader=reader,
                from_seq=from_seq,
                max_items=int(max_items),
                timeout=0.0,
            )
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=False
            ) from exc
        if not entries:
            return []
        out = [(int(e.seq), bytes(e.raw)) for e in entries]
        with self._cursor_lock:
            self._cursors[reader] = out[-1][0] + 1
        return out

    def seek_earliest(self, reader: str) -> int:
        idx, obj = self._sdk()
        try:
            res = obj.seek_earliest(reader=reader)
        except Exception as exc:
            raise self._adapter._translate_error(
                exc, used_idx=idx, sdk_may_retry_on_reused=True
            ) from exc
        new_cur = int(res.new_cursor)
        with self._cursor_lock:
            self._cursors[reader] = new_cur
        return new_cur
