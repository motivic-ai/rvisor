"""MCP JSON-RPC 2.0 server (`RvisorMcpServer`) over the rvisor Python SDK."""

from __future__ import annotations

import base64
import json
import threading
from typing import Any, Callable, Mapping
import urllib.parse

from ..client import Client, resolve_api_key
from ..errors import ApiError, ConfigurationError, RvisorError
from ..fs import SandboxFs
from ..types import validate_job_id
from .protocol import (
    INTERNAL_ERROR,
    INVALID_PARAMS,
    INVALID_REQUEST,
    JSONRPC_VERSION,
    METHOD_NOT_FOUND,
    PARSE_ERROR,
    JsonRpcError,
    initialize_result,
    jsonrpc_error,
    jsonrpc_result,
    tool_error,
    validate_arguments,
)
from .tools import (
    TOOL_SPECS,
    TOOLS_BY_NAME,
    McpConfig,
    _sandbox_info_dict,
)

SANDBOXES_RESOURCE_URI = "rvisor://sandboxes"
SANDBOX_FS_TEMPLATE_URI = "rvisor://sandboxes/{job_id}/fs/{path}"


def _resolve_config_api_key(config: McpConfig) -> str | None:
    if config.api_key is not None:
        return resolve_api_key(config.api_key)
    if config.api_key_file:
        return resolve_api_key(None, env={"RVISOR_API_KEY_FILE": config.api_key_file})
    return resolve_api_key(None)


class RvisorMcpServer:
    """Drop-in Model Context Protocol server backed by `rvisor.Client`."""

    def __init__(
        self,
        config: McpConfig | None = None,
        *,
        client: Client | None = None,
        client_factory: Callable[[], Client] | None = None,
    ) -> None:
        self._config = config if config is not None else McpConfig()
        self._client = client
        self._client_factory = client_factory
        self._owns_client = False
        self._client_lock = threading.Lock()
        self._initialized = False

    @property
    def config(self) -> McpConfig:
        return self._config

    @property
    def initialized(self) -> bool:
        return self._initialized

    def _secrets(self) -> tuple[str, ...]:
        items = list(self._config.secret_values())
        client = self._client
        if client is not None:
            key = getattr(client, "_api_key", None)
            if isinstance(key, str) and key:
                items.append(key)
        return tuple(items)

    def get_client(self) -> Client:
        """Return the injected or lazily constructed `rvisor.Client`."""
        with self._client_lock:
            if self._client is not None:
                return self._client
            if self._client_factory is not None:
                self._client = self._client_factory()
                self._owns_client = True
                return self._client
            api_key = _resolve_config_api_key(self._config)
            self._client = Client(
                url=self._config.api_url,
                api_key=api_key,
                timeout=self._config.timeout,
            )
            self._owns_client = True
            return self._client

    def close(self) -> None:
        """Close the internally owned `rvisor.Client`, if any."""
        with self._client_lock:
            client = self._client if self._owns_client else None
            if self._owns_client:
                self._client = None
                self._owns_client = False
        if client is not None:
            client.close()

    def __enter__(self) -> RvisorMcpServer:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    # ------------------------------------------------------------------
    # JSON-RPC 2.0 dispatch
    # ------------------------------------------------------------------

    def handle_raw(self, raw: bytes | str) -> bytes | None:
        """Parse and dispatch a raw JSON-RPC 2.0 frame (single message or batch).

        Returns compact UTF-8 JSON bytes, or `None` when the input consisted solely
        of notifications.
        """
        try:
            text = raw.decode("utf-8") if isinstance(raw, (bytes, bytearray)) else str(raw)
        except UnicodeDecodeError as exc:
            err = jsonrpc_error(None, PARSE_ERROR, f"invalid UTF-8: {exc}", extra_secrets=self._secrets())
            return _encode_json(err)

        try:
            payload = json.loads(text)
        except json.JSONDecodeError as exc:
            err = jsonrpc_error(None, PARSE_ERROR, f"parse error: {exc.msg}", extra_secrets=self._secrets())
            return _encode_json(err)

        if isinstance(payload, list):
            if not payload:
                err = jsonrpc_error(
                    None,
                    INVALID_REQUEST,
                    "JSON-RPC batch must not be empty",
                    extra_secrets=self._secrets(),
                )
                return _encode_json(err)
            responses: list[dict[str, Any]] = []
            for item in payload:
                resp = self.handle_message(item)
                if resp is not None:
                    responses.append(resp)
            if not responses:
                return None
            return _encode_json(responses)

        resp = self.handle_message(payload)
        if resp is None:
            return None
        return _encode_json(resp)

    def handle_message(self, msg: Any) -> dict[str, Any] | None:
        """Dispatch a single decoded JSON-RPC 2.0 message object."""
        if not isinstance(msg, Mapping):
            return jsonrpc_error(
                None,
                INVALID_REQUEST,
                "JSON-RPC request must be an object",
                extra_secrets=self._secrets(),
            )

        has_id = "id" in msg
        req_id = msg.get("id")
        if has_id and req_id is not None and not isinstance(req_id, (str, int)):
            return jsonrpc_error(
                None,
                INVALID_REQUEST,
                "JSON-RPC 'id' must be a string, integer, or null",
                extra_secrets=self._secrets(),
            )
        if isinstance(req_id, bool):
            return jsonrpc_error(
                None,
                INVALID_REQUEST,
                "JSON-RPC 'id' must not be a boolean",
                extra_secrets=self._secrets(),
            )

        if msg.get("jsonrpc") != JSONRPC_VERSION:
            return jsonrpc_error(
                req_id if has_id else None,
                INVALID_REQUEST,
                "JSON-RPC 'jsonrpc' must be '2.0'",
                extra_secrets=self._secrets(),
            )

        method = msg.get("method")
        if not isinstance(method, str) or not method:
            return jsonrpc_error(
                req_id if has_id else None,
                INVALID_REQUEST,
                "JSON-RPC 'method' must be a non-empty string",
                extra_secrets=self._secrets(),
            )

        params = msg.get("params")
        if params is not None and not isinstance(params, Mapping):
            if not has_id:
                return None
            return jsonrpc_error(
                req_id,
                INVALID_PARAMS,
                "JSON-RPC 'params' must be an object",
                extra_secrets=self._secrets(),
            )
        params_dict: Mapping[str, Any] = params if params is not None else {}

        # Notifications (no "id" field) never produce a JSON-RPC response.
        if not has_id:
            self._handle_notification(method, params_dict)
            return None

        try:
            result = self._dispatch_request(method, params_dict)
        except JsonRpcError as exc:
            return jsonrpc_error(
                req_id,
                exc.code,
                exc.message,
                data=exc.data,
                extra_secrets=self._secrets(),
            )
        except Exception as exc:
            return jsonrpc_error(
                req_id,
                INTERNAL_ERROR,
                f"internal error: {exc}",
                extra_secrets=self._secrets(),
            )

        return jsonrpc_result(req_id, result)

    # ------------------------------------------------------------------
    # MCP method implementations
    # ------------------------------------------------------------------

    def _handle_notification(self, method: str, _params: Mapping[str, Any]) -> None:
        if method == "notifications/initialized":
            self._initialized = True
        # Other notifications (e.g. notifications/cancelled) are accepted silently.

    def _dispatch_request(self, method: str, params: Mapping[str, Any]) -> dict[str, Any]:
        if method == "initialize":
            return self._handle_initialize(params)
        if method == "ping":
            return {}
        if method == "tools/list":
            return self._handle_tools_list()
        if method == "tools/call":
            return self._handle_tools_call(params)
        if method == "resources/list":
            return self._handle_resources_list()
        if method == "resources/templates/list":
            return self._handle_resource_templates_list()
        if method == "resources/read":
            return self._handle_resources_read(params)
        raise JsonRpcError(METHOD_NOT_FOUND, f"method not found: {method}")

    def _handle_initialize(self, params: Mapping[str, Any]) -> dict[str, Any]:
        requested = params.get("protocolVersion")
        if requested is not None and not isinstance(requested, str):
            raise JsonRpcError(INVALID_PARAMS, "protocolVersion must be a string")
        return initialize_result(requested)

    def _handle_tools_list(self) -> dict[str, Any]:
        return {"tools": [spec.to_mcp_dict() for spec in TOOL_SPECS]}

    def _handle_tools_call(self, params: Mapping[str, Any]) -> dict[str, Any]:
        name = params.get("name")
        if not isinstance(name, str) or not name:
            raise JsonRpcError(INVALID_PARAMS, "tools/call requires a non-empty string 'name'")

        spec = TOOLS_BY_NAME.get(name)
        if spec is None:
            return tool_error(
                f"unknown tool: {name}",
                code="unknown_tool",
                extra_secrets=self._secrets(),
            )

        validated_args = validate_arguments(params.get("arguments"), spec.input_schema)

        try:
            client = self.get_client()
            return spec.handler(client, self._config, validated_args)
        except JsonRpcError:
            raise
        except ApiError as exc:
            return tool_error(
                exc.message or str(exc),
                code=exc.code or f"http_{exc.status}",
                status=exc.status,
                extra_secrets=self._secrets(),
            )
        except ConfigurationError as exc:
            return tool_error(
                str(exc),
                code="configuration_error",
                extra_secrets=self._secrets(),
            )
        except RvisorError as exc:
            return tool_error(
                str(exc),
                code="rvisor_error",
                extra_secrets=self._secrets(),
            )
        except (ValueError, TypeError) as exc:
            return tool_error(
                str(exc),
                code="invalid_argument",
                extra_secrets=self._secrets(),
            )

    def _handle_resources_list(self) -> dict[str, Any]:
        return {
            "resources": [
                {
                    "uri": SANDBOXES_RESOURCE_URI,
                    "name": "Sandboxes",
                    "description": "Live list of rvisor sandboxes.",
                    "mimeType": "application/json",
                }
            ],
            "resourceTemplates": self._resource_templates(),
        }

    def _handle_resource_templates_list(self) -> dict[str, Any]:
        return {"resourceTemplates": self._resource_templates()}

    @staticmethod
    def _resource_templates() -> list[dict[str, Any]]:
        return [
            {
                "uriTemplate": SANDBOX_FS_TEMPLATE_URI,
                "name": "Sandbox File",
                "description": "Read a file from a running rvisor sandbox filesystem.",
                "mimeType": "text/plain",
            }
        ]

    def _handle_resources_read(self, params: Mapping[str, Any]) -> dict[str, Any]:
        uri = params.get("uri")
        if not isinstance(uri, str) or not uri:
            raise JsonRpcError(INVALID_PARAMS, "resources/read requires a non-empty string 'uri'")

        if uri == SANDBOXES_RESOURCE_URI:
            client = self.get_client()
            listing = client.list_sandboxes()
            body = json.dumps(
                {
                    "sandboxes": [_sandbox_info_dict(sb) for sb in listing.sandboxes],
                    "count": len(listing.sandboxes),
                    "next_cursor": listing.next_cursor,
                },
                sort_keys=True,
                separators=(",", ":"),
            )
            return {
                "contents": [
                    {
                        "uri": uri,
                        "mimeType": "application/json",
                        "text": body,
                    }
                ]
            }

        prefix = "rvisor://sandboxes/"
        if uri.startswith(prefix):
            rest = uri[len(prefix) :]
            marker = "/fs/"
            idx = rest.find(marker)
            if idx > 0:
                raw_job_id = urllib.parse.unquote(rest[:idx])
                raw_path = urllib.parse.unquote(rest[idx + len(marker) :])
                if not raw_path:
                    raise JsonRpcError(INVALID_PARAMS, "resource URI missing file path after /fs/")
                try:
                    job_id = validate_job_id(raw_job_id)
                except ValueError as exc:
                    raise JsonRpcError(INVALID_PARAMS, str(exc)) from exc
                fs_path = raw_path if raw_path.startswith("/") else "/" + raw_path
                client = self.get_client()
                raw_bytes = SandboxFs(client, job_id).read_bytes(
                    fs_path, max_bytes=self._config.max_read_bytes
                )
                try:
                    text = raw_bytes.decode("utf-8")
                    return {
                        "contents": [
                            {
                                "uri": uri,
                                "mimeType": "text/plain",
                                "text": text,
                            }
                        ]
                    }
                except UnicodeDecodeError:
                    return {
                        "contents": [
                            {
                                "uri": uri,
                                "mimeType": "application/octet-stream",
                                "blob": base64.b64encode(raw_bytes).decode("ascii"),
                            }
                        ]
                    }

        raise JsonRpcError(INVALID_PARAMS, f"unsupported resource URI: {uri}")


def _encode_json(obj: Any) -> bytes:
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
