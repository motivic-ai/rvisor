"""Pure-stdlib Python 3.10+ multiplexed client for `rvisor-rpc` (`RVRP`).

Zero external dependencies (uses only `socket`, `ssl`, `struct`, `threading`, `time`).
Implements the full gRPC guarantee bar on the client side:
  - Single-connection multi-stream multiplexing with independent ordering
  - Per-stream and per-connection credit flow control (`WINDOW_UPDATE`)
  - Per-call monotonic deadline propagation & enforcement
  - Cancellation (`CANCEL`) reaching the server
  - Explicit `END_STREAM` status verification (EOF without `END_STREAM` -> UNAVAILABLE)
  - Request half-close (`FLAG_HALF_CLOSE`)
  - Keepalive (`PING` / `PING(ACK)`) and `GOAWAY` handling
  - Hard max-message-size check and TLS 1.3 via stdlib `ssl`
  - Connect-time `HELLO` version negotiation
"""

from __future__ import annotations

import collections
import enum
import queue
import socket
import ssl
import struct
import threading
import time
from typing import Dict, List, Optional, Tuple

RVRP_MAGIC = b"RVRP"
FRAME_HEADER_FMT = "<BBHIII"
FRAME_HEADER_LEN = 16
HELLO_FMT = "<4sHHIII"
HELLO_LEN = 20

FRAME_HELLO = 1
FRAME_OPEN = 2
FRAME_DATA = 3
FRAME_END_STREAM = 4
FRAME_WINDOW_UPDATE = 5
FRAME_CANCEL = 6
FRAME_PING = 7
FRAME_GOAWAY = 8

FLAG_HALF_CLOSE = 0x01
FLAG_ACK = 0x02
FLAG_END_STREAM = 0x04

DEFAULT_MAX_MSG_BYTES = 1024 * 1024
DEFAULT_STREAM_WINDOW = 64 * 1024
DEFAULT_CONN_WINDOW = 4 * 1024 * 1024


class StatusCode(enum.IntEnum):
    OK = 0
    CANCELLED = 1
    UNKNOWN = 2
    INVALID_ARGUMENT = 3
    DEADLINE_EXCEEDED = 4
    NOT_FOUND = 5
    PERMISSION_DENIED = 7
    RESOURCE_EXHAUSTED = 8
    UNIMPLEMENTED = 12
    INTERNAL = 13
    UNAVAILABLE = 14
    UNAUTHENTICATED = 16


class RvrpError(Exception):
    def __init__(self, code: StatusCode, message: str) -> None:
        super().__init__(f"{code.name}: {message}")
        self.code = code
        self.message = message


def _pack_frame(
    frame_type: int,
    flags: int,
    method_id: int,
    stream_id: int,
    payload: bytes,
    aux: int,
) -> bytes:
    return (
        struct.pack(
            FRAME_HEADER_FMT,
            frame_type,
            flags,
            method_id,
            stream_id,
            len(payload),
            aux,
        )
        + payload
    )


def _encode_open_payload(
    auth_token: Optional[str],
    metadata: Optional[List[Tuple[str, str]]] = None,
    inline_body: Optional[bytes] = None,
) -> bytes:
    auth_b = (auth_token or "").encode("utf-8")
    meta = metadata or []
    parts = [struct.pack("<H", len(auth_b)), auth_b, struct.pack("<H", len(meta))]
    for k, v in meta:
        kb = k.encode("utf-8")
        vb = v.encode("utf-8")
        parts.append(struct.pack("<H", len(kb)) + kb + struct.pack("<H", len(vb)) + vb)
    if inline_body:
        parts.append(inline_body)
    return b"".join(parts)


class _StreamBuf:
    __slots__ = ("send_window", "recv_unacked", "q", "ended")

    def __init__(self, send_window: int) -> None:
        self.send_window = send_window
        self.recv_unacked = 0
        self.q: queue.SimpleQueue = queue.SimpleQueue()
        self.ended = False


class RvrpClientConn:
    """Thread-safe multiplexed single-connection `RVRP` client."""

    def __init__(
        self,
        host: str,
        port: int,
        *,
        ca_cert_path: Optional[str] = None,
        server_hostname: str = "localhost",
        min_version: int = 1,
        max_version: int = 2,
        max_message_bytes: int = DEFAULT_MAX_MSG_BYTES,
        enforce_client_max_send: bool = True,
        initial_stream_window: int = DEFAULT_STREAM_WINDOW,
        initial_conn_window: int = DEFAULT_CONN_WINDOW,
        connect_timeout: float = 5.0,
    ) -> None:
        raw_sock = socket.create_connection((host, port), timeout=connect_timeout)
        raw_sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        if ca_cert_path is not None:
            ctx = ssl.create_default_context(cafile=ca_cert_path)
            ctx.minimum_version = ssl.TLSVersion.TLSv1_2
            self._sock: socket.socket = ctx.wrap_socket(
                raw_sock, server_hostname=server_hostname
            )
        else:
            self._sock = raw_sock
        self._sock.settimeout(None)

        self._write_lock = threading.Lock()
        self._lock = threading.Lock()
        self._cv = threading.Condition(self._lock)
        self._streams: Dict[int, _StreamBuf] = {}
        self._next_stream_id = 1
        self._next_ping_seq = 1
        self._local_stream_window = initial_stream_window
        self._local_conn_window = initial_conn_window
        self._peer_stream_window = initial_stream_window
        self._conn_send_window = initial_conn_window
        self._conn_recv_unacked = 0
        self.max_message_bytes = max_message_bytes
        self._enforce_client_max_send = enforce_client_max_send
        self.negotiated_version: Optional[int] = None
        self._handshake_err: Optional[RvrpError] = None
        self.goaway_last_stream_id: Optional[int] = None
        self._pongs: Dict[int, float] = {}
        self._transport_err: Optional[str] = None
        self._closed = False

        # Send HELLO immediately.
        hello_payload = struct.pack(
            HELLO_FMT,
            RVRP_MAGIC,
            min_version,
            max_version,
            max_message_bytes,
            initial_stream_window,
            initial_conn_window,
        )
        self._send_raw(_pack_frame(FRAME_HELLO, 0, 0, 0, hello_payload, 0))

        self._reader = threading.Thread(
            target=self._read_loop, name="py-rvrpc-reader", daemon=True
        )
        self._reader.start()

        # Wait for HELLO(ACK) or GOAWAY rejection.
        deadline = time.monotonic() + connect_timeout
        with self._cv:
            while (
                self.negotiated_version is None
                and self._handshake_err is None
                and self._transport_err is None
            ):
                rem = deadline - time.monotonic()
                if rem <= 0:
                    self.close()
                    raise RvrpError(
                        StatusCode.DEADLINE_EXCEEDED, "HELLO(ACK) timed out"
                    )
                self._cv.wait(timeout=rem)
            if self._handshake_err is not None:
                err = self._handshake_err
                self.close()
                raise err
            if self._transport_err is not None:
                msg = self._transport_err
                self.close()
                raise RvrpError(StatusCode.UNAVAILABLE, msg)

    def _send_raw(self, data: bytes) -> None:
        with self._write_lock:
            self._sock.sendall(data)

    def _recv_exact(self, n: int) -> bytes:
        buf = bytearray(n)
        view = memoryview(buf)
        got = 0
        while got < n:
            chunk = self._sock.recv_into(view[got:], n - got)
            if chunk == 0:
                raise EOFError("connection closed before END_STREAM")
            got += chunk
        return bytes(buf)

    def _read_loop(self) -> None:
        err_msg = "connection closed before END_STREAM"
        try:
            while not self._closed:
                hdr_bytes = self._recv_exact(FRAME_HEADER_LEN)
                frame_type, flags, _method_id, stream_id, payload_len, aux = (
                    struct.unpack(FRAME_HEADER_FMT, hdr_bytes)
                )
                if payload_len > self.max_message_bytes + 4096:
                    err_msg = f"oversized frame {payload_len}"
                    break
                payload = self._recv_exact(payload_len) if payload_len > 0 else b""

                if frame_type == FRAME_DATA:
                    st = self._streams.get(stream_id)
                    if st is not None:
                        if payload:
                            st.q.put(("data", payload))
                        if flags & FLAG_HALF_CLOSE:
                            st.q.put(("half_close", None))
                        if flags & FLAG_END_STREAM:
                            st.ended = True
                            st.q.put(
                                (
                                    "end",
                                    (
                                        StatusCode(aux)
                                        if aux in StatusCode._value2member_map_
                                        else StatusCode.UNKNOWN,
                                        "",
                                    ),
                                )
                            )
                    continue
                if frame_type == FRAME_END_STREAM:
                    st = self._streams.get(stream_id)
                    if st is not None:
                        st.ended = True
                        st.q.put(
                            (
                                "end",
                                (
                                    StatusCode(aux)
                                    if aux in StatusCode._value2member_map_
                                    else StatusCode.UNKNOWN,
                                    payload.decode("utf-8", errors="replace"),
                                ),
                            )
                        )
                    continue

                with self._cv:
                    if frame_type == FRAME_HELLO and (flags & FLAG_ACK):
                        if len(payload) < HELLO_LEN or payload[:4] != RVRP_MAGIC:
                            self._handshake_err = RvrpError(
                                StatusCode.INVALID_ARGUMENT, "invalid HELLO(ACK)"
                            )
                        else:
                            _, _minv, maxv, max_msg, st_win, conn_win = struct.unpack(
                                HELLO_FMT, payload[:HELLO_LEN]
                            )
                            self.negotiated_version = maxv
                            self.max_message_bytes = min(
                                self.max_message_bytes, max_msg
                            )
                            self._peer_stream_window = st_win
                            self._conn_send_window = conn_win
                        self._cv.notify_all()
                    elif frame_type == FRAME_WINDOW_UPDATE:
                        if stream_id == 0:
                            self._conn_send_window += aux
                        else:
                            st = self._streams.get(stream_id)
                            if st is not None:
                                st.send_window += aux
                        self._cv.notify_all()
                    elif frame_type == FRAME_PING:
                        if flags & FLAG_ACK:
                            self._pongs[aux] = time.monotonic()
                            self._cv.notify_all()
                        else:
                            self._send_raw(
                                _pack_frame(FRAME_PING, FLAG_ACK, 0, 0, b"", aux)
                            )
                    elif frame_type == FRAME_GOAWAY:
                        self.goaway_last_stream_id = aux
                        if self.negotiated_version is None:
                            msg = payload.decode("utf-8", errors="replace") or "GOAWAY"
                            self._handshake_err = RvrpError(
                                StatusCode.INVALID_ARGUMENT, msg
                            )
                        self._cv.notify_all()
        except Exception as exc:
            err_msg = str(exc) or "connection closed before END_STREAM"

        with self._cv:
            if self._transport_err is None:
                self._transport_err = err_msg
            for st in list(self._streams.values()):
                if not st.ended:
                    st.ended = True
                    st.q.put(("err", err_msg))
            self._cv.notify_all()

    def ping(self, timeout: float = 5.0) -> float:
        t0 = time.monotonic()
        with self._cv:
            seq = self._next_ping_seq
            self._next_ping_seq += 1
        self._send_raw(_pack_frame(FRAME_PING, 0, 0, 0, b"", seq))
        deadline = t0 + timeout
        with self._cv:
            while seq not in self._pongs:
                if self._transport_err is not None:
                    raise RvrpError(StatusCode.UNAVAILABLE, self._transport_err)
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise RvrpError(StatusCode.DEADLINE_EXCEEDED, "PING timed out")
                self._cv.wait(timeout=rem)
            return self._pongs.pop(seq) - t0

    def call_unary(
        self,
        method_id: int,
        body: bytes,
        *,
        deadline_ms: int = 5000,
        auth_token: Optional[str] = None,
        metadata: Optional[List[Tuple[str, str]]] = None,
    ) -> bytes:
        payload = _encode_open_payload(auth_token, metadata, body)
        if self._enforce_client_max_send and len(payload) > self.max_message_bytes:
            raise RvrpError(
                StatusCode.RESOURCE_EXHAUSTED,
                f"request payload {len(payload)} exceeds max {self.max_message_bytes}",
            )
        with self._cv:
            if self._transport_err is not None:
                raise RvrpError(StatusCode.UNAVAILABLE, self._transport_err)
            sid = self._next_stream_id
            self._next_stream_id += 2
            if (
                self.goaway_last_stream_id is not None
                and sid > self.goaway_last_stream_id
            ):
                raise RvrpError(StatusCode.UNAVAILABLE, "connection draining (GOAWAY)")
            self._streams[sid] = _StreamBuf(self._peer_stream_window)

        self._send_raw(
            _pack_frame(
                FRAME_OPEN, FLAG_HALF_CLOSE, method_id, sid, payload, deadline_ms
            )
        )
        stream = RvrpClientStream(self, sid, time.monotonic() + deadline_ms / 1000.0)
        chunks: List[bytes] = []
        while True:
            item = stream.recv_next()
            if item is None:
                return b"".join(chunks)
            chunks.append(item)

    def open_stream(
        self,
        method_id: int,
        *,
        deadline_ms: int = 5000,
        auth_token: Optional[str] = None,
        metadata: Optional[List[Tuple[str, str]]] = None,
    ) -> "RvrpClientStream":
        payload = _encode_open_payload(auth_token, metadata, None)
        with self._cv:
            if self._transport_err is not None:
                raise RvrpError(StatusCode.UNAVAILABLE, self._transport_err)
            sid = self._next_stream_id
            self._next_stream_id += 2
            if (
                self.goaway_last_stream_id is not None
                and sid > self.goaway_last_stream_id
            ):
                raise RvrpError(StatusCode.UNAVAILABLE, "connection draining (GOAWAY)")
            self._streams[sid] = _StreamBuf(self._peer_stream_window)
        self._send_raw(_pack_frame(FRAME_OPEN, 0, method_id, sid, payload, deadline_ms))
        return RvrpClientStream(self, sid, time.monotonic() + deadline_ms / 1000.0)

    def close(self) -> None:
        self._closed = True
        try:
            self._sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        if (
            hasattr(self, "_reader")
            and self._reader.is_alive()
            and threading.current_thread() is not self._reader
        ):
            self._reader.join(timeout=2.0)
        try:
            self._sock.close()
        except OSError:
            pass


class RvrpClientStream:
    def __init__(self, conn: RvrpClientConn, stream_id: int, deadline: float) -> None:
        self._conn = conn
        self.stream_id = stream_id
        self._deadline = deadline
        self._finished = False

    def send(self, data: bytes) -> None:
        if len(data) > self._conn.max_message_bytes:
            raise RvrpError(StatusCode.RESOURCE_EXHAUSTED, "message exceeds limit")
        if data:
            with self._conn._cv:
                while True:
                    if self._conn._transport_err is not None:
                        raise RvrpError(
                            StatusCode.UNAVAILABLE, self._conn._transport_err
                        )
                    st = self._conn._streams.get(self.stream_id)
                    if (
                        st is not None
                        and st.send_window >= len(data)
                        and self._conn._conn_send_window >= len(data)
                    ):
                        st.send_window -= len(data)
                        self._conn._conn_send_window -= len(data)
                        break
                    rem = self._deadline - time.monotonic()
                    if rem <= 0:
                        self.cancel()
                        raise RvrpError(
                            StatusCode.DEADLINE_EXCEEDED, "send flow-control timeout"
                        )
                    self._conn._cv.wait(timeout=rem)
        self._conn._send_raw(_pack_frame(FRAME_DATA, 0, 0, self.stream_id, data, 0))

    def close_send(self) -> None:
        self._conn._send_raw(
            _pack_frame(FRAME_DATA, FLAG_HALF_CLOSE, 0, self.stream_id, b"", 0)
        )

    def cancel(self) -> None:
        if self._finished:
            return
        self._finished = True
        with self._conn._cv:
            self._conn._streams.pop(self.stream_id, None)
        try:
            self._conn._send_raw(
                _pack_frame(
                    FRAME_CANCEL, 0, 0, self.stream_id, b"", int(StatusCode.CANCELLED)
                )
            )
        except OSError:
            pass

    def recv_next(self) -> Optional[bytes]:
        st = self._conn._streams.get(self.stream_id)
        if st is None:
            raise RvrpError(StatusCode.UNAVAILABLE, "stream closed")
        while True:
            rem = self._deadline - time.monotonic()
            if rem <= 0:
                self._finished = True
                with self._conn._lock:
                    self._conn._streams.pop(self.stream_id, None)
                try:
                    self._conn._send_raw(
                        _pack_frame(
                            FRAME_CANCEL,
                            0,
                            0,
                            self.stream_id,
                            b"",
                            int(StatusCode.DEADLINE_EXCEEDED),
                        )
                    )
                except OSError:
                    pass
                raise RvrpError(StatusCode.DEADLINE_EXCEEDED, "call deadline exceeded")
            try:
                kind, val = st.q.get(timeout=rem)
            except queue.Empty:
                continue
            if kind == "data":
                n = len(val)
                wu_frames = []
                st.recv_unacked += n
                if st.recv_unacked >= max(1, self._conn._local_stream_window // 2):
                    wu_frames.append(
                        _pack_frame(
                            FRAME_WINDOW_UPDATE,
                            0,
                            0,
                            self.stream_id,
                            b"",
                            st.recv_unacked,
                        )
                    )
                    st.recv_unacked = 0
                with self._conn._lock:
                    self._conn._conn_recv_unacked += n
                    if self._conn._conn_recv_unacked >= max(
                        1, self._conn._local_conn_window // 2
                    ):
                        wu_frames.append(
                            _pack_frame(
                                FRAME_WINDOW_UPDATE,
                                0,
                                0,
                                0,
                                b"",
                                self._conn._conn_recv_unacked,
                            )
                        )
                        self._conn._conn_recv_unacked = 0
                if wu_frames:
                    self._conn._send_raw(b"".join(wu_frames))
                return val
            if kind == "half_close":
                continue
            if kind == "end":
                self._finished = True
                with self._conn._lock:
                    self._conn._streams.pop(self.stream_id, None)
                code, msg = val
                if code == StatusCode.OK:
                    return None
                raise RvrpError(code, msg)
            if kind == "err":
                self._finished = True
                with self._conn._lock:
                    self._conn._streams.pop(self.stream_id, None)
                raise RvrpError(StatusCode.UNAVAILABLE, val)
