"""RVGI, NVIDIA ABI, ELF64, Warden control socket, and blob store helpers for GPU E2E."""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
import os
import platform
import select
import signal
import socket
import struct
import subprocess
import time
from typing import Any, Callable

_REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))

# RVGI wire protocol constants (crates/rvisor-warden-gpuio/src/protocol.rs)
BROKER_MAGIC = b"RVGI"
PROTOCOL_VERSION = 6
HEADER_FMT = "<4sHHIIQ"
HEADER_LEN = struct.calcsize(HEADER_FMT)
assert HEADER_LEN == 24

FLAG_HAS_ONE_FD = 1 << 0
FLAG_HAS_TWO_FDS = 1 << 1

MSG_ATTACH = 1
MSG_DETACH = 3
MSG_PING = 4
MSG_GET_STATE = 5
MSG_OPEN_DEVICE = 6
MSG_CLOSE_FD = 7
MSG_IOCTL = 8
MSG_ARM_POLL = 13
MSG_TAKE_POLL_LATCH = 14
MSG_POLL_NOTIFIER = 15

MSG_OK = 101
MSG_ERROR = 102
MSG_ATTACH_REPLY = 103
MSG_PONG = 105
MSG_FD_RESULT = 107
MSG_IOCTL_RESULT = 108
MSG_POLL_LATCHED = 110
MSG_POLL_NOTIFIER_FD = 112

BROKER_ERR_OS = 1
BROKER_ERR_UNSUPPORTED_VERSION = 8
BROKER_ERR_PROTOCOL = 9
DEFAULT_ARENA_BASE = 0x3000_0000_0000
SCRIPTED_ARENA_SIZE = 2 * 1024 * 1024
DEFAULT_MAX_IOCTL_PARAM_LEN = 1024 * 1024

# NVIDIA ABI constants for scripted driver verification
SCRIPTED_DRIVER_VERSION = "580.196.11"
SCRIPTED_HOST_UUID = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
SCRIPTED_GUEST_UUID = "GPU-11111111-2222-3333-4444-555555555555"
SCRIPTED_HOST_PCI = "0000:01:00.0"
SCRIPTED_GUEST_PCI = "0000:00:00.0"
CARD_INFO_SIZE = 72
CARD_INFO_COUNT = 32
CARD_INFO_LEN = CARD_INFO_COUNT * CARD_INFO_SIZE
NV_ESC_CARD_INFO_IOWR = (3 << 30) | (CARD_INFO_LEN << 16) | (0x46 << 8) | 0xC8
NV_ESC_RM_FREE_IOWR = (3 << 30) | (16 << 16) | (0x46 << 8) | 0x29
NV_ESC_RM_CONTROL_IOWR = (3 << 30) | (32 << 16) | (0x46 << 8) | 0x2A
NV_ESC_RM_ALLOC_IOWR = (3 << 30) | (48 << 16) | (0x46 << 8) | 0x2B
NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID = 0x275
UUID_PARAMS_OFFSET = 64  # the control's parameters follow NVOS54_PARAMETERS, 64-byte aligned
UUID_PARAMS_LEN = 268

# ELF64 constants
ELF_ET_EXEC = 2
ELF_ET_DYN = 3
ELF_EM_X86_64 = 62
ELF_EM_AARCH64 = 183

# rvisor-protocol warden control socket constants (crates/rvisor-protocol)
WARDEN_FRAME_MAGIC = b"RVSP"
WARDEN_PROTOCOL_VERSION = 7
WARDEN_FRAME_HEADER_FMT = "<4sHHIQ"
WARDEN_FRAME_HEADER_LEN = struct.calcsize(WARDEN_FRAME_HEADER_FMT)
assert WARDEN_FRAME_HEADER_LEN == 20

WARDEN_MSG_START_COLD_BOOT = 101
WARDEN_MSG_READY = 102
WARDEN_MSG_TERMINATE = 103
WARDEN_MSG_EXITED = 106
WARDEN_MSG_ERROR = 107
WARDEN_MSG_SNAPSHOT = 112

WARDEN_SNAPSHOT_MODE_FORK = 0
WARDEN_SNAPSHOT_PARTS_FILESYSTEM = 1 << 0
WARDEN_SNAPSHOT_PARTS_MEMORY = 1 << 1
WARDEN_SNAPSHOT_PARTS_GPU = 1 << 2
WARDEN_SNAPSHOT_PARTS_FULL_GPU = (
    WARDEN_SNAPSHOT_PARTS_FILESYSTEM | WARDEN_SNAPSHOT_PARTS_MEMORY | WARDEN_SNAPSHOT_PARTS_GPU
)

WARDEN_RECORD_VERSION = 2
WARDEN_EXIT_RECORD_FMT = "<HHB3sQQQIiQQQ"
WARDEN_EXIT_RECORD_LEN = struct.calcsize(WARDEN_EXIT_RECORD_FMT)
assert WARDEN_EXIT_RECORD_LEN == 64
WARDEN_EXIT_REASON_KILLED = 3

# rvisor-blob LocalDirStore + ColdBootSpec constants (crates/rvisor-blob)
BLOB_DEFAULT_LEAF_SIZE = 64 * 1024
BLOB_ROOT_DOMAIN_PREFIX = b"rvisor-blob-v1\x00"
BLOB_CLASS_DATA = 0
BLOB_CLASS_INDEX = 1
BLOB_TAG_DATA = 0x01
BLOB_TAG_INDEX = 0x81
INDEX_ENVELOPE_MAGIC = b"RVIX"
INDEX_ENVELOPE_VERSION = 1
INDEX_KIND_SPEC = 2
COLD_BOOT_SPEC_MAGIC = b"RVCB"
COLD_BOOT_SPEC_VERSION = 3


@dataclass
class CaseResult:
    tier: str
    name: str
    status: str  # "pass" | "fail" | "skip"
    duration_ms: float
    detail: str = ""


class SkipCase(Exception):
    """Raised when a case is intentionally skipped (e.g., missing binaries in --self-test)."""


def _host_arch_info() -> tuple[str, int, str, str]:
    """Return `(canonical_arch, elf_e_machine, multiarch_triple, musl_triple)`."""
    machine = platform.machine().lower()
    if machine in ("x86_64", "amd64"):
        return ("x86_64", ELF_EM_X86_64, "x86_64-linux-gnu", "x86_64-linux-musl")
    if machine in ("aarch64", "arm64"):
        return ("arm64", ELF_EM_AARCH64, "aarch64-linux-gnu", "aarch64-linux-musl")
    raise RuntimeError(f"unsupported host architecture: {machine}")


def _discover_binary(explicit: str | None, name: str, repo_root: str = _REPO_ROOT) -> str | None:
    if explicit:
        return explicit if os.path.isfile(explicit) and os.access(explicit, os.X_OK) else None
    candidates = [
        os.path.join(repo_root, "target", "debug", name),
        os.path.join(repo_root, "target", "release", name),
    ]
    for path in candidates:
        if os.path.isfile(path) and os.access(path, os.X_OK):
            return path
    return None


def _discover_fixture(explicit: str | None, repo_root: str = _REPO_ROOT) -> str | None:
    if explicit:
        return explicit if os.path.isfile(explicit) and os.access(explicit, os.X_OK) else None
    _, _, _, musl_triple = _host_arch_info()
    fixture_dir = os.path.join(repo_root, "target", "fixtures", musl_triple)
    for name in ("hello", "probe", "cat_file", "busybox"):
        candidate = os.path.join(fixture_dir, name)
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
    return None


def _terminate_process(proc: subprocess.Popen[Any], timeout: float = 5.0) -> int:
    """Politely terminate and reap a tracked subprocess; never leaks children."""
    if proc.poll() is not None:
        return proc.returncode
    try:
        proc.send_signal(signal.SIGTERM)
    except ProcessLookupError:
        return proc.wait()
    try:
        return proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        try:
            proc.kill()
        except ProcessLookupError:
            pass
        return proc.wait(timeout=timeout)



# ---------------------------------------------------------------------------
# rvisor-blob LocalDirStore + rvisor-protocol warden control socket helpers
# ---------------------------------------------------------------------------


def _hash_blob(blob_class: int, data: bytes, leaf_size: int = BLOB_DEFAULT_LEAF_SIZE) -> tuple[int, bytes]:
    """Compute `(blob_tag, 32-byte digest)` matching `rvisor_blob::hash_blob`."""
    tag = BLOB_TAG_DATA if blob_class == BLOB_CLASS_DATA else BLOB_TAG_INDEX
    root = hashlib.sha256()
    root.update(BLOB_ROOT_DOMAIN_PREFIX)
    root.update(bytes([blob_class]))
    root.update(struct.pack("<IQ", leaf_size, len(data)))
    for off in range(0, len(data), leaf_size):
        root.update(hashlib.sha256(data[off : off + leaf_size]).digest())
    return tag, root.digest()


def _put_local_blob(blob_dir: str, blob_class: int, data: bytes) -> bytes:
    """Write `data` into a `LocalDirStore` directory layout and return its 33-byte `BlobId`."""
    for sub in ("d", "i", "locks"):
        os.makedirs(os.path.join(blob_dir, sub), exist_ok=True)
    tag, digest = _hash_blob(blob_class, data)
    prefix = "d" if blob_class == BLOB_CLASS_DATA else "i"
    path = os.path.join(blob_dir, prefix, digest.hex())
    with open(path, "wb") as fh:
        fh.write(data)
    return bytes([tag]) + digest


def _encode_cold_boot_spec(image_blob_id: bytes, argv: list[str], env: list[str] | None = None) -> bytes:
    """Encode a `ColdBootSpec` v3 wrapped in an `IndexEnvelope` (`RVIX` v1, `IndexKind::Spec`)."""
    if len(image_blob_id) != 33:
        raise ValueError(f"expected 33-byte BlobId, got {len(image_blob_id)}")
    env = env or []
    payload = bytearray()
    payload += struct.pack("<4sHI", COLD_BOOT_SPEC_MAGIC, COLD_BOOT_SPEC_VERSION, 0)  # magic=RVCB, version=3, image_ref_index=0
    for items in (argv, env):
        payload += struct.pack("<I", len(items))
        for item in items:
            raw = item.encode("utf-8")
            payload += struct.pack("<I", len(raw)) + raw
    payload += struct.pack("<IH", 0, 0)  # flags=0, section_count=0
    header = struct.pack(
        "<4sHHII",
        INDEX_ENVELOPE_MAGIC,
        INDEX_ENVELOPE_VERSION,
        INDEX_KIND_SPEC,
        1,  # ref_count
        0,  # reserved flags
    )
    return header + image_blob_id + bytes(payload)


def _pack_warden_frame(
    msg_type: int,
    payload: bytes,
    correlation_id: int,
    *,
    version: int = WARDEN_PROTOCOL_VERSION,
) -> bytes:
    hdr = struct.pack(
        WARDEN_FRAME_HEADER_FMT,
        WARDEN_FRAME_MAGIC,
        version,
        msg_type,
        len(payload),
        correlation_id,
    )
    return hdr + payload


def _unpack_warden_frame(data: bytes) -> tuple[int, int, int, bytes]:
    """Return `(version, msg_type, correlation_id, payload)` from a complete `RVSP` frame."""
    if len(data) < WARDEN_FRAME_HEADER_LEN:
        raise ValueError(f"short RVSP frame: {len(data)} bytes")
    magic, version, msg_type, payload_len, corr_id = struct.unpack_from(WARDEN_FRAME_HEADER_FMT, data, 0)
    if magic != WARDEN_FRAME_MAGIC:
        raise ValueError(f"bad RVSP magic: {magic!r}")
    if len(data) != WARDEN_FRAME_HEADER_LEN + payload_len:
        raise ValueError(
            f"RVSP frame length mismatch: header declares {payload_len} payload bytes, got {len(data) - WARDEN_FRAME_HEADER_LEN}"
        )
    return version, msg_type, corr_id, data[WARDEN_FRAME_HEADER_LEN:]


def _recv_exact(sock: socket.socket, nbytes: int) -> bytes:
    buf = bytearray()
    while len(buf) < nbytes:
        chunk = sock.recv(nbytes - len(buf))
        if not chunk:
            raise EOFError(f"unexpected EOF reading {nbytes} bytes (got {len(buf)})")
        buf.extend(chunk)
    return bytes(buf)


def _recv_warden_frame(sock: socket.socket) -> tuple[int, int, int, bytes]:
    hdr_bytes = _recv_exact(sock, WARDEN_FRAME_HEADER_LEN)
    magic, version, msg_type, payload_len, corr_id = struct.unpack(WARDEN_FRAME_HEADER_FMT, hdr_bytes)
    if magic != WARDEN_FRAME_MAGIC:
        raise ValueError(f"bad RVSP magic: {magic!r}")
    payload = _recv_exact(sock, payload_len) if payload_len else b""
    return version, msg_type, corr_id, payload


def _encode_warden_start_cold_boot(
    *,
    job_shard: int,
    job_sequence: int,
    worker_id: int,
    attempt: int,
    epoch: int,
    spec_blob_id: bytes,
    lease_deadline_ms: int,
    correlation_id: int,
) -> bytes:
    if len(spec_blob_id) != 33:
        raise ValueError(f"expected 33-byte spec_blob_id, got {len(spec_blob_id)}")
    payload = (
        struct.pack("<HQQIQ", job_shard, job_sequence, worker_id, attempt, epoch)
        + spec_blob_id
        + struct.pack("<Q", lease_deadline_ms)
    )
    return _pack_warden_frame(WARDEN_MSG_START_COLD_BOOT, payload, correlation_id)


def _encode_warden_snapshot(
    *,
    epoch: int,
    mode: int,
    parts: int,
    correlation_id: int,
) -> bytes:
    payload = struct.pack("<QBB", epoch, mode, parts)
    return _pack_warden_frame(WARDEN_MSG_SNAPSHOT, payload, correlation_id)


def _encode_warden_terminate(*, grace_ms: int, correlation_id: int) -> bytes:
    payload = struct.pack("<I", grace_ms)
    return _pack_warden_frame(WARDEN_MSG_TERMINATE, payload, correlation_id)


def _decode_warden_error_payload(payload: bytes) -> tuple[int, str]:
    if len(payload) < 6:
        raise ValueError(f"short WardenControlMessage::Error payload: {len(payload)} bytes")
    code, msg_len = struct.unpack_from("<iH", payload, 0)
    if len(payload) != 6 + msg_len:
        raise ValueError(f"WardenControlMessage::Error length mismatch: {len(payload)} != {6 + msg_len}")
    return code, payload[6:].decode("utf-8")


def _decode_warden_exited_payload(payload: bytes) -> dict[str, int]:
    if len(payload) != WARDEN_EXIT_RECORD_LEN:
        raise ValueError(f"expected {WARDEN_EXIT_RECORD_LEN}-byte ExitRecord, got {len(payload)}")
    (
        record_version,
        job_shard,
        reason,
        reserved,
        job_sequence,
        worker_id,
        epoch,
        attempt,
        exit_code,
        exited_at_unix_ms,
        cpu_usec_total,
        mem_byte_ms_total,
    ) = struct.unpack(WARDEN_EXIT_RECORD_FMT, payload)
    if reserved != b"\x00\x00\x00":
        raise ValueError(f"non-zero reserved bytes in ExitRecord: {reserved!r}")
    return {
        "record_version": record_version,
        "job_shard": job_shard,
        "reason": reason,
        "job_sequence": job_sequence,
        "worker_id": worker_id,
        "epoch": epoch,
        "attempt": attempt,
        "exit_code": exit_code,
        "exited_at_unix_ms": exited_at_unix_ms,
        "cpu_usec_total": cpu_usec_total,
        "mem_byte_ms_total": mem_byte_ms_total,
    }


# ---------------------------------------------------------------------------
# E2E Cases
# ---------------------------------------------------------------------------


def _run_case(name: str, fn: Callable[[], str | None]) -> CaseResult:
    t0 = time.perf_counter()
    try:
        detail = fn() or ""
        return CaseResult(
            tier="gpu",
            name=name,
            status="pass",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            detail=detail,
        )
    except SkipCase as exc:
        return CaseResult(
            tier="gpu",
            name=name,
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            detail=str(exc),
        )
    except Exception as exc:
        return CaseResult(
            tier="gpu",
            name=name,
            status="fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            detail=f"{type(exc).__name__}: {exc}",
        )


def _readline_with_timeout(stream: Any, timeout: float) -> str:
    fd = stream.fileno()
    deadline = time.monotonic() + timeout
    buf = bytearray()
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f"timed out after {timeout:.1f}s waiting for line from subprocess")
        ready, _, _ = select.select([fd], [], [], remaining)
        if not ready:
            raise TimeoutError(f"timed out after {timeout:.1f}s waiting for line from subprocess")
        chunk = os.read(fd, 1)
        if not chunk:
            break
        buf.extend(chunk)
        if chunk == b"\n":
            break
    return buf.decode("utf-8", errors="replace")


