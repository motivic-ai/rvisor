"""Test-only linearizable Dict/Queue/Future adapter shared across processes over a Unix socket.

This adapter exists solely for unit tests and trying `driver.py` locally without
an external service. One server thread per connection shares a single lock and
condition variable for all Dicts, Queues and Futures, plus optional fault
injection for negative driver tests.
"""

from __future__ import annotations

import base64
from collections import deque
import json
import math
import os
from pathlib import Path
import secrets
import socket
import threading
import time
from typing import Any, Sequence

from data_workloads.ports import Ambiguous, CAP_DICT, CAP_FUTURE, CAP_QUEUE, Rejected

FAULT_DROP_ACKED_QUEUE_ITEM = "drop_acked_queue_item"
FAULT_STALE_DICT_VALUE = "stale_dict_value"
FAULT_CLIENT_FATAL = "client_fatal"
FAULT_REJECT_GET = "reject_get"
FAULT_REJECT_DICT_PUT = "reject_dict_put"
FAULT_STUCK_CALL = "stuck_call"
FAULT_FUTURE_LOSE_WAKE = "future_lose_wake"

ALL_SHARED_FAULTS: frozenset[str] = frozenset(
    {
        FAULT_DROP_ACKED_QUEUE_ITEM,
        FAULT_STALE_DICT_VALUE,
        FAULT_CLIENT_FATAL,
        FAULT_REJECT_GET,
        FAULT_REJECT_DICT_PUT,
        FAULT_STUCK_CALL,
        FAULT_FUTURE_LOSE_WAKE,
    }
)


def _b64e(raw: bytes) -> str:
    return base64.b64encode(raw).decode("ascii")


def _b64d(text: str) -> bytes:
    return base64.b64decode(text.encode("ascii"))


class SharedMemoryServer:
    """Tiny multi-connection Unix-socket Dict/Queue/Future server with one lock."""

    def __init__(self, socket_path: str | Path, *, fault: str | None = None) -> None:
        if fault is not None and fault not in ALL_SHARED_FAULTS:
            raise ValueError(f"unknown fault {fault!r}")
        self.socket_path = Path(socket_path)
        self._fault = fault
        self._lock = threading.Lock()
        self._cond = threading.Condition(self._lock)
        self._dicts: dict[str, dict[str, bytes]] = {}
        self._queues: dict[str, deque[bytes]] = {}
        self._futures: dict[str, bytes | None] = {}
        self._first_dict_value: dict[tuple[str, str], bytes] = {}
        self._stale_pinned_key: tuple[str, str] | None = None
        self._dropped_once = False
        self._put_items_seen = 0
        self._ops_seen = 0

        self._stop = threading.Event()
        self._conn_lock = threading.Lock()
        self._conns: set[socket.socket] = set()
        self._threads: list[threading.Thread] = []
        self._srv: socket.socket | None = None
        self._accept_thread: threading.Thread | None = None

    def start(self) -> None:
        if self._srv is not None:
            return
        try:
            self.socket_path.unlink()
        except FileNotFoundError:
            pass
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(str(self.socket_path))
        srv.listen(128)
        srv.settimeout(0.2)
        self._srv = srv
        t = threading.Thread(target=self._accept_loop, name="shared-mem-accept", daemon=True)
        self._accept_thread = t
        t.start()

    def stop(self) -> None:
        self._stop.set()
        with self._cond:
            self._cond.notify_all()
        srv = self._srv
        self._srv = None
        if srv is not None:
            try:
                srv.close()
            except OSError:
                pass
        if self._accept_thread is not None:
            self._accept_thread.join(timeout=2.0)
            self._accept_thread = None
        with self._conn_lock:
            conns = list(self._conns)
            threads = list(self._threads)
        for conn in conns:
            try:
                conn.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                conn.close()
            except OSError:
                pass
        for t in threads:
            t.join(timeout=2.0)
        try:
            self.socket_path.unlink()
        except FileNotFoundError:
            pass

    def __enter__(self) -> SharedMemoryServer:
        self.start()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.stop()

    def _accept_loop(self) -> None:
        assert self._srv is not None
        while not self._stop.is_set():
            try:
                conn, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with self._conn_lock:
                if self._stop.is_set():
                    try:
                        conn.close()
                    except OSError:
                        pass
                    break
                self._conns.add(conn)
                t = threading.Thread(target=self._serve_conn, args=(conn,), daemon=True)
                self._threads.append(t)
                t.start()

    def _serve_conn(self, conn: socket.socket) -> None:
        try:
            rfile = conn.makefile("rb")
            wfile = conn.makefile("wb")
            try:
                for line in rfile:
                    if self._stop.is_set():
                        break
                    req = json.loads(line.decode("utf-8"))
                    resp = self._handle(req)
                    wfile.write((json.dumps(resp, separators=(",", ":")) + "\n").encode("utf-8"))
                    wfile.flush()
            finally:
                try:
                    rfile.close()
                except OSError:
                    pass
                try:
                    wfile.close()
                except OSError:
                    pass
        except (OSError, ValueError, EOFError):
            pass
        finally:
            with self._conn_lock:
                self._conns.discard(conn)
            try:
                conn.close()
            except OSError:
                pass

    def _handle(self, req: dict[str, Any]) -> dict[str, Any]:
        op = req.get("op")
        name = str(req.get("name", ""))
        with self._cond:
            self._ops_seen += 1
            if self._fault == FAULT_CLIENT_FATAL and self._ops_seen >= 2:
                return {"ok": False, "fatal": True, "error": "injected fatal error"}
            if self._fault == FAULT_STUCK_CALL and self._ops_seen >= 2:
                self._cond.wait_for(self._stop.is_set, timeout=60.0)
                return {"ok": False, "error": "server stopped during stuck call"}

            if op == "dict_put":
                if self._fault == FAULT_REJECT_DICT_PUT:
                    return {"ok": False, "rejected": True, "error": "injected put rejection"}
                key = str(req["key"])
                raw = _b64d(str(req["value_b64"]))
                store = self._dicts.setdefault(name, {})
                ckey = (name, key)
                if self._fault == FAULT_STALE_DICT_VALUE:
                    if ckey not in self._first_dict_value:
                        self._first_dict_value[ckey] = raw
                    elif self._stale_pinned_key is None:
                        self._stale_pinned_key = ckey
                store[key] = raw
                return {"ok": True}

            if op == "dict_get":
                key = str(req["key"])
                ckey = (name, key)
                if self._fault == FAULT_STALE_DICT_VALUE and self._stale_pinned_key == ckey:
                    stale = self._first_dict_value.get(ckey)
                    if stale is not None:
                        return {"ok": True, "value_b64": _b64e(stale)}
                val = self._dicts.get(name, {}).get(key)
                return {"ok": True, "value_b64": None if val is None else _b64e(val)}

            if op == "queue_put_many":
                items = [_b64d(x) for x in req["items_b64"]]
                q = self._queues.setdefault(name, deque())
                for raw in items:
                    self._put_items_seen += 1
                    if (
                        self._fault == FAULT_DROP_ACKED_QUEUE_ITEM
                        and not self._dropped_once
                        and self._put_items_seen >= 2
                    ):
                        self._dropped_once = True
                        continue
                    q.append(raw)
                if items:
                    self._cond.notify_all()
                return {"ok": True}

            if op == "queue_get_many":
                if self._fault == FAULT_REJECT_GET:
                    return {"ok": False, "rejected": True, "error": "injected get rejection"}
                n = int(req["n"])
                timeout = float(req.get("timeout", 0.0))
                if n <= 0:
                    return {"ok": True, "items_b64": []}
                deadline = None if timeout <= 0.0 else (time.monotonic() + timeout)
                q = self._queues.setdefault(name, deque())
                while not q and not self._stop.is_set():
                    if deadline is None:
                        return {"ok": True, "items_b64": []}
                    rem = deadline - time.monotonic()
                    if rem <= 0.0:
                        return {"ok": True, "items_b64": []}
                    self._cond.wait(timeout=rem)
                out: list[str] = []
                while q and len(out) < n:
                    out.append(_b64e(q.popleft()))
                return {"ok": True, "items_b64": out}

            if op == "future_create":
                handle = secrets.token_hex(16)
                self._futures[handle] = None
                return {"ok": True, "handle": handle}

            if op in ("future_resolve", "future_wait"):
                handle = str(req["handle"])
                if handle not in self._futures:
                    return {"ok": False, "rejected": True, "error": "unknown future"}
                if op == "future_resolve":
                    if self._futures[handle] is not None:
                        return {"ok": False, "rejected": True, "error": "future already resolved"}
                    self._futures[handle] = _b64d(str(req["value_b64"]))
                    self._cond.notify_all()
                    return {"ok": True}
                lost = self._fault == FAULT_FUTURE_LOSE_WAKE
                self._cond.wait_for(
                    lambda: self._stop.is_set() or (not lost and self._futures[handle] is not None),
                    timeout=float(req["timeout"]),
                )
                value = None if lost else self._futures[handle]
                return {"ok": True, "value_b64": None if value is None else _b64e(value)}

            return {"ok": False, "rejected": True, "error": f"unknown op {op!r}"}


class _SharedDict:
    def __init__(self, adapter: SharedMemoryAdapter, name: str) -> None:
        self._adapter = adapter
        self._name = name

    def put(self, key: str, value: bytes) -> None:
        if not isinstance(key, str):
            raise Rejected("dict key must be str")
        if not isinstance(value, bytes):
            raise Rejected("dict value must be bytes")
        self._adapter._rpc({"op": "dict_put", "name": self._name, "key": key, "value_b64": _b64e(value)})

    def get(self, key: str) -> bytes | None:
        if not isinstance(key, str):
            raise Rejected("dict key must be str")
        resp = self._adapter._rpc({"op": "dict_get", "name": self._name, "key": key})
        raw_b64 = resp.get("value_b64")
        return None if raw_b64 is None else _b64d(str(raw_b64))


class _SharedQueue:
    def __init__(self, adapter: SharedMemoryAdapter, name: str) -> None:
        self._adapter = adapter
        self._name = name

    @property
    def visibility_timeout_s(self) -> float:
        return 0.0

    def put(self, item: bytes) -> None:
        if not isinstance(item, bytes):
            raise Rejected("queue item must be bytes")
        self.put_many([item])

    def put_many(self, items: Sequence[bytes]) -> None:
        if isinstance(items, (bytes, bytearray, str)):
            raise Rejected("queue items must be sequence of bytes")
        raw_items = list(items)
        for item in raw_items:
            if not isinstance(item, bytes):
                raise Rejected("queue item must be bytes")
        if not raw_items:
            return
        self._adapter._rpc(
            {"op": "queue_put_many", "name": self._name, "items_b64": [_b64e(x) for x in raw_items]}
        )

    def get(self, timeout: float = 0.0) -> bytes | None:
        batch = self.get_many(1, timeout=timeout)
        return batch[0] if batch else None

    def get_many(self, n: int, timeout: float = 0.0) -> list[bytes]:
        if isinstance(n, bool) or not isinstance(n, int) or n < 0:
            raise Rejected("n must be int >= 0")
        if isinstance(timeout, bool) or not isinstance(timeout, (int, float)) or not math.isfinite(timeout) or timeout < 0.0:
            raise Rejected("timeout must be finite float >= 0")
        if n == 0:
            return []
        resp = self._adapter._rpc(
            {"op": "queue_get_many", "name": self._name, "n": n, "timeout": float(timeout)},
            ambig_items=None,
        )
        return [_b64d(str(x)) for x in resp.get("items_b64", [])]


class _SharedFuture:
    def __init__(self, adapter: SharedMemoryAdapter, handle: str) -> None:
        self._adapter = adapter
        self._handle = handle

    def resolve(self, value: bytes) -> None:
        self._adapter._rpc({"op": "future_resolve", "handle": self._handle, "value_b64": _b64e(value)})

    def wait(self, timeout: float) -> bytes | None:
        resp = self._adapter._rpc({"op": "future_wait", "handle": self._handle, "timeout": float(timeout)})
        raw_b64 = resp.get("value_b64")
        return None if raw_b64 is None else _b64d(str(raw_b64))


class SharedMemoryAdapter:
    """Client `Adapter` connected to a `SharedMemoryServer` over a Unix socket."""

    def __init__(self, socket_path: str | Path, *, name: str = "memory-shared") -> None:
        self.name = name
        self._socket_path = os.fspath(socket_path)
        self._lock = threading.Lock()
        self._sock: socket.socket | None = None
        self._rfile: Any = None
        self._wfile: Any = None
        self._connect()

    def _connect(self) -> None:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.connect(self._socket_path)
        self._sock = sock
        self._rfile = sock.makefile("rb")
        self._wfile = sock.makefile("wb")

    def capabilities(self) -> frozenset[str]:
        return frozenset({CAP_DICT, CAP_QUEUE, CAP_FUTURE})

    def labels(self) -> dict[str, str]:
        return {
            "runtime": "memory-shared",
            "consistency": "linearizable",
            "durability": "memory",
        }

    def open_dict(self, name: str) -> _SharedDict:
        return _SharedDict(self, name)

    def open_queue(self, name: str) -> _SharedQueue:
        return _SharedQueue(self, name)

    def create_future(self) -> tuple[bytes, _SharedFuture]:
        handle = str(self._rpc({"op": "future_create"})["handle"])
        return handle.encode("ascii"), _SharedFuture(self, handle)

    def open_future(self, handle: bytes) -> _SharedFuture:
        return _SharedFuture(self, handle.decode("ascii"))

    def _rpc(self, req: dict[str, Any], *, ambig_items: Sequence[bytes] | None = None) -> dict[str, Any]:
        payload = (json.dumps(req, separators=(",", ":")) + "\n").encode("utf-8")
        with self._lock:
            if self._wfile is None or self._rfile is None:
                raise Rejected("SharedMemoryAdapter is closed")
            try:
                self._wfile.write(payload)
                self._wfile.flush()
                line = self._rfile.readline()
            except OSError as exc:
                raise Ambiguous(f"shared memory socket error: {exc}", items=ambig_items) from exc
            if not line:
                raise Ambiguous("shared memory server closed connection", items=ambig_items)
            resp = json.loads(line.decode("utf-8"))
        if resp.get("ok"):
            return resp
        err = str(resp.get("error", "server error"))
        if resp.get("fatal"):
            raise RuntimeError(err)
        if resp.get("rejected"):
            raise Rejected(err)
        raise Ambiguous(err, items=ambig_items)

    def close(self) -> None:
        with self._lock:
            for obj in (self._rfile, self._wfile, self._sock):
                if obj is not None:
                    try:
                        obj.close()
                    except OSError:
                        pass
            self._rfile = None
            self._wfile = None
            self._sock = None
