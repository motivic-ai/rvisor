"""Modal comparator adapter implementing `data_workloads.ports.Adapter`.

Supports only the comparable `dict` and `queue` ports against `modal.Dict` and
`modal.Queue`. The `modal` package is imported lazily inside `ModalAdapter.__init__`
so this module has no runtime dependency outside the Python standard library unless
`ModalAdapter` is instantiated.
"""

from __future__ import annotations

import hashlib
import math
import queue as std_queue
import re
import threading
from typing import Any, Sequence

from data_workloads.ports import Ambiguous, CAP_DICT, CAP_QUEUE, Rejected

MAX_OBJECT_NAME_LEN = 63
HASH_HEX_LEN = 12
MAX_NAMESPACE_LEN = 24


def _sanitize_segment(raw: str, max_len: int, fallback: str) -> str:
    cleaned = re.sub(r"[^a-zA-Z0-9]+", "-", raw).strip("-")
    if max_len > 0 and len(cleaned) > max_len:
        cleaned = cleaned[:max_len].rstrip("-")
    return cleaned or fallback


def map_object_name(namespace: str, raw_name: str) -> str:
    """Map an arbitrary workload object name to a legal Modal object name.

    Modal allows `[a-zA-Z0-9-_.]`, length <= 64 (error text says shorter than 64),
    and disallows App ID shapes `^ap-[a-zA-Z0-9]{22}$`
    (`modal/_utils/name_utils.py:19-34`). Keeping two `-` separators and capping
    at 63 characters satisfies all three constraints.
    """
    ns_part = _sanitize_segment(namespace, MAX_NAMESPACE_LEN, "ns")
    prefix_budget = MAX_OBJECT_NAME_LEN - len(ns_part) - 2 - HASH_HEX_LEN
    prefix_part = _sanitize_segment(raw_name, prefix_budget, "obj")
    digest = hashlib.sha256(f"{namespace}\0{raw_name}".encode("utf-8")).hexdigest()[:HASH_HEX_LEN]
    return f"{ns_part}-{prefix_part}-{digest}"


def _check_str(value: Any, label: str) -> str:
    if not isinstance(value, str):
        raise Rejected(f"{label} must be str, got {type(value).__name__}")
    return value


def _check_bytes(value: Any, label: str) -> bytes:
    if not isinstance(value, bytes):
        raise Rejected(f"{label} must be bytes, got {type(value).__name__}")
    return value


def _check_timeout(timeout: Any) -> float:
    if isinstance(timeout, bool) or not isinstance(timeout, (int, float)):
        raise Rejected(f"timeout must be float >= 0, got {type(timeout).__name__}")
    t = float(timeout)
    if not math.isfinite(t) or t < 0.0:
        raise Rejected(f"timeout must be finite and >= 0, got {timeout!r}")
    return t


def _check_count(n: Any) -> int:
    if isinstance(n, bool) or not isinstance(n, int) or n < 0:
        raise Rejected(f"n must be int >= 0, got {n!r}")
    return n


class _ModalDict:
    """`DictPort` backed by a `modal.Dict` handle."""

    def __init__(self, handle: Any) -> None:
        self._handle = handle

    def put(self, key: str, value: bytes) -> None:
        k = _check_str(key, "dict key")
        raw = _check_bytes(value, "dict value")
        try:
            self._handle.put(k, raw)
        except Exception as exc:
            raise Ambiguous(f"modal dict put failed: {exc}") from exc

    def get(self, key: str) -> bytes | None:
        k = _check_str(key, "dict key")
        try:
            val = self._handle.get(k, None)
        except Exception as exc:
            raise Ambiguous(f"modal dict get failed: {exc}") from exc
        if val is None:
            return None
        if not isinstance(val, bytes):
            raise Ambiguous(f"modal dict get returned non-bytes: {type(val).__name__}")
        return val


class _ModalQueue:
    """`QueuePort` backed by a `modal.Queue` handle.

    `modal.Queue.get`/`get_many` remove items immediately on the server without a
    claim/visibility-timeout phase, so `visibility_timeout_s` is 0.0 and any
    post-send failure on `get`/`get_many` raises `Ambiguous(..., items=None)`.
    """

    def __init__(self, handle: Any) -> None:
        self._handle = handle

    @property
    def visibility_timeout_s(self) -> float:
        return 0.0

    def put(self, item: bytes) -> None:
        raw = _check_bytes(item, "queue item")
        try:
            self._handle.put(raw, block=False)
        except Exception as exc:
            raise Ambiguous(f"modal queue put failed: {exc}") from exc

    def put_many(self, items: Sequence[bytes]) -> None:
        if isinstance(items, (bytes, bytearray, str)):
            raise Rejected(f"queue items must be a sequence of bytes, got {type(items).__name__}")
        try:
            raw_items = list(items)
        except TypeError as exc:
            raise Rejected(f"queue items must be iterable: {exc}") from exc
        for item in raw_items:
            _check_bytes(item, "queue item")
        if not raw_items:
            return
        try:
            self._handle.put_many(raw_items, block=False)
        except Exception as exc:
            raise Ambiguous(f"modal queue put_many failed: {exc}") from exc

    def get(self, timeout: float = 0.0) -> bytes | None:
        t = _check_timeout(timeout)
        try:
            if t == 0.0:
                val = self._handle.get(block=False)
            else:
                val = self._handle.get(block=True, timeout=t)
        except std_queue.Empty:
            return None
        except Exception as exc:
            raise Ambiguous(f"modal queue get failed: {exc}", items=None) from exc
        if val is None:
            return None
        if not isinstance(val, bytes):
            raise Ambiguous(f"modal queue get returned non-bytes: {type(val).__name__}", items=None)
        return val

    def get_many(self, n: int, timeout: float = 0.0) -> list[bytes]:
        count = _check_count(n)
        t = _check_timeout(timeout)
        if count == 0:
            return []
        try:
            if t == 0.0:
                vals = self._handle.get_many(count, block=False)
            else:
                vals = self._handle.get_many(count, block=True, timeout=t)
        except std_queue.Empty:
            return []
        except Exception as exc:
            raise Ambiguous(f"modal queue get_many failed: {exc}", items=None) from exc
        if not isinstance(vals, list):
            raise Ambiguous(
                f"modal queue get_many returned non-list: {type(vals).__name__}", items=None
            )
        for item in vals:
            if not isinstance(item, bytes):
                raise Ambiguous(
                    f"modal queue get_many returned non-bytes item: {type(item).__name__}",
                    items=None,
                )
        return list(vals)


class ModalAdapter:
    """`data_workloads.ports.Adapter` over `modal.Dict` and `modal.Queue`."""

    def __init__(
        self,
        namespace: str,
        *,
        owner: bool = False,
        environment_name: str | None = None,
        client: Any = None,
        name: str = "modal",
    ) -> None:
        if not isinstance(namespace, str) or not namespace.strip():
            raise ValueError("ModalAdapter requires a non-empty namespace")
        import modal  # Lazy import so module stays stdlib-only until instantiated.

        exc_mod = getattr(modal, "exception", None)
        if exc_mod is None:
            try:
                import modal.exception as exc_mod  # type: ignore[no-redef]
            except ImportError:
                exc_mod = None
        already_exists = getattr(exc_mod, "AlreadyExistsError", None)

        self.name = name
        self._modal = modal
        self._already_exists_exc: tuple[type[BaseException], ...] = (
            (already_exists,) if isinstance(already_exists, type) else ()
        )
        self._namespace = namespace
        self._owner = bool(owner)
        self._environment_name = environment_name
        self._client = client
        self._lock = threading.Lock()
        self._dicts: dict[str, _ModalDict] = {}
        self._queues: dict[str, _ModalQueue] = {}
        self._created_dicts: set[str] = set()
        self._created_queues: set[str] = set()

    def capabilities(self) -> frozenset[str]:
        return frozenset({CAP_DICT, CAP_QUEUE})

    def labels(self) -> dict[str, str]:
        return {
            "runtime": "modal",
            "consistency": "eventual",
            "durability": "provider",
        }

    def _call_opts(self) -> dict[str, Any]:
        opts: dict[str, Any] = {}
        if self._environment_name is not None:
            opts["environment_name"] = self._environment_name
        if self._client is not None:
            opts["client"] = self._client
        return opts

    def _open_named(
        self,
        raw_name: str,
        *,
        kind: str,
        cache: dict[str, Any],
        created: set[str],
        modal_cls: Any,
        port_cls: type[Any],
    ) -> Any:
        if not isinstance(raw_name, str) or not raw_name:
            raise Rejected(f"{kind} name must be a non-empty str")
        mapped = map_object_name(self._namespace, raw_name)
        with self._lock:
            existing = cache.get(mapped)
            if existing is not None:
                return existing

        opts = self._call_opts()
        created_here = False
        if self._owner:
            try:
                modal_cls.objects.create(mapped, allow_existing=False, **opts)
                created_here = True
            except self._already_exists_exc:
                created_here = False
            except Exception as exc:
                raise Ambiguous(f"modal {kind} create failed for {mapped!r}: {exc}") from exc
            try:
                handle = modal_cls.from_name(mapped, create_if_missing=False, **opts)
            except Exception as exc:
                if created_here:
                    with self._lock:
                        created.add(mapped)
                raise Ambiguous(f"modal {kind} open failed for {mapped!r}: {exc}") from exc
        else:
            try:
                handle = modal_cls.from_name(mapped, create_if_missing=True, **opts)
            except Exception as exc:
                raise Ambiguous(f"modal {kind} open failed for {mapped!r}: {exc}") from exc

        port = port_cls(handle)
        with self._lock:
            if created_here:
                created.add(mapped)
            return cache.setdefault(mapped, port)

    def open_dict(self, name: str) -> _ModalDict:
        return self._open_named(
            name,
            kind="dict",
            cache=self._dicts,
            created=self._created_dicts,
            modal_cls=self._modal.Dict,
            port_cls=_ModalDict,
        )

    def open_queue(self, name: str) -> _ModalQueue:
        return self._open_named(
            name,
            kind="queue",
            cache=self._queues,
            created=self._created_queues,
            modal_cls=self._modal.Queue,
            port_cls=_ModalQueue,
        )

    def close(self) -> None:
        with self._lock:
            dicts_to_delete = sorted(self._created_dicts)
            queues_to_delete = sorted(self._created_queues)
            self._created_dicts.clear()
            self._created_queues.clear()
            self._dicts.clear()
            self._queues.clear()

        if not self._owner:
            return

        opts = self._call_opts()
        first_err: Exception | None = None
        for mapped in dicts_to_delete:
            try:
                self._modal.Dict.objects.delete(mapped, allow_missing=True, **opts)
            except Exception as exc:
                if first_err is None:
                    first_err = exc
        for mapped in queues_to_delete:
            try:
                self._modal.Queue.objects.delete(mapped, allow_missing=True, **opts)
            except Exception as exc:
                if first_err is None:
                    first_err = exc
        if first_err is not None:
            raise first_err
