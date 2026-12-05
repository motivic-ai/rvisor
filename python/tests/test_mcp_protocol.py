"""Protocol-level tests for `rvisor.mcp` (JSON-RPC 2.0, handshake, schemas, resources, redaction)."""

from __future__ import annotations

import base64
import json
import unittest
from typing import Any

from rvisor.errors import ApiError
from rvisor.mcp import McpConfig, RvisorMcpServer
from rvisor.mcp.protocol import (
    DEFAULT_PROTOCOL_VERSION,
    INVALID_PARAMS,
    INVALID_REQUEST,
    METHOD_NOT_FOUND,
    PARSE_ERROR,
    SERVER_NAME,
    SERVER_VERSION,
    redact_secrets,
)
from rvisor.transport import RawHttpResponse
from rvisor.types import SandboxInfo, SandboxList


EXPECTED_TOOLS = {
    # Lifecycle (4)
    "sandbox_create",
    "sandbox_list",
    "sandbox_get",
    "sandbox_terminate",
    # Direct FS (7)
    "fs_stat",
    "fs_ls",
    "fs_read",
    "fs_write",
    "fs_mkdir",
    "fs_rm",
    "fs_mv",
    # Exec (6)
    "exec_run",
    "exec_start",
    "exec_status",
    "exec_output",
    "exec_stdin",
    "exec_kill",
    # Wave 4 state & checkpoints (5)
    "sandbox_snapshot",
    "sandbox_clone",
    "sandbox_image",
    "sandbox_diff",
    "sandbox_rollback",
    # Desktop (5)
    "desktop_geometry",
    "desktop_screenshot",
    "desktop_click",
    "desktop_type",
    "desktop_press",
}


class _FakeProtocolClient:
    def __init__(self) -> None:
        self._api_key = "rvk_supersecretvalue12345"
        self.files: dict[tuple[str, str], bytes] = {
            ("job-0000000000000001", "/etc/hello.txt"): b"hello resource\n",
            ("job-0000000000000001", "/bin/raw.bin"): b"\x80\x81\x82\xff",
        }

    def close(self) -> None:
        return

    def list_sandboxes(self, **_kwargs: Any) -> SandboxList:
        return SandboxList(
            sandboxes=(
                SandboxInfo(job_id="job-0000000000000001", state="running", image="ubuntu-slim:latest"),
            )
        )

    def get_sandbox(self, job_id: str) -> SandboxInfo:
        raise ApiError(
            500,
            f"upstream failed with Authorization: Bearer topsecret999 and api_key={self._api_key}",
            code="upstream_error",
        )

    def _request(self, method: str, path: str, **_kwargs: Any) -> RawHttpResponse:
        if method == "GET" and "/fs/file?" in path:
            import urllib.parse

            parsed = urllib.parse.urlsplit(path)
            job_id = parsed.path.split("/")[3]
            qs = urllib.parse.parse_qs(parsed.query)
            file_path = qs["path"][0]
            data = self.files[(job_id, file_path)]
            return RawHttpResponse(status=200, reason="OK", headers={}, body=data)
        raise AssertionError(f"unexpected request {method} {path}")


class TestMcpProtocol(unittest.TestCase):
    def setUp(self) -> None:
        self.client = _FakeProtocolClient()
        self.server = RvisorMcpServer(
            config=McpConfig(api_key=self.client._api_key),
            client=self.client,  # type: ignore[arg-type]
        )

    def test_initialize_handshake_and_ping(self) -> None:
        resp = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "test-client", "version": "1.0"},
                },
            }
        )
        assert resp is not None
        self.assertEqual(resp["id"], 1)
        result = resp["result"]
        self.assertEqual(result["protocolVersion"], "2024-11-05")
        self.assertEqual(result["capabilities"], {"tools": {}, "resources": {}})
        self.assertEqual(result["serverInfo"], {"name": SERVER_NAME, "version": SERVER_VERSION})

        # Unsupported version negotiates to default supported version.
        resp2 = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": {"protocolVersion": "1999-01-01"},
            }
        )
        assert resp2 is not None
        self.assertEqual(resp2["result"]["protocolVersion"], DEFAULT_PROTOCOL_VERSION)

        # Notification returns None and marks server initialized.
        notif = self.server.handle_message(
            {"jsonrpc": "2.0", "method": "notifications/initialized"}
        )
        self.assertIsNone(notif)
        self.assertTrue(self.server.initialized)

        # Ping returns empty object.
        ping = self.server.handle_message({"jsonrpc": "2.0", "id": "p1", "method": "ping"})
        self.assertEqual(ping, {"jsonrpc": "2.0", "id": "p1", "result": {}})

    def test_tools_list_completeness_and_schemas(self) -> None:
        resp = self.server.handle_message({"jsonrpc": "2.0", "id": 10, "method": "tools/list"})
        assert resp is not None
        tools = resp["result"]["tools"]
        names = {t["name"] for t in tools}
        self.assertEqual(names, EXPECTED_TOOLS)
        self.assertEqual(len(tools), 27)

        for tool in tools:
            self.assertIsInstance(tool["description"], str)
            self.assertTrue(tool["description"])
            schema = tool["inputSchema"]
            self.assertEqual(schema["type"], "object")
            self.assertIsInstance(schema["properties"], dict)
            self.assertIs(schema.get("additionalProperties"), False)

    def test_jsonrpc_error_codes(self) -> None:
        # Parse error (-32700)
        raw_err = self.server.handle_raw(b"{not valid json")
        assert raw_err is not None
        parsed = json.loads(raw_err)
        self.assertEqual(parsed["error"]["code"], PARSE_ERROR)
        self.assertIsNone(parsed["id"])

        # Invalid request (-32600)
        inv = self.server.handle_message({"jsonrpc": "1.0", "id": 1, "method": "ping"})
        assert inv is not None
        self.assertEqual(inv["error"]["code"], INVALID_REQUEST)

        # Method not found (-32601)
        nf = self.server.handle_message({"jsonrpc": "2.0", "id": 2, "method": "does/not/exist"})
        assert nf is not None
        self.assertEqual(nf["error"]["code"], METHOD_NOT_FOUND)

        # Invalid params (-32602): missing required argument
        bad_params = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "sandbox_get", "arguments": {}},
            }
        )
        assert bad_params is not None
        self.assertEqual(bad_params["error"]["code"], INVALID_PARAMS)

        # Invalid params (-32602): unknown argument rejected
        bad_extra = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "sandbox_get",
                    "arguments": {"sandbox_id": "job-0000000000000001", "bogus": 123},
                },
            }
        )
        assert bad_extra is not None
        self.assertEqual(bad_extra["error"]["code"], INVALID_PARAMS)

        # Invalid params (-32602): boolean rejected for integer parameter
        bad_bool = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "sandbox_clone",
                    "arguments": {"snapshot_id": "snap-0000000000000001", "count": True},
                },
            }
        )
        assert bad_bool is not None
        self.assertEqual(bad_bool["error"]["code"], INVALID_PARAMS)

    def test_unknown_tool_returns_is_error(self) -> None:
        resp = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": {"name": "nonexistent_tool", "arguments": {}},
            }
        )
        assert resp is not None
        self.assertIn("result", resp)
        self.assertTrue(resp["result"]["isError"])
        body = json.loads(resp["result"]["content"][0]["text"])
        self.assertEqual(body["code"], "unknown_tool")

    def test_secret_redaction_in_errors(self) -> None:
        # Direct helper test
        redacted = redact_secrets(
            "failed Authorization: Bearer abcdef123456 with rvk_1234567890 and password=mysecret",
            extra_secrets=("custom-token-xyz",),
        )
        self.assertNotIn("abcdef123456", redacted)
        self.assertNotIn("rvk_1234567890", redacted)
        self.assertNotIn("mysecret", redacted)

        # End-to-end tool error redaction
        resp = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {
                    "name": "sandbox_get",
                    "arguments": {"sandbox_id": "job-0000000000000001"},
                },
            }
        )
        assert resp is not None
        self.assertTrue(resp["result"]["isError"])
        err_text = resp["result"]["content"][0]["text"]
        self.assertNotIn("topsecret999", err_text)
        self.assertNotIn(self.client._api_key, err_text)
        self.assertIn("[REDACTED]", err_text)

    def test_batch_requests_and_notifications(self) -> None:
        batch = [
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "id": 2, "method": "unknown/method"},
        ]
        raw = self.server.handle_raw(json.dumps(batch))
        assert raw is not None
        responses = json.loads(raw)
        self.assertEqual(len(responses), 2)
        self.assertEqual(responses[0], {"jsonrpc": "2.0", "id": 1, "result": {}})
        self.assertEqual(responses[1]["id"], 2)
        self.assertEqual(responses[1]["error"]["code"], METHOD_NOT_FOUND)

        # Notification-only batch yields None
        notif_only = self.server.handle_raw(
            json.dumps([{"jsonrpc": "2.0", "method": "notifications/initialized"}])
        )
        self.assertIsNone(notif_only)

        # Empty batch yields INVALID_REQUEST
        empty = self.server.handle_raw(b"[]")
        assert empty is not None
        self.assertEqual(json.loads(empty)["error"]["code"], INVALID_REQUEST)

    def test_resources_list_and_read(self) -> None:
        res_list = self.server.handle_message(
            {"jsonrpc": "2.0", "id": 30, "method": "resources/list"}
        )
        assert res_list is not None
        uris = [r["uri"] for r in res_list["result"]["resources"]]
        self.assertIn("rvisor://sandboxes", uris)

        # Read rvisor://sandboxes
        read_sbs = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 31,
                "method": "resources/read",
                "params": {"uri": "rvisor://sandboxes"},
            }
        )
        assert read_sbs is not None
        content = read_sbs["result"]["contents"][0]
        self.assertEqual(content["mimeType"], "application/json")
        data = json.loads(content["text"])
        self.assertEqual(data["count"], 1)
        self.assertEqual(data["sandboxes"][0]["sandbox_id"], "job-0000000000000001")

        # Read text file resource
        read_txt = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 32,
                "method": "resources/read",
                "params": {"uri": "rvisor://sandboxes/job-0000000000000001/fs/etc/hello.txt"},
            }
        )
        assert read_txt is not None
        txt_block = read_txt["result"]["contents"][0]
        self.assertEqual(txt_block["mimeType"], "text/plain")
        self.assertEqual(txt_block["text"], "hello resource\n")

        # Read binary file resource
        read_bin = self.server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 33,
                "method": "resources/read",
                "params": {"uri": "rvisor://sandboxes/job-0000000000000001/fs/bin/raw.bin"},
            }
        )
        assert read_bin is not None
        bin_block = read_bin["result"]["contents"][0]
        self.assertEqual(bin_block["mimeType"], "application/octet-stream")
        self.assertEqual(base64.b64decode(bin_block["blob"]), b"\x80\x81\x82\xff")


if __name__ == "__main__":
    unittest.main()
