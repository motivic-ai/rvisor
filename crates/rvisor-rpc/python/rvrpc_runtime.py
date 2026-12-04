"""Zero-dependency pure-Python 3.10+ runtime for rvisor-rpc (RVRP).

Matches `crates/rvisor-rpc/src/wire.rs` byte-for-byte:
- Unified 16-byte little-endian `FrameHeader` (`RVRP` + `RVDT` convergence)
- Multiplexed bidirectional streams over plaintext TCP or TLS 1.3 (`ssl`)
- Per-stream and per-connection credit-based `WINDOW_UPDATE` flow control
- Per-call deadlines, far-end `CANCEL`, `FLAG_HALF_CLOSE`, `PING`, `GOAWAY`
- `FLAG_NO_META` zero-overhead unary fast path (16 B + 16 B = 32 B round-trip)
- `FLAG_DURABLE` / `FLAG_STALE_OK` data hints and `FLAG_HAS_DETAILS` structured
  error payloads for `StatusCode` 0..=17 (RPC) and 256..=266 (Data domain)
"""

from __future__ import annotations

import enum
import queue
import socket
import ssl
import struct
import threading
import time
from typing import Dict, List, Optional, Sequence, Tuple, Union

RVRP_MAGIC = b"RVRP"
FRAME_HEADER_LEN = 16
HEADER_STRUCT = struct.Struct("<BBHIII")
HELLO_STRUCT = struct.Struct("<4sHHIII")

CURRENT_PROTOCOL_VERSION = 2
MIN_PROTOCOL_VERSION = 2

MAX_HARD_FRAME_PAYLOAD = 16 * 1024 * 1024
DEFAULT_MAX_MSG_BYTES = 1024 * 1024
DEFAULT_STREAM_WINDOW = 64 * 1024
DEFAULT_CONN_WINDOW = 4 * 1024 * 1024
MAX_OPEN_METADATA_ENTRIES = 128

EDGE_METHOD_MIN = 0x0001
EDGE_METHOD_MAX = 0x00FF
DATA_METHOD_BASE = 0x1000


def data_method_id(rvdt_opcode: int) -> int:
    return DATA_METHOD_BASE | (rvdt_opcode & 0x0FFF)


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
FLAG_DURABLE = 0x08
FLAG_STALE_OK = 0x10
FLAG_HAS_DETAILS = 0x20
FLAG_NO_META = 0x40
KNOWN_FLAGS_MASK = (
    FLAG_HALF_CLOSE
    | FLAG_ACK
    | FLAG_END_STREAM
    | FLAG_DURABLE
    | FLAG_STALE_OK
    | FLAG_HAS_DETAILS
    | FLAG_NO_META
)


class StatusCode(enum.IntEnum):
    OK = 0
    CANCELLED = 1
    UNKNOWN = 2
    INVALID_ARGUMENT = 3
    DEADLINE_EXCEEDED = 4
    NOT_FOUND = 5
    ALREADY_EXISTS = 6
    PERMISSION_DENIED = 7
    RESOURCE_EXHAUSTED = 8
    FAILED_PRECONDITION = 9
    ABORTED = 10
    OUT_OF_RANGE = 11
    UNIMPLEMENTED = 12
    INTERNAL = 13
    UNAVAILABLE = 14
    DATA_LOSS = 15
    UNAUTHENTICATED = 16
    DRAINING = 17

    # Data-service domain status codes (RVDT convergence)
    RING_LAGGED = 256
    LOCK_CONTENDED = 257
    LOCK_EXPIRED = 258
    LOCK_TAKEN = 259
    LOCK_NOT_HELD = 260
    FUTURE_ALREADY_RESOLVED = 261
    CAS_MISMATCH = 262
    BOUND_VIOLATED = 263
    TX_CONFLICT = 264
    NOT_LEADER = 265
    KIND_MISMATCH = 266

    @classmethod
    def from_u32(cls, v: int) -> "StatusCode":
        try:
            return cls(v)
        except ValueError:
            return cls.UNKNOWN


class RvrpError(Exception):
    def __init__(
        self, code: StatusCode, message: str, details: bytes = b""
    ) -> None:
        super().__init__(f"{code.name}: {message}")
        self.code = code
        self.message = message
        self.details = details


def validate_frame_header(
    ftype: int, flags: int, sid: int, plen: int, max_payload: int
) -> Optional[str]:
    """Mirror `FrameHeader::validate` in `wire/frame.rs`; returns error message or `None`."""
    if flags & (~KNOWN_FLAGS_MASK & 0xFF):
        return f"unknown frame flags 0x{flags & (~KNOWN_FLAGS_MASK & 0xFF):02x}"
    cap = min(max_payload, MAX_HARD_FRAME_PAYLOAD)
    if plen > cap:
        return f"frame payload_len {plen} exceeds cap {cap}"
    if ftype == FRAME_HELLO:
        if sid != 0:
            return f"connection frame type {ftype} must use stream_id=0, got {sid}"
        if plen != HELLO_STRUCT.size:
            return f"HELLO frame must have payload_len={HELLO_STRUCT.size}, got {plen}"
    elif ftype == FRAME_PING:
        if sid != 0:
            return f"connection frame type {ftype} must use stream_id=0, got {sid}"
        if plen != 0:
            return f"PING frame must have payload_len=0, got {plen}"
    elif ftype == FRAME_GOAWAY:
        if sid != 0:
            return f"connection frame type {ftype} must use stream_id=0, got {sid}"
    elif ftype in (FRAME_OPEN, FRAME_DATA, FRAME_END_STREAM):
        if sid == 0:
            return f"stream frame type {ftype} must use non-zero stream_id"
    elif ftype == FRAME_CANCEL:
        if sid == 0:
            return f"stream frame type {ftype} must use non-zero stream_id"
        if plen != 0:
            return f"CANCEL frame must have payload_len=0, got {plen}"
    elif ftype == FRAME_WINDOW_UPDATE:
        if plen != 0:
            return "WINDOW_UPDATE frame must have payload_len=0"
    else:
        return f"unknown frame_type {ftype}"
    return None


def encode_open_payload(
    auth_token: Optional[str],
    metadata: Optional[Sequence[Tuple[str, str]]],
    inline_body: Optional[bytes] = None,
) -> bytes:
    auth_b = auth_token.encode("utf-8") if auth_token else b""
    if len(auth_b) > 0xFFFF:
        raise RvrpError(
            StatusCode.INVALID_ARGUMENT,
            f"auth_token length {len(auth_b)} exceeds 65535",
        )
    meta = list(metadata) if metadata else []
    if len(meta) > MAX_OPEN_METADATA_ENTRIES:
        raise RvrpError(
            StatusCode.INVALID_ARGUMENT,
            f"metadata entry count {len(meta)} exceeds max {MAX_OPEN_METADATA_ENTRIES}",
        )
    parts = [struct.pack("<H", len(auth_b)), auth_b, struct.pack("<H", len(meta))]
    for k, v in meta:
        kb = k.encode("utf-8")
        vb = v.encode("utf-8")
        if len(kb) > 0xFFFF or len(vb) > 0xFFFF:
            raise RvrpError(
                StatusCode.INVALID_ARGUMENT,
                "metadata key or value exceeds 65535 bytes",
            )
        parts.append(struct.pack("<H", len(kb)))
        parts.append(kb)
        parts.append(struct.pack("<H", len(vb)))
        parts.append(vb)
    if inline_body:
        parts.append(inline_body)
    return b"".join(parts)


def decode_end_stream_payload(flags: int, payload: bytes) -> Tuple[str, bytes]:
    if flags & FLAG_HAS_DETAILS:
        if len(payload) < 4:
            return ("truncated END_STREAM details payload", b"")
        (msg_len,) = struct.unpack_from("<I", payload, 0)
        off = 4
        if off + msg_len + 4 > len(payload):
            return ("truncated END_STREAM message/details", b"")
        msg = payload[off : off + msg_len].decode("utf-8", errors="replace")
        off += msg_len
        (det_len,) = struct.unpack_from("<I", payload, off)
        off += 4
        if off + det_len != len(payload):
            return ("invalid END_STREAM details length (truncated or trailing bytes)", b"")
        return (msg, payload[off : off + det_len])
    return (payload.decode("utf-8", errors="replace"), b"")


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray(n)
    mv = memoryview(buf)
    got = 0
    while got < n:
        r = sock.recv_into(mv[got:], n - got)
        if r == 0:
            raise EOFError("peer closed connection before END_STREAM")
        got += r
    return bytes(buf)


def _clamp_deadline_ms(deadline_ms: int) -> int:
    if deadline_ms <= 0:
        return 0
    return min(int(deadline_ms), 0xFFFF_FFFF)


class _StreamState:
    __slots__ = (
        "stream_id",
        "inbox",
        "send_window",
        "recv_unacked",
        "recv_ended",
    )

    def __init__(self, stream_id: int, peer_stream_window: int) -> None:
        self.stream_id = stream_id
        self.inbox: queue.Queue = queue.Queue()
        self.send_window = peer_stream_window
        self.recv_unacked = 0
        self.recv_ended = False


class ClientStream:
    def __init__(
        self,
        conn: "RvrpClientConn",
        stream_id: int,
        state: _StreamState,
        deadline_at: float,
    ) -> None:
        self._conn = conn
        self.stream_id = stream_id
        self._state = state
        self._deadline_at = deadline_at
        self._finished = False

    def send(self, data: bytes) -> None:
        self._conn._send_stream_data(
            self.stream_id, self._state, data, 0, self._deadline_at
        )

    def close_send(self) -> None:
        self._conn._send_stream_data(
            self.stream_id, self._state, b"", FLAG_HALF_CLOSE, self._deadline_at
        )

    def cancel(self) -> None:
        if self._finished:
            return
        self._finished = True
        self._conn._cancel_stream(self.stream_id, self._state, StatusCode.CANCELLED)

    def recv_next(self) -> Optional[bytes]:
        """Return next payload chunk, `None` on clean `END_STREAM(OK)`, or raise `RvrpError`."""
        if self._finished:
            return None
        while True:
            rem = self._deadline_at - time.monotonic()
            if rem <= 0:
                self._finished = True
                self._conn._cancel_stream(
                    self.stream_id, self._state, StatusCode.DEADLINE_EXCEEDED
                )
                raise RvrpError(StatusCode.DEADLINE_EXCEEDED, "call deadline exceeded")
            try:
                ev = self._state.inbox.get(timeout=min(rem, 0.05))
            except queue.Empty:
                continue

            kind = ev[0]
            if kind == "data":
                payload: bytes = ev[1]
                self._conn._ack_recv_bytes(self.stream_id, self._state, len(payload))
                return payload
            if kind == "data_end_ok":
                self._finished = True
                return ev[1]
            if kind == "end":
                self._finished = True
                code: StatusCode = ev[1]
                msg: str = ev[2]
                details: bytes = ev[3]
                if code == StatusCode.OK:
                    return None
                raise RvrpError(code, msg, details)
            if kind == "err":
                self._finished = True
                raise RvrpError(StatusCode.UNAVAILABLE, ev[1])

    def __enter__(self) -> "ClientStream":
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        if not self._finished:
            self.cancel()


class RvrpClientConn:
    """Thread-safe multiplexed `rvisor-rpc` (`RVRP`) client connection."""

    def __init__(
        self,
        addr: str,
        *,
        ca_cert_pem: Optional[Union[str, bytes]] = None,
        ca_cert_path: Optional[str] = None,
        server_hostname: str = "localhost",
        min_version: int = MIN_PROTOCOL_VERSION,
        max_version: int = CURRENT_PROTOCOL_VERSION,
        max_message_bytes: int = DEFAULT_MAX_MSG_BYTES,
        initial_stream_window: int = DEFAULT_STREAM_WINDOW,
        initial_conn_window: int = DEFAULT_CONN_WINDOW,
        enforce_client_max_send: bool = True,
        connect_timeout: float = 5.0,
    ) -> None:
        addr_clean = addr.strip()
        is_unix = addr_clean.startswith("unix://")
        if is_unix:
            if ca_cert_pem is not None or ca_cert_path is not None:
                raise RvrpError(
                    StatusCode.INVALID_ARGUMENT,
                    "TLS over Unix domain sockets is not supported; use plaintext unix://",
                )
            sock_path = addr_clean[len("unix://") :]
            if not sock_path:
                raise RvrpError(
                    StatusCode.INVALID_ARGUMENT,
                    "unix:// address must include a non-empty socket path",
                )
            if not hasattr(socket, "AF_UNIX"):
                raise RvrpError(
                    StatusCode.UNIMPLEMENTED,
                    "AF_UNIX sockets are not supported on this platform",
                )
            raw_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock: socket.socket = raw_sock
            try:
                raw_sock.settimeout(connect_timeout)
                raw_sock.connect(sock_path)
                raw_sock.settimeout(None)
            except BaseException:
                try:
                    raw_sock.close()
                except OSError:
                    pass
                raise
        else:
            for prefix in ("rvrp://", "tcp://"):
                if addr_clean.startswith(prefix):
                    addr_clean = addr_clean[len(prefix) :].rstrip("/")
                    break
            host, port_s = addr_clean.rsplit(":", 1)
            if host.startswith("[") and host.endswith("]"):
                host = host[1:-1]
            port = int(port_s)
            raw_sock = socket.create_connection((host, port), timeout=connect_timeout)
            sock = raw_sock
            try:
                raw_sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

                if ca_cert_pem is not None or ca_cert_path is not None:
                    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                    ctx.minimum_version = ssl.TLSVersion.TLSv1_3
                    if ca_cert_pem is not None:
                        cadata = (
                            ca_cert_pem.decode("ascii")
                            if isinstance(ca_cert_pem, bytes)
                            else ca_cert_pem
                        )
                        ctx.load_verify_locations(cadata=cadata)
                    else:
                        ctx.load_verify_locations(cafile=ca_cert_path)
                    sock = ctx.wrap_socket(raw_sock, server_hostname=server_hostname)
                sock.settimeout(None)
            except BaseException:
                try:
                    sock.close()
                except OSError:
                    pass
                raise

        self._sock = sock
        self._send_lock = threading.Lock()
        self._cond = threading.Condition()
        self._streams: Dict[int, _StreamState] = {}
        self._next_stream_id = 1
        self._next_ping_id = 1
        self._pongs: Dict[int, float] = {}
        self._closed = False
        self._transport_err: Optional[str] = None
        self._handshake_err: Optional[RvrpError] = None
        self._goaway_last_stream_id: Optional[int] = None
        self._offered_min_version = min_version
        self._offered_max_version = max_version
        self.negotiated_version: Optional[int] = None
        self.max_message_bytes = max_message_bytes
        self._enforce_client_max_send = enforce_client_max_send
        self._local_stream_window = initial_stream_window
        self._local_conn_window = initial_conn_window
        self._conn_recv_unacked = 0
        self._peer_stream_window = initial_stream_window
        self._conn_send_window = initial_conn_window

        hello_payload = HELLO_STRUCT.pack(
            RVRP_MAGIC,
            min_version,
            max_version,
            max_message_bytes,
            initial_stream_window,
            initial_conn_window,
        )
        try:
            self._write_frame(FRAME_HELLO, 0, 0, 0, 0, hello_payload)
        except OSError as exc:
            try:
                self._sock.close()
            except OSError:
                pass
            raise RvrpError(StatusCode.UNAVAILABLE, str(exc)) from exc

        self._reader = threading.Thread(
            target=self._reader_loop, name="rvrpc-py-reader", daemon=True
        )
        self._reader.start()

        deadline = time.monotonic() + connect_timeout
        pending_err: Optional[RvrpError] = None
        with self._cond:
            while self.negotiated_version is None:
                if self._handshake_err is not None:
                    pending_err = self._handshake_err
                    break
                if self._transport_err is not None:
                    pending_err = RvrpError(StatusCode.UNAVAILABLE, self._transport_err)
                    break
                rem = deadline - time.monotonic()
                if rem <= 0:
                    pending_err = RvrpError(
                        StatusCode.DEADLINE_EXCEEDED, "HELLO handshake timed out"
                    )
                    break
                self._cond.wait(timeout=rem)
        if pending_err is not None:
            self.close()
            raise pending_err

    def _alloc_stream_id_locked(self) -> int:
        sid = self._next_stream_id
        nxt = (sid + 2) & 0xFFFF_FFFF
        if nxt == 0:
            nxt = 1
        self._next_stream_id = nxt
        return sid

    def _alloc_ping_id_locked(self) -> int:
        pid = self._next_ping_id
        self._next_ping_id = (pid + 1) & 0xFFFF_FFFF
        return pid

    def _write_frame(
        self,
        frame_type: int,
        flags: int,
        method_id: int,
        stream_id: int,
        aux: int,
        payload: bytes,
    ) -> None:
        hdr = HEADER_STRUCT.pack(
            frame_type, flags, method_id, stream_id, len(payload), aux
        )
        with self._send_lock:
            self._sock.sendall(hdr + payload if payload else hdr)

    def _credit_conn_recv_bytes(self, n: int) -> None:
        if n <= 0:
            return
        c_delta = 0
        with self._cond:
            c_thresh = max(self._local_conn_window // 2, 1)
            self._conn_recv_unacked += n
            if self._conn_recv_unacked >= c_thresh:
                c_delta = self._conn_recv_unacked
                self._conn_recv_unacked = 0
        if c_delta > 0:
            try:
                self._write_frame(FRAME_WINDOW_UPDATE, 0, 0, 0, c_delta, b"")
            except OSError:
                pass

    def _reader_loop(self) -> None:
        fail_msg: Optional[str] = None
        try:
            while not self._closed:
                hdr_bytes = _recv_exact(self._sock, FRAME_HEADER_LEN)
                (
                    ftype,
                    flags,
                    _mid,
                    sid,
                    plen,
                    aux,
                ) = HEADER_STRUCT.unpack(hdr_bytes)
                hdr_err = validate_frame_header(
                    ftype, flags, sid, plen, self.max_message_bytes + 4096
                )
                if hdr_err is not None:
                    fail_msg = f"invalid frame header from server: {hdr_err}"
                    break
                payload = _recv_exact(self._sock, plen) if plen > 0 else b""

                if ftype == FRAME_HELLO:
                    if not (flags & FLAG_ACK):
                        fail_msg = "unexpected non-ACK HELLO frame from server"
                        break
                    with self._cond:
                        if self.negotiated_version is not None:
                            fail_msg = "duplicate HELLO(ACK) from server"
                            break
                        if len(payload) != HELLO_STRUCT.size:
                            self._handshake_err = RvrpError(
                                StatusCode.INVALID_ARGUMENT,
                                f"invalid HELLO ACK length {len(payload)} != {HELLO_STRUCT.size}",
                            )
                            self._cond.notify_all()
                            continue
                        magic, minv, maxv, srv_max_msg, srv_sw, srv_cw = (
                            HELLO_STRUCT.unpack_from(payload, 0)
                        )
                        if magic != RVRP_MAGIC:
                            self._handshake_err = RvrpError(
                                StatusCode.INVALID_ARGUMENT, "bad magic in HELLO ACK"
                            )
                        elif (
                            minv == 0
                            or minv != maxv
                            or maxv < MIN_PROTOCOL_VERSION
                            or maxv < self._offered_min_version
                            or maxv > self._offered_max_version
                        ):
                            self._handshake_err = RvrpError(
                                StatusCode.INVALID_ARGUMENT,
                                f"server negotiated out-of-range version {minv}..={maxv}",
                            )
                        elif srv_max_msg == 0 or srv_max_msg > MAX_HARD_FRAME_PAYLOAD:
                            self._handshake_err = RvrpError(
                                StatusCode.INVALID_ARGUMENT,
                                f"invalid HELLO max_message_bytes {srv_max_msg}",
                            )
                        elif srv_sw == 0 or srv_cw == 0:
                            self._handshake_err = RvrpError(
                                StatusCode.INVALID_ARGUMENT,
                                "HELLO initial flow-control windows must be non-zero",
                            )
                        else:
                            self.negotiated_version = maxv
                            self.max_message_bytes = min(
                                self.max_message_bytes, srv_max_msg
                            )
                            self._peer_stream_window = srv_sw
                            self._conn_send_window = srv_cw
                        self._cond.notify_all()

                elif ftype == FRAME_DATA:
                    if (flags & FLAG_END_STREAM) and aux == int(StatusCode.OK):
                        # Single-frame unary reply does not consume server conn_send_window,
                        # so do not send conn WINDOW_UPDATE here.
                        with self._cond:
                            st = self._streams.pop(sid, None)
                        if st is not None:
                            st.recv_ended = True
                            st.inbox.put(("data_end_ok", payload))
                    else:
                        with self._cond:
                            st = self._streams.get(sid)
                            if st is not None:
                                if payload:
                                    st.inbox.put(("data", payload))
                                if flags & FLAG_END_STREAM:
                                    self._streams.pop(sid, None)
                                    st.recv_ended = True
                                    st.inbox.put(("end", StatusCode.from_u32(aux), "", b""))
                        if st is None and payload and not (flags & FLAG_END_STREAM):
                            # Stream already cancelled/dropped locally while DATA was in flight;
                            # return connection-level flow-control credit so sibling streams never stall.
                            self._credit_conn_recv_bytes(len(payload))

                elif ftype == FRAME_END_STREAM:
                    code = StatusCode.from_u32(aux)
                    msg, details = decode_end_stream_payload(flags, payload)
                    with self._cond:
                        st = self._streams.pop(sid, None)
                    if st is not None:
                        st.recv_ended = True
                        st.inbox.put(("end", code, msg, details))

                elif ftype == FRAME_WINDOW_UPDATE:
                    with self._cond:
                        if sid == 0:
                            self._conn_send_window += aux
                        else:
                            st = self._streams.get(sid)
                            if st is not None:
                                st.send_window += aux
                        self._cond.notify_all()

                elif ftype == FRAME_PING:
                    if flags & FLAG_ACK:
                        with self._cond:
                            self._pongs[aux] = time.monotonic()
                            self._cond.notify_all()
                    else:
                        self._write_frame(FRAME_PING, FLAG_ACK, 0, 0, aux, b"")

                elif ftype == FRAME_GOAWAY:
                    with self._cond:
                        self._goaway_last_stream_id = aux
                        if self.negotiated_version is None:
                            msg = (
                                payload.decode("utf-8", errors="replace")
                                or "GOAWAY during handshake"
                            )
                            self._handshake_err = RvrpError(
                                StatusCode.INVALID_ARGUMENT, msg
                            )
                        self._cond.notify_all()
        except Exception as exc:
            fail_msg = str(exc) or "connection closed before END_STREAM"
        finally:
            reason = fail_msg or "connection closed before END_STREAM"
            with self._cond:
                if self._transport_err is None:
                    self._transport_err = reason
                for st in list(self._streams.values()):
                    if not st.recv_ended:
                        st.recv_ended = True
                        st.inbox.put(("err", reason))
                self._streams.clear()
                self._cond.notify_all()

    def _ack_recv_bytes(
        self, stream_id: int, state: _StreamState, n: int
    ) -> None:
        st_delta = 0
        c_delta = 0
        with self._cond:
            st_thresh = max(self._local_stream_window // 2, 1)
            c_thresh = max(self._local_conn_window // 2, 1)
            state.recv_unacked += n
            if state.recv_unacked >= st_thresh:
                st_delta = state.recv_unacked
                state.recv_unacked = 0
            self._conn_recv_unacked += n
            if self._conn_recv_unacked >= c_thresh:
                c_delta = self._conn_recv_unacked
                self._conn_recv_unacked = 0
        try:
            if st_delta > 0:
                self._write_frame(FRAME_WINDOW_UPDATE, 0, 0, stream_id, st_delta, b"")
            if c_delta > 0:
                self._write_frame(FRAME_WINDOW_UPDATE, 0, 0, 0, c_delta, b"")
        except OSError:
            pass

    def _send_stream_data(
        self,
        stream_id: int,
        state: _StreamState,
        data: bytes,
        flags: int,
        deadline_at: float,
    ) -> None:
        if self._enforce_client_max_send and len(data) > self.max_message_bytes:
            raise RvrpError(
                StatusCode.RESOURCE_EXHAUSTED,
                f"message size {len(data)} exceeds max_message_bytes {self.max_message_bytes}",
            )
        timed_out = False
        if data:
            with self._cond:
                while True:
                    if self._transport_err is not None:
                        raise RvrpError(StatusCode.UNAVAILABLE, self._transport_err)
                    if (
                        state.send_window >= len(data)
                        and self._conn_send_window >= len(data)
                    ):
                        state.send_window -= len(data)
                        self._conn_send_window -= len(data)
                        break
                    rem = deadline_at - time.monotonic()
                    if rem <= 0:
                        self._streams.pop(stream_id, None)
                        timed_out = True
                        break
                    self._cond.wait(timeout=min(rem, 0.05))
        elif self._transport_err is not None:
            raise RvrpError(StatusCode.UNAVAILABLE, self._transport_err)
        if timed_out:
            # Perform socket I/O outside `self._cond` so `_reader_loop` is never blocked.
            self._cancel_stream(stream_id, state, StatusCode.DEADLINE_EXCEEDED)
            raise RvrpError(
                StatusCode.DEADLINE_EXCEEDED,
                "stream send deadline exceeded",
            )
        try:
            self._write_frame(FRAME_DATA, flags, 0, stream_id, 0, data)
        except OSError as exc:
            raise RvrpError(StatusCode.UNAVAILABLE, str(exc)) from exc

    def _cancel_stream(
        self, stream_id: int, state: _StreamState, code: StatusCode
    ) -> None:
        with self._cond:
            self._streams.pop(stream_id, None)
        # Drain any unread buffered DATA frames and return connection flow-control credit.
        unread_bytes = 0
        while True:
            try:
                ev = state.inbox.get_nowait()
                if ev[0] == "data":
                    unread_bytes += len(ev[1])
            except queue.Empty:
                break
        if unread_bytes > 0:
            self._credit_conn_recv_bytes(unread_bytes)
        try:
            self._write_frame(FRAME_CANCEL, 0, 0, stream_id, int(code), b"")
        except OSError:
            pass

    def ping(self, timeout: float = 2.0) -> float:
        t0 = time.monotonic()
        with self._cond:
            if self._transport_err is not None:
                raise RvrpError(StatusCode.UNAVAILABLE, self._transport_err)
            pid = self._alloc_ping_id_locked()
        try:
            self._write_frame(FRAME_PING, 0, 0, 0, pid, b"")
        except OSError as exc:
            raise RvrpError(StatusCode.UNAVAILABLE, str(exc)) from exc
        deadline = t0 + timeout
        with self._cond:
            while pid not in self._pongs:
                if self._transport_err is not None:
                    raise RvrpError(StatusCode.UNAVAILABLE, self._transport_err)
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise RvrpError(StatusCode.DEADLINE_EXCEEDED, "PING timed out")
                self._cond.wait(timeout=rem)
            t1 = self._pongs.pop(pid)
        return t1 - t0

    def is_draining(self) -> bool:
        with self._cond:
            return self._goaway_last_stream_id is not None

    def call_unary(
        self,
        method_id: int,
        body: bytes,
        *,
        deadline_ms: int = 5000,
        auth_token: Optional[str] = None,
        metadata: Optional[Sequence[Tuple[str, str]]] = None,
        durable: bool = False,
        stale_ok: bool = False,
    ) -> bytes:
        d_ms = _clamp_deadline_ms(deadline_ms)
        extra = (FLAG_DURABLE if durable else 0) | (FLAG_STALE_OK if stale_ok else 0)
        if not auth_token and not metadata:
            flags = FLAG_HALF_CLOSE | FLAG_NO_META | extra
            payload = body
        else:
            flags = FLAG_HALF_CLOSE | extra
            payload = encode_open_payload(auth_token, metadata, body)

        if self._enforce_client_max_send and len(payload) > self.max_message_bytes:
            raise RvrpError(
                StatusCode.RESOURCE_EXHAUSTED,
                f"request payload {len(payload)} exceeds max_message_bytes {self.max_message_bytes}",
            )
        deadline_at = time.monotonic() + (d_ms / 1000.0)
        with self._cond:
            if self._transport_err is not None:
                raise RvrpError(StatusCode.UNAVAILABLE, self._transport_err)
            sid = self._alloc_stream_id_locked()
            if (
                self._goaway_last_stream_id is not None
                and sid > self._goaway_last_stream_id
            ):
                raise RvrpError(StatusCode.UNAVAILABLE, "connection is draining (GOAWAY)")
            st = _StreamState(sid, self._peer_stream_window)
            self._streams[sid] = st
        try:
            self._write_frame(FRAME_OPEN, flags, method_id, sid, d_ms, payload)
        except OSError as exc:
            with self._cond:
                self._streams.pop(sid, None)
            raise RvrpError(StatusCode.UNAVAILABLE, str(exc)) from exc

        stream = ClientStream(self, sid, st, deadline_at)
        chunks: List[bytes] = []
        while True:
            item = stream.recv_next()
            if item is None:
                return b"".join(chunks)
            chunks.append(item)
            if stream._finished:
                return b"".join(chunks)

    def open_stream(
        self,
        method_id: int,
        *,
        deadline_ms: int = 5000,
        auth_token: Optional[str] = None,
        metadata: Optional[Sequence[Tuple[str, str]]] = None,
        durable: bool = False,
        stale_ok: bool = False,
    ) -> ClientStream:
        d_ms = _clamp_deadline_ms(deadline_ms)
        extra = (FLAG_DURABLE if durable else 0) | (FLAG_STALE_OK if stale_ok else 0)
        if not auth_token and not metadata:
            flags = FLAG_NO_META | extra
            payload = b""
        else:
            flags = extra
            payload = encode_open_payload(auth_token, metadata, None)
        if self._enforce_client_max_send and len(payload) > self.max_message_bytes:
            raise RvrpError(
                StatusCode.RESOURCE_EXHAUSTED,
                f"OPEN metadata {len(payload)} exceeds max_message_bytes {self.max_message_bytes}",
            )
        deadline_at = time.monotonic() + (d_ms / 1000.0)
        with self._cond:
            if self._transport_err is not None:
                raise RvrpError(StatusCode.UNAVAILABLE, self._transport_err)
            sid = self._alloc_stream_id_locked()
            if (
                self._goaway_last_stream_id is not None
                and sid > self._goaway_last_stream_id
            ):
                raise RvrpError(StatusCode.UNAVAILABLE, "connection is draining (GOAWAY)")
            st = _StreamState(sid, self._peer_stream_window)
            self._streams[sid] = st
        try:
            self._write_frame(FRAME_OPEN, flags, method_id, sid, d_ms, payload)
        except OSError as exc:
            with self._cond:
                self._streams.pop(sid, None)
            raise RvrpError(StatusCode.UNAVAILABLE, str(exc)) from exc
        return ClientStream(self, sid, st, deadline_at)

    def close(self) -> None:
        with self._cond:
            if self._closed:
                return
            self._closed = True
        try:
            self._sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        # Join reader BEFORE closing the socket FD so the kernel cannot reuse
        # the descriptor while the reader thread is still inside recv_into().
        if self._reader.is_alive() and threading.current_thread() is not self._reader:
            self._reader.join(timeout=2.0)
        try:
            self._sock.close()
        except OSError:
            pass

    def __enter__(self) -> "RvrpClientConn":
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()
