"""Pure-Python binary `RVDT` v2 client for `rvisor-infra-data`.

Implements the frozen `RVDT` v2 binary wire protocol using Python 3.10+ stdlib only
(`socket`, `struct`, `threading`, `os`, `select`, `urllib.parse`). Zero JSON, zero
external dependencies.
"""

from __future__ import annotations

from dataclasses import dataclass
from enum import IntEnum
import errno
import math
import os
import select
import socket
import stat
import struct
import threading
import time
import urllib.parse
from typing import Any, Mapping, Sequence

from .errors import (
    BoundViolationError,
    CasMismatchError,
    ConfigurationError,
    DataError,
    DataTimeoutError,
    DrainingError,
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


# ---------------------------------------------------------------------------
# Protocol Constants & Header Format
# ---------------------------------------------------------------------------

ENV_DATA_URL = "RVISOR_DATA_URL"
DEFAULT_DATA_DEVICE_PATH = "/run/rvisor/data"

DATA_FRAME_MAGIC = b"RVDT"
MIN_DATA_PROTO_VERSION = 2
DATA_PROTO_VERSION = 2
MAX_FRAME_PAYLOAD = 16_777_216  # 16 MiB
MAX_LONG_POLL_WAIT_MS = 60_000  # 60s server cap on long-poll wait_ms

HEADER_STRUCT = struct.Struct("<4sHHHHQI")
HEADER_SIZE = HEADER_STRUCT.size  # 24 bytes

# Frame flags (u16)
FLAG_RESPONSE = 0x0001
FLAG_DURABLE = 0x0002
FLAG_STALE_OK = 0x0004
FLAG_STREAM_END = 0x0008
FLAG_CANCEL = 0x0010
KNOWN_FLAGS_MASK = (
    FLAG_RESPONSE | FLAG_DURABLE | FLAG_STALE_OK | FLAG_STREAM_END | FLAG_CANCEL
)

# Ring special sequence sentinels
RING_FROM_CURSOR = 0xFFFF_FFFF_FFFF_FFFF
RING_SEEK_TAIL = 0xFFFF_FFFF_FFFF_FFFF
RING_SEEK_EARLIEST = 0xFFFF_FFFF_FFFF_FFFE

# Queue CreateOrOpenObject obj_flags bits
OBJ_FLAG_SINGLE_READER = 0x0000_0001

# DictTx write opcodes
DICT_TX_OP_PUT = 1
DICT_TX_OP_DELETE = 2

_ILLEGAL_CTRL = frozenset({"\r", "\n", "\x00"})
_U8 = struct.Struct("<B")
_U16 = struct.Struct("<H")
_U32 = struct.Struct("<I")
_U64 = struct.Struct("<Q")
_I64 = struct.Struct("<q")


class StatusCode(IntEnum):
    OK = 0
    INVALID_FRAME = 1
    INVALID_ARGUMENT = 2
    NOT_FOUND = 3
    KIND_MISMATCH = 4
    ALREADY_EXISTS = 5
    RING_LAGGED = 6
    LOCK_CONTENDED = 7
    LOCK_EXPIRED = 8
    LOCK_TAKEN = 9
    LOCK_NOT_HELD = 10
    FUTURE_ALREADY_RESOLVED = 11
    UNAUTHORIZED = 12
    CAS_MISMATCH = 13
    BOUND_VIOLATED = 14
    TX_CONFLICT = 15
    TIMEOUT = 16
    CANCELLED = 17
    NOT_LEADER = 18
    INTERNAL_ERROR = 19
    DRAINING = 20


_STATUS_NAMES: dict[int, str] = {
    StatusCode.OK: "Ok",
    StatusCode.INVALID_FRAME: "InvalidFrame",
    StatusCode.INVALID_ARGUMENT: "InvalidArgument",
    StatusCode.NOT_FOUND: "NotFound",
    StatusCode.KIND_MISMATCH: "KindMismatch",
    StatusCode.ALREADY_EXISTS: "AlreadyExists",
    StatusCode.RING_LAGGED: "RingLagged",
    StatusCode.LOCK_CONTENDED: "LockContended",
    StatusCode.LOCK_EXPIRED: "LockExpired",
    StatusCode.LOCK_TAKEN: "LockTaken",
    StatusCode.LOCK_NOT_HELD: "LockNotHeld",
    StatusCode.FUTURE_ALREADY_RESOLVED: "FutureAlreadyResolved",
    StatusCode.UNAUTHORIZED: "Unauthorized",
    StatusCode.CAS_MISMATCH: "CasMismatch",
    StatusCode.BOUND_VIOLATED: "BoundViolated",
    StatusCode.TX_CONFLICT: "TxConflict",
    StatusCode.TIMEOUT: "Timeout",
    StatusCode.CANCELLED: "Cancelled",
    StatusCode.NOT_LEADER: "NotLeader",
    StatusCode.INTERNAL_ERROR: "InternalError",
    StatusCode.DRAINING: "Draining",
}


class ObjectKind(IntEnum):
    RING = 1
    QUEUE = 2
    DICT = 3
    COUNTER = 4
    LOCK = 5
    RLOCK = 6
    RWLOCK = 7
    FUTURE = 8


class Consistency(IntEnum):
    REGIONAL = 0
    GLOBAL = 1

    @classmethod
    def coerce(cls, value: str | int | Consistency) -> Consistency:
        if isinstance(value, cls):
            return value
        if isinstance(value, int) and not isinstance(value, bool):
            if value == 0:
                return cls.REGIONAL
            if value == 1:
                return cls.GLOBAL
            raise ValueError(f"invalid Consistency integer {value!r} (expected 0 or 1)")
        if isinstance(value, str):
            norm = value.strip().lower()
            if norm == "regional":
                return cls.REGIONAL
            if norm == "global":
                return cls.GLOBAL
        raise ValueError(
            f"invalid consistency {value!r} (expected 'regional' or 'global')"
        )

    @property
    def label(self) -> str:
        return "regional" if self == Consistency.REGIONAL else "global"


class LockMode(IntEnum):
    EXCLUSIVE = 1
    REENTRANT = 2
    SHARED = 3


class Opcode(IntEnum):
    # Control / Session / Catalog (0x00xx)
    HELLO = 0x0001
    PING = 0x0002
    OPEN_SESSION = 0x0003
    HEARTBEAT_SESSION = 0x0004
    CLOSE_SESSION = 0x0005
    CREATE_OR_OPEN_OBJECT = 0x0006
    DELETE_OBJECT = 0x0007
    LIST_OBJECTS = 0x0008
    CANCEL_STREAM = 0x0009
    # Ring (0x01xx)
    RING_APPEND = 0x0101
    RING_FETCH = 0x0102
    RING_SEEK = 0x0103
    RING_STATS = 0x0104
    # Queue (0x02xx)
    QUEUE_PUT = 0x0201
    QUEUE_GET = 0x0202
    QUEUE_ACK = 0x0203
    QUEUE_NACK = 0x0204
    QUEUE_STATS = 0x0206
    # Dict (0x03xx)
    DICT_GET = 0x0301
    DICT_PUT = 0x0302
    DICT_DELETE = 0x0303
    DICT_CAS = 0x0304
    DICT_KEYS = 0x0305
    DICT_TX = 0x0306
    DICT_LEN = 0x0307
    DICT_CLEAR = 0x0308
    # Counter (0x04xx)
    COUNTER_ADD = 0x0401
    COUNTER_GET = 0x0402
    COUNTER_SET = 0x0403
    COUNTER_CAS = 0x0404
    # Lock / RLock / RWLock (0x05xx)
    LOCK_ACQUIRE = 0x0501
    LOCK_RELEASE = 0x0502
    LOCK_RENEW = 0x0503
    LOCK_CHECK = 0x0504
    # Future (0x06xx)
    FUTURE_RESOLVE = 0x0601
    FUTURE_AWAIT = 0x0602
    FUTURE_SUBSCRIBE = 0x0603
    FUTURE_ACK_NOTIFICATION = 0x0604


# ---------------------------------------------------------------------------
# Primitive Binary Encoder / Decoder
# ---------------------------------------------------------------------------


class BufWriter:
    """Little-endian binary encoder matching `rvdt-v1-spec.md` Section 2."""

    __slots__ = ("_buf",)

    def __init__(self) -> None:
        self._buf = bytearray()

    def write_u8(self, value: int) -> None:
        if isinstance(value, bool):
            value = int(value)
        self._buf += _U8.pack(value)

    def write_u16(self, value: int) -> None:
        self._buf += _U16.pack(value)

    def write_u32(self, value: int) -> None:
        self._buf += _U32.pack(value)

    def write_u64(self, value: int) -> None:
        self._buf += _U64.pack(value)

    def write_i64(self, value: int) -> None:
        self._buf += _I64.pack(value)

    def write_u128(self, value: int) -> None:
        if isinstance(value, bool) or value < 0 or value >= (1 << 128):
            raise ValueError(f"u128 out of range: {value!r}")
        self._buf += value.to_bytes(16, "little", signed=False)

    def write_bytes(self, data: bytes | bytearray | memoryview) -> None:
        if isinstance(data, memoryview):
            raw = data.tobytes()
        elif isinstance(data, bytearray):
            raw = bytes(data)
        elif isinstance(data, bytes):
            raw = data
        else:
            raise TypeError(f"expected bytes-like object, got {type(data).__name__}")
        self._buf += _U32.pack(len(raw))
        self._buf += raw

    def write_str(self, text: str) -> None:
        if not isinstance(text, str):
            raise TypeError(f"expected str, got {type(text).__name__}")
        encoded = text.encode("utf-8")
        self._buf += _U32.pack(len(encoded))
        self._buf += encoded

    def write_opt_bytes(self, data: bytes | bytearray | memoryview | None) -> None:
        if data is None:
            self._buf += b"\x00"
        else:
            self._buf += b"\x01"
            self.write_bytes(data)

    def write_opt_i64(self, value: int | None) -> None:
        if value is None:
            self._buf += b"\x00"
        else:
            self._buf += b"\x01"
            self._buf += _I64.pack(int(value))

    def write_opt_u64(self, value: int | None) -> None:
        if value is None:
            self._buf += b"\x00"
        else:
            self._buf += b"\x01"
            self._buf += _U64.pack(int(value))

    def to_bytes(self) -> bytes:
        return bytes(self._buf)


class BufReader:
    """Little-endian binary decoder matching `rvdt-v1-spec.md` Section 2."""

    __slots__ = ("_mv", "_pos", "_len")

    def __init__(self, data: bytes | bytearray | memoryview) -> None:
        self._mv = memoryview(data)
        self._pos = 0
        self._len = len(self._mv)

    @property
    def remaining(self) -> int:
        return self._len - self._pos

    def _take(self, n: int) -> memoryview:
        end = self._pos + n
        if n < 0 or end > self._len:
            raise TransportError(
                f"truncated RVDT payload: needed {n} bytes, only {self._len - self._pos} available"
            )
        chunk = self._mv[self._pos : end]
        self._pos = end
        return chunk

    def read_u8(self) -> int:
        return _U8.unpack(self._take(1))[0]

    def read_u16(self) -> int:
        return _U16.unpack(self._take(2))[0]

    def read_u32(self) -> int:
        return _U32.unpack(self._take(4))[0]

    def read_u64(self) -> int:
        return _U64.unpack(self._take(8))[0]

    def read_i64(self) -> int:
        return _I64.unpack(self._take(8))[0]

    def read_u128(self) -> int:
        return int.from_bytes(self._take(16), "little", signed=False)

    def read_bytes(self) -> bytes:
        length = self.read_u32()
        return self._take(length).tobytes()

    def read_str(self) -> str:
        raw = self.read_bytes()
        try:
            return raw.decode("utf-8", errors="strict")
        except UnicodeDecodeError as exc:
            raise TransportError(f"invalid UTF-8 string in RVDT payload: {exc}") from exc

    def read_opt_bytes(self) -> bytes | None:
        tag = self.read_u8()
        if tag == 0:
            return None
        if tag == 1:
            return self.read_bytes()
        raise TransportError(f"invalid opt_bytes tag {tag} (expected 0 or 1)")

    def read_opt_i64(self) -> int | None:
        tag = self.read_u8()
        if tag == 0:
            return None
        if tag == 1:
            return self.read_i64()
        raise TransportError(f"invalid opt_i64 tag {tag} (expected 0 or 1)")

    def read_opt_u64(self) -> int | None:
        tag = self.read_u8()
        if tag == 0:
            return None
        if tag == 1:
            return self.read_u64()
        raise TransportError(f"invalid opt_u64 tag {tag} (expected 0 or 1)")

    def ensure_eof(self, label: str = "RVDT payload") -> None:
        """Raise `TransportError` if unread trailing bytes remain in the payload."""
        if self.remaining != 0:
            raise TransportError(
                f"unexpected trailing {self.remaining} bytes in {label}"
            )


# ---------------------------------------------------------------------------
# Status Code Error Decoder (Statuses 0..=20)
# ---------------------------------------------------------------------------


def decode_status_error(status: int, payload: bytes) -> DataError:
    """Decode a non-zero `RVDT` v2 response status and structured error payload."""
    reader = BufReader(payload)

    if status == StatusCode.RING_LAGGED:
        requested_seq = reader.read_u64()
        earliest_seq = reader.read_u64()
        tail_seq = reader.read_u64()
        msg = reader.read_str()
        reader.ensure_eof("RingLagged error")
        return RingLaggedError(requested_seq, earliest_seq, tail_seq, msg, status_code=status)

    if status == StatusCode.LOCK_CONTENDED:
        current_token = reader.read_u64()
        expires_at_ms = reader.read_u64()
        msg = reader.read_str()
        reader.ensure_eof("LockContended error")
        return LockContendedError(current_token, expires_at_ms, msg, status_code=status)

    if status == StatusCode.LOCK_EXPIRED:
        expired_at_ms = reader.read_u64()
        last_token = reader.read_u64()
        msg = reader.read_str()
        reader.ensure_eof("LockExpired error")
        return LockExpiredError(expired_at_ms, last_token, msg, status_code=status)

    if status == StatusCode.LOCK_TAKEN:
        current_token = reader.read_u64()
        current_holder = reader.read_str()
        msg = reader.read_str()
        reader.ensure_eof("LockTaken error")
        return LockTakenError(current_token, current_holder, msg, status_code=status)

    if status == StatusCode.LOCK_NOT_HELD:
        msg = reader.read_str() if reader.remaining > 0 else "lock not held"
        reader.ensure_eof("LockNotHeld error")
        return LockNotHeldError(msg, status_code=status)

    if status == StatusCode.FUTURE_ALREADY_RESOLVED:
        msg = reader.read_str() if reader.remaining > 0 else "future already resolved"
        reader.ensure_eof("FutureAlreadyResolved error")
        return FutureResolvedError(msg, status_code=status)

    if status == StatusCode.CAS_MISMATCH:
        msg = reader.read_str() if reader.remaining > 0 else "compare-and-set mismatch"
        reader.ensure_eof("CasMismatch error")
        return CasMismatchError(msg, status_code=status)

    if status == StatusCode.BOUND_VIOLATED:
        current_value = reader.read_i64()
        min_val = reader.read_opt_i64()
        max_val = reader.read_opt_i64()
        msg = reader.read_str()
        reader.ensure_eof("BoundViolated error")
        return BoundViolationError(current_value, min_val, max_val, msg, status_code=status)

    if status == StatusCode.TX_CONFLICT:
        msg = reader.read_str() if reader.remaining > 0 else "transaction conflict"
        reader.ensure_eof("TxConflict error")
        return TxConflictError(msg, status_code=status)

    if status == StatusCode.TIMEOUT:
        msg = reader.read_str() if reader.remaining > 0 else "operation timed out"
        reader.ensure_eof("Timeout error")
        return DataTimeoutError(msg, status_code=status)

    if status == StatusCode.NOT_LEADER:
        leader_addr = reader.read_str()
        msg = reader.read_str()
        reader.ensure_eof("NotLeader error")
        return NotLeaderError(leader_addr, msg, status_code=status)

    if status == StatusCode.DRAINING:
        msg = reader.read_str() if reader.remaining > 0 else "server is shutting down"
        reader.ensure_eof("Draining error")
        return DrainingError(msg, status_code=status)

    # All other defined status codes (1..=5, 12, 17, 19) carry `msg: str`.
    if status in _STATUS_NAMES:
        msg = reader.read_str() if reader.remaining > 0 else ""
        reader.ensure_eof(f"{_STATUS_NAMES[status]} error")
        return DataError(status, msg, status_name=_STATUS_NAMES[status])

    # Unknown future status code: best-effort decode msg if it looks like str.
    msg = ""
    if reader.remaining >= 4:
        try:
            msg = reader.read_str()
        except TransportError:
            msg = payload.hex()
    return DataError(status, msg, status_name=f"Unknown({status})")


# ---------------------------------------------------------------------------
# Endpoint Resolution
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class _DataEndpoint:
    kind: str  # "tcp" | "unix" | "file"
    canonical: str
    host: str | None = None
    port: int | None = None
    unix_path: str | None = None
    file_path: str | None = None


def _default_chardev_url(device_path: str | None = None) -> str | None:
    """Return `file://<path>` if the default sandbox data device exists and is a chardev."""
    path = DEFAULT_DATA_DEVICE_PATH if device_path is None else device_path
    if not path:
        return None
    try:
        st = os.stat(path)
    except OSError:
        return None
    if stat.S_ISCHR(st.st_mode):
        return f"file://{path}"
    return None


def resolve_data_url(
    url: str | None = None,
    env: Mapping[str, str] | None = None,
) -> str:
    """Resolve the `RVDT` data endpoint from `url`, `RVISOR_DATA_URL`, or `/run/rvisor/data`."""
    if url is not None:
        if any(ch in _ILLEGAL_CTRL for ch in url):
            raise ConfigurationError("data URL contains illegal control characters")
        trimmed = url.strip()
        if trimmed:
            return trimmed
    source = os.environ if env is None else env
    raw = source.get(ENV_DATA_URL, "")
    if any(ch in _ILLEGAL_CTRL for ch in raw):
        raise ConfigurationError("RVISOR_DATA_URL contains illegal control characters")
    val = raw.strip()
    if val:
        return val
    chardev_url = _default_chardev_url()
    if chardev_url is not None:
        return chardev_url
    raise ConfigurationError(
        "rvisor data URL is not configured; set RVISOR_DATA_URL (or pass data_url=...)"
    )


def _parse_data_endpoint(raw_url: str) -> _DataEndpoint:
    if any(ch in _ILLEGAL_CTRL for ch in raw_url):
        raise ConfigurationError("data URL contains illegal control characters")
    raw = raw_url.strip()
    if not raw:
        raise ConfigurationError("data URL must not be empty")

    if raw.lower().startswith("unix://"):
        parsed = urllib.parse.urlsplit(raw)
        if parsed.netloc:
            raise ConfigurationError(
                f"unix data URL must use empty authority (unix:///path/to.sock), got {raw_url!r}"
            )
        if parsed.query or parsed.fragment:
            raise ConfigurationError("unix data URL must not contain query or fragment")
        unix_path = parsed.path
        if not unix_path:
            raise ConfigurationError(f"unix data URL missing socket path: {raw_url!r}")
        return _DataEndpoint(
            kind="unix",
            canonical=f"unix://{unix_path}",
            unix_path=unix_path,
        )

    if raw.lower().startswith("file://"):
        parsed = urllib.parse.urlsplit(raw)
        if parsed.username is not None or parsed.password is not None:
            raise ConfigurationError("file data URL must not contain embedded userinfo")
        if parsed.netloc and parsed.netloc.lower() != "localhost":
            raise ConfigurationError(
                f"file data URL must use empty or localhost authority "
                f"(file:///path/to/device), got {raw_url!r}"
            )
        if parsed.query or parsed.fragment:
            raise ConfigurationError("file data URL must not contain query or fragment")
        file_path = parsed.path
        if not file_path or not file_path.startswith("/") or file_path == "/":
            raise ConfigurationError(f"file data URL missing device path: {raw_url!r}")
        return _DataEndpoint(
            kind="file",
            canonical=f"file://{file_path}",
            file_path=file_path,
        )

    if "://" in raw:
        try:
            parsed = urllib.parse.urlsplit(raw)
        except ValueError as exc:
            raise ConfigurationError(f"malformed data URL {raw_url!r}: {exc}") from exc
        scheme = parsed.scheme.lower()
        if scheme not in ("tcp", "rvdt"):
            raise ConfigurationError(
                f"unsupported data URL scheme {parsed.scheme!r} "
                "(expected 'rvdt://', 'tcp://', 'unix://', 'file://', or 'host:port')"
            )
        if parsed.username is not None or parsed.password is not None:
            raise ConfigurationError("data URL must not contain embedded userinfo")
        if parsed.query or parsed.fragment:
            raise ConfigurationError("data URL must not contain query or fragment")
        if parsed.path not in ("", "/"):
            raise ConfigurationError(f"TCP data URL must not contain a path: {raw_url!r}")
        host = parsed.hostname
        try:
            port = parsed.port
        except ValueError as exc:
            raise ConfigurationError(f"invalid port in data URL {raw_url!r}: {exc}") from exc
    else:
        # Bare `host:port` (including IPv6 `[::1]:port`)
        try:
            parsed = urllib.parse.urlsplit(f"rvdt://{raw}")
        except ValueError as exc:
            raise ConfigurationError(f"malformed data address {raw_url!r}: {exc}") from exc
        if parsed.username is not None or parsed.password is not None:
            raise ConfigurationError("data address must not contain embedded userinfo")
        if parsed.query or parsed.fragment or parsed.path not in ("", "/"):
            raise ConfigurationError(f"malformed data address {raw_url!r}")
        host = parsed.hostname
        try:
            port = parsed.port
        except ValueError as exc:
            raise ConfigurationError(f"invalid port in data address {raw_url!r}: {exc}") from exc

    if not host:
        raise ConfigurationError(f"data URL missing host: {raw_url!r}")
    if port is None or port < 1 or port > 65535:
        raise ConfigurationError(f"data URL missing or invalid port (1..65535): {raw_url!r}")
    canonical_host = f"[{host}]" if ":" in host else host
    return _DataEndpoint(
        kind="tcp",
        canonical=f"rvdt://{canonical_host}:{port}",
        host=host,
        port=port,
    )


def _validate_timeout(value: float, label: str = "timeout") -> float:
    if isinstance(value, bool):
        raise ConfigurationError(f"{label} must be a positive finite number")
    try:
        out = float(value)
    except (TypeError, ValueError) as exc:
        raise ConfigurationError(f"invalid {label}: {value!r}") from exc
    if not math.isfinite(out) or out <= 0.0:
        raise ConfigurationError(f"{label} must be positive and finite, got {value!r}")
    return out


# ---------------------------------------------------------------------------
# Typed Wire Response Dataclasses
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class HelloInfo:
    negotiated_version: int
    region_id: int
    region_name: str
    server_id: int
    max_frame_bytes: int


@dataclass(frozen=True)
class PingInfo:
    nonce: int
    server_time_ms: int


@dataclass(frozen=True)
class SessionInfo:
    session_id: int
    expires_at_ms: int


@dataclass(frozen=True)
class ObjectDescriptor:
    object_id: int
    created: bool
    kind: ObjectKind
    consistency: Consistency
    read_token: int
    write_token: int


@dataclass(frozen=True)
class ListedObject:
    object_id: int
    kind: ObjectKind
    ephemeral: bool
    consistency: Consistency
    namespace: str
    name: str


@dataclass(frozen=True)
class RingAppendResult:
    first_seq: int
    last_seq: int
    tail_seq: int


@dataclass(frozen=True)
class _RingFetchResult:
    next_seq: int
    tail_seq: int
    entries: list[tuple[int, bytes]]


@dataclass(frozen=True)
class RingSeekResult:
    new_cursor: int
    earliest_seq: int
    tail_seq: int


@dataclass(frozen=True)
class RingStats:
    earliest_seq: int
    tail_seq: int
    length: int
    total_bytes: int
    capacity: int

    @property
    def len(self) -> int:
        return self.length


@dataclass(frozen=True)
class QueuePutResult:
    first_seq: int
    last_seq: int
    backlog: int


@dataclass(frozen=True)
class _QueueDelivery:
    delivery_id: int
    seq: int
    attempts: int
    payload: bytes


@dataclass(frozen=True)
class QueueStats:
    queued: int
    in_flight: int
    total_enqueued: int
    total_acked: int
    total_redelivered: int
    single_reader: bool
    oldest_queued_age_ms: int | None = None
    total_expired: int = 0


@dataclass(frozen=True)
class _DictEntryRaw:
    present: bool
    version: int = 0
    value: bytes = b""


@dataclass(frozen=True)
class _DictPutResult:
    version: int
    written: int


@dataclass(frozen=True)
class _DictDeleteResult:
    deleted: int
    version: int


@dataclass(frozen=True)
class _DictCasResult:
    swapped: bool
    version: int
    current: bytes | None


@dataclass(frozen=True)
class DictKeysPage:
    next_cursor: int
    done: bool
    total_len: int
    keys: list[bytes]


@dataclass(frozen=True)
class _DictTxResult:
    committed: bool
    new_version: int


@dataclass(frozen=True)
class _DictClearResult:
    cleared: int
    version: int


@dataclass(frozen=True)
class _CounterSetResult:
    prev_value: int
    value: int


@dataclass(frozen=True)
class _CounterCasResult:
    swapped: bool
    current_value: int


@dataclass(frozen=True)
class _LockAcquireResult:
    fencing_token: int
    expires_at_ms: int
    reentrant_depth: int


@dataclass(frozen=True)
class _LockRenewResult:
    fencing_token: int
    expires_at_ms: int


@dataclass(frozen=True)
class _LockCheckResult:
    fencing_token: int
    expires_at_ms: int
    reentrant_depth: int
    recall_pending: bool


@dataclass(frozen=True)
class _FutureAwaitResult:
    resolved: bool
    is_error: bool
    error_code: int
    payload: bytes


@dataclass(frozen=True)
class _FutureNotificationResult:
    delivered: bool
    delivery_id: int
    is_error: bool
    error_code: int
    payload: bytes


# ---------------------------------------------------------------------------
# Socket & Character-Device Helpers & Connection Pool
# ---------------------------------------------------------------------------


class _FdTransport:
    """Non-blocking file-descriptor transport for `file:///run/rvisor/data` character devices.

    Implements the subset of the `socket.socket` interface used by `DataClient`
    (`fileno`, `settimeout`, `recv`, `recv_into`, `sendall`, `close`) using
    `os.open(..., O_RDWR | O_NONBLOCK)`, `os.read`, `os.write`, `select.poll`,
    and `os.close`. Never calls `connect()`, `setsockopt()`, or `shutdown()`.
    """

    __slots__ = ("_fd", "_timeout", "_lock")

    def __init__(self, fd: int, *, timeout: float | None = None) -> None:
        self._fd = int(fd)
        self._timeout: float | None = None if timeout is None else float(timeout)
        self._lock = threading.Lock()

    @classmethod
    def open(cls, path: str, *, timeout: float | None = None) -> _FdTransport:
        flags = os.O_RDWR | os.O_NONBLOCK | getattr(os, "O_CLOEXEC", 0)
        fd = os.open(path, flags)
        return cls(fd, timeout=timeout)

    def fileno(self) -> int:
        return self._fd

    def settimeout(self, timeout: float | None) -> None:
        self._timeout = None if timeout is None else float(timeout)

    def gettimeout(self) -> float | None:
        return self._timeout

    def _poll_wait(self, events: int, deadline: float | None) -> int:
        while True:
            fd = self._fd
            if fd < 0:
                raise OSError(errno.EBADF, "Bad file descriptor")
            if deadline is None:
                timeout_s: float | None = None
                timeout_ms: float | None = None
            else:
                remaining = deadline - time.monotonic()
                if remaining <= 0.0:
                    raise socket.timeout("timed out waiting on file transport")
                timeout_s = remaining
                timeout_ms = remaining * 1000.0
            try:
                if hasattr(select, "poll"):
                    poller = select.poll()
                    poller.register(fd, events)
                    ready = poller.poll(timeout_ms)
                    if not ready:
                        raise socket.timeout("timed out waiting on file transport")
                    return ready[0][1]
                rlist = [fd] if (events & select.POLLIN) else []
                wlist = [fd] if (events & select.POLLOUT) else []
                r_out, w_out, x_out = select.select(rlist, wlist, [fd], timeout_s)
                if not (r_out or w_out or x_out):
                    raise socket.timeout("timed out waiting on file transport")
                revents = 0
                if r_out:
                    revents |= select.POLLIN
                if w_out:
                    revents |= select.POLLOUT
                if x_out:
                    revents |= select.POLLERR
                return revents
            except InterruptedError:
                continue

    def recv(self, bufsize: int) -> bytes:
        if bufsize <= 0:
            return b""
        deadline = None if self._timeout is None else (time.monotonic() + self._timeout)
        while True:
            fd = self._fd
            if fd < 0:
                raise OSError(errno.EBADF, "Bad file descriptor")
            try:
                return os.read(fd, bufsize)
            except InterruptedError:
                continue
            except BlockingIOError:
                revents = self._poll_wait(
                    select.POLLIN | select.POLLHUP | select.POLLERR,
                    deadline,
                )
                if revents & getattr(select, "POLLNVAL", 0x20):
                    raise OSError(errno.EBADF, "Bad file descriptor")
                if revents & select.POLLIN:
                    continue
                if revents & select.POLLHUP:
                    # Drain any final buffered bytes; if none remain, report EOF.
                    try:
                        return os.read(fd, bufsize)
                    except BlockingIOError:
                        return b""
                    except OSError:
                        return b""
                if revents & select.POLLERR:
                    # Retry os.read to surface the underlying errno, or raise EIO.
                    try:
                        return os.read(fd, bufsize)
                    except BlockingIOError as exc:
                        raise OSError(errno.EIO, "I/O error on file transport") from exc

    def recv_into(self, buffer: Any, nbytes: int = 0) -> int:
        mv = memoryview(buffer).cast("B")
        want = len(mv) if nbytes == 0 else min(nbytes, len(mv))
        if want <= 0:
            return 0
        chunk = self.recv(want)
        n = len(chunk)
        if n > 0:
            mv[:n] = chunk
        return n

    def sendall(self, data: bytes | bytearray | memoryview) -> None:
        mv = memoryview(data).cast("B")
        total = len(mv)
        if total == 0:
            return
        deadline = None if self._timeout is None else (time.monotonic() + self._timeout)
        sent = 0
        while sent < total:
            fd = self._fd
            if fd < 0:
                raise OSError(errno.EBADF, "Bad file descriptor")
            try:
                n = os.write(fd, mv[sent:])
                if n == 0:
                    raise BrokenPipeError("short write (0 bytes) on file transport")
                sent += n
            except InterruptedError:
                continue
            except BlockingIOError:
                revents = self._poll_wait(
                    select.POLLOUT | select.POLLHUP | select.POLLERR,
                    deadline,
                )
                if revents & getattr(select, "POLLNVAL", 0x20):
                    raise OSError(errno.EBADF, "Bad file descriptor")
                if revents & select.POLLOUT:
                    continue
                if revents & select.POLLHUP:
                    raise BrokenPipeError("peer closed file transport")
                if revents & select.POLLERR:
                    try:
                        n = os.write(fd, mv[sent:])
                        if n == 0:
                            raise BrokenPipeError("short write (0 bytes) on file transport")
                        sent += n
                    except BlockingIOError as exc:
                        raise OSError(errno.EIO, "I/O error writing to file transport") from exc

    def close(self) -> None:
        with self._lock:
            fd = self._fd
            if fd < 0:
                return
            self._fd = -1
        try:
            os.close(fd)
        except OSError:
            pass


def _open_file_transport(path: str, *, timeout: float | None = None) -> _FdTransport:
    """Open a character-device / fd transport for `file://` endpoints."""
    return _FdTransport.open(path, timeout=timeout)


def _socket_has_pending_eof(sock: Any) -> bool:
    """Return True if an idle pooled transport is readable/errored (EOF/RST/unexpected data)."""
    try:
        if hasattr(select, "poll"):
            poller = select.poll()
            poller.register(
                sock.fileno(),
                select.POLLIN | select.POLLERR | select.POLLHUP,
            )
            return bool(poller.poll(0))
        readable, _, errored = select.select([sock], [], [sock], 0)
        return bool(readable or errored)
    except (OSError, ValueError):
        return True


def _recv_exact(
    sock: Any,
    n: int,
    *,
    deadline: float | None = None,
) -> bytes:
    if n == 0:
        return b""
    buf = bytearray(n)
    mv = memoryview(buf)
    received = 0
    while received < n:
        if deadline is not None:
            remaining = deadline - time.monotonic()
            if remaining <= 0.0:
                raise socket.timeout("timed out waiting for RVDT response frame")
            sock.settimeout(remaining)
        chunk_len = sock.recv_into(mv[received:], n - received)
        if chunk_len == 0:
            raise EOFError(
                f"unexpected EOF while reading RVDT frame ({received}/{n} bytes received)"
            )
        received += chunk_len
    return bytes(buf)


def _try_consume_idle_shutdown_notice(sock: Any) -> DrainingError | None:
    """Decode an unsolicited stream-0 `Draining` frame sitting on an idle socket.

    Returns the decoded `DrainingError` if such a frame is present, or `None`
    on EOF, reset, or any other unread bytes.
    """
    try:
        sock.settimeout(0.05)
        raw_hdr = _recv_exact(sock, HEADER_SIZE)
        magic, version, resp_flags, _resp_opcode, status, resp_stream_id, payload_len = (
            HEADER_STRUCT.unpack(raw_hdr)
        )
        if (
            magic != DATA_FRAME_MAGIC
            or not (MIN_DATA_PROTO_VERSION <= version <= DATA_PROTO_VERSION)
            or (resp_flags & ~KNOWN_FLAGS_MASK) != 0
            or (resp_flags & (FLAG_RESPONSE | FLAG_STREAM_END))
            != (FLAG_RESPONSE | FLAG_STREAM_END)
            or status != StatusCode.DRAINING
            or resp_stream_id != 0
            or payload_len > MAX_FRAME_PAYLOAD
        ):
            return None
        resp_payload = _recv_exact(sock, payload_len)
        err = decode_status_error(status, resp_payload)
        return err if isinstance(err, DrainingError) else None
    except Exception:
        return None


class _RvdtConnection:
    """A single negotiated `RVDT` v2 TCP, Unix domain socket, or file-device connection."""

    __slots__ = ("sock", "hello", "max_frame_bytes")

    def __init__(self, sock: Any, hello: HelloInfo) -> None:
        self.sock = sock
        self.hello = hello
        self.max_frame_bytes = min(
            MAX_FRAME_PAYLOAD,
            hello.max_frame_bytes if hello.max_frame_bytes > 0 else MAX_FRAME_PAYLOAD,
        )

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


# ---------------------------------------------------------------------------
# Ephemeral Session Lifecycle Guard
# ---------------------------------------------------------------------------


class DataSession:
    """Managed ephemeral data session with optional background heartbeat and cleanup."""

    def __init__(
        self,
        client: DataClient,
        *,
        ttl_ms: int = 60_000,
        label: str = "",
        auto_heartbeat: bool = True,
    ) -> None:
        if ttl_ms < 100:
            raise ValueError(f"session ttl_ms must be >= 100, got {ttl_ms}")
        self._client = client
        self._ttl_ms = int(ttl_ms)
        self._label = label
        info = client.open_session(ttl_ms=self._ttl_ms, label=label)
        self._session_id = info.session_id
        self._expires_at_ms = info.expires_at_ms
        self._lock = threading.Lock()
        self._closed = False
        self._stop_event = threading.Event()
        self._hb_thread: threading.Thread | None = None

        if auto_heartbeat:
            interval = max(0.05, (self._ttl_ms / 1000.0) / 3.0)
            t = threading.Thread(
                target=self._heartbeat_loop,
                args=(interval,),
                name=f"rvisor-data-hb-{self._session_id}",
                daemon=True,
            )
            self._hb_thread = t
            t.start()

    @property
    def session_id(self) -> int:
        return self._session_id

    @property
    def expires_at_ms(self) -> int:
        with self._lock:
            return self._expires_at_ms

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._closed

    def heartbeat(self, ttl_ms: int | None = None) -> int:
        """Refresh the session lease and return the new `expires_at_ms`."""
        ms = self._ttl_ms if ttl_ms is None else int(ttl_ms)
        exp = self._client.heartbeat_session(self._session_id, ttl_ms=ms)
        with self._lock:
            self._expires_at_ms = exp
        return exp

    def _heartbeat_loop(self, interval: float) -> None:
        while not self._stop_event.wait(interval):
            with self._lock:
                if self._closed:
                    return
            try:
                self.heartbeat()
            except DataError as exc:
                if exc.status_code == int(StatusCode.NOT_FOUND):
                    # Session no longer exists on the server; stop permanently.
                    self._stop_event.set()
                    return
                if self._stop_event.is_set():
                    return
            except TransportError:
                if self._stop_event.is_set() or self._client.closed:
                    return
            except Exception:
                # Best-effort background refresh; foreground operations surface errors.
                if self._stop_event.is_set():
                    return

    def stop_heartbeat(self, *, timeout: float = 1.0) -> None:
        """Stop and join the local heartbeat thread without closing the server session."""
        self._stop_event.set()
        hb = self._hb_thread
        if hb is not None and hb is not threading.current_thread():
            hb.join(timeout=timeout)

    def close(self) -> int:
        """Close the session on the server, reaping all owned ephemeral objects."""
        with self._lock:
            if self._closed:
                return 0
            self._closed = True
        self.stop_heartbeat(timeout=1.0)
        return self._client.close_session(self._session_id)

    def __enter__(self) -> DataSession:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        try:
            self.close()
        except Exception:
            if exc_type is None:
                raise


# ---------------------------------------------------------------------------
# Pure-Python RVDT v2 DataClient
# ---------------------------------------------------------------------------


class DataClient:
    """Thread-safe binary `RVDT` v2 client talking directly to `rvisor-infra-data`."""

    def __init__(
        self,
        url: str | None = None,
        *,
        timeout: float = 30.0,
        pool_size: int = 32,
        client_name: str = "rvisor-python-sdk/0.1.0",
        max_retries: int = 3,
        retry_backoff: float = 0.02,
    ) -> None:
        resolved = resolve_data_url(url)
        self._endpoint = _parse_data_endpoint(resolved)
        self._timeout = _validate_timeout(timeout, "timeout")
        if isinstance(pool_size, bool) or int(pool_size) < 1:
            raise ConfigurationError("pool_size must be at least 1")
        self._pool_size = int(pool_size)
        self._client_name = str(client_name)
        if isinstance(max_retries, bool) or int(max_retries) < 0:
            raise ConfigurationError("max_retries must be >= 0")
        self._max_retries = int(max_retries)
        self._retry_backoff = max(0.0, float(retry_backoff))

        self._lock = threading.Lock()
        self._pool: list[_RvdtConnection] = []
        self._closed = False
        self._next_stream_id = 1
        self._last_hello: HelloInfo | None = None

    @property
    def url(self) -> str:
        return self._endpoint.canonical

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._closed

    @property
    def server_info(self) -> HelloInfo | None:
        """Last negotiated `HelloInfo` from the server (or None before first connect)."""
        with self._lock:
            return self._last_hello

    def close(self) -> None:
        """Close all idle pooled sockets and prevent further requests."""
        with self._lock:
            self._closed = True
            conns = list(self._pool)
            self._pool.clear()
        for conn in conns:
            conn.close()

    def __enter__(self) -> DataClient:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _alloc_stream_id(self) -> int:
        with self._lock:
            sid = self._next_stream_id
            self._next_stream_id += 1
            return sid

    def _send_and_recv_raw(
        self,
        sock: Any,
        *,
        opcode: int,
        flags: int,
        stream_id: int,
        payload: bytes,
        max_frame_bytes: int,
        req_timeout: float,
    ) -> tuple[int, int, int, bytes]:
        if len(payload) > max_frame_bytes:
            raise ValueError(
                f"RVDT payload length {len(payload)} exceeds max frame size {max_frame_bytes}"
            )
        header = HEADER_STRUCT.pack(
            DATA_FRAME_MAGIC,
            DATA_PROTO_VERSION,
            flags,
            opcode,
            0,  # status = 0 on requests
            stream_id,
            len(payload),
        )
        deadline = time.monotonic() + req_timeout
        sock.settimeout(req_timeout)
        sock.sendall(header + payload)

        raw_hdr = _recv_exact(sock, HEADER_SIZE, deadline=deadline)
        magic, version, resp_flags, resp_opcode, status, resp_stream_id, payload_len = (
            HEADER_STRUCT.unpack(raw_hdr)
        )
        if magic != DATA_FRAME_MAGIC:
            raise TransportError(f"invalid RVDT response magic {magic!r}")
        if not (MIN_DATA_PROTO_VERSION <= version <= DATA_PROTO_VERSION):
            raise TransportError(
                f"unsupported RVDT response version {version} "
                f"(supported {MIN_DATA_PROTO_VERSION}..={DATA_PROTO_VERSION})"
            )
        if (resp_flags & ~KNOWN_FLAGS_MASK) != 0:
            raise TransportError(f"unknown RVDT response flag bits: 0x{resp_flags:04x}")
        if (resp_flags & FLAG_RESPONSE) == 0:
            raise TransportError(
                f"RVDT response missing FLAG_RESPONSE (flags=0x{resp_flags:04x})"
            )
        if (resp_flags & FLAG_STREAM_END) == 0:
            raise TransportError(
                f"RVDT unary response missing FLAG_STREAM_END (flags=0x{resp_flags:04x})"
            )
        if payload_len > MAX_FRAME_PAYLOAD or payload_len > max_frame_bytes:
            raise TransportError(
                f"RVDT response payload_len {payload_len} exceeds limit {max_frame_bytes}"
            )
        shutdown_notice = status == StatusCode.DRAINING and resp_stream_id == 0
        if resp_stream_id != stream_id and not shutdown_notice:
            raise TransportError(
                f"RVDT stream_id mismatch: expected {stream_id}, got {resp_stream_id}"
            )
        if status == StatusCode.OK and resp_opcode != opcode:
            raise TransportError(
                f"RVDT opcode mismatch: expected 0x{opcode:04x}, got 0x{resp_opcode:04x}"
            )

        resp_payload = _recv_exact(sock, payload_len, deadline=deadline)
        return resp_flags, resp_opcode, status, resp_payload

    def _open_connection(self, timeout: float) -> _RvdtConnection:
        with self._lock:
            if self._closed:
                raise TransportError("RVDT data client is closed")

        sock: Any = None
        try:
            if self._endpoint.kind == "unix":
                assert self._endpoint.unix_path is not None
                sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                sock.settimeout(timeout)
                sock.connect(self._endpoint.unix_path)
            elif self._endpoint.kind == "file":
                assert self._endpoint.file_path is not None
                sock = _open_file_transport(self._endpoint.file_path, timeout=timeout)
            else:
                assert self._endpoint.host is not None and self._endpoint.port is not None
                sock = socket.create_connection(
                    (self._endpoint.host, self._endpoint.port),
                    timeout=timeout,
                )
                try:
                    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                except OSError:
                    pass

            # Mandatory Hello v1 handshake on stream_id = 0.
            w = BufWriter()
            w.write_u16(MIN_DATA_PROTO_VERSION)
            w.write_u16(DATA_PROTO_VERSION)
            w.write_str(self._client_name)
            _, _, status, payload = self._send_and_recv_raw(
                sock,
                opcode=Opcode.HELLO,
                flags=0,
                stream_id=0,
                payload=w.to_bytes(),
                max_frame_bytes=MAX_FRAME_PAYLOAD,
                req_timeout=timeout,
            )
            if status != StatusCode.OK:
                raise decode_status_error(status, payload)

            r = BufReader(payload)
            negotiated_ver = r.read_u16()
            region_id = r.read_u32()
            region_name = r.read_str()
            server_id = r.read_u64()
            max_frame_bytes = r.read_u32()
            r.ensure_eof("Hello response")
            if not (MIN_DATA_PROTO_VERSION <= negotiated_ver <= DATA_PROTO_VERSION):
                raise TransportError(
                    f"RVDT Hello negotiated unsupported version {negotiated_ver} "
                    f"(supported {MIN_DATA_PROTO_VERSION}..={DATA_PROTO_VERSION})"
                )
            hello = HelloInfo(
                negotiated_version=negotiated_ver,
                region_id=region_id,
                region_name=region_name,
                server_id=server_id,
                max_frame_bytes=max_frame_bytes,
            )
            with self._lock:
                self._last_hello = hello
            return _RvdtConnection(sock, hello)
        except DataError:
            if sock is not None:
                try:
                    sock.close()
                except OSError:
                    pass
            raise
        except TransportError:
            if sock is not None:
                try:
                    sock.close()
                except OSError:
                    pass
            raise
        except (OSError, EOFError) as exc:
            if sock is not None:
                try:
                    sock.close()
                except OSError:
                    pass
            raise TransportError(
                f"failed to connect to RVDT server {self.url}: {exc}"
            ) from exc

    def _acquire(
        self,
        *,
        timeout: float,
        force_fresh: bool = False,
    ) -> tuple[_RvdtConnection, bool]:
        if force_fresh:
            return self._open_connection(timeout), False
        while True:
            with self._lock:
                if self._closed:
                    raise TransportError("RVDT data client is closed")
                conn = self._pool.pop() if self._pool else None
            if conn is None:
                return self._open_connection(timeout), False
            if _socket_has_pending_eof(conn.sock):
                draining = _try_consume_idle_shutdown_notice(conn.sock)
                conn.close()
                if draining is not None:
                    self._discard_idle_pool()
                    raise draining
                continue
            return conn, True

    def _discard_idle_pool(self) -> None:
        with self._lock:
            conns = list(self._pool)
            self._pool.clear()
        for conn in conns:
            conn.close()

    def _release(self, conn: _RvdtConnection) -> None:
        with self._lock:
            if self._closed or len(self._pool) >= self._pool_size:
                close_now = True
            else:
                self._pool.append(conn)
                close_now = False
        if close_now:
            conn.close()

    def _call(
        self,
        opcode: Opcode,
        payload: bytes,
        *,
        flags: int = 0,
        stream_id: int | None = None,
        timeout: float | None = None,
        idempotent: bool = False,
    ) -> bytes:
        req_timeout = (
            self._timeout if timeout is None else _validate_timeout(timeout, "timeout")
        )
        sid = self._alloc_stream_id() if stream_id is None else int(stream_id)
        transient_retries = 0
        io_retries = 0
        force_fresh = False

        while True:
            try:
                conn, reused = self._acquire(
                    timeout=req_timeout,
                    force_fresh=force_fresh,
                )
            except DrainingError:
                if transient_retries < self._max_retries:
                    delay = min(self._retry_backoff * (2 ** transient_retries), 0.25)
                    transient_retries += 1
                    force_fresh = True
                    if delay > 0.0:
                        time.sleep(delay)
                    continue
                raise

            force_fresh = False
            try:
                _, _, status, resp_payload = self._send_and_recv_raw(
                    conn.sock,
                    opcode=int(opcode),
                    flags=flags,
                    stream_id=sid,
                    payload=payload,
                    max_frame_bytes=conn.max_frame_bytes,
                    req_timeout=req_timeout,
                )
            except (
                BrokenPipeError,
                ConnectionResetError,
                ConnectionAbortedError,
                EOFError,
            ) as exc:
                conn.close()
                if reused and idempotent and io_retries == 0:
                    io_retries += 1
                    force_fresh = True
                    continue
                raise TransportError(
                    f"RVDT opcode 0x{int(opcode):04x} failed on {self.url}: {exc}"
                ) from exc
            except DrainingError:
                conn.close()
                self._discard_idle_pool()
                if transient_retries < self._max_retries:
                    delay = min(self._retry_backoff * (2 ** transient_retries), 0.25)
                    transient_retries += 1
                    force_fresh = True
                    if delay > 0.0:
                        time.sleep(delay)
                    continue
                raise
            except (TransportError, DataError):
                conn.close()
                raise
            except OSError as exc:
                conn.close()
                raise TransportError(
                    f"RVDT opcode 0x{int(opcode):04x} failed on {self.url}: {exc}"
                ) from exc
            except BaseException:
                conn.close()
                raise

            if status != StatusCode.OK:
                try:
                    err = decode_status_error(status, resp_payload)
                except BaseException:
                    conn.close()
                    raise
                if isinstance(err, DrainingError):
                    conn.close()
                    self._discard_idle_pool()
                    if transient_retries < self._max_retries:
                        delay = min(self._retry_backoff * (2 ** transient_retries), 0.25)
                        transient_retries += 1
                        force_fresh = True
                        if delay > 0.0:
                            time.sleep(delay)
                        continue
                    raise err
                if isinstance(err, NotLeaderError):
                    self._release(conn)
                    if transient_retries < self._max_retries:
                        redirected = False
                        if err.leader_addr:
                            try:
                                new_ep = _parse_data_endpoint(err.leader_addr)
                                with self._lock:
                                    if new_ep.canonical != self._endpoint.canonical:
                                        self._endpoint = new_ep
                                        redirected = True
                                if redirected:
                                    self._discard_idle_pool()
                            except ConfigurationError:
                                pass
                        delay = 0.0 if redirected else min(self._retry_backoff * (2 ** transient_retries), 0.25)
                        transient_retries += 1
                        force_fresh = redirected
                        if delay > 0.0:
                            time.sleep(delay)
                        continue
                    raise err
                self._release(conn)
                raise err
            self._release(conn)
            return resp_payload

    def _timeout_for_wait_ms(self, wait_ms: int) -> float:
        if wait_ms <= 0:
            return self._timeout
        return max(self._timeout, (wait_ms / 1000.0) + 5.0)

    @staticmethod
    def _build_flags(*, durable: bool = False, stale_ok: bool = False) -> int:
        flags = 0
        if durable:
            flags |= FLAG_DURABLE
        if stale_ok:
            flags |= FLAG_STALE_OK
        return flags

    # -----------------------------------------------------------------------
    # Control / Session / Catalog (0x00xx)
    # -----------------------------------------------------------------------

    def ping(self, nonce: int = 0) -> PingInfo:
        """`0x0002` Ping."""
        w = BufWriter()
        w.write_u64(nonce)
        resp = self._call(Opcode.PING, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        out = PingInfo(nonce=r.read_u64(), server_time_ms=r.read_u64())
        r.ensure_eof("Ping response")
        return out

    def open_session(self, *, ttl_ms: int = 60_000, label: str = "") -> SessionInfo:
        """`0x0003` OpenSession."""
        w = BufWriter()
        w.write_u64(ttl_ms)
        w.write_str(label)
        resp = self._call(Opcode.OPEN_SESSION, w.to_bytes())
        r = BufReader(resp)
        out = SessionInfo(session_id=r.read_u64(), expires_at_ms=r.read_u64())
        r.ensure_eof("OpenSession response")
        return out

    def heartbeat_session(self, session_id: int, *, ttl_ms: int = 60_000) -> int:
        """`0x0004` HeartbeatSession -> `expires_at_ms`."""
        w = BufWriter()
        w.write_u64(session_id)
        w.write_u64(ttl_ms)
        resp = self._call(Opcode.HEARTBEAT_SESSION, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        expires_at_ms = r.read_u64()
        r.ensure_eof("HeartbeatSession response")
        return expires_at_ms

    def close_session(self, session_id: int) -> int:
        """`0x0005` CloseSession -> `reaped_objects`."""
        w = BufWriter()
        w.write_u64(session_id)
        resp = self._call(Opcode.CLOSE_SESSION, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        reaped = r.read_u32()
        r.ensure_eof("CloseSession response")
        return reaped

    def session(
        self,
        *,
        ttl_ms: int = 60_000,
        label: str = "",
        auto_heartbeat: bool = True,
    ) -> DataSession:
        """Create a managed `DataSession` context manager."""
        return DataSession(
            self,
            ttl_ms=ttl_ms,
            label=label,
            auto_heartbeat=auto_heartbeat,
        )

    def create_or_open_object(
        self,
        kind: ObjectKind,
        *,
        namespace: str = "default",
        name: str = "",
        session_id: int = 0,
        consistency: Consistency | str = Consistency.REGIONAL,
        durable_default: bool = False,
        capacity: int = 0,
        max_bytes: int = 0,
        ttl_ms: int = 0,
        obj_flags: int = 0,
        min_val: int | None = None,
        max_val: int | None = None,
        home_region: str = "",
    ) -> ObjectDescriptor:
        """`0x0006` CreateOrOpenObject."""
        cons = Consistency.coerce(consistency)
        w = BufWriter()
        w.write_u8(int(kind))
        w.write_str(namespace)
        w.write_str(name)
        w.write_u64(session_id)
        w.write_u8(int(cons))
        w.write_u8(1 if durable_default else 0)
        w.write_u64(capacity)
        w.write_u64(max_bytes)
        w.write_u64(ttl_ms)
        w.write_u32(obj_flags)
        w.write_opt_i64(min_val)
        w.write_opt_i64(max_val)
        w.write_str(home_region)
        resp = self._call(
            Opcode.CREATE_OR_OPEN_OBJECT,
            w.to_bytes(),
            idempotent=bool(name),
        )
        r = BufReader(resp)
        object_id = r.read_u64()
        created = r.read_u8() != 0
        raw_kind = r.read_u8()
        raw_cons = r.read_u8()
        try:
            resp_kind = ObjectKind(raw_kind)
            resp_cons = Consistency(raw_cons)
        except ValueError as exc:
            raise TransportError(f"invalid enum value in CreateOrOpenObject response: {exc}") from exc
        read_token = r.read_u128()
        write_token = r.read_u128()
        r.ensure_eof("CreateOrOpenObject response")
        return ObjectDescriptor(
            object_id=object_id,
            created=created,
            kind=resp_kind,
            consistency=resp_cons,
            read_token=read_token,
            write_token=write_token,
        )

    def delete_object(self, object_id: int) -> bool:
        """`0x0007` DeleteObject -> `deleted`."""
        w = BufWriter()
        w.write_u64(object_id)
        resp = self._call(Opcode.DELETE_OBJECT, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        deleted = r.read_u8() != 0
        r.ensure_eof("DeleteObject response")
        return deleted

    def list_objects(
        self,
        *,
        namespace: str = "",
        kind_filter: ObjectKind | int = 0,
    ) -> list[ListedObject]:
        """`0x0008` ListObjects."""
        w = BufWriter()
        w.write_str(namespace)
        w.write_u8(int(kind_filter))
        resp = self._call(Opcode.LIST_OBJECTS, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        count = r.read_u32()
        out: list[ListedObject] = []
        for _ in range(count):
            obj_id = r.read_u64()
            raw_kind = r.read_u8()
            ephemeral = r.read_u8() != 0
            raw_cons = r.read_u8()
            ns = r.read_str()
            nm = r.read_str()
            try:
                obj_kind = ObjectKind(raw_kind)
                obj_cons = Consistency(raw_cons)
            except ValueError as exc:
                raise TransportError(f"invalid enum value in ListObjects response: {exc}") from exc
            out.append(
                ListedObject(
                    object_id=obj_id,
                    kind=obj_kind,
                    ephemeral=ephemeral,
                    consistency=obj_cons,
                    namespace=ns,
                    name=nm,
                )
            )
        r.ensure_eof("ListObjects response")
        return out

    def cancel_stream(self, target_stream_id: int) -> bool:
        """`0x0009` CancelStream."""
        w = BufWriter()
        w.write_u64(target_stream_id)
        resp = self._call(
            Opcode.CANCEL_STREAM,
            w.to_bytes(),
            flags=FLAG_CANCEL,
            idempotent=True,
        )
        r = BufReader(resp)
        cancelled = r.read_u8() != 0
        r.ensure_eof("CancelStream response")
        return cancelled

    # -----------------------------------------------------------------------
    # Ring (0x01xx)
    # -----------------------------------------------------------------------

    def ring_append(
        self,
        object_id: int,
        items: Sequence[bytes | bytearray | memoryview],
        *,
        durable: bool = False,
    ) -> RingAppendResult:
        """`0x0101` RingAppend."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u32(len(items))
        for item in items:
            w.write_bytes(item)
        resp = self._call(
            Opcode.RING_APPEND,
            w.to_bytes(),
            flags=self._build_flags(durable=durable),
        )
        r = BufReader(resp)
        out = RingAppendResult(
            first_seq=r.read_u64(),
            last_seq=r.read_u64(),
            tail_seq=r.read_u64(),
        )
        r.ensure_eof("RingAppend response")
        return out

    def ring_fetch(
        self,
        object_id: int,
        reader_id: str,
        *,
        from_seq: int = RING_FROM_CURSOR,
        max_items: int = 0,
        max_bytes: int = 0,
        wait_ms: int = 0,
    ) -> _RingFetchResult:
        """`0x0102` RingFetch."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_str(reader_id)
        w.write_u64(from_seq)
        w.write_u32(max_items)
        w.write_u32(max_bytes)
        w.write_u32(wait_ms)
        resp = self._call(
            Opcode.RING_FETCH,
            w.to_bytes(),
            timeout=self._timeout_for_wait_ms(wait_ms),
        )
        r = BufReader(resp)
        next_seq = r.read_u64()
        tail_seq = r.read_u64()
        count = r.read_u32()
        entries: list[tuple[int, bytes]] = []
        for _ in range(count):
            seq = r.read_u64()
            payload = r.read_bytes()
            entries.append((seq, payload))
        r.ensure_eof("RingFetch response")
        return _RingFetchResult(next_seq=next_seq, tail_seq=tail_seq, entries=entries)

    def ring_seek(
        self,
        object_id: int,
        reader_id: str,
        target_seq: int,
    ) -> RingSeekResult:
        """`0x0103` RingSeek."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_str(reader_id)
        w.write_u64(target_seq)
        resp = self._call(Opcode.RING_SEEK, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        out = RingSeekResult(
            new_cursor=r.read_u64(),
            earliest_seq=r.read_u64(),
            tail_seq=r.read_u64(),
        )
        r.ensure_eof("RingSeek response")
        return out

    def ring_stats(self, object_id: int) -> RingStats:
        """`0x0104` RingStats."""
        w = BufWriter()
        w.write_u64(object_id)
        resp = self._call(Opcode.RING_STATS, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        out = RingStats(
            earliest_seq=r.read_u64(),
            tail_seq=r.read_u64(),
            length=r.read_u64(),
            total_bytes=r.read_u64(),
            capacity=r.read_u64(),
        )
        r.ensure_eof("RingStats response")
        return out

    # -----------------------------------------------------------------------
    # Queue (0x02xx)
    # -----------------------------------------------------------------------

    def queue_put(
        self,
        object_id: int,
        items: Sequence[bytes | bytearray | memoryview],
        *,
        max_wait_ms: int = 0,
        durable: bool = False,
    ) -> QueuePutResult:
        """`0x0201` QueuePut."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u64(max_wait_ms)
        w.write_u32(len(items))
        for item in items:
            w.write_bytes(item)
        resp = self._call(
            Opcode.QUEUE_PUT,
            w.to_bytes(),
            flags=self._build_flags(durable=durable),
        )
        r = BufReader(resp)
        out = QueuePutResult(
            first_seq=r.read_u64(),
            last_seq=r.read_u64(),
            backlog=r.read_u64(),
        )
        r.ensure_eof("QueuePut response")
        return out

    def queue_get(
        self,
        object_id: int,
        consumer_id: str,
        *,
        max_items: int = 1,
        wait_ms: int = 0,
        visibility_timeout_ms: int = 0,
        auto_ack: bool = False,
    ) -> list[_QueueDelivery]:
        """`0x0202` QueueGet."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_str(consumer_id)
        w.write_u32(max_items)
        w.write_u32(wait_ms)
        w.write_u64(visibility_timeout_ms)
        w.write_u8(1 if auto_ack else 0)
        resp = self._call(
            Opcode.QUEUE_GET,
            w.to_bytes(),
            timeout=self._timeout_for_wait_ms(wait_ms),
        )
        r = BufReader(resp)
        count = r.read_u32()
        out: list[_QueueDelivery] = []
        for _ in range(count):
            out.append(
                _QueueDelivery(
                    delivery_id=r.read_u64(),
                    seq=r.read_u64(),
                    attempts=r.read_u32(),
                    payload=r.read_bytes(),
                )
            )
        r.ensure_eof("QueueGet response")
        return out

    def queue_ack(self, object_id: int, delivery_ids: Sequence[int]) -> int:
        """`0x0203` QueueAck -> `acked`."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u32(len(delivery_ids))
        for did in delivery_ids:
            w.write_u64(did)
        resp = self._call(Opcode.QUEUE_ACK, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        acked = r.read_u32()
        r.ensure_eof("QueueAck response")
        return acked

    def queue_nack(self, object_id: int, delivery_ids: Sequence[int]) -> int:
        """`0x0204` QueueNack -> `requeued`."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u32(len(delivery_ids))
        for did in delivery_ids:
            w.write_u64(did)
        resp = self._call(Opcode.QUEUE_NACK, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        requeued = r.read_u32()
        r.ensure_eof("QueueNack response")
        return requeued

    def queue_stats(self, object_id: int) -> QueueStats:
        """`0x0206` QueueStats."""
        w = BufWriter()
        w.write_u64(object_id)
        resp = self._call(Opcode.QUEUE_STATS, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        out = QueueStats(
            queued=r.read_u64(),
            in_flight=r.read_u64(),
            total_enqueued=r.read_u64(),
            total_acked=r.read_u64(),
            total_redelivered=r.read_u64(),
            single_reader=r.read_u8() != 0,
            oldest_queued_age_ms=r.read_opt_u64(),
            total_expired=r.read_u64(),
        )
        r.ensure_eof("QueueStats response")
        return out

    # -----------------------------------------------------------------------
    # Dict (0x03xx)
    # -----------------------------------------------------------------------

    def dict_get(
        self,
        object_id: int,
        keys: Sequence[bytes | bytearray | memoryview],
        *,
        stale_ok: bool = False,
    ) -> list[_DictEntryRaw]:
        """`0x0301` DictGet."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u32(len(keys))
        for k in keys:
            w.write_bytes(k)
        resp = self._call(
            Opcode.DICT_GET,
            w.to_bytes(),
            flags=self._build_flags(stale_ok=stale_ok),
            idempotent=True,
        )
        r = BufReader(resp)
        count = r.read_u32()
        out: list[_DictEntryRaw] = []
        for _ in range(count):
            present = r.read_u8()
            if present == 1:
                ver = r.read_u64()
                val = r.read_bytes()
                out.append(_DictEntryRaw(present=True, version=ver, value=val))
            elif present == 0:
                out.append(_DictEntryRaw(present=False))
            else:
                raise TransportError(f"invalid DictGet present byte {present}")
        r.ensure_eof("DictGet response")
        return out

    def dict_put(
        self,
        object_id: int,
        items: Sequence[tuple[bytes | bytearray | memoryview, bytes | bytearray | memoryview]],
        *,
        durable: bool = False,
    ) -> _DictPutResult:
        """`0x0302` DictPut."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u32(len(items))
        for k, v in items:
            w.write_bytes(k)
            w.write_bytes(v)
        resp = self._call(
            Opcode.DICT_PUT,
            w.to_bytes(),
            flags=self._build_flags(durable=durable),
        )
        r = BufReader(resp)
        out = _DictPutResult(version=r.read_u64(), written=r.read_u32())
        r.ensure_eof("DictPut response")
        return out

    def dict_delete(
        self,
        object_id: int,
        keys: Sequence[bytes | bytearray | memoryview],
        *,
        durable: bool = False,
    ) -> _DictDeleteResult:
        """`0x0303` DictDelete."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u32(len(keys))
        for k in keys:
            w.write_bytes(k)
        resp = self._call(
            Opcode.DICT_DELETE,
            w.to_bytes(),
            flags=self._build_flags(durable=durable),
        )
        r = BufReader(resp)
        out = _DictDeleteResult(deleted=r.read_u32(), version=r.read_u64())
        r.ensure_eof("DictDelete response")
        return out

    def dict_cas(
        self,
        object_id: int,
        key: bytes | bytearray | memoryview,
        expected: bytes | bytearray | memoryview | None,
        new_value: bytes | bytearray | memoryview | None,
        *,
        durable: bool = False,
    ) -> _DictCasResult:
        """`0x0304` DictCas."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_bytes(key)
        w.write_opt_bytes(expected)
        w.write_opt_bytes(new_value)
        resp = self._call(
            Opcode.DICT_CAS,
            w.to_bytes(),
            flags=self._build_flags(durable=durable),
        )
        r = BufReader(resp)
        out = _DictCasResult(
            swapped=r.read_u8() != 0,
            version=r.read_u64(),
            current=r.read_opt_bytes(),
        )
        r.ensure_eof("DictCas response")
        return out

    def dict_keys(
        self,
        object_id: int,
        *,
        prefix: bytes | bytearray | memoryview = b"",
        cursor: int = 0,
        limit: int = 1000,
    ) -> DictKeysPage:
        """`0x0305` DictKeys."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_bytes(prefix)
        w.write_u64(cursor)
        w.write_u32(limit)
        resp = self._call(Opcode.DICT_KEYS, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        next_cursor = r.read_u64()
        done = r.read_u8() != 0
        total_len = r.read_u64()
        count = r.read_u32()
        keys = [r.read_bytes() for _ in range(count)]
        r.ensure_eof("DictKeys response")
        return DictKeysPage(
            next_cursor=next_cursor,
            done=done,
            total_len=total_len,
            keys=keys,
        )

    def dict_tx(
        self,
        object_id: int,
        read_checks: Sequence[tuple[bytes | bytearray | memoryview, int]],
        writes: Sequence[
            tuple[int, bytes | bytearray | memoryview, bytes | bytearray | memoryview | None]
        ],
        *,
        durable: bool = False,
    ) -> _DictTxResult:
        """`0x0306` DictTx."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u32(len(read_checks))
        for key, expected_version in read_checks:
            w.write_bytes(key)
            w.write_u64(expected_version)
        w.write_u32(len(writes))
        for op, key, value in writes:
            if op == DICT_TX_OP_PUT:
                if value is None:
                    raise ValueError("DictTx PUT operation requires a non-None bytes value")
                w.write_u8(DICT_TX_OP_PUT)
                w.write_bytes(key)
                w.write_bytes(value)
            elif op == DICT_TX_OP_DELETE:
                w.write_u8(DICT_TX_OP_DELETE)
                w.write_bytes(key)
            else:
                raise ValueError(f"invalid DictTx op {op!r} (expected 1=put or 2=del)")
        resp = self._call(
            Opcode.DICT_TX,
            w.to_bytes(),
            flags=self._build_flags(durable=durable),
        )
        r = BufReader(resp)
        out = _DictTxResult(committed=r.read_u8() != 0, new_version=r.read_u64())
        r.ensure_eof("DictTx response")
        return out

    def dict_len(self, object_id: int) -> int:
        """`0x0307` DictLen."""
        w = BufWriter()
        w.write_u64(object_id)
        resp = self._call(Opcode.DICT_LEN, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        length = r.read_u64()
        r.ensure_eof("DictLen response")
        return length

    def dict_clear(self, object_id: int, *, durable: bool = False) -> _DictClearResult:
        """`0x0308` DictClear."""
        w = BufWriter()
        w.write_u64(object_id)
        resp = self._call(
            Opcode.DICT_CLEAR,
            w.to_bytes(),
            flags=self._build_flags(durable=durable),
        )
        r = BufReader(resp)
        out = _DictClearResult(cleared=r.read_u64(), version=r.read_u64())
        r.ensure_eof("DictClear response")
        return out

    # -----------------------------------------------------------------------
    # Counter (0x04xx)
    # -----------------------------------------------------------------------

    def counter_add(
        self,
        object_id: int,
        delta: int,
        *,
        durable: bool = False,
    ) -> int:
        """`0x0401` CounterAdd."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_i64(delta)
        resp = self._call(
            Opcode.COUNTER_ADD,
            w.to_bytes(),
            flags=self._build_flags(durable=durable),
        )
        r = BufReader(resp)
        val = r.read_i64()
        r.ensure_eof("CounterAdd response")
        return val

    def counter_get(self, object_id: int, *, stale_ok: bool = False) -> int:
        """`0x0402` CounterGet."""
        w = BufWriter()
        w.write_u64(object_id)
        resp = self._call(
            Opcode.COUNTER_GET,
            w.to_bytes(),
            flags=self._build_flags(stale_ok=stale_ok),
            idempotent=True,
        )
        r = BufReader(resp)
        val = r.read_i64()
        r.ensure_eof("CounterGet response")
        return val

    def counter_set(
        self,
        object_id: int,
        value: int,
        *,
        durable: bool = False,
    ) -> _CounterSetResult:
        """`0x0403` CounterSet."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_i64(value)
        resp = self._call(
            Opcode.COUNTER_SET,
            w.to_bytes(),
            flags=self._build_flags(durable=durable),
        )
        r = BufReader(resp)
        out = _CounterSetResult(prev_value=r.read_i64(), value=r.read_i64())
        r.ensure_eof("CounterSet response")
        return out

    def counter_cas(
        self,
        object_id: int,
        expected: int,
        new_value: int,
        *,
        durable: bool = False,
    ) -> _CounterCasResult:
        """`0x0404` CounterCas."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_i64(expected)
        w.write_i64(new_value)
        resp = self._call(
            Opcode.COUNTER_CAS,
            w.to_bytes(),
            flags=self._build_flags(durable=durable),
        )
        r = BufReader(resp)
        out = _CounterCasResult(swapped=r.read_u8() != 0, current_value=r.read_i64())
        r.ensure_eof("CounterCas response")
        return out

    # -----------------------------------------------------------------------
    # Lock / RLock / RWLock (0x05xx)
    # -----------------------------------------------------------------------

    def lock_acquire(
        self,
        object_id: int,
        holder_id: str,
        mode: LockMode | int,
        *,
        ttl_ms: int = 0,
        wait_ms: int = 0,
    ) -> _LockAcquireResult:
        """`0x0501` LockAcquire."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_str(holder_id)
        w.write_u8(int(mode))
        w.write_u64(ttl_ms)
        w.write_u32(wait_ms)
        resp = self._call(
            Opcode.LOCK_ACQUIRE,
            w.to_bytes(),
            timeout=self._timeout_for_wait_ms(wait_ms),
        )
        r = BufReader(resp)
        out = _LockAcquireResult(
            fencing_token=r.read_u64(),
            expires_at_ms=r.read_u64(),
            reentrant_depth=r.read_u32(),
        )
        r.ensure_eof("LockAcquire response")
        return out

    def lock_release(
        self,
        object_id: int,
        holder_id: str,
        fencing_token: int,
    ) -> int:
        """`0x0502` LockRelease -> `remaining_depth`."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_str(holder_id)
        w.write_u64(fencing_token)
        resp = self._call(Opcode.LOCK_RELEASE, w.to_bytes())
        r = BufReader(resp)
        rem = r.read_u32()
        r.ensure_eof("LockRelease response")
        return rem

    def lock_renew(
        self,
        object_id: int,
        holder_id: str,
        fencing_token: int,
        *,
        ttl_ms: int = 0,
    ) -> _LockRenewResult:
        """`0x0503` LockRenew."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_str(holder_id)
        w.write_u64(fencing_token)
        w.write_u64(ttl_ms)
        resp = self._call(Opcode.LOCK_RENEW, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        out = _LockRenewResult(
            fencing_token=r.read_u64(),
            expires_at_ms=r.read_u64(),
        )
        r.ensure_eof("LockRenew response")
        return out

    def lock_check(
        self,
        object_id: int,
        holder_id: str,
        fencing_token: int,
    ) -> _LockCheckResult:
        """`0x0504` LockCheck."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_str(holder_id)
        w.write_u64(fencing_token)
        resp = self._call(Opcode.LOCK_CHECK, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        out = _LockCheckResult(
            fencing_token=r.read_u64(),
            expires_at_ms=r.read_u64(),
            reentrant_depth=r.read_u32(),
            recall_pending=r.read_u8() != 0,
        )
        r.ensure_eof("LockCheck response")
        return out

    # -----------------------------------------------------------------------
    # Future (0x06xx)
    # -----------------------------------------------------------------------

    def future_resolve(
        self,
        object_id: int,
        write_token: int,
        payload: bytes | bytearray | memoryview,
        *,
        is_error: bool = False,
        error_code: int = 0,
    ) -> int:
        """`0x0601` FutureResolve -> `resolved_at_ms`."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u128(write_token)
        w.write_u8(1 if is_error else 0)
        w.write_u32(error_code)
        w.write_bytes(payload)
        resp = self._call(Opcode.FUTURE_RESOLVE, w.to_bytes())
        r = BufReader(resp)
        resolved_at_ms = r.read_u64()
        r.ensure_eof("FutureResolve response")
        return resolved_at_ms

    def future_await(
        self,
        object_id: int,
        read_token: int,
        *,
        wait_ms: int = 0,
    ) -> _FutureAwaitResult:
        """`0x0602` FutureAwait."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u128(read_token)
        w.write_u32(wait_ms)
        resp = self._call(
            Opcode.FUTURE_AWAIT,
            w.to_bytes(),
            timeout=self._timeout_for_wait_ms(wait_ms),
            idempotent=True,
        )
        r = BufReader(resp)
        out = _FutureAwaitResult(
            resolved=r.read_u8() != 0,
            is_error=r.read_u8() != 0,
            error_code=r.read_u32(),
            payload=r.read_bytes(),
        )
        r.ensure_eof("FutureAwait response")
        return out

    def future_subscribe(
        self,
        object_id: int,
        read_token: int,
        subscriber_id: str,
        *,
        wait_ms: int = 0,
    ) -> _FutureNotificationResult:
        """`0x0603` FutureSubscribe."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u128(read_token)
        w.write_str(subscriber_id)
        w.write_u32(wait_ms)
        resp = self._call(
            Opcode.FUTURE_SUBSCRIBE,
            w.to_bytes(),
            timeout=self._timeout_for_wait_ms(wait_ms),
            idempotent=True,
        )
        r = BufReader(resp)
        out = _FutureNotificationResult(
            delivered=r.read_u8() != 0,
            delivery_id=r.read_u64(),
            is_error=r.read_u8() != 0,
            error_code=r.read_u32(),
            payload=r.read_bytes(),
        )
        r.ensure_eof("FutureSubscribe response")
        return out

    def future_ack_notification(self, object_id: int, delivery_id: int) -> bool:
        """`0x0604` FutureAckNotification -> `acked`."""
        w = BufWriter()
        w.write_u64(object_id)
        w.write_u64(delivery_id)
        resp = self._call(Opcode.FUTURE_ACK_NOTIFICATION, w.to_bytes(), idempotent=True)
        r = BufReader(resp)
        acked = r.read_u8() != 0
        r.ensure_eof("FutureAckNotification response")
        return acked


# ---------------------------------------------------------------------------
# Native Cancellable `asyncio` RVDT v2 Future Awaiter (Zero Threads)
# ---------------------------------------------------------------------------


class _AsyncFdStream:
    """Zero-thread `asyncio` reader/writer over a non-blocking `_FdTransport`."""

    __slots__ = ("_loop", "_fd_transport", "_read_buf", "_write_buf", "transport")

    def __init__(self, loop: Any, fd_transport: _FdTransport) -> None:
        self._loop = loop
        self._fd_transport = fd_transport
        self._read_buf = bytearray()
        self._write_buf = bytearray()
        self.transport: Any = None

    async def _wait_readable(self, fd: int) -> None:
        fut = self._loop.create_future()

        def _on_readable() -> None:
            if not fut.done():
                fut.set_result(None)

        self._loop.add_reader(fd, _on_readable)
        try:
            await fut
        finally:
            try:
                self._loop.remove_reader(fd)
            except Exception:
                pass

    async def _wait_writable(self, fd: int) -> None:
        fut = self._loop.create_future()

        def _on_writable() -> None:
            if not fut.done():
                fut.set_result(None)

        self._loop.add_writer(fd, _on_writable)
        try:
            await fut
        finally:
            try:
                self._loop.remove_writer(fd)
            except Exception:
                pass

    async def readexactly(self, n: int) -> bytes:
        import asyncio

        if n == 0:
            return b""
        while len(self._read_buf) < n:
            fd = self._fd_transport.fileno()
            if fd < 0:
                raise asyncio.IncompleteReadError(bytes(self._read_buf), n)
            try:
                chunk = os.read(fd, max(4096, n - len(self._read_buf)))
            except InterruptedError:
                continue
            except BlockingIOError:
                await self._wait_readable(fd)
                continue
            if not chunk:
                raise asyncio.IncompleteReadError(bytes(self._read_buf), n)
            self._read_buf.extend(chunk)
        out = bytes(self._read_buf[:n])
        del self._read_buf[:n]
        return out

    def write(self, data: bytes) -> None:
        self._write_buf.extend(data)

    async def drain(self) -> None:
        while self._write_buf:
            fd = self._fd_transport.fileno()
            if fd < 0:
                raise OSError(errno.EBADF, "Bad file descriptor")
            try:
                n = os.write(fd, self._write_buf)
            except InterruptedError:
                continue
            except BlockingIOError:
                await self._wait_writable(fd)
                continue
            if n == 0:
                raise BrokenPipeError("short write (0 bytes) on file transport")
            del self._write_buf[:n]

    def close(self) -> None:
        fd = self._fd_transport.fileno()
        if fd >= 0:
            try:
                self._loop.remove_reader(fd)
            except Exception:
                pass
            try:
                self._loop.remove_writer(fd)
            except Exception:
                pass
        self._fd_transport.close()

    async def wait_closed(self) -> None:
        pass


async def _async_send_and_recv_raw(
    reader: Any,
    writer: Any,
    *,
    opcode: int,
    flags: int,
    stream_id: int,
    payload: bytes,
    max_frame_bytes: int,
) -> tuple[int, int, int, bytes]:
    if len(payload) > max_frame_bytes:
        raise ValueError(
            f"RVDT payload length {len(payload)} exceeds max frame size {max_frame_bytes}"
        )
    header = HEADER_STRUCT.pack(
        DATA_FRAME_MAGIC,
        DATA_PROTO_VERSION,
        flags,
        opcode,
        0,
        stream_id,
        len(payload),
    )
    writer.write(header + payload)
    await writer.drain()

    raw_hdr = await reader.readexactly(HEADER_SIZE)
    magic, version, resp_flags, resp_opcode, status, resp_stream_id, payload_len = (
        HEADER_STRUCT.unpack(raw_hdr)
    )
    if magic != DATA_FRAME_MAGIC:
        raise TransportError(f"invalid RVDT response magic {magic!r}")
    if not (MIN_DATA_PROTO_VERSION <= version <= DATA_PROTO_VERSION):
        raise TransportError(
            f"unsupported RVDT response version {version} "
            f"(supported {MIN_DATA_PROTO_VERSION}..={DATA_PROTO_VERSION})"
        )
    if (resp_flags & ~KNOWN_FLAGS_MASK) != 0:
        raise TransportError(f"unknown RVDT response flag bits: 0x{resp_flags:04x}")
    if (resp_flags & FLAG_RESPONSE) == 0:
        raise TransportError(
            f"RVDT response missing FLAG_RESPONSE (flags=0x{resp_flags:04x})"
        )
    if (resp_flags & FLAG_STREAM_END) == 0:
        raise TransportError(
            f"RVDT unary response missing FLAG_STREAM_END (flags=0x{resp_flags:04x})"
        )
    if payload_len > MAX_FRAME_PAYLOAD or payload_len > max_frame_bytes:
        raise TransportError(
            f"RVDT response payload_len {payload_len} exceeds limit {max_frame_bytes}"
        )
    shutdown_notice = status == StatusCode.DRAINING and resp_stream_id == 0
    if resp_stream_id != stream_id and not shutdown_notice:
        raise TransportError(
            f"RVDT stream_id mismatch: expected {stream_id}, got {resp_stream_id}"
        )
    if status == StatusCode.OK and resp_opcode != opcode:
        raise TransportError(
            f"RVDT opcode mismatch: expected 0x{opcode:04x}, got 0x{resp_opcode:04x}"
        )

    resp_payload = await reader.readexactly(payload_len) if payload_len > 0 else b""
    return resp_flags, resp_opcode, status, resp_payload


async def async_future_await(
    endpoint: _DataEndpoint,
    object_id: int,
    read_token: int,
    *,
    timeout: float | None = 30.0,
    client_name: str = "rvisor-python-sdk/0.1.0",
    io_timeout: float = 30.0,
) -> _FutureAwaitResult:
    """Await an RVDT v2 Future over a native non-blocking `asyncio` stream.

    Uses zero worker threads and immediately aborts/closes its socket on
    `asyncio.CancelledError` (such as `asyncio.wait_for(...)` cancellation).
    """
    import asyncio

    non_blocking = False
    deadline: float | None = None
    if timeout is not None:
        if isinstance(timeout, bool):
            raise ValueError(f"timeout must be a finite number, got {timeout!r}")
        secs = float(timeout)
        if not math.isfinite(secs) or secs < 0.0:
            raise ValueError(f"timeout must be finite and >= 0, got {timeout!r}")
        if secs == 0.0:
            non_blocking = True
        else:
            total_ms = max(1, int(round(secs * 1000.0)))
            deadline = time.monotonic() + (total_ms / 1000.0)

    writer: Any = None
    cancelled = False
    try:
        try:
            if endpoint.kind == "unix":
                assert endpoint.unix_path is not None
                reader, writer = await asyncio.wait_for(
                    asyncio.open_unix_connection(endpoint.unix_path),
                    timeout=io_timeout,
                )
            elif endpoint.kind == "file":
                assert endpoint.file_path is not None
                loop = asyncio.get_running_loop()
                fd_transport = _open_file_transport(endpoint.file_path, timeout=io_timeout)
                stream = _AsyncFdStream(loop, fd_transport)
                reader = stream
                writer = stream
            else:
                assert endpoint.host is not None and endpoint.port is not None
                reader, writer = await asyncio.wait_for(
                    asyncio.open_connection(endpoint.host, endpoint.port),
                    timeout=io_timeout,
                )
                sock = writer.get_extra_info("socket")
                if sock is not None:
                    try:
                        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    except OSError:
                        pass

            # Mandatory Hello v1 handshake on stream_id = 0.
            hw = BufWriter()
            hw.write_u16(MIN_DATA_PROTO_VERSION)
            hw.write_u16(DATA_PROTO_VERSION)
            hw.write_str(client_name)
            _, _, h_status, h_payload = await asyncio.wait_for(
                _async_send_and_recv_raw(
                    reader,
                    writer,
                    opcode=int(Opcode.HELLO),
                    flags=0,
                    stream_id=0,
                    payload=hw.to_bytes(),
                    max_frame_bytes=MAX_FRAME_PAYLOAD,
                ),
                timeout=io_timeout,
            )
            if h_status != StatusCode.OK:
                raise decode_status_error(h_status, h_payload)
            hr = BufReader(h_payload)
            negotiated_ver = hr.read_u16()
            _region_id = hr.read_u32()
            _region_name = hr.read_str()
            _server_id = hr.read_u64()
            srv_max_frame = hr.read_u32()
            hr.ensure_eof("Hello response")
            if not (MIN_DATA_PROTO_VERSION <= negotiated_ver <= DATA_PROTO_VERSION):
                raise TransportError(
                    f"RVDT Hello negotiated unsupported version {negotiated_ver} "
                    f"(supported {MIN_DATA_PROTO_VERSION}..={DATA_PROTO_VERSION})"
                )
            max_frame_bytes = min(
                MAX_FRAME_PAYLOAD,
                srv_max_frame if srv_max_frame > 0 else MAX_FRAME_PAYLOAD,
            )

            stream_id = 1
            while True:
                if non_blocking:
                    chunk_ms = 0
                elif deadline is None:
                    chunk_ms = MAX_LONG_POLL_WAIT_MS
                else:
                    rem_s = deadline - time.monotonic()
                    if rem_s <= 0.0:
                        raise RvisorTimeoutError(
                            f"timed out after {timeout}s waiting for future {object_id}"
                        )
                    chunk_ms = min(
                        MAX_LONG_POLL_WAIT_MS,
                        max(1, int(math.ceil(rem_s * 1000.0))),
                    )

                rpc_timeout = (
                    max(io_timeout, (chunk_ms / 1000.0) + 5.0)
                    if chunk_ms > 0
                    else io_timeout
                )
                aw = BufWriter()
                aw.write_u64(object_id)
                aw.write_u128(read_token)
                aw.write_u32(chunk_ms)
                _, _, status, resp_payload = await asyncio.wait_for(
                    _async_send_and_recv_raw(
                        reader,
                        writer,
                        opcode=int(Opcode.FUTURE_AWAIT),
                        flags=0,
                        stream_id=stream_id,
                        payload=aw.to_bytes(),
                        max_frame_bytes=max_frame_bytes,
                    ),
                    timeout=rpc_timeout,
                )
                stream_id += 1
                if status != StatusCode.OK:
                    raise decode_status_error(status, resp_payload)
                r = BufReader(resp_payload)
                res = _FutureAwaitResult(
                    resolved=r.read_u8() != 0,
                    is_error=r.read_u8() != 0,
                    error_code=r.read_u32(),
                    payload=r.read_bytes(),
                )
                r.ensure_eof("FutureAwait response")
                if res.resolved:
                    return res
                if non_blocking:
                    raise RvisorTimeoutError(f"future {object_id} is not yet resolved")
                if deadline is not None and time.monotonic() >= deadline:
                    raise RvisorTimeoutError(
                        f"timed out after {timeout}s waiting for future {object_id}"
                    )
        except asyncio.CancelledError:
            cancelled = True
            raise
        except RvisorTimeoutError:
            raise
        except asyncio.TimeoutError as exc:
            raise TransportError(
                f"RVDT async FutureAwait I/O timed out on {endpoint.canonical}"
            ) from exc
        except (asyncio.IncompleteReadError, OSError) as exc:
            raise TransportError(
                f"RVDT async FutureAwait failed on {endpoint.canonical}: {exc}"
            ) from exc
    finally:
        if writer is not None:
            if cancelled:
                transport = writer.transport
                if transport is not None:
                    transport.abort()
                else:
                    writer.close()
            else:
                try:
                    writer.close()
                    await writer.wait_closed()
                except Exception:
                    pass
