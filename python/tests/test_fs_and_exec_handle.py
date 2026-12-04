"""Mock-HTTP tests for direct sandbox filesystem (`#2893`) and unified `ExecHandle` (`#2894`)."""

from __future__ import annotations

import gc
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
import unittest
import urllib.parse
import warnings

import rvisor
from rvisor import Client, ExecHandle, ExecResult, NotFoundError, Sandbox, SandboxFs, TransportError
from rvisor.exec_handle import (
    MAX_EXEC_BUFFER_BYTES,
    ExecStateKind,
    ExecStreamChunk,
    ExecStreamDone,
    ExecStreamKind,
    ExecStreamTruncated,
)
from rvisor.fs import (
    MAX_FS_PATH_BYTES,
    FsFileKind,
    FsWatchEventKind,
)
from rvisor.types import SandboxInfo

JOB_ID = "job-0000000000000001"


class _MockFsExecServer:
    def __init__(self) -> None:
        self.poll_count = 0
        self.last_requests: list[tuple[str, str, dict[str, str], bytes]] = []
        self.all_bytes = bytes(range(256))
        outer = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: object) -> None:
                return

            def _record(self) -> tuple[str, dict[str, list[str]], bytes]:
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length) if length > 0 else b""
                hdrs = {k.lower(): v for k, v in self.headers.items()}
                outer.last_requests.append((self.command, self.path, hdrs, body))
                parsed = urllib.parse.urlsplit(self.path)
                return parsed.path, urllib.parse.parse_qs(parsed.query), body

            def _send_json(self, status: int, obj: object) -> None:
                raw = json.dumps(obj).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _send_chunked(self, content_type: str, chunks: list[bytes]) -> None:
                self.send_response(200)
                self.send_header("Content-Type", content_type)
                self.send_header("Transfer-Encoding", "chunked")
                self.send_header("Connection", "close")
                self.end_headers()
                for ch in chunks:
                    self.wfile.write(f"{len(ch):x}\r\n".encode("ascii"))
                    self.wfile.write(ch)
                    self.wfile.write(b"\r\n")
                self.wfile.write(b"0\r\n\r\n")
                self.wfile.flush()

            def do_GET(self) -> None:
                path, qs, _ = self._record()
                if path == f"/v1/sandboxes/{JOB_ID}/fs/stat":
                    self._send_json(
                        200,
                        {
                            "kind": "symlink",
                            "size": 10,
                            "mode": 0o120777,
                            "uid": 0,
                            "gid": 0,
                            "nlink": 1,
                            "ino": 7,
                            "atime_ns": 1,
                            "mtime_ns": 2,
                            "ctime_ns": 3,
                            "symlink_target": "/etc/hosts",
                        },
                    )
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/fs/ls":
                    self._send_json(
                        200,
                        {
                            "path": qs.get("path", ["/"])[0],
                            "entries": [
                                {
                                    "name": "data.bin",
                                    "kind": "regular",
                                    "ino": 9,
                                    "size": 256,
                                    "mode": 0o644,
                                    "mtime_ns": 123,
                                }
                            ],
                        },
                    )
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/fs/file":
                    offset = int(qs.get("offset", ["0"])[0])
                    max_bytes = qs.get("max_bytes")
                    data = outer.all_bytes[offset:]
                    if max_bytes is not None:
                        data = data[: int(max_bytes[0])]
                    self.send_response(200)
                    self.send_header("Content-Type", "application/octet-stream")
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/fs/watch":
                    if qs.get("path") == ["/bad-schema"]:
                        self._send_chunked(
                            "application/x-ndjson",
                            [
                                b'{"watch_id":3,"seq":1,"kind":"create","path":"/w/bad","is_dir":false}\n',
                            ],
                        )
                    elif qs.get("recursive") == ["true"]:
                        self._send_chunked(
                            "text/event-stream",
                            [
                                b": ping\n\n",
                                b'data: {"watch_id":1,"seq":1,"kind":"created","path":"/w/a","is_dir":false}\n\n',
                                b'data: {"watch_id":1,"seq":2,"kind":"renamed","path":"/w/b","old_path":"/w/a","is_dir":false}',
                            ],
                        )
                    else:
                        self._send_chunked(
                            "application/x-ndjson",
                            [
                                b'{"watch_id":2,"seq":1,"kind":"modified","path":"/w/x","is_dir":false}\n',
                                b'{"watch_id":2,"seq":2,"kind":"deleted","path":"/w/x","is_dir":false}\n',
                            ],
                        )
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/exec/exec-1":
                    outer.poll_count += 1
                    if outer.poll_count == 1:
                        self._send_json(
                            200,
                            {
                                "exec_id": "exec-1",
                                "state": "running",
                                "pid": 55,
                                "stdout_bytes": 6,
                                "stderr_bytes": 0,
                                "stdout_dropped_bytes": 0,
                                "stderr_dropped_bytes": 0,
                            },
                        )
                    else:
                        self._send_json(
                            200,
                            {
                                "exec_id": "exec-1",
                                "state": "exited",
                                "pid": 55,
                                "exit_code": 0,
                                "stdout_bytes": 12,
                                "stderr_bytes": 4,
                                "stdout_dropped_bytes": 0,
                                "stderr_dropped_bytes": 0,
                            },
                        )
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/exec/exec-1/output":
                    self._send_json(
                        200,
                        {
                            "exec_id": "exec-1",
                            "stdout": "world\n",
                            "stdout_offset": int(qs.get("stdout_offset", ["0"])[0]),
                            "stdout_next_offset": 12,
                            "stderr": "warn",
                            "stderr_offset": int(qs.get("stderr_offset", ["0"])[0]),
                            "stderr_next_offset": 4,
                            "done": True,
                        },
                    )
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/exec/exec-1/stream":
                    self._send_chunked(
                        "application/x-ndjson",
                        [
                            b'{"type":"chunk","exec_id":"exec-1","stream":"stdout","offset":0,"data":"hello\\n"}\n',
                            b'data: {"type":"truncated","exec_id":"exec-1","stream":"stderr","dropped_until":64}\n',
                            b'{"type":"done","exec_id":"exec-1","state":"exited","exit_code":0}',
                        ],
                    )
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/exec/exec-bad-schema/stream":
                    self._send_chunked(
                        "application/x-ndjson",
                        [
                            b'{"type":"bogus","exec_id":"exec-bad-schema"}\n',
                        ],
                    )
                    return
                self._send_json(404, {"error": "not_found", "message": "missing"})

            def do_POST(self) -> None:
                path, _, body = self._record()
                payload = json.loads(body.decode("utf-8")) if body else {}
                if path == f"/v1/sandboxes/{JOB_ID}/fs/mkdir":
                    self._send_json(200, {"ok": True, "path": payload["path"]})
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/fs/mv":
                    self._send_json(200, {"ok": True, "path": payload["dst"]})
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/exec/start":
                    self._send_json(
                        200,
                        {"exec_id": "exec-1", "pid": 55, "state": "running"},
                    )
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/exec":
                    self._send_json(
                        200,
                        {"exit_code": 0, "stdout": "sync\n", "stderr": ""},
                    )
                    return
                if path == f"/v1/sandboxes/{JOB_ID}/exec/exec-1/kill":
                    self._send_json(
                        200,
                        {
                            "exec_id": "exec-1",
                            "signaled": True,
                            "signal": payload.get("signal", 15),
                        },
                    )
                    return
                self._send_json(404, {"error": "not_found", "message": "missing"})

            def do_PUT(self) -> None:
                path, qs, body = self._record()
                if path == f"/v1/sandboxes/{JOB_ID}/fs/file":
                    self._send_json(200, {"ok": True, "path": qs["path"][0]})
                    return
                self._send_json(404, {"error": "not_found", "message": "missing"})

            def do_DELETE(self) -> None:
                path, qs, _ = self._record()
                if path == f"/v1/sandboxes/{JOB_ID}/fs":
                    self._send_json(200, {"deleted": True, "id": qs["path"][0]})
                    return
                self._send_json(404, {"error": "not_found", "message": "missing"})

        self._httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._httpd.server_address[1]}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5.0)


class TestFsAndExecHandle(unittest.TestCase):
    def setUp(self) -> None:
        self.srv = _MockFsExecServer()
        self.client = Client(self.srv.url)
        self.sb = Sandbox(
            client=self.client,
            _info=SandboxInfo(job_id=JOB_ID, state="running"),
            _track=False,
        )

    def tearDown(self) -> None:
        self.client.close()
        self.srv.close()

    def test_top_level_exports_and_all_budget(self) -> None:
        self.assertLessEqual(len(rvisor.__all__), 32)
        self.assertIs(rvisor.SandboxFs, SandboxFs)
        self.assertIs(rvisor.ExecHandle, ExecHandle)

    def test_fs_crud_raw_binary_and_watch(self) -> None:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always", ResourceWarning)

            fs = self.sb.fs
            self.assertIsInstance(fs, SandboxFs)

            st = fs.stat("/workspace/my file.txt", follow_symlinks=True, as_root=True)
            self.assertEqual(st.kind, FsFileKind.SYMLINK)
            self.assertEqual(st.symlink_target, "/etc/hosts")
            _, stat_target, _, _ = self.srv.last_requests[-1]
            self.assertIn("path=%2Fworkspace%2Fmy%20file.txt", stat_target)
            self.assertNotIn("+", stat_target)

            ls = fs.ls("/workspace")
            self.assertEqual(len(ls.entries), 1)
            self.assertEqual(ls.entries[0].name, "data.bin")

            mk = fs.mkdir("/workspace/sub", mode=0o750, parents=True, as_root=True)
            self.assertTrue(mk.ok)

            mv = fs.mv("/a", "/b", replace=True)
            self.assertEqual(mv.path, "/b")

            rm = fs.rm("/workspace/sub", recursive=True, force=True)
            self.assertTrue(rm.deleted)

            wr = fs.write_bytes(
                "/workspace/data.bin",
                self.srv.all_bytes,
                mode=0o600,
                create_parents=True,
            )
            self.assertTrue(wr.ok)
            method, target, hdrs, body = self.srv.last_requests[-1]
            self.assertEqual(method, "PUT")
            self.assertEqual(hdrs.get("content-type"), "application/octet-stream")
            self.assertIn("atomic=true", target)
            self.assertEqual(body, self.srv.all_bytes)

            got = fs.read_bytes("/workspace/data.bin", offset=4, max_bytes=8)
            self.assertEqual(got, self.srv.all_bytes[4:12])

            with fs.watch("/w", recursive=True) as stream:
                sse_events = list(stream)
            self.assertEqual(len(sse_events), 2)
            self.assertEqual(sse_events[0].kind, FsWatchEventKind.CREATED)
            self.assertEqual(sse_events[1].kind, FsWatchEventKind.RENAMED)
            self.assertEqual(sse_events[1].old_path, "/w/a")

            with fs.watch("/w") as stream:
                first_only = next(stream)
            self.assertEqual(first_only.kind, FsWatchEventKind.MODIFIED)

            self.assertEqual(caught, [])

    def test_exec_handle_lifecycle_and_sandbox_exec_modes(self) -> None:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always", ResourceWarning)

            # Default sb.exec returns ExecResult (backwards-compatible).
            sync_res = self.sb.exec("echo", "sync")
            self.assertIsInstance(sync_res, ExecResult)
            self.assertEqual(sync_res.stdout, "sync\n")

            # background=True returns ExecHandle.
            handle = self.sb.exec(
                "sh",
                "-c",
                "echo hello",
                background=True,
                stream=True,
                workdir="/workspace",
                env={"A": "1"},
                max_output_buffer_bytes=65536,
            )
            self.assertIsInstance(handle, ExecHandle)
            self.assertEqual(handle.exec_id, "exec-1")
            self.assertEqual(handle.pid, 55)
            self.assertEqual(handle.initial_state, ExecStateKind.RUNNING)

            waited = handle.wait(poll_interval=0.005, timeout=2.0)
            self.assertEqual(waited.state, ExecStateKind.EXITED)
            self.assertEqual(waited.exit_code, 0)
            self.assertGreaterEqual(self.srv.poll_count, 2)

            out = handle.output(stdout_offset=6, stderr_offset=0, max_bytes=1024)
            self.assertEqual(out.stdout, "world\n")
            self.assertEqual(out.stdout_next_offset, 12)
            self.assertEqual(out.stderr, "warn")
            self.assertTrue(out.done)

            killed = handle.kill(signal=15)
            self.assertTrue(killed.signaled)
            self.assertEqual(killed.signal, 15)

            with handle.stream() as stream:
                events = list(stream)
            self.assertEqual(
                events,
                [
                    ExecStreamChunk(
                        exec_id="exec-1",
                        stream=ExecStreamKind.STDOUT,
                        offset=0,
                        data="hello\n",
                    ),
                    ExecStreamTruncated(
                        exec_id="exec-1",
                        stream=ExecStreamKind.STDERR,
                        dropped_until=64,
                    ),
                    ExecStreamDone(
                        exec_id="exec-1",
                        state=ExecStateKind.EXITED,
                        exit_code=0,
                    ),
                ],
            )

            missing = self.client.exec_handle(JOB_ID, "exec-missing")
            with self.assertRaises(NotFoundError):
                missing.poll()

            self.assertEqual(caught, [])

    def test_validation_errors(self) -> None:
        fs = self.sb.fs
        with self.assertRaises(ValueError):
            fs.stat("")
        with self.assertRaises(ValueError):
            fs.stat("/a\x00b")
        with self.assertRaises(ValueError):
            fs.stat("/" * (MAX_FS_PATH_BYTES + 1))

        with self.assertRaises(ValueError):
            self.client.exec_start(JOB_ID, [])
        with self.assertRaises(ValueError):
            self.client.exec_start(
                JOB_ID, ["true"], max_output_buffer_bytes=MAX_EXEC_BUFFER_BYTES + 1
            )
        handle = self.client.exec_handle(JOB_ID, "exec-1")
        with self.assertRaises(ValueError):
            handle.kill(signal=0)
        with self.assertRaises(ValueError):
            handle.kill(signal=65)
        with self.assertRaises(ValueError):
            self.client.exec_handle(JOB_ID, "../bad")

    def test_watch_event_kind_canonical_discriminants_and_rejects_legacy(self) -> None:
        for expected in (
            FsWatchEventKind.CREATED,
            FsWatchEventKind.MODIFIED,
            FsWatchEventKind.DELETED,
            FsWatchEventKind.RENAMED,
            FsWatchEventKind.ATTR_CHANGED,
            FsWatchEventKind.OVERFLOW,
        ):
            self.assertEqual(FsWatchEventKind.from_wire(expected.value), expected)
        for legacy in ("create", "modify", "delete", "rename", "attrib"):
            with self.assertRaises(TransportError):
                FsWatchEventKind.from_wire(legacy)

    def test_streams_close_on_schema_parse_failure_without_resource_warning(self) -> None:
        watch_stream = self.sb.fs.watch("/bad-schema")
        with self.assertRaises(TransportError):
            next(watch_stream)
        self.assertTrue(watch_stream._stream._closed)
        del watch_stream

        exec_stream = self.client.exec_handle(JOB_ID, "exec-bad-schema").stream()
        with self.assertRaises(TransportError):
            next(exec_stream)
        self.assertTrue(exec_stream._stream._closed)
        del exec_stream

        gc.collect()


if __name__ == "__main__":
    unittest.main()
