"""Comprehensive tool handler tests for all 27 `rvisor-mcp` tools."""

from __future__ import annotations

import base64
import json
import unittest
from typing import Any, Mapping, Sequence
import urllib.parse

from rvisor.errors import ApiError
from rvisor.exec_handle import ExecHandle, ExecStateKind
from rvisor.mcp import McpConfig, RvisorMcpServer
from rvisor.transport import RawHttpResponse
from rvisor.types import (
    ExecResult,
    ExitReason,
    JobRuntime,
    SandboxExit,
    SandboxInfo,
    SandboxList,
    Snapshot,
    SnapshotMode,
    TerminateOutcome,
    TerminateResponse,
    TunnelAuth,
    TunnelInfo,
)

# Minimal valid PNG header + IHDR bytes for desktop_screenshot verification.
_SAMPLE_PNG = (
    b"\x89PNG\r\n\x1a\n"
    b"\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde"
)


class _MockRvisorClient:
    """In-memory mock of `rvisor.Client` covering lifecycle, FS, exec, state, and desktop calls."""

    def __init__(self) -> None:
        self._api_key = "rvk_mocksecretkey999"
        self.calls: list[tuple[str, Any]] = []
        self._clone_seq = 0
        self.files: dict[str, bytes] = {
            "/app/hello.txt": b"hello world",
            "/app/big.txt": b"A" * 1024,
        }
        self.snapshot_409_when_no_gpu = False
        self.exec_stdout_override: str | None = None
        self.exit_override: SandboxExit | None = None

    def close(self) -> None:
        return

    # --- Lifecycle ---
    def create_sandbox(self, **kwargs: Any) -> SandboxInfo:
        self.calls.append(("create_sandbox", kwargs))
        rt = JobRuntime.coerce(kwargs["runtime"]) if kwargs.get("runtime") else JobRuntime.WARDEN
        return SandboxInfo(
            job_id="job-00000000000000aa",
            state="running",
            runtime=rt,
            image=kwargs.get("image"),
            region=(kwargs.get("regions") or [kwargs.get("region")])[0]
            if (kwargs.get("regions") or kwargs.get("region"))
            else None,
        )

    def list_sandboxes(self, **kwargs: Any) -> SandboxList:
        self.calls.append(("list_sandboxes", kwargs))
        return SandboxList(
            sandboxes=(
                SandboxInfo(job_id="job-00000000000000aa", state="running", image="ubuntu-slim:latest"),
            ),
            next_cursor="cur-next-1",
        )

    def get_sandbox(self, job_id: str) -> SandboxInfo:
        self.calls.append(("get_sandbox", job_id))
        return SandboxInfo(
            job_id=job_id,
            state="exited" if self.exit_override is not None else "running",
            image="ubuntu-slim:latest",
            exit=self.exit_override,
        )

    def terminate_sandbox(self, job_id: str, *, grace: float | None = None, grace_ms: int | None = None) -> TerminateResponse:
        self.calls.append(("terminate_sandbox", {"job_id": job_id, "grace": grace, "grace_ms": grace_ms}))
        return TerminateResponse(job_id=job_id, status=TerminateOutcome.DELIVERED)

    def create_tunnel(self, job_id: str, port: int, *, auth: TunnelAuth = TunnelAuth.TOKEN) -> TunnelInfo:
        self.calls.append(("create_tunnel", {"job_id": job_id, "port": port, "auth": auth}))
        return TunnelInfo(
            tunnel_id=f"tun-{port}",
            port=port,
            url=f"https://p{port}.tunnels.local",
            hostname=f"p{port}.tunnels.local",
            auth=auth,
            token=None,
            generation=1,
            created_at_unix_ms=1700000000000,
        )

    # --- Exec ---
    def exec_sandbox(
        self,
        job_id: str,
        cmd: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        workdir: str | None = None,
        timeout_ms: int | None = None,
        snapshot: bool = False,
    ) -> ExecResult:
        argv = list(cmd)
        self.calls.append(("exec_sandbox", {"job_id": job_id, "cmd": argv, "env": env, "workdir": workdir, "timeout_ms": timeout_ms}))
        if argv == ["rvisor-desktop-start"]:
            return ExecResult(exit_code=0, stdout="started\n", stderr="")
        if argv[:1] == ["rvisor-desktop-ready"]:
            ready_json = json.dumps(
                {
                    "display": ":99",
                    "geometry": "1280 720",
                    "vnc_port": 6080,
                    "cdp_port": 9222,
                    "cdp_version": {"Browser": "Chrome/120"},
                }
            )
            return ExecResult(exit_code=0, stdout=ready_json + "\n", stderr="")
        if argv == ["rvisor-desktop-ctl", "geometry"]:
            return ExecResult(exit_code=0, stdout="1920 1080\n", stderr="")
        if len(argv) >= 3 and argv[0] == "sh" and "rvisor-desktop-ctl screenshot" in argv[-1]:
            return ExecResult(exit_code=0, stdout=base64.b64encode(_SAMPLE_PNG).decode("ascii") + "\n", stderr="")
        if argv[:2] == ["rvisor-desktop-ctl", "click"]:
            return ExecResult(exit_code=0, stdout="", stderr="")
        if argv[:2] == ["rvisor-desktop-ctl", "type"]:
            return ExecResult(exit_code=0, stdout="", stderr="")
        if argv[:2] == ["rvisor-desktop-ctl", "press"]:
            return ExecResult(exit_code=0, stdout="", stderr="")
        stdout = self.exec_stdout_override if self.exec_stdout_override is not None else "ok\n"
        return ExecResult(exit_code=0, stdout=stdout, stderr="warn\n")

    def exec_start(self, job_id: str, command: Sequence[str], **kwargs: Any) -> ExecHandle:
        self.calls.append(("exec_start", {"job_id": job_id, "command": list(command), **kwargs}))
        return ExecHandle(
            self,  # type: ignore[arg-type]
            job_id,
            "exec-001",
            pid=4242,
            initial_state=ExecStateKind.RUNNING,
        )

    def exec_handle(self, job_id: str, exec_id: str) -> ExecHandle:
        return ExecHandle(self, job_id, exec_id)  # type: ignore[arg-type]

    # --- Snapshots & Clones ---
    def snapshot_sandbox(self, job_id: str, *, mode: str | SnapshotMode = SnapshotMode.STOP) -> Snapshot:
        self.calls.append(("snapshot_sandbox", {"job_id": job_id, "mode": str(mode)}))
        if self.snapshot_409_when_no_gpu:
            raise ApiError(
                409,
                "active CUDA context detected; pass gpu=true to capture GPU state",
                code="active_cuda_context",
            )
        return Snapshot(
            snapshot_id="snap-00000000000000000001",
            source_job_id=job_id,
            mode=SnapshotMode.coerce(mode),
            manifest_digest="a" * 64,
            captured_parts=2,
        )

    def clone_sandbox(self, snapshot_id: str, **kwargs: Any) -> SandboxInfo:
        self._clone_seq += 1
        self.calls.append(("clone_sandbox", {"snapshot_id": snapshot_id, **kwargs}))
        return SandboxInfo(
            job_id=f"job-{self._clone_seq:016x}",
            state="running",
            image="snapshot:" + snapshot_id,
        )

    # --- Low-level HTTP transport hook used by SandboxFs, ExecHandle, and Wave 4 endpoints ---
    def _try_parse_json(self, resp: RawHttpResponse) -> Any:
        return json.loads(resp.body.decode("utf-8"))

    def _parse_sandbox_response(self, resp: RawHttpResponse) -> SandboxInfo:
        return SandboxInfo.from_dict(json.loads(resp.body.decode("utf-8")))

    def _request_raw(
        self,
        method: str,
        path: str,
        *,
        body: bytes | None = None,
        **_kwargs: Any,
    ) -> RawHttpResponse:
        self.calls.append(("_request_raw", {"method": method, "path": path, "body": body}))
        parsed = urllib.parse.urlsplit(path)
        qs = urllib.parse.parse_qs(parsed.query)
        if method == "PUT" and parsed.path.endswith("/fs/file"):
            file_path = qs["path"][0]
            self.files[file_path] = body or b""
            return _json_resp({"ok": True, "path": file_path})
        raise AssertionError(f"unexpected _request_raw {method} {path}")

    def _request(
        self,
        method: str,
        path: str,
        *,
        json_body: Mapping[str, Any] | None = None,
        **_kwargs: Any,
    ) -> RawHttpResponse:
        self.calls.append(("_request", {"method": method, "path": path, "json_body": json_body}))
        parsed = urllib.parse.urlsplit(path)
        qs = urllib.parse.parse_qs(parsed.query)

        # Direct FS endpoints
        if method == "GET" and parsed.path.endswith("/fs/stat"):
            p = qs["path"][0]
            size = len(self.files.get(p, b""))
            return _json_resp(
                {
                    "kind": "regular",
                    "size": size,
                    "mode": 0o644,
                    "uid": 0,
                    "gid": 0,
                    "nlink": 1,
                    "ino": 100,
                    "atime_ns": 1,
                    "mtime_ns": 2,
                    "ctime_ns": 3,
                }
            )
        if method == "GET" and parsed.path.endswith("/fs/ls"):
            p = qs["path"][0]
            if p == "/app":
                entries = [
                    {"name": "hello.txt", "kind": "regular", "ino": 101, "size": 11, "mode": 0o644, "mtime_ns": 2},
                    {"name": "sub", "kind": "directory", "ino": 102, "size": 4096, "mode": 0o755, "mtime_ns": 2},
                ]
            elif p == "/app/sub":
                entries = [
                    {"name": "nested.txt", "kind": "regular", "ino": 103, "size": 5, "mode": 0o644, "mtime_ns": 2},
                ]
            else:
                entries = []
            return _json_resp({"path": p, "entries": entries})
        if method == "GET" and parsed.path.endswith("/fs/file"):
            p = qs["path"][0]
            data = self.files[p]
            if "max_bytes" in qs:
                data = data[: int(qs["max_bytes"][0])]
            return RawHttpResponse(status=200, reason="OK", headers={}, body=data)
        if method == "POST" and parsed.path.endswith("/fs/mkdir"):
            assert json_body is not None
            return _json_resp({"ok": True, "path": json_body["path"]})
        if method == "DELETE" and parsed.path.endswith("/fs"):
            return _json_resp({"id": qs["path"][0], "deleted": True})
        if method == "POST" and parsed.path.endswith("/fs/mv"):
            assert json_body is not None
            return _json_resp({"ok": True, "path": json_body["dst"]})

        # ExecHandle endpoints
        if method == "GET" and "/exec/" in parsed.path and parsed.path.endswith("/output"):
            return _json_resp(
                {
                    "exec_id": "exec-001",
                    "stdout": "chunk-1\n",
                    "stdout_offset": 0,
                    "stdout_next_offset": 8,
                    "stderr": "",
                    "stderr_offset": 0,
                    "stderr_next_offset": 0,
                    "done": False,
                }
            )
        if method == "POST" and parsed.path.endswith("/stdin"):
            assert json_body is not None
            raw = base64.b64decode(json_body["data_b64"]) if "data_b64" in json_body else b""
            return _json_resp(
                {
                    "exec_id": "exec-001",
                    "bytes_written": len(raw),
                    "eof": bool(json_body.get("eof", False)),
                }
            )
        if method == "POST" and parsed.path.endswith("/kill"):
            sig = int((json_body or {}).get("signal", 15))
            return _json_resp({"exec_id": "exec-001", "signaled": True, "signal": sig})
        if method == "GET" and "/exec/" in parsed.path:
            return _json_resp(
                {
                    "exec_id": "exec-001",
                    "state": "exited",
                    "pid": 4242,
                    "exit_code": 0,
                    "stdout_bytes": 8,
                    "stderr_bytes": 0,
                    "stdout_dropped_bytes": 0,
                    "stderr_dropped_bytes": 0,
                }
            )

        # Wave 4 endpoints
        if method == "POST" and parsed.path.endswith("/snapshot"):
            assert json_body is not None
            return _json_resp(
                {
                    "snapshot_id": "snap-00000000000000000002",
                    "manifest_digest": "b" * 64,
                    "captured_parts": 3,
                }
            )
        if method == "POST" and parsed.path.endswith("/clone"):
            self._clone_seq += 1
            return _json_resp({"job_id": f"job-{self._clone_seq:016x}", "state": "running"})
        if method == "POST" and parsed.path.endswith("/image"):
            assert json_body is not None
            return _json_resp(
                {
                    "name": json_body["name"],
                    "tag": json_body.get("tag", "latest"),
                    "digest": "c" * 64,
                }
            )
        if method == "GET" and parsed.path.endswith("/diff"):
            return _json_resp(
                {
                    "changes": [{"path": "/app/hello.txt", "kind": "modified"}],
                    "include_patch": qs.get("include_patch", ["false"])[0] == "true",
                }
            )
        if method == "POST" and parsed.path == "/v1/sandboxes":
            assert json_body is not None
            return _json_resp(
                {
                    "job_id": "job-00000000000000bb",
                    "state": "running",
                    "image": json_body.get("image"),
                }
            )
        if method == "POST" and parsed.path.endswith("/rollback"):
            assert json_body is not None
            return _json_resp({"ok": True, "snapshot_id": json_body["snapshot_id"]})

        raise AssertionError(f"unexpected _request {method} {path}")


def _json_resp(obj: Any) -> RawHttpResponse:
    return RawHttpResponse(
        status=200,
        reason="OK",
        headers={"content-type": "application/json"},
        body=json.dumps(obj).encode("utf-8"),
    )


class TestMcpTools(unittest.TestCase):
    def setUp(self) -> None:
        self.client = _MockRvisorClient()
        self.server = RvisorMcpServer(
            config=McpConfig(max_read_bytes=128, max_exec_output_bytes=64),
            client=self.client,  # type: ignore[arg-type]
        )

    def _call(self, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
        resp = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }
        )
        assert resp is not None
        self.assertIn("result", resp, f"unexpected JSON-RPC error: {resp}")
        return resp["result"]

    def _call_json(self, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
        res = self._call(name, arguments)
        self.assertFalse(res["isError"], f"tool {name} failed: {res}")
        return json.loads(res["content"][0]["text"])

    def test_lifecycle_tools_and_desktop_create(self) -> None:
        created = self._call_json(
            "sandbox_create",
            {"image": "ubuntu-slim:latest", "cpu_millis": 1500, "memory_mib": 512, "env": {"A": "1"}},
        )
        self.assertEqual(created["sandbox_id"], "job-00000000000000aa")

        desktop = self._call_json(
            "sandbox_create",
            {"image": "vivid-desktop:latest", "desktop": True},
        )
        self.assertTrue(desktop["desktop"])
        self.assertEqual(desktop["vnc_url"], "https://p6080.tunnels.local/vnc.html")
        self.assertEqual(desktop["cdp_url"], "https://p9222.tunnels.local")
        self.assertEqual(desktop["geometry"], {"width": 1280, "height": 720})

        listed = self._call_json("sandbox_list", {"state": "running", "limit": 10})
        self.assertEqual(listed["count"], 1)
        self.assertEqual(listed["next_cursor"], "cur-next-1")

        got = self._call_json("sandbox_get", {"sandbox_id": "job-00000000000000aa"})
        self.assertEqual(got["sandbox_id"], "job-00000000000000aa")

        term = self._call_json("sandbox_terminate", {"sandbox_id": "job-00000000000000aa", "grace_secs": 2})
        self.assertEqual(term["status"], "delivered")

    def test_all_seven_fs_tools(self) -> None:
        jid = "job-00000000000000aa"

        st = self._call_json("fs_stat", {"sandbox_id": jid, "path": "/app/hello.txt"})
        self.assertEqual(st["kind"], "regular")
        self.assertEqual(st["size"], 11)

        ls_flat = self._call_json("fs_ls", {"sandbox_id": jid, "path": "/app"})
        self.assertEqual([e["name"] for e in ls_flat["entries"]], ["hello.txt", "sub"])

        ls_rec = self._call_json("fs_ls", {"sandbox_id": jid, "path": "/app", "recursive": True})
        paths = [e["path"] for e in ls_rec["entries"]]
        self.assertIn("/app/sub/nested.txt", paths)

        # UTF-8 read
        read_utf8 = self._call_json("fs_read", {"sandbox_id": jid, "path": "/app/hello.txt"})
        self.assertEqual(read_utf8["content"], "hello world")
        self.assertFalse(read_utf8["truncated"])

        # Max-byte guard truncation
        read_trunc = self._call_json("fs_read", {"sandbox_id": jid, "path": "/app/big.txt", "max_bytes": 100})
        self.assertEqual(read_trunc["size"], 100)
        self.assertTrue(read_trunc["truncated"])

        # Base64 binary write + read round-trip
        payload = bytes(range(256))
        payload_b64 = base64.b64encode(payload).decode("ascii")
        written = self._call_json(
            "fs_write",
            {
                "sandbox_id": jid,
                "path": "/app/blob.bin",
                "content": payload_b64,
                "encoding": "base64",
                "atomic": True,
                "mode": 0o600,
            },
        )
        self.assertTrue(written["ok"])
        self.assertEqual(written["bytes_written"], 256)

        read_b64 = self._call_json(
            "fs_read",
            {"sandbox_id": jid, "path": "/app/blob.bin", "encoding": "base64", "max_bytes": 512},
        )
        self.assertFalse(read_b64["truncated"])
        self.assertEqual(base64.b64decode(read_b64["content"]), payload)

        mk = self._call_json("fs_mkdir", {"sandbox_id": jid, "path": "/app/new/dir"})
        self.assertTrue(mk["ok"])

        mv = self._call_json("fs_mv", {"sandbox_id": jid, "src": "/app/hello.txt", "dst": "/app/hello2.txt"})
        self.assertTrue(mv["ok"])

        rm = self._call_json("fs_rm", {"sandbox_id": jid, "path": "/app/new", "recursive": True})
        self.assertTrue(rm["deleted"])

    def test_all_six_exec_tools(self) -> None:
        jid = "job-00000000000000aa"

        # exec_run with truncation (max_exec_output_bytes=64)
        self.client.exec_stdout_override = "X" * 200
        run_res = self._call_json("exec_run", {"sandbox_id": jid, "command": "echo hi", "cwd": "/app"})
        self.assertTrue(run_res["ok"])
        self.assertTrue(run_res["truncated"])
        self.assertTrue(run_res["stdout_truncated"])
        self.assertEqual(len(run_res["stdout"]), 64)
        self.client.exec_stdout_override = None

        # exec_start
        started = self._call_json("exec_start", {"sandbox_id": jid, "command": ["cat"]})
        self.assertEqual(started["exec_id"], "exec-001")
        self.assertEqual(started["status"], "running")

        # exec_stdin
        stdin_res = self._call_json(
            "exec_stdin",
            {"sandbox_id": jid, "exec_id": "exec-001", "data": "hello\n", "eof": True},
        )
        self.assertEqual(stdin_res["bytes_written"], 6)
        self.assertTrue(stdin_res["eof"])

        # exec_status
        st = self._call_json("exec_status", {"sandbox_id": jid, "exec_id": "exec-001"})
        self.assertEqual(st["state"], "exited")
        self.assertTrue(st["is_done"])

        # exec_output
        out = self._call_json(
            "exec_output",
            {"sandbox_id": jid, "exec_id": "exec-001", "stdout_offset": 0, "max_bytes": 1024},
        )
        self.assertEqual(out["stdout"], "chunk-1\n")
        self.assertEqual(out["stdout_next_offset"], 8)

        # exec_kill
        killed = self._call_json("exec_kill", {"sandbox_id": jid, "exec_id": "exec-001", "signal": 9})
        self.assertTrue(killed["signaled"])
        self.assertEqual(killed["signal"], 9)

    def test_all_five_wave4_state_tools(self) -> None:
        jid = "job-00000000000000aa"

        # Default snapshot (gpu=False)
        snap = self._call_json("sandbox_snapshot", {"sandbox_id": jid})
        self.assertEqual(snap["snapshot_id"], "snap-00000000000000000001")
        self.assertFalse(snap["gpu"])

        # 409 CUDA conflict propagation when gpu=False
        self.client.snapshot_409_when_no_gpu = True
        err_res = self._call("sandbox_snapshot", {"sandbox_id": jid})
        self.assertTrue(err_res["isError"])
        err_payload = json.loads(err_res["content"][0]["text"])
        self.assertEqual(err_payload["status"], 409)
        self.assertIn("gpu=true", err_payload["error"])

        # Opt-in gpu=True passes gpu flag via POST /snapshot
        snap_gpu = self._call_json("sandbox_snapshot", {"sandbox_id": jid, "gpu": True})
        self.assertEqual(snap_gpu["snapshot_id"], "snap-00000000000000000002")
        self.assertTrue(snap_gpu["gpu"])
        self.client.snapshot_409_when_no_gpu = False

        # Fan-out clone with count=3
        cloned = self._call_json(
            "sandbox_clone",
            {"snapshot_id": "snap-00000000000000000001", "count": 3, "cpu_millis": 500, "memory_mib": 256},
        )
        self.assertEqual(cloned["count"], 3)
        self.assertEqual(len(cloned["sandboxes"]), 3)
        self.assertEqual(len({s["sandbox_id"] for s in cloned["sandboxes"]}), 3)

        # sandbox_image
        img = self._call_json("sandbox_image", {"sandbox_id": jid, "name": "my-agent-img", "tag": "v1"})
        self.assertEqual(img["name"], "my-agent-img")
        self.assertEqual(img["tag"], "v1")

        # sandbox_diff
        diff = self._call_json(
            "sandbox_diff",
            {"sandbox_id": jid, "since": "snap-00000000000000000001", "include_patch": True, "max_patch_bytes": 4096},
        )
        self.assertTrue(diff["include_patch"])
        self.assertEqual(diff["changes"][0]["path"], "/app/hello.txt")

        # sandbox_rollback
        rb = self._call_json(
            "sandbox_rollback",
            {"sandbox_id": jid, "snapshot_id": "snap-00000000000000000001"},
        )
        self.assertTrue(rb["ok"])
        self.assertEqual(rb["snapshot_id"], "snap-00000000000000000001")

    def test_all_five_desktop_tools(self) -> None:
        jid = "job-00000000000000aa"

        geom = self._call_json("desktop_geometry", {"sandbox_id": jid})
        self.assertEqual(geom["width"], 1920)
        self.assertEqual(geom["height"], 1080)

        shot = self._call("desktop_screenshot", {"sandbox_id": jid, "timeout_secs": 15})
        self.assertFalse(shot["isError"])
        self.assertEqual(len(shot["content"]), 2)
        img_block = shot["content"][0]
        self.assertEqual(img_block["type"], "image")
        self.assertEqual(img_block["mimeType"], "image/png")
        decoded = base64.b64decode(img_block["data"])
        self.assertEqual(decoded, _SAMPLE_PNG)
        summary = json.loads(shot["content"][1]["text"])
        self.assertEqual(summary["bytes"], len(_SAMPLE_PNG))

        click = self._call_json("desktop_click", {"sandbox_id": jid, "x": 100, "y": 200, "button": 1})
        self.assertTrue(click["ok"])

        typed = self._call_json("desktop_type", {"sandbox_id": jid, "text": "hello desktop"})
        self.assertTrue(typed["ok"])
        self.assertEqual(typed["chars"], len("hello desktop"))

        pressed = self._call_json("desktop_press", {"sandbox_id": jid, "key": "Return"})
        self.assertTrue(pressed["ok"])
        self.assertEqual(pressed["key"], "Return")

    def test_exited_sandbox_info_and_meshes_create_regression(self) -> None:
        # Blocker 1 regression: real SandboxExit has reason/exit_code/exited_at_unix_ms/exit_count (no .signal).
        self.client.exit_override = SandboxExit(
            reason=ExitReason.EXITED,
            exit_code=42,
            exited_at_unix_ms=1733400000000,
            exit_count=2,
        )
        got = self._call_json("sandbox_get", {"sandbox_id": "job-00000000000000aa"})
        self.assertEqual(got["state"], "exited")
        self.assertEqual(
            got["exit"],
            {
                "reason": "exited",
                "exit_code": 42,
                "exited_at_unix_ms": 1733400000000,
                "exit_count": 2,
            },
        )
        self.client.exit_override = None

        # Blocker 2 regression: Sandbox.create does not accept meshes, so sandbox_create must route via POST /v1/sandboxes.
        created = self._call_json(
            "sandbox_create",
            {"image": "ubuntu-slim:latest", "meshes": ["mesh-alpha", "mesh-beta"]},
        )
        self.assertEqual(created["sandbox_id"], "job-00000000000000bb")
        post_calls = [
            payload
            for kind, payload in self.client.calls
            if kind == "_request" and payload["method"] == "POST" and payload["path"] == "/v1/sandboxes"
        ]
        self.assertEqual(len(post_calls), 1)
        self.assertEqual(post_calls[0]["json_body"]["meshes"], ["mesh-alpha", "mesh-beta"])


if __name__ == "__main__":
    unittest.main()
