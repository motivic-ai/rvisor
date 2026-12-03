"""Console attach (`rvisor-console/1`) and output against a stand-in server on `127.0.0.1:0`."""

from __future__ import annotations

import fcntl
import json
import os
import pty
import signal
import socket
import struct
import termios
import threading
import time
import unittest

from rvisor import Client, ConsoleExit, ConsoleStart, Sandbox
from rvisor.console import interact
from rvisor.errors import ApiError, ConfigurationError, NotFoundError, TransportError

API_KEY = "console-test-key"
WAIT = 10.0


def _frame(frame_type: int, payload: bytes = b"") -> bytes:
    return struct.pack("<BI", frame_type, len(payload)) + payload


def _read_exact(conn: socket.socket, n: int) -> bytes | None:
    buf = b""
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            return None
        buf += chunk
    return buf


class _ConsoleStub:
    """Answers `GET /v1/sandboxes/job-0000000000000001` and its `attach` and `output`; `job-0000000000000002` has no
    console, `job-0000000000000003` drops the stream after `Start`. The console echoes stdin, reports a resize as a
    line, and ends with exit code 3 on `StdinEof` or a Ctrl-D byte."""

    def __init__(self) -> None:
        self.requests: list[tuple[str, dict[str, str]]] = []
        self.frames: list[tuple[int, int]] = []
        self.output = b"0123456789"
        self._listener = socket.create_server(("127.0.0.1", 0))
        self._listener.settimeout(0.05)
        self.url = f"http://127.0.0.1:{self._listener.getsockname()[1]}"
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._accept, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._stop.set()
        self._thread.join()
        self._listener.close()

    def _accept(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._listener.accept()
            except (socket.timeout, InterruptedError):
                continue
            conn.settimeout(None)
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn: socket.socket) -> None:
        with conn:
            head = b""
            while b"\r\n\r\n" not in head:
                chunk = conn.recv(4096)
                if not chunk:
                    return
                head += chunk
            request_line, *lines = head.split(b"\r\n\r\n", 1)[0].decode().split("\r\n")
            headers = {k.strip().lower(): v.strip() for k, _, v in (ln.partition(":") for ln in lines)}
            target = request_line.split(" ")[1]
            self.requests.append((target, headers))
            path, _, query = target.partition("?")
            if headers.get("authorization") != f"Bearer {API_KEY}":
                return self._reply(conn, 401, b'{"error":"unauthorized","message":"bad key"}')
            if path == "/v1/sandboxes/job-0000000000000001":
                return self._reply(conn, 200, json.dumps({"job_id": "job-0000000000000001", "state": "running"}).encode())
            if path == "/v1/sandboxes/job-0000000000000001/output":
                offset = int(dict(kv.split("=") for kv in query.split("&"))["offset"])
                data = self.output[offset:]
                extra = f"X-Rvisor-Output-Offset: {offset}\r\nX-Rvisor-Output-Next: {offset + len(data)}\r\n"
                return self._reply(conn, 200, data, "application/octet-stream", extra)
            if path == "/v1/sandboxes/job-0000000000000006/attach":
                # Armed by a heartbeat, then not reading for a while: the client's sends wait.
                conn.sendall(
                    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n"
                    b"Upgrade: rvisor-console/1\r\n\r\n"
                    + _frame(16, struct.pack("<Q", 0))
                    + _frame(17)
                    + _frame(17, b"go")
                )
                time.sleep(0.5)
                self.stdin_bytes = 0
                while True:
                    header = _read_exact(conn, 5)
                    if header is None:
                        return None
                    frame_type, length = struct.unpack("<BI", header)
                    _read_exact(conn, length)
                    if frame_type == 2:
                        conn.sendall(_frame(18, struct.pack("<Bi", 0, 0)))
                        return None
                    self.stdin_bytes += length
            if path in ("/v1/sandboxes/job-0000000000000004/attach", "/v1/sandboxes/job-0000000000000005/attach"):
                conn.sendall(
                    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n"
                    b"Upgrade: rvisor-console/1\r\n\r\n" + _frame(16, struct.pack("<Q", 0))
                )
                if path.startswith("/v1/sandboxes/job-0000000000000004"):
                    # A heartbeat between two outputs, another, then silence on an open stream.
                    conn.sendall(_frame(17, b"a") + _frame(17) + _frame(17, b"b") + _frame(17))
                    conn.recv(1)
                else:
                    # No heartbeats at all, quiet for a while, then the exit.
                    time.sleep(0.6)
                    conn.sendall(_frame(18, struct.pack("<Bi", 0, 0)))
                return None
            if path == "/v1/sandboxes/job-0000000000000002/attach":
                return self._reply(conn, 409, b'{"error":"no_console","message":"no console"}')
            if path == "/v1/sandboxes/job-0000000000000001/attach" or path == "/v1/sandboxes/job-0000000000000003/attach":
                offset = int(dict(kv.split("=") for kv in query.split("&"))["offset"])
                conn.sendall(
                    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n"
                    b"Upgrade: rvisor-console/1\r\n\r\n"
                    + _frame(16, struct.pack("<Q", offset))
                    + _frame(99, b"from the future")
                    + _frame(17, b"hello$ ")
                )
                if path.startswith("/v1/sandboxes/job-0000000000000001"):
                    self._console(conn)
                return None
            return self._reply(conn, 404, b'{"error":"not_found","message":"sandbox not found"}')

    @staticmethod
    def _reply(conn: socket.socket, status: int, body: bytes, ctype: str = "application/json", extra: str = "") -> None:
        conn.sendall(
            f"HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {len(body)}\r\n{extra}"
            f"Connection: close\r\n\r\n".encode()
            + body
        )

    def _console(self, conn: socket.socket) -> None:
        while True:
            header = _read_exact(conn, 5)
            if header is None:
                return
            frame_type, length = struct.unpack("<BI", header)
            payload = _read_exact(conn, length) or b""
            self.frames.append((frame_type, length))
            if frame_type == 2 or (frame_type == 1 and b"\x04" in payload):
                conn.sendall(_frame(18, struct.pack("<Bi", 0, 3)))
                return
            if frame_type == 1:
                out = _frame(17, payload)
                conn.sendall(out[:3])
                conn.sendall(out[3:])
            elif frame_type == 3:
                rows, cols = struct.unpack("<HH", payload)
                conn.sendall(_frame(17, f"[resize {rows}x{cols}]".encode()))


class ConsoleTests(unittest.TestCase):
    def setUp(self) -> None:
        self.stub = _ConsoleStub()
        self.client = Client(self.stub.url, api_key=API_KEY)

    def tearDown(self) -> None:
        self.client.close()
        self.stub.close()

    def test_attach_carries_bytes_both_ways_and_ends_with_the_exit(self) -> None:
        with self.client.attach_console("job-0000000000000001", offset=5, kill_on_close=True) as session:
            target, headers = self.stub.requests[-1]
            self.assertEqual(target, "/v1/sandboxes/job-0000000000000001/attach?offset=5&kill_on_close=1")
            self.assertEqual(headers["upgrade"], "rvisor-console/1")
            self.assertEqual(headers["connection"], "Upgrade")
            self.assertEqual(session.recv(), ConsoleStart(5))
            self.assertEqual(session.recv(), b"hello$ ")

            session.send_stdin(b"\xff\x00a")
            self.assertEqual(session.recv(), b"\xff\x00a")
            session.resize(40, 120)
            self.assertEqual(session.recv(), b"[resize 40x120]")

            big = bytes(b for b in range(256) if b != 4) * 800
            session.send_stdin(big)
            got = b""
            while len(got) < len(big):
                got += session.recv()
            self.assertEqual(got, big)
            self.assertTrue(all(length <= 65536 for _, length in self.stub.frames))

            session.close_stdin()
            exit_event = session.recv()
            self.assertEqual(exit_event, ConsoleExit(0, 3))
            self.assertEqual(exit_event.status, 3)

    def test_attach_errors_are_the_servers_answers(self) -> None:
        with self.assertRaises(NotFoundError):
            self.client.attach_console("job-004g000000000009")
        with self.assertRaises(ApiError) as caught:
            self.client.attach_console("job-0000000000000002")
        self.assertEqual(caught.exception.status, 409)
        with self.assertRaises(ApiError) as caught:
            Client(self.stub.url, api_key="wrong").attach_console("job-0000000000000001")
        self.assertEqual(caught.exception.status, 401)

    def test_attach_needs_the_http_api(self) -> None:
        with Client("rvrp://127.0.0.1:9", api_key=API_KEY) as rpc_only:
            with self.assertRaises(ConfigurationError):
                rpc_only.attach_console("job-0000000000000001")

    def test_a_stream_that_ends_without_an_exit_is_an_error(self) -> None:
        with self.client.attach_console("job-0000000000000003") as session:
            self.assertEqual(session.recv(), ConsoleStart(0))
            self.assertEqual(session.recv(), b"hello$ ")
            with self.assertRaises(TransportError):
                session.recv()

    def test_a_heartbeat_is_no_bytes_and_arms_the_liveness_timeout(self) -> None:
        with self.client.attach_console("job-0000000000000004", heartbeat_timeout=0.3) as session:
            self.assertEqual(session.recv(), ConsoleStart(0))
            self.assertEqual(session.recv(), b"a")
            self.assertFalse(session.heartbeat_armed)
            self.assertEqual(session.recv(), b"b")
            self.assertTrue(session.heartbeat_armed)
            started = time.monotonic()
            with self.assertRaises(TransportError) as caught:
                session.recv()
            self.assertIn("connection is dead", str(caught.exception))
            self.assertGreaterEqual(time.monotonic() - started, 0.25)

    def test_sends_after_the_timeout_is_armed_still_wait_for_the_server(self) -> None:
        big = b"y" * (8 << 20)
        with self.client.attach_console("job-0000000000000006", heartbeat_timeout=0.2) as session:
            self.assertEqual(session.recv(), ConsoleStart(0))
            self.assertEqual(session.recv(), b"go")
            self.assertTrue(session.heartbeat_armed)
            session.send_stdin(big)
            session.close_stdin()
            self.assertEqual(session.recv(), ConsoleExit(0, 0))
        self.assertEqual(self.stub.stdin_bytes, len(big))

    def test_a_server_without_heartbeats_is_not_declared_dead_for_being_quiet(self) -> None:
        with self.client.attach_console("job-0000000000000005", heartbeat_timeout=0.2) as session:
            self.assertEqual(session.recv(), ConsoleStart(0))
            self.assertEqual(session.recv(), ConsoleExit(0, 0))

    def test_exit_status_is_what_a_shell_reports(self) -> None:
        self.assertEqual(ConsoleExit(0, 7).status, 7)
        self.assertEqual(ConsoleExit(0, 263).status, 7)
        self.assertEqual(ConsoleExit(1, 9).status, 137)
        self.assertEqual(ConsoleExit(1, 15).status, 143)
        self.assertEqual(ConsoleExit(3, 9).status, 137)
        self.assertEqual(ConsoleExit(4, 0).status, 1)

    def test_output_returns_bytes_and_offsets(self) -> None:
        sb = Sandbox.from_id("job-0000000000000001", client=self.client)
        out = sb.output(offset=4)
        self.assertEqual((out.offset, out.next, out.data), (4, 10, b"456789"))
        self.assertEqual(self.stub.requests[-1][0], "/v1/sandboxes/job-0000000000000001/output?offset=4")

    def test_interact_without_a_terminal_forwards_stdin_and_its_end(self) -> None:
        in_r, in_w = os.pipe()
        out_r, out_w = os.pipe()
        try:
            os.write(in_w, b"abc")
            os.close(in_w)
            in_w = -1
            with self.client.attach_console("job-0000000000000001") as session:
                status = interact(session, stdin_fd=in_r, stdout_fd=out_w)
            self.assertEqual(status, 3)
            os.close(out_w)
            out_w = -1
            shown = b""
            while chunk := os.read(out_r, 4096):
                shown += chunk
            self.assertEqual(shown, b"hello$ abc")
            self.assertNotIn(3, [t for t, _ in self.stub.frames], "a resize was sent without a terminal")
            self.assertEqual(self.stub.frames[-1], (2, 0))
        finally:
            for fd in (in_r, in_w, out_r, out_w):
                if fd >= 0:
                    os.close(fd)


def _set_size(fd: int, rows: int, cols: int) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


class _Screen:
    def __init__(self, master: int) -> None:
        self.seen = b""
        self._cond = threading.Condition()
        threading.Thread(target=self._read, args=(master,), daemon=True).start()

    def _read(self, master: int) -> None:
        while True:
            try:
                chunk = os.read(master, 4096)
            except OSError:
                return
            if not chunk:
                return
            with self._cond:
                self.seen += chunk
                self._cond.notify_all()

    def wait_for(self, needle: bytes) -> None:
        with self._cond:
            if not self._cond.wait_for(lambda: needle in self.seen, timeout=WAIT):
                raise AssertionError(f"{needle!r} not on the terminal: {self.seen!r}")


@unittest.skipUnless(threading.current_thread() is threading.main_thread(), "needs the main thread")
class InteractOnATerminalTests(unittest.TestCase):
    def setUp(self) -> None:
        self.stub = _ConsoleStub()
        self.client = Client(self.stub.url, api_key=API_KEY)
        self.master, self.slave = pty.openpty()
        _set_size(self.slave, 30, 100)
        self.before = termios.tcgetattr(self.slave)
        self.screen = _Screen(self.master)

    def tearDown(self) -> None:
        os.close(self.slave)
        os.close(self.master)
        self.client.close()
        self.stub.close()

    def _drive(self, steps) -> threading.Thread:
        def run() -> None:
            try:
                steps()
            except AssertionError as exc:
                self.failure = exc
                os.write(self.master, b"\x04")

        self.failure: AssertionError | None = None
        thread = threading.Thread(target=run, daemon=True)
        thread.start()
        return thread

    def _is_raw(self) -> bool:
        lflag = termios.tcgetattr(self.slave)[3]
        return not lflag & (termios.ECHO | termios.ICANON | termios.ISIG)

    def test_raw_unbuffered_resized_and_restored(self) -> None:
        winch_before = signal.getsignal(signal.SIGWINCH)
        raw_during: list[bool] = []

        def steps() -> None:
            self.screen.wait_for(b"[resize 30x100]")
            raw_during.append(self._is_raw())
            os.write(self.master, b"Q")
            self.screen.wait_for(b"[resize 30x100]Q")
            _set_size(self.slave, 41, 132)
            os.kill(os.getpid(), signal.SIGWINCH)
            self.screen.wait_for(b"[resize 41x132]")
            os.write(self.master, b"\x04")

        driver = self._drive(steps)
        with self.client.attach_console("job-0000000000000001") as session:
            status = interact(session, stdin_fd=self.slave, stdout_fd=self.slave)
        driver.join(WAIT)
        if self.failure:
            raise self.failure
        self.assertEqual(status, 3)
        self.assertEqual(raw_during, [True])
        self.assertEqual(termios.tcgetattr(self.slave), self.before)
        self.assertEqual(signal.getsignal(signal.SIGWINCH), winch_before)

    def test_sigterm_ends_the_session_and_restores_the_terminal(self) -> None:
        term_before = signal.getsignal(signal.SIGTERM)

        def steps() -> None:
            self.screen.wait_for(b"[resize 30x100]")
            time.sleep(0.05)
            os.kill(os.getpid(), signal.SIGTERM)

        driver = self._drive(steps)
        with self.assertRaises(SystemExit) as caught:
            with self.client.attach_console("job-0000000000000001") as session:
                interact(session, stdin_fd=self.slave, stdout_fd=self.slave)
        driver.join(WAIT)
        if self.failure:
            raise self.failure
        self.assertEqual(caught.exception.code, 128 + signal.SIGTERM)
        self.assertEqual(termios.tcgetattr(self.slave), self.before)
        self.assertEqual(signal.getsignal(signal.SIGTERM), term_before)


if __name__ == "__main__":
    unittest.main()
