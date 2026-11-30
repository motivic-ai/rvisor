"""A sandbox's console over `GET /v1/sandboxes/<id>/attach`, upgraded to `rvisor-console/1`.

After the `101` both directions carry frames `[type: u8][len: u32 LE][payload]`,
`len <= 65536`. Either side ignores a type it does not know. A server sends an empty
`Output` frame on a stream that carried nothing for a while (a heartbeat).
"""

from __future__ import annotations

from dataclasses import dataclass
import os
import select
import signal
import socket
import struct
import threading
from typing import Any

from .errors import TransportError

CONSOLE_PROTOCOL = "rvisor-console/1"
MAX_FRAME_PAYLOAD = 65536

FRAME_STDIN = 1
FRAME_STDIN_EOF = 2
FRAME_RESIZE = 3
FRAME_START = 16
FRAME_OUTPUT = 17
FRAME_EXIT = 18

_HEADER = struct.Struct("<BI")

EXIT_REASON_EXITED = 0
EXIT_REASON_SIGNALED = 1
EXIT_REASON_KILLED = 3


@dataclass(frozen=True)
class ConsoleStart:
    """Offset of the first output byte that follows."""

    offset: int


@dataclass(frozen=True)
class ConsoleExit:
    """How the sandbox's main process ended, as in its exit record. The last event."""

    reason: int
    code: int

    @property
    def status(self) -> int:
        """The status a shell would report: the exit code, or 128 + the signal number."""
        if self.reason == EXIT_REASON_EXITED:
            return self.code & 0xFF
        if self.reason == EXIT_REASON_SIGNALED:
            return 128 + (self.code & 0x7F)
        if self.reason == EXIT_REASON_KILLED:
            return 137
        return 1


@dataclass(frozen=True)
class SandboxOutput:
    """What `GET /v1/sandboxes/<id>/output` returned."""

    offset: int
    next: int
    data: bytes


class ConsoleSession:
    """An attached console. `recv` belongs to one thread; the send methods may be called
    from any thread, and each frame is written whole.

    With `heartbeat_timeout` (seconds), once the server has sent a heartbeat, a `recv` that
    sees no frame for that long raises `TransportError`: a server that sends no heartbeats
    is never declared dead for being quiet. On TLS a connection that dies in the middle of a
    record is not noticed: the wait sees the first part as readable and the read then blocks.
    """

    def __init__(
        self,
        sock: socket.socket,
        initial: bytes = b"",
        heartbeat_timeout: float | None = None,
    ) -> None:
        self._sock = sock
        self._buf = bytearray(initial)
        self._send_lock = threading.Lock()
        self._heartbeat_timeout = heartbeat_timeout if heartbeat_timeout else None
        self.heartbeat_armed = False

    def fileno(self) -> int:
        return self._sock.fileno()

    def buffered(self) -> bool:
        """`True` when `recv` has a whole frame without reading the socket."""
        if len(self._buf) < _HEADER.size:
            return False
        _, length = _HEADER.unpack_from(self._buf)
        return len(self._buf) >= _HEADER.size + length

    def _wait_readable(self) -> None:
        """Wait for the socket under the armed heartbeat timeout. The socket itself stays
        blocking, so sends from other threads keep waiting as backpressure."""
        if not self.heartbeat_armed or getattr(self._sock, "pending", lambda: 0)():
            return
        timeout = self._heartbeat_timeout
        if hasattr(select, "poll"):
            poller = select.poll()
            poller.register(self._sock, select.POLLIN)
            ready = poller.poll(timeout * 1000.0)
        else:
            ready = select.select([self._sock], [], [], timeout)[0]
        if not ready:
            raise TransportError(
                f"no frame from the server for {timeout} s although it sends heartbeats: "
                "the connection is dead"
            )

    def _fill(self, n: int) -> None:
        while len(self._buf) < n:
            self._wait_readable()
            chunk = self._sock.recv(max(65536, n - len(self._buf)))
            if not chunk:
                raise TransportError("console stream ended without an exit frame")
            self._buf += chunk

    def recv(self) -> ConsoleStart | bytes | ConsoleExit:
        """Block for the next event: a `ConsoleStart`, output bytes, or the `ConsoleExit`."""
        while True:
            try:
                self._fill(_HEADER.size)
                frame_type, length = _HEADER.unpack_from(self._buf)
                if length > MAX_FRAME_PAYLOAD:
                    raise TransportError(f"console frame of {length} bytes exceeds {MAX_FRAME_PAYLOAD}")
                self._fill(_HEADER.size + length)
            except OSError as exc:
                raise TransportError(f"console stream failed: {exc}") from exc
            payload = bytes(self._buf[_HEADER.size : _HEADER.size + length])
            del self._buf[: _HEADER.size + length]
            if frame_type == FRAME_START:
                if length < 8:
                    raise TransportError(f"console start frame too short ({length} bytes)")
                return ConsoleStart(struct.unpack_from("<Q", payload)[0])
            if frame_type == FRAME_EXIT:
                if length < 5:
                    raise TransportError(f"console exit frame too short ({length} bytes)")
                reason, code = struct.unpack_from("<Bi", payload)
                return ConsoleExit(reason, code)
            if frame_type == FRAME_OUTPUT and payload:
                return payload
            if frame_type == FRAME_OUTPUT and self._heartbeat_timeout:
                self.heartbeat_armed = True

    def _send(self, frame_type: int, payload: bytes = b"") -> None:
        frame = _HEADER.pack(frame_type, len(payload)) + payload
        try:
            with self._send_lock:
                self._sock.sendall(frame)
        except OSError as exc:
            raise TransportError(f"console stream failed: {exc}") from exc

    def send_stdin(self, data: bytes) -> None:
        """Bytes for the guest's stdin, sent at once."""
        view = memoryview(data)
        for start in range(0, len(view), MAX_FRAME_PAYLOAD):
            self._send(FRAME_STDIN, bytes(view[start : start + MAX_FRAME_PAYLOAD]))

    def close_stdin(self) -> None:
        """The guest reads end of file on its stdin."""
        self._send(FRAME_STDIN_EOF)

    def resize(self, rows: int, cols: int) -> None:
        self._send(FRAME_RESIZE, struct.pack("<HH", rows, cols))

    def close(self) -> None:
        try:
            self._sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self._sock.close()

    def __enter__(self) -> ConsoleSession:
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()


def _write_all(fd: int, data: bytes) -> None:
    view = memoryview(data)
    while view:
        view = view[os.write(fd, view) :]


def _window_size(fd: int) -> tuple[int, int] | None:
    try:
        size = os.get_terminal_size(fd)
    except OSError:
        return None
    return size.lines, size.columns


def interact(
    session: ConsoleSession,
    *,
    raw: bool | None = None,
    stdin_fd: int = 0,
    stdout_fd: int = 1,
) -> int:
    """Pump the local terminal (or any pair of fds) to `session` until the sandbox's main
    process exits; returns the status to exit with.

    `raw` (default: whether `stdin_fd` is a terminal) puts the terminal in raw mode for the
    session and forwards its size after the first start and on every `SIGWINCH`. The
    terminal is restored on every way out. Without a terminal, the end of `stdin_fd` is
    forwarded as end of file. When called on the main thread, `SIGTERM` and `SIGHUP` end the
    session with `SystemExit(128 + signal)` instead of killing the process outright.
    """
    is_tty = os.isatty(stdin_fd)
    raw = is_tty if raw is None else raw
    wake_r, wake_w = os.pipe()
    os.set_blocking(wake_w, False)
    stop = threading.Event()
    winch = threading.Event()

    def poke() -> None:
        try:
            os.write(wake_w, b"\0")
        except OSError:
            pass

    def pump_stdin() -> None:
        reading = True
        while not stop.is_set():
            fds = [stdin_fd, wake_r] if reading else [wake_r]
            ready, _, _ = select.select(fds, [], [])
            if wake_r in ready:
                os.read(wake_r, 512)
            try:
                if winch.is_set():
                    winch.clear()
                    size = _window_size(stdin_fd)
                    if size is not None:
                        session.resize(*size)
                if reading and stdin_fd in ready:
                    data = os.read(stdin_fd, 4096)
                    if data:
                        session.send_stdin(data)
                    else:
                        reading = False
                        session.close_stdin()
            except (OSError, TransportError):
                return

    def on_winch(_signum: int, _frame: Any) -> None:
        winch.set()
        poke()

    def on_exit_signal(signum: int, _frame: Any) -> None:
        raise SystemExit(128 + signum)

    saved_handlers: list[tuple[int, Any]] = []
    if threading.current_thread() is threading.main_thread():
        wanted = [(signal.SIGTERM, on_exit_signal), (signal.SIGHUP, on_exit_signal)]
        if is_tty:
            wanted.append((signal.SIGWINCH, on_winch))
        for signum, handler in wanted:
            saved_handlers.append((signum, signal.signal(signum, handler)))

    saved_termios = None
    thread = threading.Thread(target=pump_stdin, name="rvisor-console-stdin", daemon=True)
    try:
        if raw:
            import termios
            import tty

            saved_termios = termios.tcgetattr(stdin_fd)
            tty.setraw(stdin_fd)
        thread.start()
        started = False
        while True:
            event = session.recv()
            if isinstance(event, ConsoleStart):
                if not started and is_tty:
                    winch.set()
                    poke()
                started = True
            elif isinstance(event, ConsoleExit):
                return event.status
            else:
                _write_all(stdout_fd, event)
    finally:
        if saved_termios is not None:
            import termios

            try:
                termios.tcsetattr(stdin_fd, termios.TCSANOW, saved_termios)
            except termios.error:
                pass
        for signum, handler in saved_handlers:
            signal.signal(signum, handler)
        stop.set()
        poke()
        if thread.ident is not None:
            thread.join(timeout=1.0)
        if not thread.is_alive():
            os.close(wake_r)
            os.close(wake_w)
