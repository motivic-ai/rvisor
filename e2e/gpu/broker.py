"""RVGI wire framing and scripted in-process GPU broker for GPU E2E."""

from __future__ import annotations

import array
import errno
import mmap
import os
import select
import socket
import struct
import threading

from .protocol import (
    BROKER_ERR_OS,
    BROKER_ERR_PROTOCOL,
    BROKER_ERR_UNSUPPORTED_VERSION,
    BROKER_MAGIC,
    CARD_INFO_LEN,
    CARD_INFO_SIZE,
    DEFAULT_ARENA_BASE,
    DEFAULT_MAX_IOCTL_PARAM_LEN,
    FLAG_HAS_ONE_FD,
    FLAG_HAS_TWO_FDS,
    HEADER_FMT,
    HEADER_LEN,
    MSG_ARM_POLL,
    MSG_ATTACH,
    MSG_ATTACH_REPLY,
    MSG_CLOSE_FD,
    MSG_DETACH,
    MSG_ERROR,
    MSG_FD_RESULT,
    MSG_GET_STATE,
    MSG_IOCTL,
    MSG_IOCTL_RESULT,
    MSG_OK,
    MSG_OPEN_DEVICE,
    MSG_PING,
    MSG_POLL_LATCHED,
    MSG_POLL_NOTIFIER,
    MSG_POLL_NOTIFIER_FD,
    MSG_PONG,
    MSG_TAKE_POLL_LATCH,
    NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
    NV_ESC_CARD_INFO_IOWR,
    NV_ESC_RM_ALLOC_IOWR,
    NV_ESC_RM_CONTROL_IOWR,
    NV_ESC_RM_FREE_IOWR,
    PROTOCOL_VERSION,
    SCRIPTED_ARENA_SIZE,
    SCRIPTED_DRIVER_VERSION,
    SCRIPTED_GUEST_PCI,
    SCRIPTED_GUEST_UUID,
    SCRIPTED_HOST_PCI,
    SCRIPTED_HOST_UUID,
    UUID_PARAMS_LEN,
    UUID_PARAMS_OFFSET,
)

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


