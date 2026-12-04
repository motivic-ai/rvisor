#!/usr/bin/env python3
"""Black-box GPU end-to-end verification suite for rvisor (Step 10 of docs/roadmap/gpu.md).

Exercises the real built binaries (`rvisor-warden-gpuio`, `rvisor-warden`, `rvisor-bench`)
and the NVIDIA ABI extractor self-test without requiring NVIDIA hardware or root privileges.
Designed to run cleanly on both `Linux (x86_64)` and `Linux (arm64)` CI runners.
"""

from __future__ import annotations

import argparse
import array
from dataclasses import asdict, dataclass
import errno
import hashlib
import json
import mmap
import os
import platform
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable


_REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))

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
WARDEN_PROTOCOL_VERSION = 6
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
# RVGI wire helpers (used for both live broker verification and scripted broker)
# ---------------------------------------------------------------------------


def _pack_frame(
    msg_type: int,
    payload: bytes,
    correlation_id: int,
    *,
    version: int = PROTOCOL_VERSION,
    fd_count: int = 0,
) -> bytes:
    if fd_count == 0:
        flags = 0
    elif fd_count == 1:
        flags = FLAG_HAS_ONE_FD
    elif fd_count == 2:
        flags = FLAG_HAS_TWO_FDS
    else:
        raise ValueError(f"unsupported fd_count: {fd_count}")
    hdr = struct.pack(
        HEADER_FMT,
        BROKER_MAGIC,
        version,
        msg_type,
        flags,
        len(payload),
        correlation_id,
    )
    return hdr + payload


def _send_rvgi_frame(
    sock: socket.socket,
    msg_type: int,
    payload: bytes,
    correlation_id: int,
    *,
    version: int = PROTOCOL_VERSION,
    fds: list[int] | None = None,
) -> None:
    fds = fds or []
    frame = _pack_frame(
        msg_type,
        payload,
        correlation_id,
        version=version,
        fd_count=len(fds),
    )
    if fds:
        cmsg = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", fds))]
        sent = sock.sendmsg([frame[:1]], cmsg)
        if sent != 1:
            raise OSError("short sendmsg for SCM_RIGHTS frame")
        if len(frame) > 1:
            sock.sendall(frame[1:])
    else:
        sock.sendall(frame)


def _recv_exact_with_fds(sock: socket.socket, nbytes: int, fds_out: list[int]) -> bytes:
    buf = bytearray()
    cmsg_space = socket.CMSG_SPACE(4 * array.array("i").itemsize)
    while len(buf) < nbytes:
        chunk, ancdata, _, _ = sock.recvmsg(nbytes - len(buf), cmsg_space)
        for cmsg_level, cmsg_type, cmsg_data in ancdata:
            if cmsg_level == socket.SOL_SOCKET and cmsg_type == socket.SCM_RIGHTS:
                arr = array.array("i")
                arr.frombytes(cmsg_data[: len(cmsg_data) - (len(cmsg_data) % arr.itemsize)])
                fds_out.extend(arr)
        if not chunk:
            raise EOFError("unexpected EOF reading RVGI frame")
        buf.extend(chunk)
    return bytes(buf)


def _recv_rvgi_frame(sock: socket.socket) -> tuple[int, int, int, bytes, list[int]]:
    """Return `(version, msg_type, correlation_id, payload, fds)`."""
    fds: list[int] = []
    hdr_bytes = _recv_exact_with_fds(sock, HEADER_LEN, fds)
    magic, version, msg_type, flags, payload_len, corr_id = struct.unpack(HEADER_FMT, hdr_bytes)
    if magic != BROKER_MAGIC:
        raise ValueError(f"bad RVGI magic: {magic!r}")
    payload = _recv_exact_with_fds(sock, payload_len, fds) if payload_len else b""
    expected_fds = 1 if (flags & FLAG_HAS_ONE_FD) else (2 if (flags & FLAG_HAS_TWO_FDS) else 0)
    if len(fds) != expected_fds:
        for fd in fds:
            os.close(fd)
        raise ValueError(f"expected {expected_fds} SCM_RIGHTS fd(s), got {len(fds)}")
    return version, msg_type, corr_id, payload, fds


def _build_card_info_table() -> bytes:
    """Build an `nv_ioctl_card_info_t[32]` table with host minor 0 (assigned) and minor 1 (unassigned)."""
    buf = bytearray(CARD_INFO_LEN)
    cards = [
        # (minor, gpu_id, pci_bus, device_id)
        (0, 0x100, 1, 0x2B85),
        (1, 0x200, 2, 0x1111),
    ]
    for slot, (minor, gpu_id, pci_bus, dev_id) in enumerate(cards):
        base = slot * CARD_INFO_SIZE
        buf[base + 0] = 1  # valid = 1
        # pci_info: domain(u32 @4), bus(u8 @8), slot(u8 @9), func(u8 @10), pad(u8 @11),
        # vendor_id(u16 @12), device_id(u16 @14)
        struct.pack_into("<IBBBBHH", buf, base + 4, 0, pci_bus, 0, 0, 0, 0x10DE, dev_id)
        struct.pack_into("<I", buf, base + 16, gpu_id)
        struct.pack_into("<H", buf, base + 20, 40 + minor)  # interrupt_line
        struct.pack_into("<Q", buf, base + 48, 32 << 30)  # fb_size = 32 GiB
        struct.pack_into("<I", buf, base + 56, minor)
        buf[base + 60 : base + 65] = b"nvhst"
    return bytes(buf)


class ScriptedGpuBroker:
    """In-process scripted RVGI broker answering the warden's start checks over UDS (no SHM ring)."""

    def __init__(self, socket_path: str, dev_dir: str) -> None:
        self.socket_path = socket_path
        self.dev_dir = dev_dir.rstrip("/")
        self.arena_fd = os.memfd_create("rvisor-gpu-e2e-arena", os.MFD_CLOEXEC)
        os.ftruncate(self.arena_fd, SCRIPTED_ARENA_SIZE)
        self.arena_mm = mmap.mmap(
            self.arena_fd,
            SCRIPTED_ARENA_SIZE,
            mmap.MAP_SHARED,
            mmap.PROT_READ | mmap.PROT_WRITE,
        )
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.bind(socket_path)
        self._sock.listen(4)
        self._sock.settimeout(0.1)
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._serve, name="scripted-gpu-broker", daemon=True)
        self._extra_fds: list[int] = []
        self.allowed_paths = {
            f"{self.dev_dir}/nvidiactl",
            f"{self.dev_dir}/nvidia-uvm",
            f"{self.dev_dir}/nvidia0",
        }
        self.open_paths: list[str] = []
        self.ioctl_count = 0
        self.card_info_served = 0
        self.uuid_served = 0
        self.detached = False
        self.disconnected = threading.Event()
        self.errors: list[str] = []

    def start(self) -> None:
        self._thread.start()

    def close(self) -> None:
        self._stop.set()
        if self._thread.is_alive():
            self._thread.join(timeout=5.0)
        try:
            self._sock.close()
        except OSError:
            pass
        for fd in self._extra_fds:
            try:
                os.close(fd)
            except OSError:
                pass
        self._extra_fds.clear()
        try:
            self.arena_mm.close()
        except Exception:
            pass
        try:
            os.close(self.arena_fd)
        except OSError:
            pass
        if os.path.exists(self.socket_path):
            try:
                os.unlink(self.socket_path)
            except OSError:
                pass

    def _serve(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            try:
                self._handle_conn(conn)
            except Exception as exc:
                self.errors.append(f"{type(exc).__name__}: {exc}")
            finally:
                try:
                    conn.close()
                except OSError:
                    pass

    def _send_error(self, conn: socket.socket, corr_id: int, code: int, err_no: int, detail: str) -> None:
        detail_bytes = detail.encode("utf-8")
        payload = struct.pack("<IiI", code, err_no, len(detail_bytes)) + detail_bytes
        _send_rvgi_frame(conn, MSG_ERROR, payload, corr_id)

    def _serve_uuid_check(self, request: int, off: int, length: int) -> bool:
        """The root-client calls of the warden's start: allocate, the card's UUID, free."""
        if (
            request == NV_ESC_RM_ALLOC_IOWR
            and length == 48
            and struct.unpack_from("<IIII", self.arena_mm, off) == (0, 0, 0, 0x41)  # NV01_ROOT_CLIENT
        ):
            struct.pack_into("<I", self.arena_mm, off + 8, 1)  # hObjectNew
        elif (
            request == NV_ESC_RM_CONTROL_IOWR
            and length == UUID_PARAMS_OFFSET + UUID_PARAMS_LEN
            and struct.unpack_from("<III", self.arena_mm, off) == (1, 1, NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID)
            and struct.unpack_from("<Q", self.arena_mm, off + 16)[0] == DEFAULT_ARENA_BASE + off + UUID_PARAMS_OFFSET
            and struct.unpack_from("<I", self.arena_mm, off + 24)[0] == UUID_PARAMS_LEN
            and struct.unpack_from("<II", self.arena_mm, off + UUID_PARAMS_OFFSET) == (0x100, 2)  # gpuId, binary
        ):
            params = off + UUID_PARAMS_OFFSET
            self.arena_mm[params + 8 : params + 24] = bytes.fromhex(SCRIPTED_HOST_UUID[4:].replace("-", ""))
            struct.pack_into("<I", self.arena_mm, params + 264, 16)  # uuidStrLen
            self.uuid_served += 1
        elif not (
            request == NV_ESC_RM_FREE_IOWR
            and length == 16
            and struct.unpack_from("<III", self.arena_mm, off) == (1, 1, 1)
        ):
            return False
        return True

    def _handle_conn(self, conn: socket.socket) -> None:
        conn.settimeout(0.2)
        next_fd = 100
        open_fds: dict[int, str] = {}
        card_table = _build_card_info_table()
        while not self._stop.is_set():
            ready, _, _ = select.select([conn], [], [], 0.1)
            if not ready:
                continue
            try:
                version, msg_type, corr_id, payload, rfds = _recv_rvgi_frame(conn)
            except EOFError:
                self.disconnected.set()
                return
            finally:
                pass
            for fd in rfds:
                os.close(fd)

            if version != PROTOCOL_VERSION:
                self._send_error(
                    conn,
                    corr_id,
                    BROKER_ERR_UNSUPPORTED_VERSION,
                    version,
                    f"unsupported protocol version {version} (expected {PROTOCOL_VERSION})",
                )
                return

            if msg_type == MSG_ATTACH:
                if len(payload) != 2 or payload[1] != 0:
                    self._send_error(conn, corr_id, BROKER_ERR_PROTOCOL, 0, "invalid Attach payload")
                    return
                reply = struct.pack(
                    "<BBH I Q Q Q",
                    1,  # WardenRole::Active
                    0,  # has_ring = false (use UDS ioctl path)
                    0,  # reserved
                    DEFAULT_MAX_IOCTL_PARAM_LEN,
                    1,  # epoch
                    DEFAULT_ARENA_BASE,
                    SCRIPTED_ARENA_SIZE,
                )
                _send_rvgi_frame(conn, MSG_ATTACH_REPLY, reply, corr_id, fds=[self.arena_fd])
            elif msg_type == MSG_PING:
                (nonce,) = struct.unpack("<Q", payload)
                _send_rvgi_frame(conn, MSG_PONG, struct.pack("<QQ", nonce, 1), corr_id)
            elif msg_type == MSG_OPEN_DEVICE:
                _flags, path_len = struct.unpack_from("<II", payload, 0)
                path = payload[8 : 8 + path_len].decode("utf-8")
                if path not in self.allowed_paths:
                    self._send_error(conn, corr_id, BROKER_ERR_OS, errno.ENOENT, f"no such scripted device: {path}")
                    continue
                bfd = next_fd
                next_fd += 1
                open_fds[bfd] = path
                self.open_paths.append(path)
                _send_rvgi_frame(conn, MSG_FD_RESULT, struct.pack("<I", bfd), corr_id)
            elif msg_type == MSG_CLOSE_FD:
                (bfd,) = struct.unpack("<I", payload)
                open_fds.pop(bfd, None)
                _send_rvgi_frame(conn, MSG_OK, b"", corr_id)
            elif msg_type == MSG_IOCTL:
                bfd, _flags, request, arena_offset, arena_len = struct.unpack_from("<IIQQI", payload, 0)
                self.ioctl_count += 1
                path = open_fds.get(bfd, "")
                if (
                    path.endswith("/nvidiactl")
                    and request == NV_ESC_CARD_INFO_IOWR
                    and arena_len == CARD_INFO_LEN
                    and arena_offset + arena_len <= SCRIPTED_ARENA_SIZE
                ):
                    self.arena_mm[arena_offset : arena_offset + arena_len] = card_table
                    self.card_info_served += 1
                    _send_rvgi_frame(conn, MSG_IOCTL_RESULT, struct.pack("<i", 0), corr_id)
                elif (
                    path.endswith("/nvidiactl")
                    and arena_offset + arena_len <= SCRIPTED_ARENA_SIZE
                    and self._serve_uuid_check(request, arena_offset, arena_len)
                ):
                    _send_rvgi_frame(conn, MSG_IOCTL_RESULT, struct.pack("<i", 0), corr_id)
                else:
                    self._send_error(conn, corr_id, BROKER_ERR_OS, errno.ENOTTY, "unsupported scripted ioctl")
            elif msg_type == MSG_ARM_POLL:
                _send_rvgi_frame(conn, MSG_OK, b"", corr_id)
            elif msg_type == MSG_TAKE_POLL_LATCH:
                _send_rvgi_frame(conn, MSG_POLL_LATCHED, struct.pack("<IIQ", 0, 0, 0), corr_id)
            elif msg_type == MSG_POLL_NOTIFIER:
                rfd, wfd = os.pipe()
                self._extra_fds.append(wfd)
                try:
                    _send_rvgi_frame(conn, MSG_POLL_NOTIFIER_FD, b"", corr_id, fds=[rfd])
                finally:
                    os.close(rfd)
            elif msg_type == MSG_DETACH:
                self.detached = True
                self.disconnected.set()
                _send_rvgi_frame(conn, MSG_OK, b"", corr_id)
                return
            else:
                self._send_error(conn, corr_id, BROKER_ERR_OS, errno.ENOSYS, f"unhandled msg_type={msg_type}")


# ---------------------------------------------------------------------------
# Synthetic ELF64 helpers (driver layer libraries + minimal static probe guest)
# ---------------------------------------------------------------------------


def _synthetic_elf64(e_type: int, e_machine: int, tag: bytes) -> bytes:
    """Build a minimal valid 64-byte ELF64 header plus distinguishing trailer."""
    hdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        e_type,
        e_machine,
        1,  # EV_CURRENT
        0,
        0,
        0,
        0,
        64,
        0,
        0,
        0,
        0,
        0,
    )
    return hdr + tag


def _stage_mock_driver_layer(
    layer_dir: str,
    driver_version: str = SCRIPTED_DRIVER_VERSION,
    *,
    include_checkpoint_helper: bool = True,
) -> dict[str, str]:
    """Stage a host-arch-matched mock NVIDIA driver layer matching `rvisor-warden-gpu::driver_layer`."""
    _, e_machine, multiarch, _ = _host_arch_info()
    lib_dir = os.path.join(layer_dir, "usr", "lib", multiarch)
    bin_dir = os.path.join(layer_dir, "usr", "bin")
    os.makedirs(lib_dir, exist_ok=True)
    os.makedirs(bin_dir, exist_ok=True)

    libcuda = os.path.join(lib_dir, f"libcuda.so.{driver_version}")
    libnvml = os.path.join(lib_dir, f"libnvidia-ml.so.{driver_version}")
    smi = os.path.join(bin_dir, "nvidia-smi")

    entries: list[tuple[str, int, bytes]] = [
        (libcuda, ELF_ET_DYN, b"mock-libcuda-e2e"),
        (libnvml, ELF_ET_DYN, b"mock-libnvml-e2e"),
        (smi, ELF_ET_EXEC, b"mock-nvidia-smi-e2e"),
    ]
    staged = {
        "multiarch": multiarch,
        "libcuda": libcuda,
        "libnvml": libnvml,
        "nvidia_smi": smi,
    }
    if include_checkpoint_helper:
        helper = os.path.join(bin_dir, "rvisor-gpu-checkpoint")
        entries.append((helper, ELF_ET_EXEC, b"mock-rvisor-gpu-checkpoint-e2e"))
        staged["checkpoint_helper"] = helper

    for path, e_type, tag in entries:
        with open(path, "wb") as fh:
            fh.write(_synthetic_elf64(e_type, e_machine, tag))
        os.chmod(path, 0o755)

    return staged


def _build_probe_guest_elf_x86_64(checks: list[tuple[bytes, int, bool, int]], ok_msg: bytes) -> bytes:
    """Build a tiny static x86_64 ELF64 that runs `openat(AT_FDCWD, path, flags, 0)` checks."""
    vaddr = 0x400000
    code_off = 64 + 56

    # Lay out strings at the end; patch RIP-relative displacements after assembling.
    code = bytearray()
    patch_sites: list[tuple[int, int]] = []  # (disp32_offset_in_code, string_index)
    strings: list[bytes] = []

    for path, open_flags, expect_ok, fail_code in checks:
        str_idx = len(strings)
        strings.append(path + b"\x00")
        # mov eax, 257 (SYS_openat)
        code += b"\xb8" + struct.pack("<I", 257)
        # mov rdi, -100 (AT_FDCWD, sign-extended to 64-bit)
        code += b"\x48\xc7\xc7" + struct.pack("<i", -100)
        # lea rsi, [rip + disp32]
        code += b"\x48\x8d\x35"
        patch_sites.append((len(code), str_idx))
        code += b"\x00\x00\x00\x00"
        # mov edx, open_flags
        code += b"\xba" + struct.pack("<I", open_flags)
        # xor r10d, r10d
        code += b"\x45\x31\xd2"
        # syscall
        code += b"\x0f\x05"
        # test rax, rax
        code += b"\x48\x85\xc0"
        if expect_ok:
            # jns +12 (skip fail block: mov eax,231 (5) + mov edi,fail (5) + syscall (2) = 12)
            code += b"\x79\x0c"
        else:
            # js +12 (expect negative errno)
            code += b"\x78\x0c"
        # fail block (12 bytes):
        code += b"\xb8" + struct.pack("<I", 231)  # SYS_exit_group
        code += b"\xbf" + struct.pack("<I", fail_code)
        code += b"\x0f\x05"
        if expect_ok:
            # close(rax): mov rdi, rax; mov eax, 3; syscall
            code += b"\x48\x89\xc7"
            code += b"\xb8" + struct.pack("<I", 3)
            code += b"\x0f\x05"

    # write(1, ok_msg, len(ok_msg))
    msg_idx = len(strings)
    strings.append(ok_msg)
    code += b"\xb8" + struct.pack("<I", 1)  # SYS_write
    code += b"\xbf" + struct.pack("<I", 1)  # stdout
    code += b"\x48\x8d\x35"
    patch_sites.append((len(code), msg_idx))
    code += b"\x00\x00\x00\x00"
    code += b"\xba" + struct.pack("<I", len(ok_msg))
    code += b"\x0f\x05"
    # exit_group(0)
    code += b"\xb8" + struct.pack("<I", 231)
    code += b"\x31\xff"
    code += b"\x0f\x05"

    # Append string table and patch RIP-relative displacements.
    str_offsets: list[int] = []
    for s in strings:
        str_offsets.append(len(code))
        code += s

    for disp_pos, str_idx in patch_sites:
        rip_after = disp_pos + 4
        disp = str_offsets[str_idx] - rip_after
        struct.pack_into("<i", code, disp_pos, disp)

    total_size = code_off + len(code)
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        ELF_ET_EXEC,
        ELF_EM_X86_64,
        1,
        vaddr + code_off,
        64,
        0,
        0,
        64,
        56,
        1,
        0,
        0,
        0,
    )
    phdr = struct.pack("<IIQQQQQQ", 1, 5, 0, vaddr, vaddr, total_size, total_size, 0x1000)
    return ehdr + phdr + bytes(code)


def _build_probe_guest_elf_aarch64(checks: list[tuple[bytes, int, bool, int]], ok_msg: bytes) -> bytes:
    """Build a tiny static aarch64 ELF64 that runs `openat(AT_FDCWD, path, flags, 0)` checks."""
    vaddr = 0x400000
    code_off = 64 + 56

    insns: list[int] = []
    adr_sites: list[tuple[int, int]] = []  # (insn_index, string_index)
    strings: list[bytes] = []

    def movz(rd: int, imm16: int) -> int:
        return 0xD2800000 | ((imm16 & 0xFFFF) << 5) | rd

    def movn(rd: int, imm16: int) -> int:
        return 0x92800000 | ((imm16 & 0xFFFF) << 5) | rd

    def svc0() -> int:
        return 0xD4000001

    for path, open_flags, expect_ok, fail_code in checks:
        str_idx = len(strings)
        strings.append(path + b"\x00")
        insns.append(movz(8, 56))  # SYS_openat
        insns.append(movn(0, 99))  # AT_FDCWD = -100
        adr_sites.append((len(insns), str_idx))
        insns.append(0)  # placeholder for `adr x1, <str>`
        insns.append(movz(2, open_flags))
        insns.append(movz(3, 0))
        insns.append(svc0())
        if expect_ok:
            # tbz x0, #63, +4 (skip 3-insn fail block -> land at close)
            insns.append(0xB6F80000 | (4 << 5))
        else:
            # tbnz x0, #63, +4 (expect negative errno -> skip 3-insn fail block)
            insns.append(0xB7F80000 | (4 << 5))
        # fail block (3 insns):
        insns.append(movz(0, fail_code))
        insns.append(movz(8, 94))  # SYS_exit_group
        insns.append(svc0())
        if expect_ok:
            # close(x0)
            insns.append(movz(8, 57))  # SYS_close
            insns.append(svc0())

    # write(1, ok_msg, len(ok_msg))
    msg_idx = len(strings)
    strings.append(ok_msg)
    insns.append(movz(0, 1))
    adr_sites.append((len(insns), msg_idx))
    insns.append(0)  # placeholder for `adr x1, <ok_msg>`
    insns.append(movz(2, len(ok_msg)))
    insns.append(movz(8, 64))  # SYS_write
    insns.append(svc0())
    # exit_group(0)
    insns.append(movz(0, 0))
    insns.append(movz(8, 94))  # SYS_exit_group
    insns.append(svc0())

    code_bytes_len = len(insns) * 4
    str_offsets: list[int] = []
    str_blob = bytearray()
    for s in strings:
        str_offsets.append(code_bytes_len + len(str_blob))
        str_blob += s

    for insn_idx, str_idx in adr_sites:
        pc = insn_idx * 4
        imm = str_offsets[str_idx] - pc
        immlo = imm & 0x3
        immhi = (imm >> 2) & 0x7FFFF
        insns[insn_idx] = (immlo << 29) | (0x10 << 24) | (immhi << 5) | 1  # Rd = x1

    code = b"".join(struct.pack("<I", w) for w in insns) + bytes(str_blob)
    total_size = code_off + len(code)
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        ELF_ET_EXEC,
        ELF_EM_AARCH64,
        1,
        vaddr + code_off,
        64,
        0,
        0,
        64,
        56,
        1,
        0,
        0,
        0,
    )
    phdr = struct.pack("<IIQQQQQQ", 1, 5, 0, vaddr, vaddr, total_size, total_size, 0x1000)
    return ehdr + phdr + code


def build_gpu_probe_guest_elf(expect_checkpoint_helper: bool = True) -> bytes:
    """Build a minimal static ELF64 guest for the current host arch that probes GPU nodes & driver layer."""
    arch, _, multiarch, _ = _host_arch_info()
    o_rdonly = 0
    o_rdwr = 2
    checks = [
        (b"/dev/nvidiactl", o_rdwr, True, 11),
        (b"/dev/nvidia0", o_rdwr, True, 12),
        (b"/dev/nvidia-uvm", o_rdwr, True, 13),
        (b"/dev/nvidia1", o_rdonly, False, 14),
        (b"/usr/bin/nvidia-smi", o_rdonly, True, 15),
        (f"/usr/lib/{multiarch}/libcuda.so.1".encode("ascii"), o_rdonly, True, 16),
        (b"/usr/bin/rvisor-gpu-checkpoint", o_rdonly, expect_checkpoint_helper, 17),
    ]
    ok_msg = b"gpu_e2e_ok\n"
    if arch == "x86_64":
        return _build_probe_guest_elf_x86_64(checks, ok_msg)
    return _build_probe_guest_elf_aarch64(checks, ok_msg)


def _build_hold_guest_elf_x86_64() -> bytes:
    """Build a tiny static x86_64 ELF64 that prints `held\\n` and sleeps in a `nanosleep` loop."""
    vaddr = 0x400000
    code_off = 64 + 56
    msg = b"held\n"

    code = bytearray()
    # write(1, msg, len(msg))
    code += b"\xb8" + struct.pack("<I", 1)  # SYS_write
    code += b"\xbf" + struct.pack("<I", 1)  # stdout
    code += b"\x48\x8d\x35"  # lea rsi, [rip + disp_msg]
    msg_disp_pos = len(code)
    code += b"\x00\x00\x00\x00"
    code += b"\xba" + struct.pack("<I", len(msg))
    code += b"\x0f\x05"

    # loop: nanosleep(&ts, NULL); jmp loop
    loop_off = len(code)
    code += b"\xb8" + struct.pack("<I", 35)  # SYS_nanosleep
    code += b"\x48\x8d\x3d"  # lea rdi, [rip + disp_ts]
    ts_disp_pos = len(code)
    code += b"\x00\x00\x00\x00"
    code += b"\x31\xf6"  # xor esi, esi
    code += b"\x0f\x05"  # syscall
    rel = loop_off - (len(code) + 2)
    code += b"\xeb" + struct.pack("<b", rel)

    # Align timespec to 8 bytes (code_off=120 is already 8-byte aligned).
    while len(code) % 8 != 0:
        code += b"\x90"
    ts_off = len(code)
    code += struct.pack("<qq", 1, 0)
    msg_off = len(code)
    code += msg

    struct.pack_into("<i", code, msg_disp_pos, msg_off - (msg_disp_pos + 4))
    struct.pack_into("<i", code, ts_disp_pos, ts_off - (ts_disp_pos + 4))

    total_size = code_off + len(code)
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        ELF_ET_EXEC,
        ELF_EM_X86_64,
        1,
        vaddr + code_off,
        64,
        0,
        0,
        64,
        56,
        1,
        0,
        0,
        0,
    )
    phdr = struct.pack("<IIQQQQQQ", 1, 5, 0, vaddr, vaddr, total_size, total_size, 0x1000)
    return ehdr + phdr + bytes(code)


def _build_hold_guest_elf_aarch64() -> bytes:
    """Build a tiny static aarch64 ELF64 that prints `held\\n` and sleeps in a `nanosleep` loop."""
    vaddr = 0x400000
    code_off = 64 + 56
    msg = b"held\n"

    def movz(rd: int, imm16: int) -> int:
        return 0xD2800000 | ((imm16 & 0xFFFF) << 5) | rd

    def svc0() -> int:
        return 0xD4000001

    def adr(rd: int, pc_rel_bytes: int) -> int:
        immlo = pc_rel_bytes & 0x3
        immhi = (pc_rel_bytes >> 2) & 0x7FFFF
        return (immlo << 29) | (0x10 << 24) | (immhi << 5) | rd

    insns: list[int] = []
    # write(1, msg, len(msg))
    insns.append(movz(0, 1))
    msg_adr_idx = len(insns)
    insns.append(0)  # placeholder for `adr x1, msg`
    insns.append(movz(2, len(msg)))
    insns.append(movz(8, 64))  # SYS_write
    insns.append(svc0())

    # loop: nanosleep(&ts, NULL); b loop
    loop_idx = len(insns)
    ts_adr_idx = len(insns)
    insns.append(0)  # placeholder for `adr x0, ts`
    insns.append(movz(1, 0))
    insns.append(movz(8, 101))  # SYS_nanosleep
    insns.append(svc0())
    branch_off = (loop_idx - len(insns)) & 0x03FFFFFF
    insns.append(0x14000000 | branch_off)  # b loop

    if len(insns) % 2 != 0:
        insns.append(0xD503201F)  # nop (align timespec to 8 bytes)

    ts_off = len(insns) * 4
    msg_off = ts_off + 16
    insns[msg_adr_idx] = adr(1, msg_off - msg_adr_idx * 4)
    insns[ts_adr_idx] = adr(0, ts_off - ts_adr_idx * 4)

    code = b"".join(struct.pack("<I", w) for w in insns) + struct.pack("<qq", 1, 0) + msg
    total_size = code_off + len(code)
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        ELF_ET_EXEC,
        ELF_EM_AARCH64,
        1,
        vaddr + code_off,
        64,
        0,
        0,
        64,
        56,
        1,
        0,
        0,
        0,
    )
    phdr = struct.pack("<IIQQQQQQ", 1, 5, 0, vaddr, vaddr, total_size, total_size, 0x1000)
    return ehdr + phdr + code


def build_gpu_hold_guest_elf() -> bytes:
    """Build a minimal static ELF64 guest for the current host arch that prints `held\\n` and sleeps."""
    arch, _, _, _ = _host_arch_info()
    if arch == "x86_64":
        return _build_hold_guest_elf_x86_64()
    return _build_hold_guest_elf_aarch64()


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
    payload += struct.pack("<HI", COLD_BOOT_SPEC_VERSION, 0)  # version=3, image_ref_index=0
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


def case_broker_cli_and_ready(gpuio_bin: str | None, timeout: float, self_test: bool) -> str:
    if not gpuio_bin:
        if self_test:
            raise SkipCase("rvisor-warden-gpuio binary not built")
        raise RuntimeError("rvisor-warden-gpuio binary not found (build with `cargo build --bin rvisor-warden-gpuio`)")

    with tempfile.TemporaryDirectory(prefix="rvisor-gpu-e2e-broker-") as tmpdir:
        # Part A: Full live READY -> RVGI Attach -> Ping -> Detach -> clean exit 0 & socket cleanup
        sock_a = os.path.join(tmpdir, "broker-detach.sock")
        proc_a = subprocess.Popen(
            [
                gpuio_bin,
                "--socket",
                sock_a,
                "--allow-prefix",
                tmpdir,
                "--workers",
                "2",
                "--arena-size",
                str(SCRIPTED_ARENA_SIZE),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            assert proc_a.stdout is not None
            ready_line = _readline_with_timeout(proc_a.stdout, timeout).strip()
            if not ready_line.startswith(f"READY socket={sock_a} "):
                stderr_a = proc_a.stderr.read() if proc_a.stderr else ""
                raise AssertionError(f"unexpected READY line: {ready_line!r} (stderr={stderr_a!r})")
            if not os.path.exists(sock_a):
                raise AssertionError(f"broker socket not created at {sock_a}")

            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
                client.settimeout(timeout)
                client.connect(sock_a)
                # Attach(Active)
                attach_payload = struct.pack("<BB", 1, 0)
                _send_rvgi_frame(client, MSG_ATTACH, attach_payload, 1)
                ver, mtype, corr, rpayload, rfds = _recv_rvgi_frame(client)
                try:
                    if ver != PROTOCOL_VERSION or mtype != MSG_ATTACH_REPLY or corr != 1:
                        raise AssertionError(
                            f"expected ATTACH_REPLY v{PROTOCOL_VERSION} corr=1, got ver={ver} mtype={mtype} corr={corr}"
                        )
                    role, has_ring, reserved, max_param, epoch, arena_base, arena_size = struct.unpack(
                        "<BBHIQQQ", rpayload
                    )
                    if reserved != 0:
                        raise AssertionError(f"non-zero reserved bytes in attach reply: {reserved:#x}")
                    if role != 1 or not has_ring:
                        raise AssertionError(
                            f"unexpected attach reply: role={role} has_ring={has_ring}"
                        )
                    if arena_size != SCRIPTED_ARENA_SIZE or max_param == 0 or epoch == 0 or arena_base == 0:
                        raise AssertionError(
                            f"unexpected arena/epoch metadata: size={arena_size} max_param={max_param} epoch={epoch}"
                        )
                finally:
                    for fd in rfds:
                        os.close(fd)

                # Ping
                nonce = 0xCAFE_BABE_1234_5678
                _send_rvgi_frame(client, MSG_PING, struct.pack("<Q", nonce), 2)
                _ver, mtype, corr, rpayload, rfds = _recv_rvgi_frame(client)
                for fd in rfds:
                    os.close(fd)
                if mtype != MSG_PONG or corr != 2:
                    raise AssertionError(f"expected PONG corr=2, got mtype={mtype} corr={corr}")
                got_nonce, _got_epoch = struct.unpack("<QQ", rpayload)
                if got_nonce != nonce:
                    raise AssertionError(f"ping nonce mismatch: {got_nonce:#x} != {nonce:#x}")

                # Detach -> triggers last-detach clean teardown
                _send_rvgi_frame(client, MSG_DETACH, b"", 3)
                _ver, mtype, corr, _rpayload, rfds = _recv_rvgi_frame(client)
                for fd in rfds:
                    os.close(fd)
                if mtype != MSG_OK or corr != 3:
                    raise AssertionError(f"expected OK for Detach, got mtype={mtype} corr={corr}")

            rc_a = proc_a.wait(timeout=timeout)
            if rc_a != 0:
                stderr_a = proc_a.stderr.read() if proc_a.stderr else ""
                raise AssertionError(f"broker did not exit 0 on last-detach: rc={rc_a} stderr={stderr_a!r}")
            if os.path.exists(sock_a):
                raise AssertionError(f"broker left stale socket after clean detach: {sock_a}")
        finally:
            _terminate_process(proc_a)

        # Part B: SIGTERM lifecycle check
        sock_b = os.path.join(tmpdir, "broker-sigterm.sock")
        proc_b = subprocess.Popen(
            [
                gpuio_bin,
                "--socket",
                sock_b,
                "--allow-prefix",
                tmpdir,
                "--workers",
                "1",
                "--arena-size",
                str(SCRIPTED_ARENA_SIZE),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            assert proc_b.stdout is not None
            ready_b = _readline_with_timeout(proc_b.stdout, timeout).strip()
            if not ready_b.startswith(f"READY socket={sock_b} "):
                raise AssertionError(f"unexpected READY line (SIGTERM test): {ready_b!r}")
            rc_b = _terminate_process(proc_b, timeout=timeout)
            if rc_b not in (0, -signal.SIGTERM, 128 + signal.SIGTERM):
                raise AssertionError(f"unexpected exit code after SIGTERM: {rc_b}")
        finally:
            _terminate_process(proc_b)

    return "READY + RVGI Attach/Ping/Detach exit=0 + socket cleanup + SIGTERM ok"


def case_warden_cli_fail_closed(warden_bin: str | None, timeout: float, self_test: bool) -> str:
    if not warden_bin:
        if self_test:
            raise SkipCase("rvisor-warden binary not built")
        raise RuntimeError("rvisor-warden binary not found (build with `cargo build --bin rvisor-warden`)")

    valid_gpu = (
        f"minor=0,id=0x100,uuid={SCRIPTED_HOST_UUID},pci={SCRIPTED_HOST_PCI},"
        f"guest-uuid={SCRIPTED_GUEST_UUID},guest-pci={SCRIPTED_GUEST_PCI}"
    )

    with tempfile.TemporaryDirectory(prefix="rvisor-gpu-e2e-cli-") as tmpdir:
        dummy_sock = os.path.join(tmpdir, "broker.sock")
        snap_dir = os.path.join(tmpdir, "snap")
        missing_layer = os.path.join(tmpdir, "nonexistent-driver-layer")
        probe_path = os.path.join(tmpdir, "probe_guest")
        with open(probe_path, "wb") as fh:
            fh.write(build_gpu_probe_guest_elf())
        os.chmod(probe_path, 0o755)

        checks = [
            (
                "missing_broker",
                [
                    "--run",
                    probe_path,
                    "--nvidia-driver",
                    SCRIPTED_DRIVER_VERSION,
                    "--nvidia-gpu",
                    valid_gpu,
                ],
                "--gpu-broker",
            ),
            (
                "missing_driver_layer",
                [
                    "--run",
                    probe_path,
                    "--gpu-broker",
                    dummy_sock,
                    "--nvidia-driver",
                    SCRIPTED_DRIVER_VERSION,
                    "--nvidia-gpu",
                    valid_gpu,
                    "--nvidia-driver-layer",
                    missing_layer,
                ],
                "--nvidia-driver-layer",
            ),
            (
                "snapshot_refused",
                [
                    "--run",
                    probe_path,
                    "--gpu-broker",
                    dummy_sock,
                    "--nvidia-driver",
                    SCRIPTED_DRIVER_VERSION,
                    "--nvidia-gpu",
                    valid_gpu,
                    "--snapshot-roundtrip",
                    snap_dir,
                ],
                "snapshots of sandboxes with GPUs are not supported",
            ),
            (
                "invalid_gpu_spec_bad_uuid",
                [
                    "--run",
                    probe_path,
                    "--gpu-broker",
                    dummy_sock,
                    "--nvidia-driver",
                    SCRIPTED_DRIVER_VERSION,
                    "--nvidia-gpu",
                    "minor=0,id=0x100,uuid=NOT-A-UUID,pci=0000:01:00.0",
                ],
                "bad uuid",
            ),
            (
                "invalid_gpu_spec_missing_fields",
                [
                    "--run",
                    probe_path,
                    "--gpu-broker",
                    dummy_sock,
                    "--nvidia-driver",
                    SCRIPTED_DRIVER_VERSION,
                    "--nvidia-gpu",
                    "minor=0",
                ],
                "needs minor=",
            ),
        ]

        for label, argv, expected_substr in checks:
            res = subprocess.run(
                [warden_bin, *argv],
                capture_output=True,
                text=True,
                timeout=timeout,
            )
            combined = res.stdout + "\n" + res.stderr
            if res.returncode == 0:
                raise AssertionError(f"{label}: expected non-zero exit, got 0 (output={combined!r})")
            if expected_substr not in combined:
                raise AssertionError(
                    f"{label}: expected {expected_substr!r} in output, got rc={res.returncode} output={combined!r}"
                )

    return f"verified {len(checks)} fail-closed GPU CLI rejections"


def case_warden_live_broker_and_driver_layer(
    warden_bin: str | None,
    fixture_bin: str | None,
    timeout: float,
    self_test: bool,
) -> str:
    if not warden_bin:
        if self_test:
            raise SkipCase("rvisor-warden binary not built")
        raise RuntimeError("rvisor-warden binary not found (build with `cargo build --bin rvisor-warden`)")

    with tempfile.TemporaryDirectory(prefix="rvisor-gpu-e2e-live-") as tmpdir:
        layer_dir = os.path.join(tmpdir, "driver-layer")
        staged = _stage_mock_driver_layer(layer_dir, SCRIPTED_DRIVER_VERSION)
        dev_dir = os.path.join(tmpdir, "dev")
        os.makedirs(dev_dir, exist_ok=True)
        broker_sock = os.path.join(tmpdir, "broker.sock")

        using_builtin_probe = fixture_bin is None
        if fixture_bin is not None:
            guest_path = fixture_bin
        else:
            guest_path = os.path.join(tmpdir, "gpu_probe_guest")
            with open(guest_path, "wb") as fh:
                fh.write(build_gpu_probe_guest_elf())
            os.chmod(guest_path, 0o755)

        broker = ScriptedGpuBroker(broker_sock, dev_dir)
        broker.start()
        try:
            gpu_spec = (
                f"minor=0,id=0x100,uuid={SCRIPTED_HOST_UUID},pci={SCRIPTED_HOST_PCI},"
                f"pci-id=10de:2b85,guest-uuid={SCRIPTED_GUEST_UUID},guest-pci={SCRIPTED_GUEST_PCI}"
            )
            cmd = [
                warden_bin,
                "--run",
                guest_path,
                "--gpu-broker",
                broker_sock,
                "--nvidia-driver",
                SCRIPTED_DRIVER_VERSION,
                "--nvidia-gpu",
                gpu_spec,
                "--nvidia-dev-dir",
                dev_dir,
                "--nvidia-driver-layer",
                layer_dir,
            ]
            env = os.environ.copy()
            env.pop("RVISOR_PLATFORM", None)
            res = subprocess.run(
                cmd,
                capture_output=True,
                text=True,
                timeout=timeout,
                env=env,
            )
            if res.returncode != 0:
                raise AssertionError(
                    f"rvisor-warden exited {res.returncode}\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}\n"
                    f"broker_errors={broker.errors}"
                )
            if using_builtin_probe and "gpu_e2e_ok" not in res.stdout:
                raise AssertionError(
                    f"builtin GPU probe guest did not print gpu_e2e_ok\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}"
                )
            if broker.card_info_served < 1:
                raise AssertionError(f"expected NV_ESC_CARD_INFO ioctl on broker, got {broker.card_info_served}")
            if broker.uuid_served < 1:
                raise AssertionError("the warden did not ask the broker for the card's UUID")
            opened_names = {os.path.basename(p) for p in broker.open_paths}
            for req_dev in ("nvidiactl", "nvidia-uvm", "nvidia0"):
                if req_dev not in opened_names:
                    raise AssertionError(f"broker did not observe open of {req_dev}; saw {sorted(opened_names)}")
            if not broker.disconnected.wait(timeout=2.0):
                raise AssertionError("warden did not disconnect from scripted broker on exit")
            if broker.errors:
                raise AssertionError(f"scripted broker recorded errors: {broker.errors}")
        finally:
            broker.close()

    guest_label = "builtin-elf64-probe" if using_builtin_probe else os.path.basename(guest_path)
    return (
        f"guest={guest_label} arch={staged['multiarch']} card_info={broker.card_info_served} "
        f"opens={len(broker.open_paths)} detached={broker.detached}"
    )


def case_warden_gpu_snapshot_refuses_missing_checkpoint_helper(
    warden_bin: str | None,
    timeout: float,
    self_test: bool,
) -> str:
    if not warden_bin:
        if self_test:
            raise SkipCase("rvisor-warden binary not built")
        raise RuntimeError("rvisor-warden binary not found (build with `cargo build --bin rvisor-warden`)")

    with tempfile.TemporaryDirectory(prefix="rvisor-gpu-e2e-snap-refuse-") as tmpdir:
        layer_dir = os.path.join(tmpdir, "driver-layer")
        _stage_mock_driver_layer(layer_dir, SCRIPTED_DRIVER_VERSION, include_checkpoint_helper=False)
        dev_dir = os.path.join(tmpdir, "dev")
        os.makedirs(dev_dir, exist_ok=True)
        broker_sock = os.path.join(tmpdir, "broker.sock")
        control_sock = os.path.join(tmpdir, "warden.sock")
        blob_dir = os.path.join(tmpdir, "blobs")
        exit_journal = os.path.join(tmpdir, "exit.journal")

        image_blob_id = _put_local_blob(blob_dir, BLOB_CLASS_DATA, build_gpu_hold_guest_elf())
        spec_bytes = _encode_cold_boot_spec(image_blob_id, argv=["/gpu_hold"], env=[])
        spec_blob_id = _put_local_blob(blob_dir, BLOB_CLASS_INDEX, spec_bytes)

        broker = ScriptedGpuBroker(broker_sock, dev_dir)
        broker.start()
        proc: subprocess.Popen[bytes] | None = None
        try:
            gpu_spec = (
                f"minor=0,id=0x100,uuid={SCRIPTED_HOST_UUID},pci={SCRIPTED_HOST_PCI},"
                f"pci-id=10de:2b85,guest-uuid={SCRIPTED_GUEST_UUID},guest-pci={SCRIPTED_GUEST_PCI}"
            )
            cmd = [
                warden_bin,
                "--control-socket",
                control_sock,
                "--blob-dir",
                blob_dir,
                "--exit-journal",
                exit_journal,
                "--gpu-broker",
                broker_sock,
                "--nvidia-driver",
                SCRIPTED_DRIVER_VERSION,
                "--nvidia-gpu",
                gpu_spec,
                "--nvidia-dev-dir",
                dev_dir,
                "--nvidia-driver-layer",
                layer_dir,
            ]
            env = os.environ.copy()
            env.pop("RVISOR_PLATFORM", None)
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
            )

            connect_deadline = time.monotonic() + min(timeout, 10.0)
            ctrl = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                while True:
                    try:
                        ctrl.connect(control_sock)
                        break
                    except OSError as exc:
                        if proc.poll() is not None:
                            stderr_text = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
                            raise AssertionError(
                                f"rvisor-warden exited {proc.returncode} before binding control socket: {stderr_text!r}"
                            ) from exc
                        if time.monotonic() >= connect_deadline:
                            raise TimeoutError(f"control socket {control_sock} never bound: {exc}") from exc
                        time.sleep(0.02)
                ctrl.settimeout(timeout)

                ctrl.sendall(
                    _encode_warden_start_cold_boot(
                        job_shard=4,
                        job_sequence=2,
                        worker_id=1,
                        attempt=1,
                        epoch=1,
                        spec_blob_id=spec_blob_id,
                        lease_deadline_ms=60_000,
                        correlation_id=1,
                    )
                )
                ver, mtype, corr, payload = _recv_warden_frame(ctrl)
                if ver != WARDEN_PROTOCOL_VERSION or mtype != WARDEN_MSG_READY or corr != 1:
                    extra = ""
                    if mtype == WARDEN_MSG_ERROR:
                        extra = f" error={_decode_warden_error_payload(payload)!r}"
                    raise AssertionError(
                        f"expected Ready v{WARDEN_PROTOCOL_VERSION} corr=1, got ver={ver} mtype={mtype} corr={corr}{extra}"
                    )

                assert proc.stdout is not None
                held_line = _readline_with_timeout(proc.stdout, timeout).strip()
                if held_line != "held":
                    raise AssertionError(f"expected guest to print 'held', got {held_line!r}")

                ctrl.sendall(
                    _encode_warden_snapshot(
                        epoch=1,
                        mode=WARDEN_SNAPSHOT_MODE_FORK,
                        parts=WARDEN_SNAPSHOT_PARTS_FULL_GPU,
                        correlation_id=2,
                    )
                )
                ver, mtype, corr, payload = _recv_warden_frame(ctrl)
                if ver != WARDEN_PROTOCOL_VERSION or mtype != WARDEN_MSG_ERROR or corr != 2:
                    raise AssertionError(
                        f"expected Error refusal for GPU snapshot without helper, got ver={ver} mtype={mtype} corr={corr}"
                    )
                err_code, err_msg = _decode_warden_error_payload(payload)
                if "rvisor-gpu-checkpoint" not in err_msg or "missing" not in err_msg:
                    raise AssertionError(
                        f"expected refusal naming 'rvisor-gpu-checkpoint' and 'missing', got code={err_code} msg={err_msg!r}"
                    )

                ctrl.sendall(_encode_warden_terminate(grace_ms=0, correlation_id=3))
                while True:
                    _ver, mtype, _corr, payload = _recv_warden_frame(ctrl)
                    if mtype == WARDEN_MSG_EXITED:
                        exit_rec = _decode_warden_exited_payload(payload)
                        if exit_rec["reason"] != WARDEN_EXIT_REASON_KILLED:
                            raise AssertionError(
                                f"expected ExitReason::Killed ({WARDEN_EXIT_REASON_KILLED}), got {exit_rec!r}"
                            )
                        break
            finally:
                ctrl.close()

            rc = proc.wait(timeout=timeout)
            if rc != 0:
                stderr_text = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
                raise AssertionError(f"rvisor-warden exited {rc} after Terminate: stderr={stderr_text!r}")
            if not broker.disconnected.wait(timeout=2.0):
                raise AssertionError("warden did not disconnect from scripted broker on exit")
            if broker.errors:
                raise AssertionError(f"scripted broker recorded errors: {broker.errors}")
        finally:
            if proc is not None:
                _terminate_process(proc)
            broker.close()

    return f"refused live GPU snapshot without rvisor-gpu-checkpoint (code={err_code})"


def case_bench_scoreboard_self_test(bench_bin: str | None, timeout: float, self_test: bool) -> str:
    if not bench_bin:
        if self_test:
            raise SkipCase("rvisor-bench binary not built")
        raise RuntimeError("rvisor-bench binary not found (build with `cargo build --bin rvisor-bench`)")

    with tempfile.TemporaryDirectory(prefix="rvisor-gpu-e2e-bench-") as tmpdir:
        report_path = os.path.join(tmpdir, "gpu_report.json")
        res = subprocess.run(
            [bench_bin, "gpu", "--self-test", "--save", report_path, "--json"],
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        if res.returncode != 0:
            raise AssertionError(
                f"rvisor-bench gpu --self-test exited {res.returncode}\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}"
            )
        if not os.path.isfile(report_path):
            raise AssertionError(f"expected saved JSON report at {report_path}")
        with open(report_path, "r", encoding="utf-8") as fh:
            report = json.load(fh)

        if report.get("scoreboard") != "gpu":
            raise AssertionError(f"unexpected scoreboard tag: {report.get('scoreboard')!r}")
        if report.get("all_measured_passed") is not True:
            raise AssertionError(f"expected all_measured_passed=true, got {report.get('all_measured_passed')!r}")
        rows = report.get("rows")
        if not isinstance(rows, list) or len(rows) < 3:
            raise AssertionError(f"expected >= 3 workload rows, got {rows!r}")

        saw_smi_iso = False
        for row in rows:
            workload = row.get("workload")
            for col_name in ("native", "runsc", "rvisor"):
                col = row.get(col_name)
                if not isinstance(col, dict) or col.get("status") != "measured":
                    raise AssertionError(f"{workload}.{col_name}: expected measured status, got {col!r}")
                wall = col.get("wall_ms")
                if not isinstance(wall, dict):
                    raise AssertionError(f"{workload}.{col_name}: missing wall_ms stats")
                if not (wall["min"] <= wall["median"] <= wall["max"] and wall["min"] > 0):
                    raise AssertionError(f"{workload}.{col_name}: invalid wall_ms stats {wall!r}")
                if col.get("verdict") != "PASS":
                    raise AssertionError(f"{workload}.{col_name}: expected verdict=PASS, got {col.get('verdict')!r}")
                if workload == "nvidia-smi" and col_name == "rvisor":
                    if col.get("isolation_ok") is not True:
                        raise AssertionError(f"nvidia-smi.rvisor expected isolation_ok=true, got {col!r}")
                    saw_smi_iso = True
        if not saw_smi_iso:
            raise AssertionError("missing nvidia-smi rvisor isolation_ok check in report")

    return f"rows={len(rows)} columns=native,runsc,rvisor isolation_ok=True all_measured_passed=True"


def case_abi_extractor_self_test(timeout: float) -> str:
    script = os.path.join(_REPO_ROOT, "crates", "rvisor-warden-gpu", "tools", "extract_nvidia_abi.py")
    if not os.path.isfile(script):
        raise RuntimeError(f"ABI extractor script not found at {script}")
    res = subprocess.run(
        [sys.executable, script, "--self-test"],
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if res.returncode != 0:
        raise AssertionError(
            f"extract_nvidia_abi.py --self-test exited {res.returncode}\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    if "SELF-TEST PASSED" not in res.stdout:
        raise AssertionError(f"expected SELF-TEST PASSED in stdout, got: {res.stdout!r}")
    return res.stdout.strip().splitlines()[-1]


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Black-box GPU end-to-end verification suite against real rvisor binaries and a scripted driver."
    )
    parser.add_argument("--warden-bin", default=None, help="Path to rvisor-warden binary")
    parser.add_argument("--gpuio-bin", default=None, help="Path to rvisor-warden-gpuio binary")
    parser.add_argument("--bench-bin", default=None, help="Path to rvisor-bench binary")
    parser.add_argument(
        "--fixture-bin",
        default=None,
        help="Optional static musl guest binary (defaults to an inline static ELF64 GPU probe)",
    )
    parser.add_argument("--json", action="store_true", help="Emit structured JSON summary to stdout")
    parser.add_argument("--timeout", type=float, default=30.0, help="Per-case subprocess timeout in seconds (default: 30)")
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline checks and any built binary checks without failing when binaries are absent",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    warden_bin = _discover_binary(args.warden_bin, "rvisor-warden")
    gpuio_bin = _discover_binary(args.gpuio_bin, "rvisor-warden-gpuio")
    bench_bin = _discover_binary(args.bench_bin, "rvisor-bench")
    if args.fixture_bin:
        explicit_fixture = _discover_fixture(args.fixture_bin)
        if explicit_fixture is None:
            print(
                f"error: explicit --fixture-bin does not exist or is not executable: {args.fixture_bin}",
                file=sys.stderr,
            )
            return 2
    else:
        explicit_fixture = None
    discovered_fixture = explicit_fixture or _discover_fixture(None)

    results: list[CaseResult] = [
        _run_case(
            "broker_cli_and_ready",
            lambda: case_broker_cli_and_ready(gpuio_bin, args.timeout, args.self_test),
        ),
        _run_case(
            "warden_cli_fail_closed",
            lambda: case_warden_cli_fail_closed(warden_bin, args.timeout, args.self_test),
        ),
        _run_case(
            "warden_live_broker_and_driver_layer",
            lambda: case_warden_live_broker_and_driver_layer(
                warden_bin, explicit_fixture, args.timeout, args.self_test
            ),
        ),
        _run_case(
            "warden_gpu_snapshot_refuses_missing_checkpoint_helper",
            lambda: case_warden_gpu_snapshot_refuses_missing_checkpoint_helper(
                warden_bin, args.timeout, args.self_test
            ),
        ),
        _run_case(
            "bench_scoreboard_self_test",
            lambda: case_bench_scoreboard_self_test(bench_bin, args.timeout, args.self_test),
        ),
        _run_case(
            "abi_extractor_self_test",
            lambda: case_abi_extractor_self_test(args.timeout),
        ),
    ]

    passed = sum(1 for r in results if r.status == "pass")
    skipped = sum(1 for r in results if r.status == "skip")
    failed = sum(1 for r in results if r.status == "fail")

    report: dict[str, Any] = {
        "environment": {
            "python": platform.python_version(),
            "system": platform.system(),
            "release": platform.release(),
            "machine": platform.machine(),
            "cpu_count": os.cpu_count(),
            "self_test": args.self_test,
            "warden_bin": warden_bin,
            "gpuio_bin": gpuio_bin,
            "bench_bin": bench_bin,
            "fixture_bin": discovered_fixture,
        },
        "summary": {
            "passed": passed,
            "skipped": skipped,
            "failed": failed,
            "total": len(results),
        },
        "cases": [asdict(r) for r in results],
    }

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        env = report["environment"]
        print(
            f"=== rvisor gpu e2e ({env['system']} {env['release']} {env['machine']}, "
            f"Python {env['python']}, self_test={args.self_test}) ==="
        )
        for r in results:
            tag = r.status.upper()
            print(f"[{tag:<4}] {r.tier}.{r.name:<40} ({r.duration_ms:6.2f} ms)  {r.detail}")
        print(f"\nSummary: {passed} passed, {skipped} skipped, {failed} failed ({len(results)} total)")

    return 0 if failed == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
