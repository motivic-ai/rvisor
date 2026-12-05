"""Transport tests for `rvisor-mcp`: stdio (in-process & subprocess) and HTTP+SSE / Streamable HTTP."""

from __future__ import annotations

import http.client
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import unittest

from rvisor.mcp import McpConfig, McpHttpServer, RvisorMcpServer, run_stdio

_PYTHON_SRC = str(Path(__file__).resolve().parents[1] / "src")


def _read_sse_event(resp: http.client.HTTPResponse) -> tuple[str, str]:
    """Read one SSE event (`event:` + `data:`) terminated by a blank line."""
    event_name = "message"
    data_lines: list[str] = []
    while True:
        raw_line = resp.readline()
        if not raw_line:
            raise EOFError("SSE stream closed before event completed")
        line = raw_line.decode("utf-8").rstrip("\r\n")
        if line == "":
            if data_lines:
                return event_name, "\n".join(data_lines)
            continue
        if line.startswith(":"):
            continue
        if line.startswith("event:"):
            event_name = line[len("event:") :].strip()
        elif line.startswith("data:"):
            data_lines.append(line[len("data:") :].strip())


class TestMcpStdioTransport(unittest.TestCase):
    def test_in_process_stdio_roundtrip(self) -> None:
        server = RvisorMcpServer(config=McpConfig())
        messages = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "ping"},
        ]
        stdin = io.BytesIO(
            b"\n".join(json.dumps(m).encode("utf-8") for m in messages) + b"\n"
        )
        stdout = io.BytesIO()

        run_stdio(server, stdin=stdin, stdout=stdout)

        lines = [ln for ln in stdout.getvalue().splitlines() if ln.strip()]
        self.assertEqual(len(lines), 2)
        first = json.loads(lines[0])
        second = json.loads(lines[1])
        self.assertEqual(first["id"], 1)
        self.assertEqual(first["result"]["serverInfo"]["name"], "rvisor-mcp")
        self.assertEqual(second, {"jsonrpc": "2.0", "id": 2, "result": {}})

    def test_subprocess_stdio_handshake_and_tools_list(self) -> None:
        env = dict(os.environ)
        existing_pp = env.get("PYTHONPATH", "")
        env["PYTHONPATH"] = f"{_PYTHON_SRC}:{existing_pp}" if existing_pp else _PYTHON_SRC

        proc = subprocess.Popen(
            [sys.executable, "-m", "rvisor.mcp", "--transport", "stdio"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
        )
        try:
            assert proc.stdin is not None
            assert proc.stdout is not None
            reqs = (
                json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})
                + "\n"
                + json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"})
                + "\n"
                + json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
                + "\n"
            ).encode("utf-8")
            stdout_data, stderr_data = proc.communicate(input=reqs, timeout=10.0)
            self.assertEqual(proc.returncode, 0, f"stderr={stderr_data.decode('utf-8', 'replace')}")

            lines = [ln for ln in stdout_data.splitlines() if ln.strip()]
            self.assertEqual(len(lines), 2)
            init_resp = json.loads(lines[0])
            tools_resp = json.loads(lines[1])
            self.assertEqual(init_resp["result"]["serverInfo"]["name"], "rvisor-mcp")
            self.assertEqual(len(tools_resp["result"]["tools"]), 27)
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=3.0)


class TestMcpHttpSseTransport(unittest.TestCase):
    def test_healthz_streamable_http_and_sse_flow(self) -> None:
        server = RvisorMcpServer(config=McpConfig())
        with McpHttpServer(server, host="127.0.0.1", port=0, keepalive_interval_s=5.0) as httpd:
            # 1. GET /healthz
            conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
            try:
                conn.request("GET", "/healthz")
                resp = conn.getresponse()
                body = json.loads(resp.read().decode("utf-8"))
                self.assertEqual(resp.status, 200)
                self.assertEqual(body, {"status": "ok", "server": "rvisor-mcp"})
            finally:
                conn.close()

            # 2. Streamable HTTP POST /mcp (request -> 200, notification -> 202)
            conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
            try:
                payload = json.dumps({"jsonrpc": "2.0", "id": 7, "method": "ping"}).encode("utf-8")
                conn.request("POST", "/mcp", body=payload, headers={"Content-Type": "application/json"})
                resp = conn.getresponse()
                data = json.loads(resp.read().decode("utf-8"))
                self.assertEqual(resp.status, 200)
                self.assertEqual(data, {"jsonrpc": "2.0", "id": 7, "result": {}})
            finally:
                conn.close()

            conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
            try:
                notif = json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}).encode("utf-8")
                conn.request("POST", "/mcp", body=notif, headers={"Content-Type": "application/json"})
                resp = conn.getresponse()
                resp.read()
                self.assertEqual(resp.status, 202)
            finally:
                conn.close()

            # 3. Unknown SSE session -> 404
            conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
            try:
                conn.request(
                    "POST",
                    "/messages?session_id=doesnotexist",
                    body=b'{"jsonrpc":"2.0","id":1,"method":"ping"}',
                    headers={"Content-Type": "application/json"},
                )
                resp = conn.getresponse()
                resp.read()
                self.assertEqual(resp.status, 404)
            finally:
                conn.close()

            # 4. Full SSE flow: GET /sse -> endpoint event -> POST /messages -> message event
            sse_conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
            try:
                sse_conn.request("GET", "/sse")
                sse_resp = sse_conn.getresponse()
                self.assertEqual(sse_resp.status, 200)
                self.assertIn("text/event-stream", sse_resp.getheader("Content-Type", ""))

                ev_name, endpoint = _read_sse_event(sse_resp)
                self.assertEqual(ev_name, "endpoint")
                self.assertTrue(endpoint.startswith("/messages?session_id="))

                # Invalid JSON on /messages -> 400
                post_conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
                try:
                    post_conn.request("POST", endpoint, body=b"{broken")
                    bad = post_conn.getresponse()
                    bad.read()
                    self.assertEqual(bad.status, 400)
                finally:
                    post_conn.close()

                # Valid JSON-RPC request -> 202 + SSE message event
                post_conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
                try:
                    req_body = json.dumps(
                        {"jsonrpc": "2.0", "id": 42, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}
                    ).encode("utf-8")
                    post_conn.request(
                        "POST",
                        endpoint,
                        body=req_body,
                        headers={"Content-Type": "application/json"},
                    )
                    accepted = post_conn.getresponse()
                    accepted.read()
                    self.assertEqual(accepted.status, 202)
                finally:
                    post_conn.close()

                msg_ev, msg_data = _read_sse_event(sse_resp)
                self.assertEqual(msg_ev, "message")
                parsed = json.loads(msg_data)
                self.assertEqual(parsed["id"], 42)
                self.assertEqual(parsed["result"]["serverInfo"]["name"], "rvisor-mcp")
            finally:
                sse_conn.close()

    def test_bearer_auth_and_prompt_shutdown_with_active_sse_client(self) -> None:
        token = "secret-mcp-token-12345"
        server = RvisorMcpServer(config=McpConfig(auth_token=token))
        httpd = McpHttpServer(
            server,
            host="127.0.0.1",
            port=0,
            auth_token=token,
            keepalive_interval_s=30.0,
        )
        httpd.start_background()
        sse_conn: http.client.HTTPConnection | None = None
        try:
            # /healthz remains unauthenticated
            conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
            try:
                conn.request("GET", "/healthz")
                resp = conn.getresponse()
                resp.read()
                self.assertEqual(resp.status, 200)
            finally:
                conn.close()

            # /mcp without token -> 401
            conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
            try:
                conn.request("POST", "/mcp", body=b'{"jsonrpc":"2.0","id":1,"method":"ping"}')
                resp = conn.getresponse()
                resp.read()
                self.assertEqual(resp.status, 401)
            finally:
                conn.close()

            # /mcp with wrong token -> 401
            conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
            try:
                conn.request(
                    "POST",
                    "/mcp",
                    body=b'{"jsonrpc":"2.0","id":1,"method":"ping"}',
                    headers={"Authorization": "Bearer wrong-token"},
                )
                resp = conn.getresponse()
                resp.read()
                self.assertEqual(resp.status, 401)
            finally:
                conn.close()

            # /mcp with valid token -> 200
            conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
            try:
                conn.request(
                    "POST",
                    "/mcp",
                    body=b'{"jsonrpc":"2.0","id":1,"method":"ping"}',
                    headers={"Authorization": f"Bearer {token}"},
                )
                resp = conn.getresponse()
                data = json.loads(resp.read().decode("utf-8"))
                self.assertEqual(resp.status, 200)
                self.assertEqual(data["result"], {})
            finally:
                conn.close()

            # Open an active SSE client and verify shutdown() returns promptly (well under 2s)
            sse_conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=5.0)
            sse_conn.request("GET", "/sse", headers={"Authorization": f"Bearer {token}"})
            sse_resp = sse_conn.getresponse()
            self.assertEqual(sse_resp.status, 200)
            ev, _ep = _read_sse_event(sse_resp)
            self.assertEqual(ev, "endpoint")

            t0 = time.monotonic()
            httpd.close()
            elapsed = time.monotonic() - t0
            self.assertLess(elapsed, 2.0, f"McpHttpServer.close() took too long: {elapsed:.2f}s")
        finally:
            if sse_conn is not None:
                sse_conn.close()
            httpd.server_close()


if __name__ == "__main__":
    unittest.main()
