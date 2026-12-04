"""Comprehensive unit & loopback integration tests for the RVDT v2 binary Python SDK.

Runs an exact in-process `RVDT` v2 binary server implementing `WIRE_PROTOCOL.md` over
ephemeral loopback TCP (`127.0.0.1:0`) and Unix domain sockets inside fresh temp dirs.
Zero JSON, zero external dependencies.
"""

from __future__ import annotations

import asyncio
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
import importlib.util
import os
import pickle
import secrets
import socket
import tempfile
import threading
import time
from typing import Any
import unittest

import collections.abc
import rvisor
from rvisor.data import ABSENT, DictTxDelete, DictTxPut, FutureHandle
from rvisor.errors import (
    BoundViolationError,
    CasMismatchError,
    ConfigurationError,
    DataError,
    DataTimeoutError,
    DrainingError,
    FutureError,
    FutureResolvedError,
    LockContendedError,
    LockExpiredError,
    LockNotHeldError,
    LockTakenError,
    NotLeaderError,
    RingLaggedError,
    RvisorTimeoutError,
    TransportError,
    TxConflictError,
)
from rvisor.sdk import reset_default_client
from rvisor.data_client import (
    BufReader,
    BufWriter,
    Consistency,
    DATA_FRAME_MAGIC,
    DATA_PROTO_VERSION,
    DICT_TX_OP_DELETE,
    DICT_TX_OP_PUT,
    DataClient,
    FLAG_DURABLE,
    FLAG_RESPONSE,
    FLAG_STALE_OK,
    FLAG_STREAM_END,
    HEADER_SIZE,
    HEADER_STRUCT,
    KNOWN_FLAGS_MASK,
    LockMode,
    MAX_FRAME_PAYLOAD,
    OBJ_FLAG_SINGLE_READER,
    ObjectKind,
    Opcode,
    RING_FROM_CURSOR,
    RING_SEEK_EARLIEST,
    RING_SEEK_TAIL,
    StatusCode,
    decode_status_error,
    resolve_data_url,
)


def _now_ms() -> int:
    return int(time.time() * 1000)


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray(n)
    mv = memoryview(buf)
    got = 0
    while got < n:
        r = sock.recv_into(mv[got:], n - got)
        if r == 0:
            raise EOFError("client closed connection")
        got += r
    return bytes(buf)


# ---------------------------------------------------------------------------
# In-Process Spec-Exact RVDT v2 Binary Server
# ---------------------------------------------------------------------------


@dataclass
class _MockRingState:
    capacity: int = 65536
    max_bytes: int = 64 * 1024 * 1024
    earliest_seq: int = 0
    tail_seq: int = 0
    entries: deque[tuple[int, bytes]] = field(default_factory=deque)
    total_bytes: int = 0
    cursors: dict[str, int] = field(default_factory=dict)


@dataclass
class _MockQueueInFlight:
    delivery_id: int
    seq: int
    attempts: int
    payload: bytes
    consumer_id: str
    visible_at_ms: int


@dataclass
class _MockQueueState:
    default_vis_ms: int = 30_000
    single_reader: bool = False
    next_seq: int = 0
    next_delivery_id: int = 1
    queued: deque[tuple[int, int, bytes]] = field(default_factory=deque)  # (seq, attempts, payload)
    in_flight: dict[int, _MockQueueInFlight] = field(default_factory=dict)
    total_enqueued: int = 0
    total_acked: int = 0
    total_redelivered: int = 0
    total_expired: int = 0
    put_ms: dict[int, int] = field(default_factory=dict)  # seq -> first put time
    expire_at_ms: dict[int, int] = field(default_factory=dict)  # seq -> absolute expiry ms (0=none)


@dataclass
class _MockDictState:
    version: int = 0
    data: dict[bytes, tuple[int, bytes]] = field(default_factory=dict)  # key -> (version, value)


@dataclass
class _MockCounterState:
    value: int = 0
    min_val: int | None = None
    max_val: int | None = None


@dataclass
class _MockLockHolder:
    holder_id: str
    mode: int
    fencing_token: int
    expires_at_ms: int
    depth: int


@dataclass
class _MockLockState:
    default_ttl_ms: int = 30_000
    next_token: int = 1
    exclusive: _MockLockHolder | None = None
    shared: dict[str, _MockLockHolder] = field(default_factory=dict)
    # Track expired / released leases for accurate LockExpired vs LockTaken checks:
    # (holder_id, token) -> expired_at_ms
    expired_leases: dict[tuple[str, int], int] = field(default_factory=dict)
    last_active_holder: str | None = None
    last_active_token: int = 0


@dataclass
class _MockFutureState:
    read_token: int
    write_token: int
    resolved: bool = False
    is_error: bool = False
    error_code: int = 0
    payload: bytes = b""
    resolved_at_ms: int = 0
    next_delivery_id: int = 1
    acked_subs: set[str] = field(default_factory=set)
    deliveries: dict[int, str] = field(default_factory=dict)  # delivery_id -> subscriber_id


@dataclass
class _MockObject:
    object_id: int
    kind: ObjectKind
    namespace: str
    name: str
    ephemeral: bool
    session_id: int
    consistency: Consistency
    durable_default: bool
    state: Any


class _MockRvdtServer:
    """In-process binary `RVDT` v2 server speaking `WIRE_PROTOCOL.md` byte-for-byte."""

    def __init__(
        self,
        *,
        unix_path: str | None = None,
        force_hello_version: int | None = None,
        close_after_first_rpc: bool = False,
        corrupt_next_response: str | None = None,
    ) -> None:
        self.unix_path = unix_path
        self.force_hello_version = force_hello_version
        self.close_after_first_rpc = close_after_first_rpc
        self.corrupt_next_response = corrupt_next_response

        self._lock = threading.Lock()
        self._cond = threading.Condition(self._lock)
        self._stop = threading.Event()
        self._next_session_id = 1
        self._next_object_id = 1
        self._sessions: dict[int, tuple[int, str]] = {}
        self._objects: dict[int, _MockObject] = {}
        self._named: dict[tuple[str, str], int] = {}

        self.accepted_connections = 0
        self.rpc_count = 0
        self.recorded_flags: list[tuple[int, int]] = []  # (opcode, flags)

        if unix_path is not None:
            self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self._sock.bind(unix_path)
            self._sock.listen(32)
            self.addr = unix_path
            self.url = f"unix://{unix_path}"
        else:
            self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            self._sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            self._sock.bind(("127.0.0.1", 0))
            self._sock.listen(32)
            host, port = self._sock.getsockname()
            self.addr = f"{host}:{port}"
            self.url = f"rvdt://{host}:{port}"

        self._thread = threading.Thread(target=self._accept_loop, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._stop.set()
        with self._cond:
            self._cond.notify_all()
        try:
            self._sock.close()
        except OSError:
            pass
        self._thread.join(timeout=3.0)

    def _accept_loop(self) -> None:
        self._sock.settimeout(0.1)
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            if self.unix_path is None:
                try:
                    conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                except OSError:
                    pass
            with self._lock:
                self.accepted_connections += 1
            threading.Thread(target=self._serve_conn, args=(conn,), daemon=True).start()

    @staticmethod
    def _err_str(status: StatusCode, msg: str) -> tuple[int, bytes]:
        w = BufWriter()
        w.write_str(msg)
        return int(status), w.to_bytes()

    def _serve_conn(self, conn: socket.socket) -> None:
        conn.settimeout(0.2)
        non_hello_count = 0
        try:
            while not self._stop.is_set():
                try:
                    raw_hdr = _recv_exact(conn, HEADER_SIZE)
                except socket.timeout:
                    continue
                except (EOFError, OSError):
                    break

                magic, version, flags, opcode, _req_status, stream_id, payload_len = (
                    HEADER_STRUCT.unpack(raw_hdr)
                )
                if magic != DATA_FRAME_MAGIC or version != DATA_PROTO_VERSION:
                    status, resp = self._err_str(
                        StatusCode.INVALID_FRAME, "bad magic or unsupported version"
                    )
                    self._send_frame(conn, opcode, status, stream_id, resp)
                    break
                if (flags & ~KNOWN_FLAGS_MASK) != 0 or payload_len > MAX_FRAME_PAYLOAD:
                    status, resp = self._err_str(
                        StatusCode.INVALID_FRAME, "unknown flags or oversized payload"
                    )
                    self._send_frame(conn, opcode, status, stream_id, resp)
                    break

                conn.settimeout(5.0)
                try:
                    payload = _recv_exact(conn, payload_len)
                except (EOFError, OSError):
                    break
                conn.settimeout(0.2)

                with self._lock:
                    self.recorded_flags.append((opcode, flags))
                    if opcode != Opcode.HELLO:
                        self.rpc_count += 1
                        non_hello_count += 1

                status, resp_payload = self._dispatch(opcode, flags, payload)
                try:
                    self._send_frame(conn, opcode, status, stream_id, resp_payload)
                except OSError:
                    break

                if self.close_after_first_rpc and non_hello_count == 1:
                    break
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def _send_frame(
        self,
        conn: socket.socket,
        opcode: int,
        status: int,
        stream_id: int,
        payload: bytes,
    ) -> None:
        magic = DATA_FRAME_MAGIC
        ver = DATA_PROTO_VERSION
        resp_flags = FLAG_RESPONSE | FLAG_STREAM_END
        resp_sid = stream_id
        resp_len = len(payload)

        corrupt = self.corrupt_next_response
        if corrupt is not None and opcode != Opcode.HELLO:
            self.corrupt_next_response = None
            if corrupt == "bad_magic":
                magic = b"NOPE"
            elif corrupt == "bad_version":
                ver = 99
            elif corrupt == "unknown_flags":
                resp_flags |= 0x8000
            elif corrupt == "missing_response_flag":
                resp_flags = FLAG_STREAM_END
            elif corrupt == "missing_stream_end":
                resp_flags = FLAG_RESPONSE
            elif corrupt == "bad_stream_id":
                resp_sid = stream_id + 12345
            elif corrupt == "oversized_len":
                resp_len = MAX_FRAME_PAYLOAD + 1
                payload = b""
            elif corrupt == "trailing_bytes":
                payload = payload + b"\xde\xad"
                resp_len = len(payload)

        hdr = HEADER_STRUCT.pack(magic, ver, resp_flags, opcode, status, resp_sid, resp_len)
        conn.sendall(hdr + payload)

    def _sweep_queue_locked(self, qs: _MockQueueState, now: int) -> None:
        live_queued: deque[tuple[int, int, bytes]] = deque()
        for seq, attempts, raw in qs.queued:
            exp = qs.expire_at_ms.get(seq, 0)
            if exp != 0 and exp <= now:
                qs.total_expired += 1
            else:
                live_queued.append((seq, attempts, raw))
        qs.queued = live_queued

        expired = [
            did for did, inf in qs.in_flight.items() if inf.visible_at_ms <= now
        ]
        for did in expired:
            inf = qs.in_flight.pop(did)
            exp = qs.expire_at_ms.get(inf.seq, 0)
            if exp != 0 and exp <= now:
                qs.total_expired += 1
            else:
                qs.queued.appendleft((inf.seq, inf.attempts, inf.payload))
                qs.total_redelivered += 1

    def _sweep_lock_locked(self, ls: _MockLockState, now: int) -> None:
        if ls.exclusive is not None and ls.exclusive.expires_at_ms <= now:
            old = ls.exclusive
            ls.exclusive = None
            ls.expired_leases[(old.holder_id, old.fencing_token)] = old.expires_at_ms
        expired_shared = [
            hid for hid, h in ls.shared.items() if h.expires_at_ms <= now
        ]
        for hid in expired_shared:
            old = ls.shared.pop(hid)
            ls.expired_leases[(old.holder_id, old.fencing_token)] = old.expires_at_ms

    def _dispatch(self, opcode: int, flags: int, payload: bytes) -> tuple[int, bytes]:
        r = BufReader(payload)

        if opcode == Opcode.HELLO:
            min_v = r.read_u16()
            max_v = r.read_u16()
            _client_name = r.read_str()
            if self.force_hello_version is not None:
                neg = self.force_hello_version
            elif min_v <= DATA_PROTO_VERSION <= max_v:
                neg = DATA_PROTO_VERSION
            else:
                return self._err_str(StatusCode.INVALID_FRAME, "incompatible protocol version")
            w = BufWriter()
            w.write_u16(neg)
            w.write_u32(1)
            w.write_str("local-test-region")
            w.write_u64(42)
            w.write_u32(MAX_FRAME_PAYLOAD)
            return int(StatusCode.OK), w.to_bytes()

        if opcode == Opcode.PING:
            nonce = r.read_u64()
            w = BufWriter()
            w.write_u64(nonce)
            w.write_u64(_now_ms())
            return int(StatusCode.OK), w.to_bytes()

        if opcode == Opcode.OPEN_SESSION:
            ttl_ms = r.read_u64() or 60_000
            label = r.read_str()
            with self._lock:
                sid = self._next_session_id
                self._next_session_id += 1
                exp = _now_ms() + ttl_ms
                self._sessions[sid] = (exp, label)
            w = BufWriter()
            w.write_u64(sid)
            w.write_u64(exp)
            return int(StatusCode.OK), w.to_bytes()

        if opcode == Opcode.HEARTBEAT_SESSION:
            sid = r.read_u64()
            ttl_ms = r.read_u64() or 60_000
            with self._lock:
                if sid not in self._sessions:
                    return self._err_str(StatusCode.NOT_FOUND, f"session {sid} not found")
                _, label = self._sessions[sid]
                exp = _now_ms() + ttl_ms
                self._sessions[sid] = (exp, label)
            w = BufWriter()
            w.write_u64(exp)
            return int(StatusCode.OK), w.to_bytes()

        if opcode == Opcode.CLOSE_SESSION:
            sid = r.read_u64()
            reaped = 0
            with self._cond:
                self._sessions.pop(sid, None)
                to_del = [
                    oid
                    for oid, obj in self._objects.items()
                    if obj.ephemeral and obj.session_id == sid
                ]
                for oid in to_del:
                    self._objects.pop(oid, None)
                    reaped += 1
                self._cond.notify_all()
            w = BufWriter()
            w.write_u32(reaped)
            return int(StatusCode.OK), w.to_bytes()

        if opcode == Opcode.CREATE_OR_OPEN_OBJECT:
            kind = ObjectKind(r.read_u8())
            ns = r.read_str()
            name = r.read_str()
            session_id = r.read_u64()
            consistency = Consistency(r.read_u8())
            durable_default = r.read_u8() != 0
            capacity = r.read_u64()
            max_bytes = r.read_u64()
            ttl_ms = r.read_u64()
            obj_flags = r.read_u32()
            min_val = r.read_opt_i64()
            max_val = r.read_opt_i64()
            _home_region = r.read_str()

            with self._lock:
                if name:
                    existing_id = self._named.get((ns, name))
                    if existing_id is not None and existing_id in self._objects:
                        obj = self._objects[existing_id]
                        if obj.kind != kind:
                            return self._err_str(
                                StatusCode.KIND_MISMATCH,
                                f"object {ns}/{name} has kind {obj.kind.name}, requested {kind.name}",
                            )
                        rt = obj.state.read_token if kind == ObjectKind.FUTURE else 0
                        wt = obj.state.write_token if kind == ObjectKind.FUTURE else 0
                        w = BufWriter()
                        w.write_u64(obj.object_id)
                        w.write_u8(0)
                        w.write_u8(int(obj.kind))
                        w.write_u8(int(obj.consistency))
                        w.write_u128(rt)
                        w.write_u128(wt)
                        return int(StatusCode.OK), w.to_bytes()

                oid = self._next_object_id
                self._next_object_id += 1
                read_tok = 0
                write_tok = 0
                if kind == ObjectKind.RING:
                    state: Any = _MockRingState(
                        capacity=capacity if capacity > 0 else 65536,
                        max_bytes=max_bytes if max_bytes > 0 else 64 * 1024 * 1024,
                    )
                elif kind == ObjectKind.QUEUE:
                    state = _MockQueueState(
                        default_vis_ms=ttl_ms if ttl_ms > 0 else 30_000,
                        single_reader=(obj_flags & OBJ_FLAG_SINGLE_READER) != 0,
                    )
                elif kind == ObjectKind.DICT:
                    state = _MockDictState()
                elif kind == ObjectKind.COUNTER:
                    state = _MockCounterState(min_val=min_val, max_val=max_val)
                elif kind in (ObjectKind.LOCK, ObjectKind.RLOCK, ObjectKind.RWLOCK):
                    state = _MockLockState(default_ttl_ms=ttl_ms if ttl_ms > 0 else 30_000)
                elif kind == ObjectKind.FUTURE:
                    read_tok = int.from_bytes(secrets.token_bytes(16), "little")
                    write_tok = int.from_bytes(secrets.token_bytes(16), "little")
                    state = _MockFutureState(read_token=read_tok, write_token=write_tok)
                else:
                    return self._err_str(StatusCode.INVALID_ARGUMENT, f"unknown kind {kind}")

                obj = _MockObject(
                    object_id=oid,
                    kind=kind,
                    namespace=ns,
                    name=name,
                    ephemeral=(name == ""),
                    session_id=session_id,
                    consistency=consistency,
                    durable_default=durable_default,
                    state=state,
                )
                self._objects[oid] = obj
                if name:
                    self._named[(ns, name)] = oid

            w = BufWriter()
            w.write_u64(oid)
            w.write_u8(1)
            w.write_u8(int(kind))
            w.write_u8(int(consistency))
            w.write_u128(read_tok)
            w.write_u128(write_tok)
            return int(StatusCode.OK), w.to_bytes()

        if opcode == Opcode.DELETE_OBJECT:
            oid = r.read_u64()
            with self._cond:
                obj = self._objects.pop(oid, None)
                if obj is not None and obj.name:
                    self._named.pop((obj.namespace, obj.name), None)
                self._cond.notify_all()
            w = BufWriter()
            w.write_u8(1 if obj is not None else 0)
            return int(StatusCode.OK), w.to_bytes()

        if opcode == Opcode.LIST_OBJECTS:
            ns_filter = r.read_str()
            kind_filter = r.read_u8()
            with self._lock:
                items = [
                    o
                    for o in self._objects.values()
                    if (not ns_filter or o.namespace == ns_filter)
                    and (kind_filter == 0 or int(o.kind) == kind_filter)
                ]
            w = BufWriter()
            w.write_u32(len(items))
            for o in items:
                w.write_u64(o.object_id)
                w.write_u8(int(o.kind))
                w.write_u8(1 if o.ephemeral else 0)
                w.write_u8(int(o.consistency))
                w.write_str(o.namespace)
                w.write_str(o.name)
            return int(StatusCode.OK), w.to_bytes()

        if opcode == Opcode.CANCEL_STREAM:
            _target = r.read_u64()
            w = BufWriter()
            w.write_u8(1)
            return int(StatusCode.OK), w.to_bytes()

        # All remaining opcodes start with object_id: u64
        oid = r.read_u64()
        with self._cond:
            obj = self._objects.get(oid)
            if obj is None:
                return self._err_str(StatusCode.NOT_FOUND, f"object {oid} not found")

            # --- Ring ---
            if opcode == Opcode.RING_APPEND:
                if obj.kind != ObjectKind.RING:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Ring")
                rs: _MockRingState = obj.state
                count = r.read_u32()
                items = [r.read_bytes() for _ in range(count)]
                if count == 0:
                    first_seq = rs.tail_seq
                    last_seq = rs.tail_seq
                else:
                    first_seq = rs.tail_seq
                    for raw in items:
                        seq = rs.tail_seq
                        rs.tail_seq += 1
                        rs.entries.append((seq, raw))
                        rs.total_bytes += len(raw)
                        while len(rs.entries) > rs.capacity or (
                            rs.total_bytes > rs.max_bytes and len(rs.entries) > 1
                        ):
                            _, old_raw = rs.entries.popleft()
                            rs.total_bytes -= len(old_raw)
                    rs.earliest_seq = rs.entries[0][0] if rs.entries else rs.tail_seq
                    last_seq = rs.tail_seq - 1
                    self._cond.notify_all()
                w = BufWriter()
                w.write_u64(first_seq)
                w.write_u64(last_seq)
                w.write_u64(rs.tail_seq)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.RING_FETCH:
                if obj.kind != ObjectKind.RING:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Ring")
                rs = obj.state
                reader_id = r.read_str()
                from_seq = r.read_u64()
                max_items = r.read_u32()
                max_bytes = r.read_u32() or (4 * 1024 * 1024)
                wait_ms = r.read_u32()
                deadline = time.monotonic() + (wait_ms / 1000.0)
                while True:
                    cur = (
                        rs.cursors.get(reader_id, rs.earliest_seq)
                        if from_seq == RING_FROM_CURSOR
                        else from_seq
                    )
                    if cur < rs.earliest_seq:
                        w = BufWriter()
                        w.write_u64(cur)
                        w.write_u64(rs.earliest_seq)
                        w.write_u64(rs.tail_seq)
                        w.write_str("reader lagged behind ring retention")
                        return int(StatusCode.RING_LAGGED), w.to_bytes()

                    batch: list[tuple[int, bytes]] = []
                    used_bytes = 0
                    for seq, raw in rs.entries:
                        if seq < cur:
                            continue
                        if max_items > 0 and len(batch) >= max_items:
                            break
                        if batch and used_bytes + len(raw) > max_bytes:
                            break
                        batch.append((seq, raw))
                        used_bytes += len(raw)
                    if batch or wait_ms == 0 or time.monotonic() >= deadline or self._stop.is_set():
                        next_seq = (batch[-1][0] + 1) if batch else cur
                        rs.cursors[reader_id] = next_seq
                        w = BufWriter()
                        w.write_u64(next_seq)
                        w.write_u64(rs.tail_seq)
                        w.write_u32(len(batch))
                        for seq, raw in batch:
                            w.write_u64(seq)
                            w.write_bytes(raw)
                        return int(StatusCode.OK), w.to_bytes()
                    self._cond.wait(timeout=max(0.005, deadline - time.monotonic()))

            if opcode == Opcode.RING_SEEK:
                if obj.kind != ObjectKind.RING:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Ring")
                rs = obj.state
                reader_id = r.read_str()
                target = r.read_u64()
                if target == RING_SEEK_TAIL:
                    new_cur = rs.tail_seq
                elif target == RING_SEEK_EARLIEST:
                    new_cur = rs.earliest_seq
                else:
                    new_cur = target
                rs.cursors[reader_id] = new_cur
                w = BufWriter()
                w.write_u64(new_cur)
                w.write_u64(rs.earliest_seq)
                w.write_u64(rs.tail_seq)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.RING_STATS:
                if obj.kind != ObjectKind.RING:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Ring")
                rs = obj.state
                w = BufWriter()
                w.write_u64(rs.earliest_seq)
                w.write_u64(rs.tail_seq)
                w.write_u64(len(rs.entries))
                w.write_u64(rs.total_bytes)
                w.write_u64(rs.capacity)
                return int(StatusCode.OK), w.to_bytes()

            # --- Queue ---
            if opcode == Opcode.QUEUE_PUT:
                if obj.kind != ObjectKind.QUEUE:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Queue")
                qs: _MockQueueState = obj.state
                max_wait_ms = r.read_u64()
                count = r.read_u32()
                items = [r.read_bytes() for _ in range(count)]
                now = _now_ms()
                self._sweep_queue_locked(qs, now)
                exp = 0 if max_wait_ms == 0 else now + max_wait_ms
                if count == 0:
                    first_seq = qs.next_seq
                    last_seq = qs.next_seq
                else:
                    first_seq = qs.next_seq
                    for raw in items:
                        seq = qs.next_seq
                        qs.next_seq += 1
                        qs.queued.append((seq, 0, raw))
                        qs.put_ms[seq] = now
                        qs.expire_at_ms[seq] = exp
                        qs.total_enqueued += 1
                    last_seq = qs.next_seq - 1
                    self._cond.notify_all()
                w = BufWriter()
                w.write_u64(first_seq)
                w.write_u64(last_seq)
                w.write_u64(len(qs.queued))
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.QUEUE_GET:
                if obj.kind != ObjectKind.QUEUE:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Queue")
                qs = obj.state
                consumer_id = r.read_str()
                max_items = max(1, r.read_u32())
                wait_ms = r.read_u32()
                vis_ms = r.read_u64() or qs.default_vis_ms
                auto_ack = r.read_u8() != 0
                deadline = time.monotonic() + (wait_ms / 1000.0)
                while True:
                    now = _now_ms()
                    self._sweep_queue_locked(qs, now)
                    if qs.queued or wait_ms == 0 or time.monotonic() >= deadline or self._stop.is_set():
                        delivered: list[tuple[int, int, int, bytes]] = []
                        while qs.queued and len(delivered) < max_items:
                            seq, prev_attempts, raw = qs.queued.popleft()
                            attempts = prev_attempts + 1
                            if qs.single_reader or auto_ack:
                                qs.total_acked += 1
                                delivered.append((0, seq, attempts, raw))
                            else:
                                did = qs.next_delivery_id
                                qs.next_delivery_id += 1
                                qs.in_flight[did] = _MockQueueInFlight(
                                    delivery_id=did,
                                    seq=seq,
                                    attempts=attempts,
                                    payload=raw,
                                    consumer_id=consumer_id,
                                    visible_at_ms=now + vis_ms,
                                )
                                delivered.append((did, seq, attempts, raw))
                        w = BufWriter()
                        w.write_u32(len(delivered))
                        for did, seq, attempts, raw in delivered:
                            w.write_u64(did)
                            w.write_u64(seq)
                            w.write_u32(attempts)
                            w.write_bytes(raw)
                        return int(StatusCode.OK), w.to_bytes()
                    self._cond.wait(timeout=min(0.05, max(0.005, deadline - time.monotonic())))

            if opcode == Opcode.QUEUE_ACK:
                if obj.kind != ObjectKind.QUEUE:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Queue")
                qs = obj.state
                count = r.read_u32()
                acked = 0
                for _ in range(count):
                    did = r.read_u64()
                    if qs.in_flight.pop(did, None) is not None:
                        qs.total_acked += 1
                        acked += 1
                w = BufWriter()
                w.write_u32(acked)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.QUEUE_NACK:
                if obj.kind != ObjectKind.QUEUE:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Queue")
                qs = obj.state
                count = r.read_u32()
                requeued = 0
                for _ in range(count):
                    did = r.read_u64()
                    inf = qs.in_flight.pop(did, None)
                    if inf is not None:
                        qs.queued.appendleft((inf.seq, inf.attempts, inf.payload))
                        qs.total_redelivered += 1
                        requeued += 1
                if requeued > 0:
                    self._cond.notify_all()
                w = BufWriter()
                w.write_u32(requeued)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.QUEUE_STATS:
                if obj.kind != ObjectKind.QUEUE:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Queue")
                qs = obj.state
                now = _now_ms()
                self._sweep_queue_locked(qs, now)
                w = BufWriter()
                w.write_u64(len(qs.queued))
                w.write_u64(len(qs.in_flight))
                w.write_u64(qs.total_enqueued)
                w.write_u64(qs.total_acked)
                w.write_u64(qs.total_redelivered)
                w.write_u8(1 if qs.single_reader else 0)
                age = max((now - qs.put_ms[seq] for seq, _, _ in qs.queued), default=None)
                w.write_u8(0 if age is None else 1)
                if age is not None:
                    w.write_u64(age)
                w.write_u64(qs.total_expired)
                return int(StatusCode.OK), w.to_bytes()

            # --- Dict ---
            if opcode == Opcode.DICT_GET:
                if obj.kind != ObjectKind.DICT:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Dict")
                ds: _MockDictState = obj.state
                count = r.read_u32()
                keys = [r.read_bytes() for _ in range(count)]
                w = BufWriter()
                w.write_u32(len(keys))
                for k in keys:
                    entry = ds.data.get(k)
                    if entry is None:
                        w.write_u8(0)
                    else:
                        w.write_u8(1)
                        w.write_u64(entry[0])
                        w.write_bytes(entry[1])
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.DICT_PUT:
                if obj.kind != ObjectKind.DICT:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Dict")
                ds = obj.state
                count = r.read_u32()
                pairs = [(r.read_bytes(), r.read_bytes()) for _ in range(count)]
                if pairs:
                    ds.version += 1
                    for k, v in pairs:
                        ds.data[k] = (ds.version, v)
                w = BufWriter()
                w.write_u64(ds.version)
                w.write_u32(len(pairs))
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.DICT_DELETE:
                if obj.kind != ObjectKind.DICT:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Dict")
                ds = obj.state
                count = r.read_u32()
                keys = [r.read_bytes() for _ in range(count)]
                deleted = 0
                for k in keys:
                    if ds.data.pop(k, None) is not None:
                        deleted += 1
                if deleted > 0:
                    ds.version += 1
                w = BufWriter()
                w.write_u32(deleted)
                w.write_u64(ds.version)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.DICT_CAS:
                if obj.kind != ObjectKind.DICT:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Dict")
                ds = obj.state
                key = r.read_bytes()
                expected = r.read_opt_bytes()
                new_val = r.read_opt_bytes()
                cur_entry = ds.data.get(key)
                cur_bytes = None if cur_entry is None else cur_entry[1]
                if cur_bytes == expected:
                    ds.version += 1
                    if new_val is None:
                        ds.data.pop(key, None)
                    else:
                        ds.data[key] = (ds.version, new_val)
                    swapped = 1
                    out_cur = new_val
                else:
                    swapped = 0
                    out_cur = cur_bytes
                w = BufWriter()
                w.write_u8(swapped)
                w.write_u64(ds.version)
                w.write_opt_bytes(out_cur)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.DICT_KEYS:
                if obj.kind != ObjectKind.DICT:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Dict")
                ds = obj.state
                prefix = r.read_bytes()
                cursor = r.read_u64()
                limit = r.read_u32()
                matched = sorted(k for k in ds.data.keys() if k.startswith(prefix))
                total_len = len(matched)
                page = matched[cursor : cursor + limit] if limit > 0 else matched[cursor:]
                next_cur = cursor + len(page)
                done = 1 if next_cur >= total_len else 0
                w = BufWriter()
                w.write_u64(next_cur)
                w.write_u8(done)
                w.write_u64(total_len)
                w.write_u32(len(page))
                for k in page:
                    w.write_bytes(k)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.DICT_TX:
                if obj.kind != ObjectKind.DICT:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Dict")
                ds = obj.state
                check_count = r.read_u32()
                checks = [(r.read_bytes(), r.read_u64()) for _ in range(check_count)]
                write_count = r.read_u32()
                writes: list[tuple[int, bytes, bytes]] = []
                for _ in range(write_count):
                    op = r.read_u8()
                    k = r.read_bytes()
                    v = r.read_bytes() if op == DICT_TX_OP_PUT else b""
                    writes.append((op, k, v))
                for k, exp_ver in checks:
                    cur = ds.data.get(k)
                    cur_ver = 0 if cur is None else cur[0]
                    if cur_ver != exp_ver:
                        return self._err_str(
                            StatusCode.TX_CONFLICT,
                            f"version mismatch on key {k!r}: expected {exp_ver}, actual {cur_ver}",
                        )
                ds.version += 1
                for op, k, v in writes:
                    if op == DICT_TX_OP_PUT:
                        ds.data[k] = (ds.version, v)
                    elif op == DICT_TX_OP_DELETE:
                        ds.data.pop(k, None)
                w = BufWriter()
                w.write_u8(1)
                w.write_u64(ds.version)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.DICT_LEN:
                if obj.kind != ObjectKind.DICT:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Dict")
                ds = obj.state
                w = BufWriter()
                w.write_u64(len(ds.data))
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.DICT_CLEAR:
                if obj.kind != ObjectKind.DICT:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Dict")
                ds = obj.state
                cleared = len(ds.data)
                ds.data.clear()
                if cleared > 0:
                    ds.version += 1
                w = BufWriter()
                w.write_u64(cleared)
                w.write_u64(ds.version)
                return int(StatusCode.OK), w.to_bytes()

            # --- Counter ---
            if opcode == Opcode.COUNTER_ADD:
                if obj.kind != ObjectKind.COUNTER:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Counter")
                cs: _MockCounterState = obj.state
                delta = r.read_i64()
                candidate = cs.value + delta
                if (cs.min_val is not None and candidate < cs.min_val) or (
                    cs.max_val is not None and candidate > cs.max_val
                ):
                    w = BufWriter()
                    w.write_i64(cs.value)
                    w.write_opt_i64(cs.min_val)
                    w.write_opt_i64(cs.max_val)
                    w.write_str(f"counter delta {delta} violates bounds")
                    return int(StatusCode.BOUND_VIOLATED), w.to_bytes()
                cs.value = candidate
                w = BufWriter()
                w.write_i64(cs.value)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.COUNTER_GET:
                if obj.kind != ObjectKind.COUNTER:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Counter")
                cs = obj.state
                w = BufWriter()
                w.write_i64(cs.value)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.COUNTER_SET:
                if obj.kind != ObjectKind.COUNTER:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Counter")
                cs = obj.state
                new_val = r.read_i64()
                if (cs.min_val is not None and new_val < cs.min_val) or (
                    cs.max_val is not None and new_val > cs.max_val
                ):
                    w = BufWriter()
                    w.write_i64(cs.value)
                    w.write_opt_i64(cs.min_val)
                    w.write_opt_i64(cs.max_val)
                    w.write_str(f"counter set {new_val} violates bounds")
                    return int(StatusCode.BOUND_VIOLATED), w.to_bytes()
                prev = cs.value
                cs.value = new_val
                w = BufWriter()
                w.write_i64(prev)
                w.write_i64(cs.value)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.COUNTER_CAS:
                if obj.kind != ObjectKind.COUNTER:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Counter")
                cs = obj.state
                expected = r.read_i64()
                new_val = r.read_i64()
                if cs.value != expected:
                    w = BufWriter()
                    w.write_u8(0)
                    w.write_i64(cs.value)
                    return int(StatusCode.OK), w.to_bytes()
                if (cs.min_val is not None and new_val < cs.min_val) or (
                    cs.max_val is not None and new_val > cs.max_val
                ):
                    w = BufWriter()
                    w.write_i64(cs.value)
                    w.write_opt_i64(cs.min_val)
                    w.write_opt_i64(cs.max_val)
                    w.write_str("counter CAS violates bounds")
                    return int(StatusCode.BOUND_VIOLATED), w.to_bytes()
                cs.value = new_val
                w = BufWriter()
                w.write_u8(1)
                w.write_i64(cs.value)
                return int(StatusCode.OK), w.to_bytes()

            # --- Lock / RLock / RWLock ---
            if opcode == Opcode.LOCK_ACQUIRE:
                if obj.kind not in (ObjectKind.LOCK, ObjectKind.RLOCK, ObjectKind.RWLOCK):
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Lock")
                ls: _MockLockState = obj.state
                holder_id = r.read_str()
                mode = r.read_u8()
                ttl_ms = r.read_u64() or ls.default_ttl_ms
                wait_ms = r.read_u32()
                deadline = time.monotonic() + (wait_ms / 1000.0)
                while True:
                    now = _now_ms()
                    self._sweep_lock_locked(ls, now)
                    granted: _MockLockHolder | None = None
                    if mode == LockMode.SHARED:
                        if ls.exclusive is None:
                            if holder_id in ls.shared:
                                h = ls.shared[holder_id]
                                h.depth += 1
                                h.expires_at_ms = now + ttl_ms
                                granted = h
                            else:
                                tok = ls.next_token
                                ls.next_token += 1
                                h = _MockLockHolder(
                                    holder_id=holder_id,
                                    mode=mode,
                                    fencing_token=tok,
                                    expires_at_ms=now + ttl_ms,
                                    depth=1,
                                )
                                ls.shared[holder_id] = h
                                ls.last_active_holder = holder_id
                                ls.last_active_token = tok
                                granted = h
                    elif mode == LockMode.REENTRANT:
                        if ls.exclusive is not None and ls.exclusive.holder_id == holder_id:
                            ls.exclusive.depth += 1
                            ls.exclusive.expires_at_ms = now + ttl_ms
                            granted = ls.exclusive
                        elif ls.exclusive is None and not ls.shared:
                            tok = ls.next_token
                            ls.next_token += 1
                            h = _MockLockHolder(
                                holder_id=holder_id,
                                mode=mode,
                                fencing_token=tok,
                                expires_at_ms=now + ttl_ms,
                                depth=1,
                            )
                            ls.exclusive = h
                            ls.last_active_holder = holder_id
                            ls.last_active_token = tok
                            granted = h
                    else:  # Exclusive
                        if ls.exclusive is None and not ls.shared:
                            tok = ls.next_token
                            ls.next_token += 1
                            h = _MockLockHolder(
                                holder_id=holder_id,
                                mode=mode,
                                fencing_token=tok,
                                expires_at_ms=now + ttl_ms,
                                depth=1,
                            )
                            ls.exclusive = h
                            ls.last_active_holder = holder_id
                            ls.last_active_token = tok
                            granted = h

                    if granted is not None:
                        w = BufWriter()
                        w.write_u64(granted.fencing_token)
                        w.write_u64(granted.expires_at_ms)
                        w.write_u32(granted.depth)
                        return int(StatusCode.OK), w.to_bytes()

                    if wait_ms == 0 or time.monotonic() >= deadline:
                        cur_tok = (
                            ls.exclusive.fencing_token
                            if ls.exclusive is not None
                            else next(iter(ls.shared.values())).fencing_token
                        )
                        cur_exp = (
                            ls.exclusive.expires_at_ms
                            if ls.exclusive is not None
                            else next(iter(ls.shared.values())).expires_at_ms
                        )
                        w = BufWriter()
                        w.write_u64(cur_tok)
                        w.write_u64(cur_exp)
                        w.write_str("lock is held by another holder")
                        return int(StatusCode.LOCK_CONTENDED), w.to_bytes()

                    if self._stop.is_set():
                        return self._err_str(StatusCode.DRAINING, "server is shutting down")
                    self._cond.wait(timeout=min(0.05, max(0.005, deadline - time.monotonic())))

            if opcode == Opcode.LOCK_RELEASE:
                ls = obj.state
                holder_id = r.read_str()
                token = r.read_u64()
                now = _now_ms()
                self._sweep_lock_locked(ls, now)
                if ls.exclusive is not None and ls.exclusive.holder_id == holder_id and ls.exclusive.fencing_token == token:
                    ls.exclusive.depth -= 1
                    rem = ls.exclusive.depth
                    if rem == 0:
                        ls.exclusive = None
                        self._cond.notify_all()
                    w = BufWriter()
                    w.write_u32(rem)
                    return int(StatusCode.OK), w.to_bytes()
                if holder_id in ls.shared and ls.shared[holder_id].fencing_token == token:
                    ls.shared[holder_id].depth -= 1
                    rem = ls.shared[holder_id].depth
                    if rem == 0:
                        ls.shared.pop(holder_id, None)
                        self._cond.notify_all()
                    w = BufWriter()
                    w.write_u32(rem)
                    return int(StatusCode.OK), w.to_bytes()
                return self._check_failed_lock(ls, holder_id, token)

            if opcode == Opcode.LOCK_RENEW:
                ls = obj.state
                holder_id = r.read_str()
                token = r.read_u64()
                ttl_ms = r.read_u64() or ls.default_ttl_ms
                now = _now_ms()
                self._sweep_lock_locked(ls, now)
                if ls.exclusive is not None and ls.exclusive.holder_id == holder_id and ls.exclusive.fencing_token == token:
                    ls.exclusive.expires_at_ms = now + ttl_ms
                    w = BufWriter()
                    w.write_u64(token)
                    w.write_u64(ls.exclusive.expires_at_ms)
                    return int(StatusCode.OK), w.to_bytes()
                if holder_id in ls.shared and ls.shared[holder_id].fencing_token == token:
                    ls.shared[holder_id].expires_at_ms = now + ttl_ms
                    w = BufWriter()
                    w.write_u64(token)
                    w.write_u64(ls.shared[holder_id].expires_at_ms)
                    return int(StatusCode.OK), w.to_bytes()
                return self._check_failed_lock(ls, holder_id, token)

            if opcode == Opcode.LOCK_CHECK:
                ls = obj.state
                holder_id = r.read_str()
                token = r.read_u64()
                now = _now_ms()
                self._sweep_lock_locked(ls, now)
                if ls.exclusive is not None and ls.exclusive.holder_id == holder_id and ls.exclusive.fencing_token == token:
                    w = BufWriter()
                    w.write_u64(token)
                    w.write_u64(ls.exclusive.expires_at_ms)
                    w.write_u32(ls.exclusive.depth)
                    w.write_u8(0)
                    return int(StatusCode.OK), w.to_bytes()
                if holder_id in ls.shared and ls.shared[holder_id].fencing_token == token:
                    h = ls.shared[holder_id]
                    w = BufWriter()
                    w.write_u64(token)
                    w.write_u64(h.expires_at_ms)
                    w.write_u32(h.depth)
                    w.write_u8(0)
                    return int(StatusCode.OK), w.to_bytes()
                return self._check_failed_lock(ls, holder_id, token)

            # --- Future ---
            if opcode == Opcode.FUTURE_RESOLVE:
                if obj.kind != ObjectKind.FUTURE:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Future")
                fs: _MockFutureState = obj.state
                wt = r.read_u128()
                is_err = r.read_u8() != 0
                err_code = r.read_u32()
                raw_payload = r.read_bytes()
                if wt != fs.write_token:
                    return self._err_str(StatusCode.UNAUTHORIZED, "invalid write_token")
                if fs.resolved:
                    return self._err_str(
                        StatusCode.FUTURE_ALREADY_RESOLVED, "future already resolved"
                    )
                fs.resolved = True
                fs.is_error = is_err
                fs.error_code = err_code
                fs.payload = raw_payload
                fs.resolved_at_ms = _now_ms()
                self._cond.notify_all()
                w = BufWriter()
                w.write_u64(fs.resolved_at_ms)
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.FUTURE_AWAIT:
                if obj.kind != ObjectKind.FUTURE:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Future")
                fs = obj.state
                rt = r.read_u128()
                wait_ms = r.read_u32()
                if rt != fs.read_token:
                    return self._err_str(StatusCode.UNAUTHORIZED, "invalid read_token")
                deadline = time.monotonic() + (wait_ms / 1000.0)
                while not fs.resolved and wait_ms > 0 and time.monotonic() < deadline and not self._stop.is_set():
                    self._cond.wait(timeout=min(0.05, max(0.005, deadline - time.monotonic())))
                w = BufWriter()
                if fs.resolved:
                    w.write_u8(1)
                    w.write_u8(1 if fs.is_error else 0)
                    w.write_u32(fs.error_code)
                    w.write_bytes(fs.payload)
                else:
                    w.write_u8(0)
                    w.write_u8(0)
                    w.write_u32(0)
                    w.write_bytes(b"")
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.FUTURE_SUBSCRIBE:
                if obj.kind != ObjectKind.FUTURE:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Future")
                fs = obj.state
                rt = r.read_u128()
                sub_id = r.read_str()
                wait_ms = r.read_u32()
                if rt != fs.read_token:
                    return self._err_str(StatusCode.UNAUTHORIZED, "invalid read_token")
                deadline = time.monotonic() + (wait_ms / 1000.0)
                while not fs.resolved and wait_ms > 0 and time.monotonic() < deadline and not self._stop.is_set():
                    self._cond.wait(timeout=min(0.05, max(0.005, deadline - time.monotonic())))
                w = BufWriter()
                if fs.resolved and sub_id not in fs.acked_subs:
                    did = fs.next_delivery_id
                    fs.next_delivery_id += 1
                    fs.deliveries[did] = sub_id
                    w.write_u8(1)
                    w.write_u64(did)
                    w.write_u8(1 if fs.is_error else 0)
                    w.write_u32(fs.error_code)
                    w.write_bytes(fs.payload)
                else:
                    w.write_u8(0)
                    w.write_u64(0)
                    w.write_u8(0)
                    w.write_u32(0)
                    w.write_bytes(b"")
                return int(StatusCode.OK), w.to_bytes()

            if opcode == Opcode.FUTURE_ACK_NOTIFICATION:
                if obj.kind != ObjectKind.FUTURE:
                    return self._err_str(StatusCode.KIND_MISMATCH, "not a Future")
                fs = obj.state
                did = r.read_u64()
                sub = fs.deliveries.pop(did, None)
                acked = 0
                if sub is not None:
                    fs.acked_subs.add(sub)
                    acked = 1
                w = BufWriter()
                w.write_u8(acked)
                return int(StatusCode.OK), w.to_bytes()

        return self._err_str(StatusCode.INVALID_FRAME, f"unknown opcode 0x{opcode:04x}")

    def _check_failed_lock(
        self,
        ls: _MockLockState,
        holder_id: str,
        token: int,
    ) -> tuple[int, bytes]:
        # If another holder currently holds the lock -> LockTaken!
        if ls.exclusive is not None and (
            ls.exclusive.holder_id != holder_id or ls.exclusive.fencing_token != token
        ):
            w = BufWriter()
            w.write_u64(ls.exclusive.fencing_token)
            w.write_str(ls.exclusive.holder_id)
            w.write_str(f"lock taken by {ls.exclusive.holder_id}")
            return int(StatusCode.LOCK_TAKEN), w.to_bytes()
        if ls.shared and (
            holder_id not in ls.shared or ls.shared[holder_id].fencing_token != token
        ):
            other = next(iter(ls.shared.values()))
            w = BufWriter()
            w.write_u64(other.fencing_token)
            w.write_str(other.holder_id)
            w.write_str(f"lock taken by {other.holder_id}")
            return int(StatusCode.LOCK_TAKEN), w.to_bytes()
        # If this lease expired -> LockExpired!
        exp_at = ls.expired_leases.get((holder_id, token))
        if exp_at is not None:
            w = BufWriter()
            w.write_u64(exp_at)
            w.write_u64(token)
            w.write_str("lock lease expired")
            return int(StatusCode.LOCK_EXPIRED), w.to_bytes()
        return self._err_str(StatusCode.LOCK_NOT_HELD, "lock not held")


# ---------------------------------------------------------------------------
# Tests
# ---------------------------------------------------------------------------


class TestRvdtWireAndTransport(unittest.TestCase):
    def test_url_resolution_and_validation(self) -> None:
        self.assertEqual(resolve_data_url(None, {"RVISOR_DATA_URL": "127.0.0.1:9000"}), "127.0.0.1:9000")
        self.assertEqual(resolve_data_url("rvdt://127.0.0.1:9001", {}), "rvdt://127.0.0.1:9001")
        with self.assertRaises(ConfigurationError):
            resolve_data_url(None, {})

        for bad in (
            "",
            "http://127.0.0.1:9000",
            "rvdt://127.0.0.1:0",
            "rvdt://127.0.0.1:70000",
            "rvdt://user@127.0.0.1:9000",
            "rvdt://127.0.0.1:9000/path",
            "rvdt://127.0.0.1:9000?q=1",
            "rvdt://[::1",
            "127.0.0.1",
            "unix://host/path.sock",
            "unix://",
            "127.0.0.1:9000\r\n",
        ):
            with self.assertRaises(ConfigurationError, msg=f"bad={bad!r}"):
                DataClient(url=bad)

    def test_all_status_codes_0_through_20_decoding(self) -> None:
        # 1..5, 10, 11, 12, 13, 15, 16, 17, 19, 20 carry `msg: str`
        simple_cases = [
            (1, DataError),
            (2, DataError),
            (3, DataError),
            (4, DataError),
            (5, DataError),
            (10, LockNotHeldError),
            (11, FutureResolvedError),
            (12, DataError),
            (13, CasMismatchError),
            (15, TxConflictError),
            (16, DataTimeoutError),
            (17, DataError),
            (19, DataError),
            (20, DataError),
        ]
        for code, expected_cls in simple_cases:
            w = BufWriter()
            w.write_str(f"msg-{code}")
            err = decode_status_error(code, w.to_bytes())
            self.assertIsInstance(err, expected_cls)
            self.assertIsInstance(err, DataError)
            self.assertEqual(err.status_code, code)
            self.assertEqual(err.message, f"msg-{code}")
            if code == 16:
                self.assertIsInstance(err, RvisorTimeoutError)
                self.assertIsInstance(err, TimeoutError)

        # 6 RingLagged
        w = BufWriter()
        w.write_u64(10)
        w.write_u64(50)
        w.write_u64(100)
        w.write_str("lagged")
        e6 = decode_status_error(6, w.to_bytes())
        self.assertIsInstance(e6, RingLaggedError)
        assert isinstance(e6, RingLaggedError)
        self.assertEqual((e6.requested_seq, e6.earliest_seq, e6.tail_seq, e6.message), (10, 50, 100, "lagged"))

        # 7 LockContended
        w = BufWriter()
        w.write_u64(77)
        w.write_u64(99999)
        w.write_str("busy")
        e7 = decode_status_error(7, w.to_bytes())
        self.assertIsInstance(e7, LockContendedError)
        assert isinstance(e7, LockContendedError)
        self.assertEqual((e7.current_token, e7.expires_at_ms, e7.message), (77, 99999, "busy"))

        # 8 LockExpired
        w = BufWriter()
        w.write_u64(123456)
        w.write_u64(9)
        w.write_str("expired")
        e8 = decode_status_error(8, w.to_bytes())
        self.assertIsInstance(e8, LockExpiredError)
        assert isinstance(e8, LockExpiredError)
        self.assertEqual((e8.expired_at_ms, e8.last_token, e8.message), (123456, 9, "expired"))

        # 9 LockTaken
        w = BufWriter()
        w.write_u64(12)
        w.write_str("holder-b")
        w.write_str("taken")
        e9 = decode_status_error(9, w.to_bytes())
        self.assertIsInstance(e9, LockTakenError)
        assert isinstance(e9, LockTakenError)
        self.assertEqual((e9.current_token, e9.current_holder, e9.message), (12, "holder-b", "taken"))

        # 14 BoundViolated
        w = BufWriter()
        w.write_i64(-5)
        w.write_opt_i64(0)
        w.write_opt_i64(None)
        w.write_str("below min")
        e14 = decode_status_error(14, w.to_bytes())
        self.assertIsInstance(e14, BoundViolationError)
        assert isinstance(e14, BoundViolationError)
        self.assertEqual((e14.current_value, e14.min_value, e14.max_value, e14.message), (-5, 0, None, "below min"))

        # 18 NotLeader
        w = BufWriter()
        w.write_str("10.0.0.2:9000")
        w.write_str("redirect")
        e18 = decode_status_error(18, w.to_bytes())
        self.assertIsInstance(e18, NotLeaderError)
        assert isinstance(e18, NotLeaderError)
        self.assertEqual((e18.leader_addr, e18.message), ("10.0.0.2:9000", "redirect"))

        # 20 Draining
        w = BufWriter()
        w.write_str("server is shutting down")
        e20 = decode_status_error(20, w.to_bytes())
        self.assertIsInstance(e20, DrainingError)
        self.assertIsInstance(e20, DataError)
        self.assertNotIsInstance(e20, TransportError)
        self.assertEqual((e20.status_code, e20.status_name, e20.message), (20, "Draining", "server is shutting down"))
        e20_empty = decode_status_error(20, b"")
        self.assertIsInstance(e20_empty, DrainingError)
        self.assertEqual(e20_empty.status_code, 20)

    def test_hello_version_mismatch_and_frame_corruption_rejected(self) -> None:
        bad_ver_srv = _MockRvdtServer(force_hello_version=1)
        try:
            with DataClient(url=bad_ver_srv.addr) as dc:
                with self.assertRaises(TransportError):
                    dc.ping(1)
        finally:
            bad_ver_srv.close()

        for fault in (
            "bad_magic",
            "bad_version",
            "unknown_flags",
            "missing_response_flag",
            "missing_stream_end",
            "bad_stream_id",
            "oversized_len",
            "trailing_bytes",
        ):
            srv = _MockRvdtServer(corrupt_next_response=fault)
            try:
                with DataClient(url=srv.url) as dc:
                    with self.assertRaises(TransportError, msg=f"fault={fault}"):
                        dc.ping(7)
            finally:
                srv.close()

    def test_queue_put_max_wait_ms_and_total_expired(self) -> None:
        srv = _MockRvdtServer()
        try:
            with DataClient(url=srv.url) as dc:
                q = dc.create_or_open_object(ObjectKind.QUEUE, name="max-wait-q")
                dc.queue_put(q.object_id, [b"expiring"], max_wait_ms=25)
                dc.queue_put(q.object_id, [b"lasting"], max_wait_ms=0)
                time.sleep(0.05)
                st = dc.queue_stats(q.object_id)
                self.assertEqual(st.queued, 1)
                self.assertEqual(st.total_expired, 1)
                got = dc.queue_get(q.object_id, "c1", max_items=10)
                self.assertEqual([m.payload for m in got], [b"lasting"])
        finally:
            srv.close()

    def test_all_url_schemes_unix_socket_pool_reconnect_and_control_ops(self) -> None:
        srv = _MockRvdtServer()
        try:
            # Bare host:port, tcp://, and rvdt:// all connect cleanly.
            for endpoint in (srv.addr, f"tcp://{srv.addr}", f"rvdt://{srv.addr}"):
                with DataClient(url=endpoint) as dc:
                    pong = dc.ping(12345)
                    self.assertEqual(pong.nonce, 12345)
                    self.assertGreater(pong.server_time_ms, 0)
                    self.assertIsNotNone(dc.server_info)
                    assert dc.server_info is not None
                    self.assertEqual(dc.server_info.negotiated_version, 2)
                    self.assertEqual(dc.server_info.region_name, "local-test-region")

            # ListObjects & CancelStream & Session heartbeat/close.
            with DataClient(url=srv.url) as dc:
                with dc.session(ttl_ms=5000, label="unit-sess", auto_heartbeat=True) as sess:
                    exp = sess.heartbeat(ttl_ms=10_000)
                    self.assertGreater(exp, 0)
                    desc = dc.create_or_open_object(
                        ObjectKind.DICT,
                        namespace="ns-a",
                        name="",
                        session_id=sess.session_id,
                    )
                    listed = dc.list_objects(namespace="ns-a", kind_filter=ObjectKind.DICT)
                    self.assertTrue(any(o.object_id == desc.object_id and o.ephemeral for o in listed))
                    self.assertTrue(dc.cancel_stream(999))
                # Session exit reaped the ephemeral object.
                listed_after = dc.list_objects(namespace="ns-a")
                self.assertFalse(any(o.object_id == desc.object_id for o in listed_after))
        finally:
            srv.close()

        # Unix domain socket (`unix:///path/to.sock`) support.
        with tempfile.TemporaryDirectory(prefix="rvisor-rvdt-unix-") as tmpdir:
            sock_path = os.path.join(tmpdir, "data.sock")
            usock_srv = _MockRvdtServer(unix_path=sock_path)
            try:
                with DataClient(url=f"unix://{sock_path}") as dc:
                    self.assertEqual(dc.ping(99).nonce, 99)
            finally:
                usock_srv.close()

        # Stale socket reconnect + concurrent thread pool safety.
        drop_srv = _MockRvdtServer(close_after_first_rpc=True)
        try:
            with DataClient(url=drop_srv.url) as dc:
                self.assertEqual(dc.ping(1).nonce, 1)
                # Server closed socket after 1st RPC; idempotent ping transparently reconnects.
                self.assertEqual(dc.ping(2).nonce, 2)
                self.assertGreaterEqual(drop_srv.accepted_connections, 2)

                with ThreadPoolExecutor(max_workers=6) as ex:
                    results = list(ex.map(lambda i: dc.ping(i).nonce == i, range(24)))
                self.assertTrue(all(results))
        finally:
            drop_srv.close()


class TestDataPrimitives(unittest.TestCase):
    def setUp(self) -> None:
        self._old_data_url = os.environ.get("RVISOR_DATA_URL")
        self._old_api_url = os.environ.get("RVISOR_API_URL")
        self.srv = _MockRvdtServer()
        os.environ["RVISOR_DATA_URL"] = self.srv.url
        reset_default_client()

    def tearDown(self) -> None:
        reset_default_client()
        self.srv.close()
        if self._old_data_url is None:
            os.environ.pop("RVISOR_DATA_URL", None)
        else:
            os.environ["RVISOR_DATA_URL"] = self._old_data_url
        if self._old_api_url is None:
            os.environ.pop("RVISOR_API_URL", None)
        else:
            os.environ["RVISOR_API_URL"] = self._old_api_url

    def test_ring_pickle_bytes_lag_seek_blocking_and_durable_flag(self) -> None:
        with rvisor.Ring("events", capacity=4, durable=True) as ring:
            s0 = ring.append({"k": 0})
            self.assertEqual(s0, 0)
            batch = ring.append_many([{"k": 1}, {"k": 2}])
            self.assertEqual((batch.first_seq, batch.last_seq, batch.tail_seq), (1, 2, 3))

            # Verify FLAG_DURABLE was sent on wire.
            append_flags = [f for op, f in self.srv.recorded_flags if op == Opcode.RING_APPEND]
            self.assertTrue(all((f & FLAG_DURABLE) != 0 for f in append_flags))

            entries = ring.read(reader="r1")
            self.assertEqual([e.value for e in entries], [{"k": 0}, {"k": 1}, {"k": 2}])
            self.assertEqual(ring.read(reader="r1"), [])

            # Blocking read wakes up when producer appends.
            def producer() -> None:
                time.sleep(0.03)
                ring.append({"k": 3})

            t = threading.Thread(target=producer, daemon=True)
            t.start()
            woken = ring.read(reader="r1", timeout=2.0)
            t.join(timeout=2.0)
            self.assertEqual([e.value for e in woken], [{"k": 3}])

            # Independent reader falls behind when ring rolls over capacity=4.
            ring.seek(0, reader="laggy")
            ring.append_many([{"k": 4}, {"k": 5}, {"k": 6}])
            with self.assertRaises(RingLaggedError) as ctx:
                ring.read(reader="laggy")
            self.assertEqual(ctx.exception.requested_seq, 0)
            self.assertGreater(ctx.exception.earliest_seq, 0)
            self.assertEqual(ctx.exception.tail_seq, 7)

            ring.seek_earliest(reader="laggy")
            caught = ring.read(reader="laggy")
            self.assertEqual(len(caught), 4)
            ring.seek_tail(reader="laggy")
            self.assertEqual(ring.read(reader="laggy"), [])
            self.assertEqual(len(ring), 4)
            ring.delete()

        # Raw bytes codec fast path
        with rvisor.Ring(codec="bytes") as raw_ring:
            raw_ring.append(b"raw-0")
            raw_ring.append(bytearray(b"raw-1"))
            raw_ring.append(memoryview(b"raw-2"))
            got = raw_ring.read()
            self.assertEqual([e.value for e in got], [b"raw-0", b"raw-1", b"raw-2"])
            with self.assertRaises(TypeError):
                raw_ring.append("not-bytes")

    def test_queue_single_reader_competing_ack_nack_and_visibility_redelivery(self) -> None:
        # Single-reader fast path with raw bytes codec
        with rvisor.Queue(single_reader=True, codec="bytes") as sq:
            sq.put(b"a")
            sq.put_many([b"b", b"c"])
            m = sq.get()
            assert m is not None
            self.assertEqual(m.delivery_id, 0)
            self.assertEqual(m.value, b"a")
            self.assertEqual([x.value for x in sq.get_many(10)], [b"b", b"c"])
            self.assertTrue(sq.stats().single_reader)

        # Competing consumers + nack + visibility timeout redelivery + blocking get
        with rvisor.Queue(visibility_timeout=0.12) as mq:
            mq.put_many(["t1", "t2"])
            self.assertEqual(mq.backlog(), 2)
            self.assertEqual(mq.len(), 2)
            self.assertEqual(len(mq), 2)

            m1 = mq.get(consumer="c1")
            m2 = mq.get(consumer="c2")
            assert m1 is not None and m2 is not None
            self.assertEqual({m1.value, m2.value}, {"t1", "t2"})
            st = mq.stats()
            self.assertEqual(st.in_flight, 2)
            self.assertIsNone(st.oldest_queued_age_ms)

            # Explicit nack immediately requeues m1.
            self.assertEqual(mq.nack(m1), 1)
            self.assertGreaterEqual(mq.stats().oldest_queued_age_ms, 0)
            m1_redel = mq.get(consumer="c2")
            assert m1_redel is not None
            self.assertEqual(m1_redel.value, m1.value)
            self.assertEqual(m1_redel.attempts, 2)
            self.assertEqual(m1_redel.ack(), 1)

            # Visibility timeout expires m2 and redelivers it automatically.
            time.sleep(0.16)
            m2_redel = mq.get(consumer="c1")
            assert m2_redel is not None
            self.assertEqual(m2_redel.value, m2.value)
            self.assertEqual(m2_redel.attempts, 2)
            self.assertEqual(mq.ack(m2_redel.delivery_id), 1)
            self.assertEqual(mq.backlog(), 0)

            # Blocking get wakes on put.
            def enqueue_later() -> None:
                time.sleep(0.03)
                mq.put("late-job")

            th = threading.Thread(target=enqueue_later, daemon=True)
            th.start()
            woken = mq.get(timeout=2.0, auto_ack=True)
            th.join(timeout=2.0)
            assert woken is not None
            self.assertEqual(woken.value, "late-job")
            self.assertEqual(woken.delivery_id, 0)

            # Empty queue: get_nowait() and get(block=False) return None immediately;
            # default get(timeout=0.04) blocks briefly and returns None.
            self.assertIsNone(mq.get_nowait())
            self.assertIsNone(mq.get(block=False))
            t0 = time.monotonic()
            self.assertIsNone(mq.get(timeout=0.04))
            self.assertGreaterEqual(time.monotonic() - t0, 0.03)

    def test_dict_full_surface_flags_cas_tx_pagination_and_bytes_codec(self) -> None:
        with rvisor.Dict("kv-main", consistency="global", durable=True) as d:
            self.assertIsInstance(d, collections.abc.Mapping)
            self.assertEqual(d.consistency, "global")
            self.assertTrue(d.durable)

            d["a"] = [1, 2, 3]
            self.assertEqual(d["a"], [1, 2, 3])
            self.assertIn("a", d)
            self.assertEqual(len(d), 1)
            self.assertEqual(d.get("a", stale_ok=True), [1, 2, 3])
            self.assertEqual(d.get("nope", "def"), "def")
            self.assertEqual(d.pop("a"), [1, 2, 3])
            self.assertEqual(d.pop("a", "fallback"), "fallback")
            with self.assertRaises(KeyError):
                d.pop("a")
            d["a"] = [1, 2, 3]

            # Verify FLAG_DURABLE and FLAG_STALE_OK on wire.
            self.assertTrue(
                any(op == Opcode.DICT_PUT and (f & FLAG_DURABLE) for op, f in self.srv.recorded_flags)
            )
            self.assertTrue(
                any(op == Opcode.DICT_GET and (f & FLAG_STALE_OK) for op, f in self.srv.recorded_flags)
            )

            del d["a"]
            with self.assertRaises(KeyError):
                _ = d["a"]
            with self.assertRaises(KeyError):
                del d["a"]

            d.put_many({"k:1": 10, "k:2": 20, "k:3": 30, "other": 40})
            self.assertEqual(d.get_many(["k:1", "k:3", "missing"]), {"k:1": 10, "k:3": 30})
            self.assertEqual(sorted(d), ["k:1", "k:2", "k:3", "other"])
            self.assertEqual(sorted(d.keys()), ["k:1", "k:2", "k:3", "other"])
            self.assertEqual(sorted(d.values()), [10, 20, 30, 40])
            self.assertEqual(sorted(d.items()), [("k:1", 10), ("k:2", 20), ("k:3", 30), ("other", 40)])

            page1 = d.keys_page(prefix="k:", limit=2)
            self.assertEqual(page1.keys, ["k:1", "k:2"])
            self.assertFalse(page1.done)
            self.assertEqual(page1.total_len, 3)
            page2 = d.keys_page(prefix="k:", limit=2, cursor=page1.next_cursor)
            self.assertEqual(page2.keys, ["k:3"])
            self.assertTrue(page2.done)

            self.assertEqual(d.delete_many(["other"]), 1)

            # CAS insert, mismatch, update, delete
            c1 = d.cas("lockstep", ABSENT, "v1")
            self.assertTrue(c1)
            c_bad = d.cas("lockstep", "v0", "v2")
            self.assertFalse(c_bad)
            self.assertEqual(c_bad.current, "v1")
            self.assertTrue(d.cas("lockstep", "v1", "v2"))
            self.assertTrue(d.cas("lockstep", "v2", ABSENT))
            self.assertNotIn("lockstep", d)

            # Optimistic versioned transactions (puts + deletes + TxConflictError)
            v1 = d.version("k:1")
            v2 = d.version("k:2")
            new_v = d.transaction(
                {"k:1": v1, "k:2": v2, "new-key": 0},
                [
                    ("put", "k:1", 11),
                    ("del", "k:2", None),
                    DictTxPut("new-key", "hello"),
                ],
            )
            self.assertGreater(new_v, v1)
            self.assertEqual(d["k:1"], 11)
            self.assertNotIn("k:2", d)
            self.assertEqual(d["new-key"], "hello")

            with self.assertRaises(TxConflictError):
                d.transaction({"k:1": v1}, {"k:1": 999})

            # Named object persists across handles until .destroy() or Dict.delete(name)
            d_same = rvisor.Dict("kv-main")
            self.assertEqual(d_same["new-key"], "hello")
            self.assertGreaterEqual(d_same.clear(), 2)
            self.assertEqual(len(d_same), 0)
            self.assertTrue(rvisor.Dict.delete("kv-main"))

        # Bytes codec
        with rvisor.Dict(codec="bytes") as bd:
            bd[b"bin"] = b"\x00\x01\xff"
            self.assertEqual(bd[b"bin"], b"\x00\x01\xff")
            with self.assertRaises(TypeError):
                bd[b"bin"] = 123

    def test_counter_ops_bounds_cas_and_flags(self) -> None:
        with rvisor.Counter(consistency="global", min_value=-5, max_value=5, durable=True) as c:
            self.assertEqual(c.get(stale_ok=True), 0)
            self.assertEqual(c.inc(), 1)
            self.assertEqual(c.inc(4), 5)
            with self.assertRaises(BoundViolationError) as hi:
                c.inc(1)
            self.assertEqual((hi.exception.current_value, hi.exception.min_value, hi.exception.max_value), (5, -5, 5))

            self.assertEqual(c.dec(10), -5)
            with self.assertRaises(BoundViolationError) as lo:
                c.dec(1)
            self.assertEqual(lo.exception.current_value, -5)

            self.assertEqual(c.set(2), 2)
            self.assertFalse(c.cas(99, 3))
            self.assertTrue(c.cas(2, 4))
            self.assertEqual(c.get(), 4)

    def test_lock_rlock_rwlock_blocking_renew_and_expiry_takeover(self) -> None:
        lk1 = rvisor.Lock("mutex-1", ttl=5.0)
        lk2 = rvisor.Lock("mutex-1", ttl=5.0)
        try:
            with lk1:
                t1 = lk1.fence
                assert t1 is not None
                self.assertEqual(lk1.depth, 1)
                self.assertIsNone(lk2.try_acquire())
                renewed = lk1.renew(ttl=10.0)
                self.assertEqual(renewed.fence, t1)
                self.assertEqual(lk1.check().fence, t1)

                # Blocking acquire in second thread waits until lk1 exits.
                acquired_t2: list[int] = []

                def waiter() -> None:
                    h = lk2.acquire(timeout=2.0)
                    acquired_t2.append(h.fence)
                    lk2.release()

                th = threading.Thread(target=waiter, daemon=True)
                th.start()
                time.sleep(0.05)
                self.assertEqual(acquired_t2, [])
            th.join(timeout=2.0)
            self.assertEqual(len(acquired_t2), 1)
            self.assertGreater(acquired_t2[0], t1)

            with self.assertRaises(LockNotHeldError):
                lk1.check()
        finally:
            lk1.delete()

        # RLock reentrant depth tracking
        rl1 = rvisor.RLock("reent-1", ttl=5.0)
        rl2 = rvisor.RLock("reent-1", ttl=5.0)
        try:
            with rl1:
                self.assertEqual(rl1.depth, 1)
                with rl1:
                    self.assertEqual(rl1.depth, 2)
                    self.assertIsNone(rl2.try_acquire())
                self.assertEqual(rl1.depth, 1)
                self.assertIsNone(rl2.try_acquire())
            self.assertEqual(rl1.depth, 0)
            self.assertIsNotNone(rl2.try_acquire())
            rl2.release()
        finally:
            rl1.delete()

        # RWLock shared concurrency vs exclusive writer
        rw = rvisor.RWLock("rw-1", ttl=5.0)
        try:
            with rw.read_lock() as r1, rw.read_lock() as r2:
                self.assertNotEqual(r1.holder_id, r2.holder_id)
                self.assertIsNone(rw.try_acquire_write())
                self.assertEqual(rw.check(r1).fence, r1.fence)
                self.assertEqual(rw.fence, r2.fence)
                self.assertEqual(rw.depth, 1)
            with rw.write_lock() as w:
                self.assertIsNone(rw.try_acquire_read())
                self.assertIsNone(rw.try_acquire_write())
                w.renew(ttl=10.0)
        finally:
            rw.delete()

        # TTL expiry -> LockExpiredError -> takeover -> LockTakenError
        s1 = rvisor.Lock("ttl-lease-1", ttl=0.12)
        s2 = rvisor.Lock("ttl-lease-1", ttl=5.0)
        try:
            h1 = s1.acquire(ttl=0.12)
            time.sleep(0.18)
            with self.assertRaises(LockExpiredError) as exp_ctx:
                s1.check()
            self.assertEqual(exp_ctx.exception.last_token, h1.fence)
            self.assertGreater(exp_ctx.exception.expired_at_ms, 0)

            h2 = s2.acquire(ttl=5.0)
            with self.assertRaises(LockTakenError) as taken_ctx:
                s1.check()
            self.assertEqual(taken_ctx.exception.current_token, h2.fence)
            self.assertEqual(taken_ctx.exception.current_holder, s2.holder_id)
            s2.release()
        finally:
            s1.delete()

    def test_lock_wait_expiry_status_and_sdk_behavior(self) -> None:
        # A wait that runs out is status 7 on the wire and LockContendedError, never a
        # RvisorTimeoutError, from DataClient.lock_acquire(wait_ms=) and from acquire(timeout=) alike.
        def assert_not_acquired(acquire: Any, holder_token: int | None) -> None:
            with self.assertRaises(LockContendedError) as cm:
                acquire(timeout=0.04)
            self.assertNotIsInstance(cm.exception, RvisorTimeoutError)
            self.assertEqual(cm.exception.status_code, int(StatusCode.LOCK_CONTENDED))
            self.assertEqual(cm.exception.current_token, holder_token)
            self.assertGreater(cm.exception.expires_at_ms, 0)

        lk1 = rvisor.Lock("wait-status-lk", ttl=5.0)
        lk2 = rvisor.Lock("wait-status-lk", ttl=5.0)
        rl1 = rvisor.RLock("wait-status-rlk", ttl=5.0)
        rl2 = rvisor.RLock("wait-status-rlk", ttl=5.0)
        rw = rvisor.RWLock("wait-status-rw", ttl=5.0)
        try:
            with lk1:
                t1 = lk1.fence
                assert t1 is not None
                with self.assertRaises(LockContendedError) as raw_cm:
                    lk2._client.lock_acquire(
                        lk2.object_id,
                        lk2.holder_id,
                        LockMode.EXCLUSIVE,
                        ttl_ms=5_000,
                        wait_ms=25,
                    )
                self.assertEqual(raw_cm.exception.status_code, int(StatusCode.LOCK_CONTENDED))
                self.assertEqual(raw_cm.exception.current_token, t1)
                self.assertGreater(raw_cm.exception.expires_at_ms, 0)

                with self.assertRaises(LockContendedError):
                    lk2.acquire(timeout=0)
                assert_not_acquired(lk2.acquire, t1)
                self.assertIsNone(lk2.try_acquire())

            with rl1:
                rt1 = rl1.fence
                assert rt1 is not None
                with self.assertRaises(LockContendedError) as r_raw:
                    rl2._client.lock_acquire(
                        rl2.object_id,
                        rl2.holder_id,
                        LockMode.REENTRANT,
                        ttl_ms=5_000,
                        wait_ms=25,
                    )
                self.assertEqual(r_raw.exception.status_code, int(StatusCode.LOCK_CONTENDED))
                self.assertEqual(r_raw.exception.current_token, rt1)
                assert_not_acquired(rl2.acquire, rt1)

            with rw.read_lock() as rh:
                with self.assertRaises(LockContendedError) as rw_raw:
                    rw._client.lock_acquire(
                        rw.object_id,
                        "raw-writer",
                        LockMode.EXCLUSIVE,
                        ttl_ms=5_000,
                        wait_ms=25,
                    )
                self.assertEqual(rw_raw.exception.status_code, int(StatusCode.LOCK_CONTENDED))
                self.assertEqual(rw_raw.exception.current_token, rh.fence)
                assert_not_acquired(rw.acquire_write, rh.fence)
                self.assertIsNone(rw.try_acquire_write())

            with rw.write_lock() as wh:
                with self.assertRaises(LockContendedError) as rw_read_raw:
                    rw._client.lock_acquire(
                        rw.object_id,
                        "raw-reader",
                        LockMode.SHARED,
                        ttl_ms=5_000,
                        wait_ms=25,
                    )
                self.assertEqual(rw_read_raw.exception.status_code, int(StatusCode.LOCK_CONTENDED))
                self.assertEqual(rw_read_raw.exception.current_token, wh.fence)
                assert_not_acquired(rw.acquire_read, wh.fence)
                self.assertIsNone(rw.try_acquire_read())

            # Ambiguous status-16 DataTimeoutError (e.g., Raft proposal timeout) must NEVER
            # be retried by Lock.acquire(timeout=None) or swallowed by try_acquire().
            calls = 0

            def _raise_proposal_timeout(*args: Any, **kwargs: Any) -> Any:
                nonlocal calls
                calls += 1
                raise DataTimeoutError("raft proposal timed out")

            self.assertIs(lk2._client, rw._client)
            orig_acquire = lk2._client.lock_acquire
            lk2._client.lock_acquire = _raise_proposal_timeout  # type: ignore[method-assign]
            try:
                # The bounded ones first: a loop that retried would then fail here, not hang.
                attempts: list[Any] = [
                    lambda: lk2.acquire(timeout=0.5),
                    lambda: rw.acquire_read(timeout=0.5),
                    lambda: lk2.acquire(timeout=None),
                    lk2.try_acquire,
                    lambda: rw.acquire_write(timeout=None),
                    rw.try_acquire_read,
                    rw.try_acquire_write,
                ]
                for n, attempt in enumerate(attempts, start=1):
                    with self.assertRaises(DataTimeoutError):
                        attempt()
                    self.assertEqual(calls, n)

                # A server that answers LockContended before the wait is over: the caller
                # still waits out its timeout, without a busy loop.
                calls = 0

                def _contended_at_once(*args: Any, **kwargs: Any) -> Any:
                    nonlocal calls
                    calls += 1
                    raise LockContendedError(7, 0, "held")

                lk2._client.lock_acquire = _contended_at_once  # type: ignore[method-assign]
                t0 = time.monotonic()
                with self.assertRaises(LockContendedError):
                    lk2.acquire(timeout=0.03)
                self.assertGreaterEqual(time.monotonic() - t0, 0.03)
                self.assertTrue(2 <= calls <= 12, msg=f"calls={calls}")
            finally:
                lk2._client.lock_acquire = orig_acquire  # type: ignore[method-assign]
        finally:
            lk1.delete()
            rl1.delete()
            rw.delete()

    def test_rlock_holder_drains_a_grant_it_has_no_handle_for(self) -> None:
        # What `Lock.acquire` tells a caller to do after an unknown outcome on an `RLock`:
        # the grant below stands for one made by a call that raised `DataTimeoutError`.
        rl = rvisor.RLock("unknown-grant-rlk", ttl=5.0)
        try:
            rl._client.lock_acquire(
                rl.object_id, rl.holder_id, LockMode.REENTRANT, ttl_ms=5_000, wait_ms=0
            )
            handle = rl.acquire(timeout=0)
            self.assertEqual(handle.depth, 2)
            self.assertEqual(handle.release(), 1)
            with self.assertRaises(LockNotHeldError):
                handle.release()
            self.assertEqual(rl.release(), 0)
            other = rvisor.RLock("unknown-grant-rlk", ttl=5.0)
            with other.acquire(timeout=0):
                pass
        finally:
            rl.delete()

    def test_lock_acquire_wait_stays_within_its_deadline_and_tries_at_least_once(self) -> None:
        import types
        from unittest import mock

        import rvisor.data as data_mod

        class _Clock:
            def __init__(self, jump: float) -> None:
                self.now, self.jump = 0.0, jump

            def monotonic(self) -> float:
                now = self.now
                self.now, self.jump = self.now + self.jump, 0.0
                return now

            def sleep(self, seconds: float) -> None:
                assert seconds > 0.0, seconds
                self.now += seconds

        class _Held:
            """A held lock: answers after `wait_ms`, or after 1 ms when it does not honour the wait."""

            def __init__(self, clock: _Clock, honours_wait: bool) -> None:
                self.clock, self.honours_wait = clock, honours_wait
                self.calls: list[tuple[float, int]] = []

            def lock_acquire(self, *args: Any, wait_ms: int, **kwargs: Any) -> Any:
                self.calls.append((round(self.clock.now, 6), wait_ms))
                self.clock.now += wait_ms / 1000.0 if self.honours_wait else 0.001
                raise LockContendedError(7, 0, "held")

        # timeout, how far the clock jumps between setting the deadline and the first attempt,
        # whether the service honours the wait, and the attempts expected as (start, wait_ms).
        for timeout, jump, honours_wait, calls in (
            (0.010, 0.0, False, [(0.0, 10), (0.006, 4)]),
            (0.010, 1.0, False, [(1.0, 0)]),
            (60.002, 0.0, True, [(0.0, 60_000)]),
            (120.0, 0.0, True, [(0.0, 60_000), (60.005, 59_995)]),
        ):
            clock = _Clock(jump)
            client = _Held(clock, honours_wait)
            fake = types.SimpleNamespace(
                **{**vars(time), "monotonic": clock.monotonic, "sleep": clock.sleep}
            )
            with mock.patch.object(data_mod, "time", fake):
                with self.assertRaises(LockContendedError):
                    data_mod._acquire_with_timeout(
                        client, 1, "h", LockMode.EXCLUSIVE, 1_000, timeout  # type: ignore[arg-type]
                    )
            self.assertEqual(client.calls, calls, msg=f"timeout={timeout} jump={jump}")
            if not jump:
                self.assertLessEqual(clock.now, timeout + 1e-9)

    def test_future_sync_asyncio_serialize_pickle_error_and_fanout(self) -> None:
        fut = rvisor.Future()
        self.assertIsInstance(fut, rvisor.Future)
        handle = fut.read_handle()
        self.assertIsNone(handle.poll())
        self.assertFalse(handle.done())

        # Unauthorized read_token fails with DataError status 12.
        bad_handle = rvisor.Future.from_handle(handle.object_id, handle.read_token ^ 1)
        with self.assertRaises(DataError) as unauth:
            bad_handle.poll()
        self.assertEqual(unauth.exception.status_code, int(StatusCode.UNAUTHORIZED))

        # Binary serialize/deserialize AND pickle round-trip through a Queue!
        blob = handle.serialize()
        h_deser = FutureHandle.deserialize(blob)
        with rvisor.Queue() as q:
            q.put(handle)
            msg = q.get(auto_ack=True)
            assert msg is not None
            h_from_q = msg.value
            self.assertIsInstance(h_from_q, FutureHandle)
            self.assertEqual(h_from_q.object_id, handle.object_id)

        def resolve_soon() -> None:
            time.sleep(0.03)
            fut.set_result({"status": "ok", "items": [1, 2, 3]})

        th = threading.Thread(target=resolve_soon, daemon=True)
        th.start()

        async def gather_both() -> tuple[Any, Any]:
            return await asyncio.gather(h_deser, h_from_q)

        res1, res2 = asyncio.run(gather_both())
        th.join(timeout=2.0)
        self.assertEqual(res1, {"status": "ok", "items": [1, 2, 3]})
        self.assertEqual(res2, res1)
        self.assertTrue(handle.done())
        self.assertEqual(handle.poll(), res1)
        self.assertEqual(fut.poll(), res1)

        with self.assertRaises(FutureResolvedError):
            fut.result("twice")

        # Error resolution (Exception and str)
        f_err1 = rvisor.Future()
        f_err1.err(ValueError("bad value"))
        with self.assertRaises(FutureError) as fe1:
            f_err1.get(timeout=1.0)
        self.assertIn("ValueError: bad value", fe1.exception.message)
        with self.assertRaises(FutureResolvedError):
            f_err1.set_exception("again")

        f_err2 = rvisor.Future()
        f_err2.err("plain string failure", error_code=42)
        with self.assertRaises(FutureError) as fe2:
            f_err2.poll()
        self.assertEqual(fe2.exception.error_code, 42)
        self.assertEqual(fe2.exception.message, "plain string failure")

        # Timeout on pending future raises RvisorTimeoutError (a builtin TimeoutError)
        f_pend = rvisor.Future()
        with self.assertRaises(RvisorTimeoutError):
            f_pend.get(timeout=0.05)

        # At-least-once fanout subscribe + redelivery before ack + ack stops redelivery
        f_fan = rvisor.Future()
        f_fan.result("broadcast")
        n1_a = f_fan.subscribe("sub-alpha", timeout=1.0)
        n1_b = f_fan.subscribe("sub-alpha", timeout=1.0)  # unacked -> redelivered!
        n2 = f_fan.subscribe("sub-beta", timeout=1.0)
        assert n1_a is not None and n1_b is not None and n2 is not None
        self.assertEqual(n1_a.value, "broadcast")
        self.assertEqual(n1_b.value, "broadcast")
        self.assertEqual(n2.value, "broadcast")
        self.assertTrue(f_fan.ack(n1_a.delivery_id))
        self.assertTrue(n2.ack())
        # Already acked subscriber gets None on subsequent subscribe.
        self.assertIsNone(f_fan.subscribe("sub-alpha", timeout=0.0))

        for ctrl in (fut, f_err1, f_err2, f_pend, f_fan):
            ctrl.delete()

    def test_app_run_lazy_sessions_ephemeral_cleanup_and_isolation(self) -> None:
        # 1. Data-only App.run() works even when RVISOR_API_URL is UNSET!
        os.environ.pop("RVISOR_API_URL", None)
        app = rvisor.App("data-app")
        with app.run():
            eph_dict = rvisor.Dict()
            eph_dict["x"] = 1
            eph_id = eph_dict.object_id

            eph_ring = app.ring()
            eph_ring_id = eph_ring.object_id

            named_dict = app.dict("persisted-state")
            named_dict["y"] = 2
            self.assertEqual(named_dict.namespace, "data-app")

        # Ephemeral objects reaped on app.run() exit; named object survives!
        with DataClient(url=self.srv.url) as dc:
            for reaped_id in (eph_id, eph_ring_id):
                with self.assertRaises(rvisor.DataError) as nf:
                    dc.dict_len(reaped_id)
                self.assertEqual(nf.exception.status_code, int(StatusCode.NOT_FOUND))

        reopened = app.dict("persisted-state")
        self.assertEqual(reopened["y"], 2)
        reopened.destroy()

        # 2. Standalone `with rvisor.Dict() as d:` reaps ephemeral object on __exit__.
        with rvisor.Dict() as standalone:
            standalone["k"] = "v"
            standalone_id = standalone.object_id
        with DataClient(url=self.srv.url) as dc:
            with self.assertRaises(DataError) as nf2:
                dc.dict_len(standalone_id)
            self.assertEqual(nf2.exception.status_code, int(StatusCode.NOT_FOUND))

        # 3. Control-plane-only App.run() works even when RVISOR_DATA_URL is UNSET!
        os.environ.pop("RVISOR_DATA_URL", None)
        reset_default_client()
        empty_app = rvisor.App("no-data-url-app")
        with empty_app.run():
            # Neither API nor Data client is eagerly opened.
            pass

    def test_e2e_run_data_tier_all_cases_pass_against_rvdt_v1_server(self) -> None:
        import sys

        repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
        e2e_path = os.path.join(repo_root, "e2e", "run_e2e.py")
        mod_name = "rvisor_e2e_runner"
        spec = importlib.util.spec_from_file_location(mod_name, e2e_path)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        sys.modules[mod_name] = mod
        try:
            spec.loader.exec_module(mod)
            results = mod.run_data_tier(strict=True)
        finally:
            sys.modules.pop(mod_name, None)

        self.assertEqual(len(results), 7)
        for case in results:
            self.assertEqual(
                case.status,
                "pass",
                msg=f"e2e data case {case.name} did not pass: {case.status} ({case.detail})",
            )


class TestCriticReviewRegressions(unittest.TestCase):
    """Targeted regression tests for every blocking, major, and minor review finding."""

    def setUp(self) -> None:
        self._old_data_url = os.environ.get("RVISOR_DATA_URL")
        self._old_api_url = os.environ.get("RVISOR_API_URL")
        self.srv = _MockRvdtServer()
        os.environ["RVISOR_DATA_URL"] = self.srv.url
        reset_default_client()

    def tearDown(self) -> None:
        reset_default_client()
        self.srv.close()
        if self._old_data_url is None:
            os.environ.pop("RVISOR_DATA_URL", None)
        else:
            os.environ["RVISOR_DATA_URL"] = self._old_data_url
        if self._old_api_url is None:
            os.environ.pop("RVISOR_API_URL", None)
        else:
            os.environ["RVISOR_API_URL"] = self._old_api_url

    def test_blocking_1_future_subscribe_already_acked_returns_immediately(self) -> None:
        fut = rvisor.Future()
        try:
            fut.result("done-payload")
            notif = fut.subscribe("sub-1", timeout=2.0)
            self.assertIsNotNone(notif)
            assert notif is not None
            self.assertEqual(notif.value, "done-payload")
            self.assertTrue(fut.ack(notif))

            # Bounded timeout MUST return None immediately without spinning.
            rpcs_before = self.srv.rpc_count
            t0 = time.monotonic()
            res = fut.subscribe("sub-1", timeout=5.0)
            elapsed = time.monotonic() - t0
            self.assertIsNone(res)
            self.assertLess(elapsed, 0.5)
            self.assertLessEqual(self.srv.rpc_count - rpcs_before, 4)

            # Unbounded timeout=None MUST also return None immediately (no infinite spin).
            t1 = time.monotonic()
            res_inf = fut.subscribe("sub-1", timeout=None)
            self.assertIsNone(res_inf)
            self.assertLess(time.monotonic() - t1, 0.5)
        finally:
            fut.delete()

    def test_blocking_2_future_await_cancels_cleanly_without_hanging_asyncio_run(self) -> None:
        pending_fut = rvisor.Future(timeout=30.0)
        inf_fut = rvisor.Future(timeout=None)
        pending_handle = pending_fut.read_handle()
        inf_handle = inf_fut.read_handle()
        try:
            async def wait_and_cancel() -> None:
                with self.assertRaises(asyncio.TimeoutError):
                    await asyncio.wait_for(pending_handle, timeout=0.05)
                with self.assertRaises(asyncio.TimeoutError):
                    await asyncio.wait_for(inf_handle, timeout=0.05)

            threads_before = threading.active_count()
            t0 = time.monotonic()
            asyncio.run(wait_and_cancel())
            elapsed = time.monotonic() - t0
            self.assertLess(elapsed, 0.3)
            # Zero worker threads stranded by native asyncio stream awaiter.
            self.assertLessEqual(threading.active_count(), threads_before + 2)

            # Internal default_timeout raises RvisorTimeoutError cleanly.
            short_handle = rvisor.Future.from_handle(pending_handle, timeout=0.05)

            async def wait_internal_timeout() -> Any:
                return await short_handle

            with self.assertRaises(RvisorTimeoutError):
                asyncio.run(wait_internal_timeout())
        finally:
            pending_fut.delete()
            inf_fut.delete()

        # Also verify native asyncio await & cancellation over Unix domain socket.
        with tempfile.TemporaryDirectory(prefix="rvisor-rvdt-async-unix-") as tmpdir:
            sock_path = os.path.join(tmpdir, "data.sock")
            usock_srv = _MockRvdtServer(unix_path=sock_path)
            try:
                uf = rvisor.Future(data_url=f"unix://{sock_path}", timeout=30.0)
                uh = uf.read_handle()
                t0 = time.monotonic()

                async def cancel_unix() -> None:
                    with self.assertRaises(asyncio.TimeoutError):
                        await asyncio.wait_for(uh, timeout=0.05)

                asyncio.run(cancel_unix())
                self.assertLess(time.monotonic() - t0, 0.3)

                def resolve_unix() -> None:
                    time.sleep(0.02)
                    uf.result("unix-ok")

                th = threading.Thread(target=resolve_unix, daemon=True)
                th.start()

                async def await_unix() -> Any:
                    return await uh

                self.assertEqual(asyncio.run(await_unix()), "unix-ok")
                th.join(timeout=2.0)
                uf.delete()
            finally:
                usock_srv.close()

    def test_blocking_3a_shared_rlock_instance_enforces_mutual_exclusion_across_threads(
        self,
    ) -> None:
        rl = rvisor.RLock("shared-rlock", ttl=5.0)
        try:
            active_lock = threading.Lock()
            active = 0
            max_active = 0
            holder_ids: set[str] = set()
            errors: list[BaseException] = []
            barrier = threading.Barrier(2)

            def worker() -> None:
                nonlocal active, max_active
                try:
                    barrier.wait(timeout=2.0)
                    for _ in range(12):
                        with rl:
                            with rl:
                                self.assertEqual(rl.depth, 2)
                                with active_lock:
                                    holder_ids.add(rl.holder_id)
                                    active += 1
                                    if active > max_active:
                                        max_active = active
                                time.sleep(0.004)
                                with active_lock:
                                    active -= 1
                except BaseException as exc:
                    errors.append(exc)

            t1 = threading.Thread(target=worker)
            t2 = threading.Thread(target=worker)
            t1.start()
            t2.start()
            t1.join(timeout=10.0)
            t2.join(timeout=10.0)

            self.assertEqual(errors, [])
            self.assertEqual(max_active, 1)
            self.assertEqual(len(holder_ids), 2)
            # Lock must be fully released afterwards.
            probe = rl.try_acquire()
            self.assertIsNotNone(probe)
            assert probe is not None
            probe.release()
        finally:
            rl.delete()

    def test_blocking_3b_shared_lock_instance_no_token_clobber_or_leak(self) -> None:
        lk = rvisor.Lock("shared-lock", ttl=5.0)
        try:
            active_lock = threading.Lock()
            active = 0
            max_active = 0
            seen_tokens: list[int] = []
            holder_ids: set[str] = set()
            errors: list[BaseException] = []
            barrier = threading.Barrier(2)

            def worker() -> None:
                nonlocal active, max_active
                try:
                    barrier.wait(timeout=2.0)
                    for _ in range(12):
                        with lk:
                            tok = lk.fence
                            self.assertIsNotNone(tok)
                            assert tok is not None
                            info = lk.check()
                            self.assertEqual(info.fence, tok)
                            with active_lock:
                                holder_ids.add(lk.holder_id)
                                seen_tokens.append(tok)
                                active += 1
                                if active > max_active:
                                    max_active = active
                            time.sleep(0.004)
                            with active_lock:
                                active -= 1
                except BaseException as exc:
                    errors.append(exc)

            t1 = threading.Thread(target=worker)
            t2 = threading.Thread(target=worker)
            t1.start()
            t2.start()
            t1.join(timeout=10.0)
            t2.join(timeout=10.0)

            self.assertEqual(errors, [])
            self.assertEqual(max_active, 1)
            self.assertEqual(len(holder_ids), 2)
            self.assertEqual(len(seen_tokens), 24)
            self.assertEqual(len(set(seen_tokens)), 24)
            # No leaked lock on server.
            probe = rvisor.Lock("shared-lock", ttl=5.0)
            h = probe.try_acquire()
            self.assertIsNotNone(h)
            assert h is not None
            h.release()
        finally:
            lk.delete()

    def test_blocking_3c_nested_rlock_handle_explicit_release_and_token_guard(self) -> None:
        rl = rvisor.RLock("nested-rl-handle", ttl=5.0)
        other = rvisor.RLock("nested-rl-handle", ttl=5.0)
        try:
            with rl.acquire() as h1:
                self.assertEqual(rl.depth, 1)
                with rl.acquire() as h2:
                    self.assertEqual(rl.depth, 2)
                    self.assertEqual(h2.release(), 1)
                    # Second explicit release on same LeaseHandle MUST fail (no double-release).
                    with self.assertRaises(LockNotHeldError):
                        h2.release()
                # Exiting inner `with rl.acquire() as h2:` MUST NOT release h1's hold!
                self.assertEqual(rl.depth, 1)
                self.assertIsNone(other.try_acquire())
                self.assertEqual(h1.check().depth, 1)
            self.assertEqual(rl.depth, 0)
            h_other = other.try_acquire()
            self.assertIsNotNone(h_other)
            assert h_other is not None
            h_other.release()
        finally:
            rl.delete()

        # Explicit holder_id: stale token callback must not clobber newer token.
        exp_lk = rvisor.Lock("explicit-tok-guard", ttl=5.0, holder_id="fixed-holder")
        try:
            h = exp_lk.acquire()
            exp_lk._on_handle_release(h.fence + 999, 0)
            self.assertEqual(exp_lk.fence, h.fence)
            self.assertEqual(exp_lk.depth, 1)
            h.release()
            self.assertIsNone(exp_lk.fence)
        finally:
            exp_lk.delete()

    def test_blocking_4_app_run_named_persists_and_cleanup_false_stops_heartbeat(self) -> None:
        # (a) Named Dict handle created inside `with app.run():` continues working after exit.
        app = rvisor.App("named-survive-app")
        with app.run():
            d = app.dict("persisted-after-run")
            d["before"] = 1
        d["after"] = 2
        self.assertEqual(d["before"], 1)
        self.assertEqual(d["after"], 2)
        d.destroy()

        # (b) `cleanup_on_exit=False` stops & joins heartbeat threads without calling CloseSession.
        before_hb = {
            t for t in threading.enumerate() if t.name.startswith("rvisor-data-hb-")
        }
        keep_app = rvisor.App("keep-ephemeral-app", cleanup_on_exit=False)
        hb_threads: list[threading.Thread] = []
        with keep_app.run():
            eph = rvisor.Dict()
            eph["alive"] = True
            hb_threads = [
                t
                for t in threading.enumerate()
                if t.name.startswith("rvisor-data-hb-") and t not in before_hb
            ]
            self.assertEqual(len(hb_threads), 1)
            self.assertTrue(hb_threads[0].is_alive())

        # Heartbeat thread stopped cleanly on exit, and ephemeral object was NOT reaped early.
        self.assertFalse(hb_threads[0].is_alive())
        self.assertTrue(eph["alive"])
        eph.destroy()

    def test_major_1_socket_eof_check_uses_poll_and_fallback(self) -> None:
        import select as real_select
        from types import SimpleNamespace
        from unittest import mock
        from rvisor import data_client as dc_mod

        s1, s2 = socket.socketpair()
        try:
            if hasattr(real_select, "poll"):
                # Verify select.select is NOT called when select.poll is available.
                with mock.patch.object(
                    real_select,
                    "select",
                    side_effect=AssertionError("select.select must not be used when poll exists"),
                ):
                    self.assertFalse(dc_mod._socket_has_pending_eof(s1))
                    s2.close()
                    self.assertTrue(dc_mod._socket_has_pending_eof(s1))
            else:
                self.assertFalse(dc_mod._socket_has_pending_eof(s1))
                s2.close()
                self.assertTrue(dc_mod._socket_has_pending_eof(s1))
        finally:
            s1.close()
            s2.close()

        # Verify fallback path when `select.poll` is absent.
        s3, s4 = socket.socketpair()
        try:
            fake_select = SimpleNamespace(select=real_select.select)
            with mock.patch.object(dc_mod, "select", fake_select):
                self.assertFalse(dc_mod._socket_has_pending_eof(s3))
                s4.close()
                self.assertTrue(dc_mod._socket_has_pending_eof(s3))
            s3.close()
            self.assertTrue(dc_mod._socket_has_pending_eof(s3))
        finally:
            s3.close()
            s4.close()

    def test_major_2_e2e_managed_data_server_no_pipe_deadlock_and_hermetic_self_test(
        self,
    ) -> None:
        import io
        import sys
        from unittest import mock

        repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
        e2e_path = os.path.join(repo_root, "e2e", "run_e2e.py")
        mod_name = "rvisor_e2e_regression_mod"
        spec = importlib.util.spec_from_file_location(mod_name, e2e_path)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        sys.modules[mod_name] = mod
        try:
            spec.loader.exec_module(mod)

            # 1. Noisy server emitting > 256 KiB to stdout & stderr must not deadlock on pipe.
            with tempfile.TemporaryDirectory(prefix="rvisor-noisy-data-") as tmpdir:
                noisy_bin = os.path.join(tmpdir, "fake-noisy-data")
                with open(noisy_bin, "w", encoding="utf-8") as fh:
                    fh.write(
                        "#!/usr/bin/env python3\n"
                        "import sys, time\n"
                        "addr_file = sys.argv[sys.argv.index('--addr-file') + 1]\n"
                        "sys.stdout.write('A' * (256 * 1024))\n"
                        "sys.stdout.flush()\n"
                        "sys.stderr.write('B' * (256 * 1024))\n"
                        "sys.stderr.flush()\n"
                        "with open(addr_file, 'w', encoding='utf-8') as f:\n"
                        "    f.write('127.0.0.1:42424\\n')\n"
                        "time.sleep(30)\n"
                    )
                os.chmod(noisy_bin, 0o755)
                t0 = time.monotonic()
                managed = mod._ManagedDataServer(noisy_bin)
                try:
                    self.assertEqual(managed.url, "127.0.0.1:42424")
                    self.assertLess(time.monotonic() - t0, 2.5)
                finally:
                    managed.close()

            # 2. `--self-test` must hermetically ignore ambient RVISOR_DATA_URL and restore it.
            ambient_bogus = "rvdt://127.0.0.1:1"
            os.environ["RVISOR_DATA_URL"] = ambient_bogus
            buf = io.StringIO()
            with mock.patch.object(mod, "_find_data_binary", return_value=None):
                with mock.patch("sys.stdout", buf):
                    rc = mod.main(["--self-test", "--tier", "g1,data", "--json"])
            self.assertEqual(rc, 0)
            self.assertEqual(os.environ.get("RVISOR_DATA_URL"), ambient_bogus)

            # 3. If `_ManagedDataServer` raises, mock control plane & env vars are still cleaned up.
            os.environ["RVISOR_API_URL"] = "http://127.0.0.1:2"
            os.environ["RVISOR_DATA_URL"] = ambient_bogus
            with mock.patch.object(mod, "_find_data_binary", return_value="/fake/bin"):
                with mock.patch.object(
                    mod, "_ManagedDataServer", side_effect=RuntimeError("boom-data")
                ):
                    with self.assertRaisesRegex(RuntimeError, "boom-data"):
                        mod.main(["--self-test", "--tier", "g1,data"])
            self.assertEqual(os.environ.get("RVISOR_API_URL"), "http://127.0.0.1:2")
            self.assertEqual(os.environ.get("RVISOR_DATA_URL"), ambient_bogus)
        finally:
            sys.modules.pop(mod_name, None)

    def test_major_3_ephemeral_with_explicit_data_url_reaped_on_app_run_exit(self) -> None:
        srv2 = _MockRvdtServer()
        try:
            app = rvisor.App("explicit-url-reap")
            with app.run():
                eph2 = rvisor.Dict(data_url=srv2.url)
                eph2["k"] = "v"
                oid2 = eph2.object_id

            with DataClient(url=srv2.url) as dc2:
                with self.assertRaises(rvisor.DataError) as nf:
                    dc2.dict_len(oid2)
                self.assertEqual(nf.exception.status_code, int(StatusCode.NOT_FOUND))
        finally:
            srv2.close()

    def test_minor_1_2_3_dict_tx_cas_absent_and_get_many_edge_cases(self) -> None:
        from unittest import mock

        with rvisor.Dict() as d:
            # Minor 1: 2-tuple ("del", "my-value") is ALWAYS a PUT, never a DELETE!
            d["my-value"] = "keep"
            d["to-del-1"] = 1
            d["to-del-2"] = 2
            d["to-del-3"] = 3
            d["to-del-4"] = 4
            v = d.version("my-value")
            d.transaction(
                {"my-value": v},
                [
                    ("del", "my-value"),
                    ("delete", "keep-me"),
                    (DICT_TX_OP_DELETE, "to-del-1"),
                    ("del", "to-del-2", None),
                    ("delete", "to-del-3", ABSENT),
                    DictTxDelete("to-del-4"),
                ],
            )
            self.assertEqual(d["my-value"], "keep")
            self.assertEqual(d["del"], "my-value")
            self.assertEqual(d["delete"], "keep-me")
            for removed in ("to-del-1", "to-del-2", "to-del-3", "to-del-4"):
                self.assertNotIn(removed, d)

            # Minor 2: `ABSENT` vs pickled `None` in Dict.cas().
            self.assertTrue(d.cas("nullable", ABSENT, None))
            self.assertIn("nullable", d)
            self.assertIsNone(d["nullable"])
            # Key is present (with None), so expecting ABSENT must fail.
            self.assertFalse(d.cas("nullable", ABSENT, "nope"))
            # Expecting None matches pickled None!
            self.assertTrue(d.cas("nullable", None, "v1"))
            self.assertEqual(d["nullable"], "v1")
            # Deleting via ABSENT removes the key.
            self.assertTrue(d.cas("nullable", "v1", ABSENT))
            self.assertNotIn("nullable", d)

            # Minor 3: `get_many` normalizes bytearray/memoryview keys to bytes & checks length.
            d.put_many({b"ba": 10, b"mv": 20})
            got = d.get_many([bytearray(b"ba"), memoryview(b"mv"), "missing"])
            self.assertEqual(got, {b"ba": 10, b"mv": 20})
            with mock.patch.object(d._client, "dict_get", return_value=[]):
                with self.assertRaises(TransportError):
                    d.get_many(["a", "b"])

        # Bytes codec accepts both ABSENT and None for absent/delete in CAS.
        with rvisor.Dict(codec="bytes") as bd:
            self.assertTrue(bd.cas(b"bk", None, b"val"))
            self.assertEqual(bd[b"bk"], b"val")
            self.assertTrue(bd.cas(b"bk", b"val", None))
            self.assertNotIn(b"bk", bd)

    def test_minor_4_rwlock_per_thread_last_handle_and_clear_on_release(self) -> None:
        rw = rvisor.RWLock("rw-per-thread", ttl=5.0)
        try:
            barrier = threading.Barrier(2)
            errors: list[BaseException] = []

            def reader_worker() -> None:
                try:
                    h = rw.acquire_read()
                    barrier.wait(timeout=2.0)
                    info = rw.check()
                    self.assertEqual(info.fence, h.fence)
                    barrier.wait(timeout=2.0)
                    rw.release()
                    with self.assertRaises(LockNotHeldError):
                        rw.check()
                except BaseException as exc:
                    errors.append(exc)

            t1 = threading.Thread(target=reader_worker)
            t2 = threading.Thread(target=reader_worker)
            t1.start()
            t2.start()
            t1.join(timeout=5.0)
            t2.join(timeout=5.0)
            self.assertEqual(errors, [])
        finally:
            rw.delete()

    def test_minor_5_wire_deadline_closed_cache_none_timeout_deserialize_and_hb_stop(
        self,
    ) -> None:
        from rvisor.data import get_default_data_client
        from rvisor.data_client import _recv_exact as dc_recv_exact

        # 1. Cumulative deadline in _recv_exact fires even on slow-drip sender.
        s_rx, s_tx = socket.socketpair()
        stop_drip = threading.Event()

        def slow_drip() -> None:
            for _ in range(20):
                if stop_drip.is_set():
                    break
                try:
                    s_tx.sendall(b"x")
                except OSError:
                    break
                time.sleep(0.03)

        drip_thread = threading.Thread(target=slow_drip, daemon=True)
        drip_thread.start()
        try:
            t0 = time.monotonic()
            with self.assertRaises(socket.timeout):
                dc_recv_exact(s_rx, 20, deadline=t0 + 0.08)
            self.assertLess(time.monotonic() - t0, 0.35)
        finally:
            stop_drip.set()
            s_rx.close()
            s_tx.close()
            drip_thread.join(timeout=2.0)

        # 2. Closed cached default DataClient is replaced automatically.
        c1 = get_default_data_client()
        self.assertEqual(c1.ping(1).nonce, 1)
        c1.close()
        c2 = get_default_data_client()
        self.assertIsNot(c2, c1)
        self.assertEqual(c2.ping(2).nonce, 2)

        # 3. `timeout=None` supported on Ring.read() and Queue.get()/get_many().
        with rvisor.Ring() as ring:
            th_r = threading.Thread(
                target=lambda: (time.sleep(0.03), ring.append("woke-ring")),
                daemon=True,
            )
            th_r.start()
            entries = ring.read(timeout=None)
            th_r.join(timeout=2.0)
            self.assertEqual([e.value for e in entries], ["woke-ring"])

        with rvisor.Queue() as q:
            th_q = threading.Thread(
                target=lambda: (time.sleep(0.03), q.put("woke-queue")),
                daemon=True,
            )
            th_q.start()
            msg = q.get(timeout=None, auto_ack=True)
            th_q.join(timeout=2.0)
            assert msg is not None
            self.assertEqual(msg.value, "woke-queue")

        # 4. FutureHandle.deserialize rejects truncated and trailing bytes with ValueError.
        ff = rvisor.Future(timeout=None)
        fh = ff.read_handle()
        try:
            blob = fh.serialize()
            with self.assertRaises(ValueError):
                FutureHandle.deserialize(blob[:-3])
            with self.assertRaises(ValueError):
                FutureHandle.deserialize(blob + b"\x00")
            # Round-trip with timeout=None succeeds.
            rebuilt = FutureHandle.deserialize(blob, timeout=None)
            self.assertEqual(rebuilt.object_id, fh.object_id)
        finally:
            ff.delete()

        # 5. DataSession._heartbeat_loop stops permanently on NotFound (status 3).
        with DataClient(url=self.srv.url) as dc:
            sess = dc.session(ttl_ms=150, label="hb-stop-test", auto_heartbeat=True)
            hb = sess._hb_thread
            assert hb is not None
            self.assertTrue(hb.is_alive())
            # Remotely close the session on the server; next heartbeat gets NotFound (3).
            dc.close_session(sess.session_id)
            hb.join(timeout=1.0)
            self.assertFalse(hb.is_alive())


def _pack_rvdt_frame(
    opcode: int,
    status: int,
    stream_id: int,
    payload: bytes,
    *,
    flags: int = FLAG_RESPONSE | FLAG_STREAM_END,
) -> bytes:
    return HEADER_STRUCT.pack(
        DATA_FRAME_MAGIC,
        DATA_PROTO_VERSION,
        flags,
        opcode,
        status,
        stream_id,
        len(payload),
    ) + payload


def _hello_ok_payload() -> bytes:
    w = BufWriter()
    w.write_u16(DATA_PROTO_VERSION)
    w.write_u32(1)
    w.write_str("drain-test")
    w.write_u64(42)
    w.write_u32(16_777_216)
    return w.to_bytes()


def _error_str_payload(msg: str) -> bytes:
    w = BufWriter()
    w.write_str(msg)
    return w.to_bytes()


def _recv_rvdt_frame(conn: socket.socket) -> tuple[int, int, int, bytes]:
    raw_hdr = b""
    while len(raw_hdr) < HEADER_SIZE:
        chunk = conn.recv(HEADER_SIZE - len(raw_hdr))
        if not chunk:
            raise EOFError("client closed")
        raw_hdr += chunk
    _magic, _ver, flags, opcode, _status, stream_id, payload_len = HEADER_STRUCT.unpack(raw_hdr)
    payload = b""
    while len(payload) < payload_len:
        chunk = conn.recv(payload_len - len(payload))
        if not chunk:
            raise EOFError("client closed mid-payload")
        payload += chunk
    return flags, opcode, stream_id, payload


class _RawRvdtScriptServer:
    """Minimal raw TCP server running a caller-provided handler per accepted socket."""

    def __init__(self, handler: Any) -> None:
        self._handler = handler
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._sock.bind(("127.0.0.1", 0))
        self._sock.listen(16)
        self._sock.settimeout(0.05)
        host, port = self._sock.getsockname()
        self.url = f"rvdt://{host}:{port}"
        self.accepted = 0
        self._stop = threading.Event()
        self._threads: list[threading.Thread] = []
        self._thread = threading.Thread(target=self._accept_loop, daemon=True)
        self._thread.start()

    def _accept_loop(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            self.accepted += 1
            idx = self.accepted
            t = threading.Thread(target=self._run_conn, args=(conn, idx), daemon=True)
            self._threads.append(t)
            t.start()

    def _run_conn(self, conn: socket.socket, idx: int) -> None:
        try:
            conn.settimeout(5.0)
            self._handler(conn, idx)
        except Exception:
            pass
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def close(self) -> None:
        self._stop.set()
        try:
            self._sock.close()
        except OSError:
            pass
        self._thread.join(timeout=2.0)
        for t in self._threads:
            t.join(timeout=2.0)


class TestDataClientDraining(unittest.TestCase):
    """Issue #427: Draining status and unsolicited stream-0 Draining shutdown notices."""

    def test_per_request_draining_raises_draining_error_and_closes_conn(self) -> None:
        def handler(conn: socket.socket, _idx: int) -> None:
            _, op, sid, _ = _recv_rvdt_frame(conn)
            self.assertEqual(op, int(Opcode.HELLO))
            conn.sendall(_pack_rvdt_frame(op, int(StatusCode.OK), sid, _hello_ok_payload()))
            _, op2, sid2, _ = _recv_rvdt_frame(conn)
            conn.sendall(
                _pack_rvdt_frame(
                    op2,
                    int(StatusCode.DRAINING),
                    sid2,
                    _error_str_payload("server shutting down"),
                )
            )
            # Connection should be closed by client, not reused.
            try:
                conn.settimeout(0.5)
                conn.recv(1)
            except OSError:
                pass

        srv = _RawRvdtScriptServer(handler)
        try:
            with DataClient(url=srv.url, max_retries=0) as dc:
                with self.assertRaises(DrainingError) as ctx:
                    dc.counter_add(1, 5)
                self.assertEqual(ctx.exception.status_code, int(StatusCode.DRAINING))
                self.assertEqual(ctx.exception.status_name, "Draining")
                self.assertIn("server shutting down", ctx.exception.message)
                self.assertNotIsInstance(ctx.exception, TransportError)
                # Socket was closed, not returned to the pool.
                self.assertEqual(len(dc._pool), 0)
        finally:
            srv.close()

    def test_unsolicited_stream0_draining_during_inflight_call_closes_and_discards_stale_frames(
        self,
    ) -> None:
        client_closed = threading.Event()

        def handler(conn: socket.socket, idx: int) -> None:
            _, op, sid, _ = _recv_rvdt_frame(conn)
            self.assertEqual(op, int(Opcode.HELLO))
            conn.sendall(_pack_rvdt_frame(op, int(StatusCode.OK), sid, _hello_ok_payload()))
            _, op2, sid2, _ = _recv_rvdt_frame(conn)
            if idx == 1:
                # Emit unsolicited stream-0 Draining notice (opcode=Ping, stream_id=0),
                # followed by a stale per-request Draining frame just as the server does
                # in refuse_until_quiet().
                notice = _pack_rvdt_frame(
                    int(Opcode.PING),
                    int(StatusCode.DRAINING),
                    0,
                    _error_str_payload("server is shutting down"),
                )
                stale = _pack_rvdt_frame(
                    op2,
                    int(StatusCode.DRAINING),
                    sid2,
                    _error_str_payload("stale follow-up"),
                )
                conn.sendall(notice + stale)
                # Verify the client closes the socket rather than pooling it
                # (EOF or RST when unread stale bytes remain in the client's buffer).
                try:
                    if conn.recv(1) == b"":
                        client_closed.set()
                except (ConnectionResetError, BrokenPipeError, OSError):
                    client_closed.set()
            else:
                # Subsequent connection (e.g. after server restart / VIP failover) works.
                w = BufWriter()
                w.write_i64(42)
                conn.sendall(_pack_rvdt_frame(op2, int(StatusCode.OK), sid2, w.to_bytes()))

        srv = _RawRvdtScriptServer(handler)
        try:
            with DataClient(url=srv.url, max_retries=0) as dc:
                with self.assertRaises(DrainingError) as ctx:
                    dc.counter_add(7, 1)
                self.assertEqual(ctx.exception.status_code, int(StatusCode.DRAINING))
                self.assertIn("server is shutting down", ctx.exception.message)
                self.assertNotIsInstance(ctx.exception, TransportError)
                self.assertEqual(len(dc._pool), 0)
                self.assertTrue(client_closed.wait(timeout=2.0))
                # A retry opens a fresh connection (does not read the stale frame).
                self.assertEqual(dc.counter_add(7, 1), 42)
                self.assertEqual(srv.accepted, 2)
        finally:
            srv.close()

    def test_idle_pooled_socket_stream0_draining_raises_draining_error_without_reconnect(
        self,
    ) -> None:
        import select

        pushed_notice = threading.Event()

        def handler(conn: socket.socket, _idx: int) -> None:
            _, op, sid, _ = _recv_rvdt_frame(conn)
            conn.sendall(_pack_rvdt_frame(op, int(StatusCode.OK), sid, _hello_ok_payload()))
            _, op2, sid2, payload2 = _recv_rvdt_frame(conn)
            self.assertEqual(op2, int(Opcode.PING))
            r = BufReader(payload2)
            nonce = r.read_u64()
            w = BufWriter()
            w.write_u64(nonce)
            w.write_u64(123456)
            conn.sendall(_pack_rvdt_frame(op2, int(StatusCode.OK), sid2, w.to_bytes()))
            # Push unsolicited stream-0 Draining while connection sits idle in the pool.
            conn.sendall(
                _pack_rvdt_frame(
                    int(Opcode.PING),
                    int(StatusCode.DRAINING),
                    0,
                    _error_str_payload("idle drain notice"),
                )
            )
            pushed_notice.set()
            try:
                conn.recv(1)
            except OSError:
                pass

        srv = _RawRvdtScriptServer(handler)
        try:
            with DataClient(url=srv.url, max_retries=0) as dc:
                self.assertEqual(dc.ping(99).nonce, 99)
                self.assertTrue(pushed_notice.wait(timeout=2.0))
                # Wait deterministically until the kernel buffer has the notice bytes.
                sock = dc._pool[0].sock
                deadline = time.monotonic() + 2.0
                while time.monotonic() < deadline:
                    rlist, _, _ = select.select([sock], [], [], 0.01)
                    if rlist:
                        break
                with self.assertRaises(DrainingError) as ctx:
                    dc.queue_put(1, [b"msg"])
                self.assertIn("idle drain notice", ctx.exception.message)
                self.assertEqual(srv.accepted, 1)
                self.assertEqual(len(dc._pool), 0)
        finally:
            srv.close()

    def test_hello_draining_raises_draining_error(self) -> None:
        def handler(conn: socket.socket, _idx: int) -> None:
            _recv_rvdt_frame(conn)
            conn.sendall(
                _pack_rvdt_frame(
                    int(Opcode.PING),
                    int(StatusCode.DRAINING),
                    0,
                    _error_str_payload("draining during hello"),
                )
            )

        srv = _RawRvdtScriptServer(handler)
        try:
            with DataClient(url=srv.url, max_retries=0) as dc:
                with self.assertRaises(DrainingError) as ctx:
                    dc.ping(1)
                self.assertIn("draining during hello", ctx.exception.message)
        finally:
            srv.close()

    def test_default_client_retries_draining_and_not_leader_transparently(self) -> None:
        # 1. Transient DrainingError on first connection succeeds transparently on retry.
        def draining_once(conn: socket.socket, idx: int) -> None:
            _, op, sid, _ = _recv_rvdt_frame(conn)
            conn.sendall(_pack_rvdt_frame(op, int(StatusCode.OK), sid, _hello_ok_payload()))
            _, op2, sid2, _ = _recv_rvdt_frame(conn)
            if idx == 1:
                conn.sendall(
                    _pack_rvdt_frame(
                        op2,
                        int(StatusCode.DRAINING),
                        sid2,
                        _error_str_payload("transient drain"),
                    )
                )
            else:
                w = BufWriter()
                w.write_i64(77)
                conn.sendall(_pack_rvdt_frame(op2, int(StatusCode.OK), sid2, w.to_bytes()))

        drain_srv = _RawRvdtScriptServer(draining_once)
        try:
            with DataClient(url=drain_srv.url, retry_backoff=0.005) as dc:
                self.assertEqual(dc.counter_add(1, 1), 77)
                self.assertEqual(drain_srv.accepted, 2)
        finally:
            drain_srv.close()

        # 2. NotLeaderError redirects transparently to leader_addr.
        leader_srv = _MockRvdtServer()
        try:
            def follower_handler(conn: socket.socket, _idx: int) -> None:
                _, op, sid, _ = _recv_rvdt_frame(conn)
                conn.sendall(_pack_rvdt_frame(op, int(StatusCode.OK), sid, _hello_ok_payload()))
                _, op2, sid2, _ = _recv_rvdt_frame(conn)
                w = BufWriter()
                w.write_str(leader_srv.addr)
                w.write_str("follow the leader")
                conn.sendall(_pack_rvdt_frame(op2, int(StatusCode.NOT_LEADER), sid2, w.to_bytes()))

            follower_srv = _RawRvdtScriptServer(follower_handler)
            try:
                with DataClient(url=follower_srv.url, retry_backoff=0.005) as dc:
                    pong = dc.ping(555)
                    self.assertEqual(pong.nonce, 555)
                    self.assertEqual(dc.url, f"rvdt://{leader_srv.addr}")
            finally:
                follower_srv.close()
        finally:
            leader_srv.close()

    def test_non_draining_stream0_and_wrong_nonzero_stream_id_stay_transport_error(self) -> None:
        cases = [
            (int(StatusCode.INTERNAL_ERROR), 0),
            (int(StatusCode.NOT_LEADER), 0),
            (int(StatusCode.DRAINING), 99999),
        ]
        for status_code, bad_sid in cases:
            def handler(
                conn: socket.socket,
                _idx: int,
                sc: int = status_code,
                sid_out: int = bad_sid,
            ) -> None:
                _, op, sid, _ = _recv_rvdt_frame(conn)
                conn.sendall(_pack_rvdt_frame(op, int(StatusCode.OK), sid, _hello_ok_payload()))
                _, op2, _sid2, _ = _recv_rvdt_frame(conn)
                conn.sendall(
                    _pack_rvdt_frame(op2, sc, sid_out, _error_str_payload("mismatch"))
                )

            srv = _RawRvdtScriptServer(handler)
            try:
                with DataClient(url=srv.url) as dc:
                    with self.assertRaisesRegex(TransportError, "stream_id mismatch"):
                        dc.ping(1)
            finally:
                srv.close()

    def test_async_future_await_stream0_draining_raises_draining_error(self) -> None:
        import asyncio
        from rvisor.data_client import _parse_data_endpoint, async_future_await

        def handler(conn: socket.socket, _idx: int) -> None:
            _, op, sid, _ = _recv_rvdt_frame(conn)
            conn.sendall(_pack_rvdt_frame(op, int(StatusCode.OK), sid, _hello_ok_payload()))
            _recv_rvdt_frame(conn)
            conn.sendall(
                _pack_rvdt_frame(
                    int(Opcode.PING),
                    int(StatusCode.DRAINING),
                    0,
                    _error_str_payload("async draining"),
                )
            )

        srv = _RawRvdtScriptServer(handler)
        try:
            endpoint = _parse_data_endpoint(srv.url)
            with self.assertRaises(DrainingError) as ctx:
                asyncio.run(async_future_await(endpoint, 1, 1, timeout=5.0))
            self.assertIn("async draining", ctx.exception.message)
        finally:
            srv.close()


class TestQueueStatsAndCharDevTransport(unittest.TestCase):
    """Issues #616 (QueueStats oldest_queued_age_ms) and #618 (file:// chardev transport)."""

    def test_opt_u64_codec_and_queue_stats_empty_nonempty_and_invalid_wire(self) -> None:
        # Wire-codec round-trip for opt_u64.
        for val in (None, 0, 42, (1 << 64) - 1):
            w = BufWriter()
            w.write_opt_u64(val)
            raw = w.to_bytes()
            self.assertEqual(len(raw), 1 if val is None else 9)
            r = BufReader(raw)
            self.assertEqual(r.read_opt_u64(), val)
            r.ensure_eof()

        # Invalid opt_u64 tag and truncated payload raise TransportError.
        for bad_raw in (b"\x02", b"\xff", b"\x01\x00\x00\x00"):
            with self.assertRaises(rvisor.TransportError):
                BufReader(bad_raw).read_opt_u64()

        # Live round-trip against _MockRvdtServer covering empty, non-empty, in-flight, and nack.
        srv = _MockRvdtServer()
        try:
            with DataClient(url=srv.url) as dc:
                q = rvisor.Queue("stats-q", data_client=dc)
                st_empty = q.stats()
                self.assertEqual((st_empty.queued, st_empty.in_flight), (0, 0))
                self.assertIsNone(st_empty.oldest_queued_age_ms)

                q.put("item-1")
                st_one = q.stats()
                self.assertEqual((st_one.queued, st_one.in_flight), (1, 0))
                self.assertIsNotNone(st_one.oldest_queued_age_ms)
                assert st_one.oldest_queued_age_ms is not None
                self.assertGreaterEqual(st_one.oldest_queued_age_ms, 0)

                time.sleep(0.025)
                st_aged = dc.queue_stats(q.object_id)
                self.assertIsNotNone(st_aged.oldest_queued_age_ms)
                assert st_aged.oldest_queued_age_ms is not None
                self.assertGreaterEqual(st_aged.oldest_queued_age_ms, 15)

                msg = q.get()
                self.assertIsNotNone(msg)
                assert msg is not None
                st_inflight = q.stats()
                self.assertEqual((st_inflight.queued, st_inflight.in_flight), (0, 1))
                self.assertIsNone(st_inflight.oldest_queued_age_ms)

                q.nack(msg)
                st_nacked = q.stats()
                self.assertEqual((st_nacked.queued, st_nacked.in_flight), (1, 0))
                self.assertIsNotNone(st_nacked.oldest_queued_age_ms)
                assert st_nacked.oldest_queued_age_ms is not None
                self.assertGreaterEqual(st_nacked.oldest_queued_age_ms, 15)
        finally:
            srv.close()

        # Corrupt QueueStats wire payloads (invalid tag / missing total_expired / trailing bytes)
        # raise TransportError.
        for bad_tail in (b"\x02", b"\x00", b"\x00" + b"\x00" * 8 + b"\xff"):
            def handler(conn: socket.socket, _idx: int, tail: bytes = bad_tail) -> None:
                _, op, sid, _ = _recv_rvdt_frame(conn)
                conn.sendall(_pack_rvdt_frame(op, int(StatusCode.OK), sid, _hello_ok_payload()))
                _, op2, sid2, _ = _recv_rvdt_frame(conn)
                self.assertEqual(op2, int(Opcode.QUEUE_STATS))
                w = BufWriter()
                for _ in range(5):
                    w.write_u64(0)
                w.write_u8(0)
                conn.sendall(
                    _pack_rvdt_frame(op2, int(StatusCode.OK), sid2, w.to_bytes() + tail)
                )

            raw_srv = _RawRvdtScriptServer(handler)
            try:
                with DataClient(url=raw_srv.url) as dc:
                    with self.assertRaises(rvisor.TransportError):
                        dc.queue_stats(1)
            finally:
                raw_srv.close()

    def test_file_url_parsing_validation_and_chardev_auto_detect(self) -> None:
        import stat
        from unittest import mock
        import rvisor.data_client as data_client_mod
        from rvisor.data_client import _parse_data_endpoint

        ep1 = _parse_data_endpoint("file:///run/rvisor/data")
        self.assertEqual(ep1.kind, "file")
        self.assertEqual(ep1.file_path, "/run/rvisor/data")
        self.assertEqual(ep1.canonical, "file:///run/rvisor/data")

        ep2 = _parse_data_endpoint("file://localhost/run/rvisor/data")
        self.assertEqual(ep2.kind, "file")
        self.assertEqual(ep2.file_path, "/run/rvisor/data")
        self.assertEqual(ep2.canonical, "file:///run/rvisor/data")

        for bad in (
            "file://",
            "file:///",
            "file://localhost",
            "file://localhost/",
            "file://remotehost/run/rvisor/data",
            "file://user@localhost/run/rvisor/data",
            "file:///run/rvisor/data?q=1",
            "file:///run/rvisor/data#frag",
        ):
            with self.assertRaises(ConfigurationError, msg=f"bad={bad!r}"):
                _parse_data_endpoint(bad)

        # Auto-detection when RVISOR_DATA_URL is unset and /run/rvisor/data is a chardev.
        chr_stat = os.stat_result((stat.S_IFCHR | 0o660, 0, 0, 1, 0, 0, 0, 0, 0, 0))
        reg_stat = os.stat_result((stat.S_IFREG | 0o644, 0, 0, 1, 0, 0, 0, 0, 0, 0))
        dir_stat = os.stat_result((stat.S_IFDIR | 0o755, 0, 0, 2, 0, 0, 0, 0, 0, 0))

        with mock.patch.object(data_client_mod.os, "stat", return_value=chr_stat):
            self.assertEqual(resolve_data_url(None, {}), "file:///run/rvisor/data")
            # Explicit URL and RVISOR_DATA_URL still take precedence.
            self.assertEqual(
                resolve_data_url(None, {"RVISOR_DATA_URL": "127.0.0.1:9000"}),
                "127.0.0.1:9000",
            )
            self.assertEqual(
                resolve_data_url("unix:///tmp/custom.sock", {}),
                "unix:///tmp/custom.sock",
            )

        for non_chr_stat in (reg_stat, dir_stat):
            with mock.patch.object(data_client_mod.os, "stat", return_value=non_chr_stat):
                with self.assertRaises(ConfigurationError):
                    resolve_data_url(None, {})

        with mock.patch.object(data_client_mod.os, "stat", side_effect=FileNotFoundError):
            with self.assertRaises(ConfigurationError):
                resolve_data_url(None, {})

    def test_fd_transport_timeout_eof_double_close_and_no_socket_only_methods(self) -> None:
        from rvisor.data_client import _FdTransport

        s_client, s_peer = socket.socketpair()
        try:
            fd = os.dup(s_client.fileno())
            os.set_blocking(fd, False)
            t = _FdTransport(fd, timeout=0.05)

            # Must not expose socket-only methods that fail on character devices.
            self.assertFalse(hasattr(t, "connect"))
            self.assertFalse(hasattr(t, "setsockopt"))
            self.assertFalse(hasattr(t, "shutdown"))

            # Timeout when peer has not written anything.
            with self.assertRaises((TimeoutError, socket.timeout)):
                t.recv(16)

            # Round-trip sendall + recv_into.
            t.sendall(b"hello-chardev")
            self.assertEqual(s_peer.recv(32), b"hello-chardev")

            s_peer.sendall(b"reply-bytes")
            buf = bytearray(11)
            n = t.recv_into(buf, 11)
            self.assertEqual(n, 11)
            self.assertEqual(bytes(buf), b"reply-bytes")

            # Peer close -> EOF returns b"".
            s_peer.close()
            self.assertEqual(t.recv(16), b"")

            # Double-close is a safe no-op and never closes a reused fd.
            t.close()
            self.assertEqual(t.fileno(), -1)
            t.close()
        finally:
            s_client.close()
            try:
                s_peer.close()
            except OSError:
                pass

    def test_file_transport_rvdt_roundtrip_draining_and_async_future_await(self) -> None:
        import asyncio
        from unittest import mock
        import rvisor.data_client as data_client_mod
        from rvisor.data_client import _FdTransport, _parse_data_endpoint, async_future_await

        srv = _MockRvdtServer()
        peer_threads: list[threading.Thread] = []

        def fake_open_file(path: str, *, timeout: float | None = None) -> _FdTransport:
            self.assertEqual(path, "/run/rvisor/data")
            s_client, s_server = socket.socketpair()
            fd = os.dup(s_client.fileno())
            s_client.close()
            os.set_blocking(fd, False)
            th = threading.Thread(target=srv._serve_conn, args=(s_server,), daemon=True)
            peer_threads.append(th)
            th.start()
            return _FdTransport(fd, timeout=timeout)

        try:
            with mock.patch.object(data_client_mod, "_open_file_transport", side_effect=fake_open_file):
                with DataClient(url="file:///run/rvisor/data") as dc:
                    self.assertEqual(dc.url, "file:///run/rvisor/data")
                    self.assertEqual(dc.ping(77).nonce, 77)

                    d = rvisor.Dict("chardev-dict", data_client=dc)
                    d["k"] = {"v": 123}
                    self.assertEqual(d["k"], {"v": 123})

                    q = rvisor.Queue("chardev-queue", data_client=dc)
                    q.put("job-1")
                    st = q.stats()
                    self.assertEqual(st.queued, 1)
                    self.assertIsNotNone(st.oldest_queued_age_ms)
                    msg = q.get()
                    self.assertIsNotNone(msg)
                    assert msg is not None
                    self.assertEqual(msg.value, "job-1")
                    msg.ack()

                    # Async FutureAwait over file:// using _AsyncFdStream (zero threads).
                    desc = dc.create_or_open_object(ObjectKind.FUTURE, name="chardev-fut")

                    def resolve_later() -> None:
                        time.sleep(0.03)
                        dc.future_resolve(desc.object_id, desc.write_token, b"async-ok")

                    t_res = threading.Thread(target=resolve_later, daemon=True)
                    t_res.start()
                    ep = _parse_data_endpoint("file:///run/rvisor/data")
                    res = asyncio.run(
                        async_future_await(ep, desc.object_id, desc.read_token, timeout=5.0)
                    )
                    t_res.join(timeout=2.0)
                    self.assertTrue(res.resolved)
                    self.assertFalse(res.is_error)
                    self.assertEqual(res.payload, b"async-ok")
        finally:
            srv.close()
            for th in peer_threads:
                th.join(timeout=2.0)

        # Idle-pool stream-0 Draining notice works identically on _FdTransport.
        pushed = threading.Event()
        drain_threads: list[threading.Thread] = []

        def drain_peer(conn: socket.socket) -> None:
            try:
                _, op, sid, _ = _recv_rvdt_frame(conn)
                conn.sendall(_pack_rvdt_frame(op, int(StatusCode.OK), sid, _hello_ok_payload()))
                _, op2, sid2, p2 = _recv_rvdt_frame(conn)
                nonce = BufReader(p2).read_u64()
                w = BufWriter()
                w.write_u64(nonce)
                w.write_u64(999)
                conn.sendall(_pack_rvdt_frame(op2, int(StatusCode.OK), sid2, w.to_bytes()))
                conn.sendall(
                    _pack_rvdt_frame(
                        int(Opcode.PING),
                        int(StatusCode.DRAINING),
                        0,
                        _error_str_payload("chardev draining"),
                    )
                )
                pushed.set()
                try:
                    conn.settimeout(0.5)
                    conn.recv(1)
                except OSError:
                    pass
            finally:
                conn.close()

        def fake_open_drain(path: str, *, timeout: float | None = None) -> _FdTransport:
            s_client, s_server = socket.socketpair()
            fd = os.dup(s_client.fileno())
            s_client.close()
            os.set_blocking(fd, False)
            th = threading.Thread(target=drain_peer, args=(s_server,), daemon=True)
            drain_threads.append(th)
            th.start()
            return _FdTransport(fd, timeout=timeout)

        try:
            with mock.patch.object(data_client_mod, "_open_file_transport", side_effect=fake_open_drain):
                with DataClient(url="file:///run/rvisor/data", max_retries=0) as dc:
                    self.assertEqual(dc.ping(5).nonce, 5)
                    self.assertTrue(pushed.wait(timeout=2.0))
                    import select

                    sock = dc._pool[0].sock
                    deadline = time.monotonic() + 2.0
                    while time.monotonic() < deadline:
                        rlist, _, _ = select.select([sock], [], [], 0.01)
                        if rlist:
                            break
                    with self.assertRaises(DrainingError) as ctx:
                        dc.ping(6)
                    self.assertIn("chardev draining", ctx.exception.message)
                    self.assertEqual(len(dc._pool), 0)
        finally:
            for th in drain_threads:
                th.join(timeout=2.0)

    def test_file_transport_real_pty_character_device_os_open(self) -> None:
        import tty
        from unittest import mock
        import rvisor.data_client as data_client_mod

        master_fd, slave_fd = os.openpty()
        slave_path = os.ttyname(slave_fd)
        stop = threading.Event()

        def pty_server() -> None:
            def read_exact_fd(fd: int, n: int) -> bytes:
                out = bytearray()
                while len(out) < n and not stop.is_set():
                    chunk = os.read(fd, n - len(out))
                    if not chunk:
                        raise EOFError("pty eof")
                    out.extend(chunk)
                return bytes(out)

            try:
                while not stop.is_set():
                    hdr = read_exact_fd(master_fd, HEADER_SIZE)
                    _, _, _, op, _, sid, plen = HEADER_STRUCT.unpack(hdr)
                    body = read_exact_fd(master_fd, plen) if plen else b""
                    if op == int(Opcode.HELLO):
                        os.write(
                            master_fd,
                            _pack_rvdt_frame(op, int(StatusCode.OK), sid, _hello_ok_payload()),
                        )
                    elif op == int(Opcode.PING):
                        nonce = BufReader(body).read_u64()
                        w = BufWriter()
                        w.write_u64(nonce)
                        w.write_u64(424242)
                        os.write(
                            master_fd,
                            _pack_rvdt_frame(op, int(StatusCode.OK), sid, w.to_bytes()),
                        )
                        return
            except OSError:
                pass

        th = threading.Thread(target=pty_server, daemon=True)
        try:
            tty.setraw(slave_fd)
            tty.setraw(master_fd)
            th.start()

            # Real os.stat sees S_ISCHR on the PTY slave path!
            with mock.patch.object(data_client_mod, "DEFAULT_DATA_DEVICE_PATH", slave_path):
                resolved = resolve_data_url(None, {})
                self.assertEqual(resolved, f"file://{slave_path}")
                with DataClient(url=resolved) as dc:
                    pong = dc.ping(2026)
                    self.assertEqual(pong.nonce, 2026)
                    self.assertEqual(pong.server_time_ms, 424242)
        finally:
            stop.set()
            try:
                os.close(slave_fd)
            except OSError:
                pass
            try:
                os.close(master_fd)
            except OSError:
                pass
            th.join(timeout=2.0)


if __name__ == "__main__":
    unittest.main()
