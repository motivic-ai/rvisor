"""MCP JSON-RPC 2.0 protocol helpers, schema validation, and secret redaction."""

from __future__ import annotations

import json
import math
import re
from typing import Any, Mapping, Sequence

JSONRPC_VERSION = "2.0"
SUPPORTED_PROTOCOL_VERSIONS: tuple[str, ...] = ("2025-03-26", "2024-11-05")
DEFAULT_PROTOCOL_VERSION = SUPPORTED_PROTOCOL_VERSIONS[0]

SERVER_NAME = "rvisor-mcp"
SERVER_VERSION = "0.1.0"

# Standard JSON-RPC 2.0 error codes.
PARSE_ERROR = -32700
INVALID_REQUEST = -32600
METHOD_NOT_FOUND = -32601
INVALID_PARAMS = -32602
INTERNAL_ERROR = -32603

_BEARER_RE = re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{4,}")
_TOKEN_PREFIX_RE = re.compile(
    r"\b(?:rvk_[A-Za-z0-9_-]{6,}|rv_(?:live|test|sk|tok)_[A-Za-z0-9_-]{6,}|sk-[A-Za-z0-9_-]{10,})\b"
)
_KV_SECRET_RE = re.compile(
    r"(?i)\b(api[_-]?key|auth[_-]?token|access[_-]?token|bearer[_-]?token|secret|password|authorization)"
    r"(\s*[:=]\s*['\"]?)([^\s'\",;}{]+)(['\"]?)"
)


class JsonRpcError(Exception):
    """Structured JSON-RPC 2.0 error."""

    def __init__(self, code: int, message: str, data: Any = None) -> None:
        self.code = int(code)
        self.message = str(message)
        self.data = data
        super().__init__(self.message)


def redact_secrets(text: str, extra_secrets: Sequence[str] = ()) -> str:
    """Redact API keys, bearer tokens, and explicit secret values from error text."""
    if not text:
        return text
    out = str(text)
    for secret in extra_secrets:
        if secret and len(secret) >= 4:
            out = out.replace(secret, "[REDACTED]")
    out = _BEARER_RE.sub("Bearer [REDACTED]", out)
    out = _TOKEN_PREFIX_RE.sub("[REDACTED]", out)
    out = _KV_SECRET_RE.sub(r"\1\2[REDACTED]\4", out)
    return out


def negotiate_protocol_version(requested: Any) -> str:
    """Select a supported MCP protocol version for the `initialize` handshake."""
    if isinstance(requested, str) and requested in SUPPORTED_PROTOCOL_VERSIONS:
        return requested
    return DEFAULT_PROTOCOL_VERSION


def initialize_result(protocol_version: Any = None) -> dict[str, Any]:
    """Build the MCP `initialize` response payload."""
    return {
        "protocolVersion": negotiate_protocol_version(protocol_version),
        "capabilities": {
            "tools": {},
            "resources": {},
        },
        "serverInfo": {
            "name": SERVER_NAME,
            "version": SERVER_VERSION,
        },
    }


def jsonrpc_result(req_id: Any, result: Any) -> dict[str, Any]:
    """Build a JSON-RPC 2.0 success response object."""
    return {
        "jsonrpc": JSONRPC_VERSION,
        "id": req_id,
        "result": result,
    }


def jsonrpc_error(
    req_id: Any,
    code: int,
    message: str,
    *,
    data: Any = None,
    extra_secrets: Sequence[str] = (),
) -> dict[str, Any]:
    """Build a JSON-RPC 2.0 error response object with secret redaction."""
    err: dict[str, Any] = {
        "code": int(code),
        "message": redact_secrets(str(message), extra_secrets),
    }
    if data is not None:
        err["data"] = _redact_value(data, extra_secrets)
    return {
        "jsonrpc": JSONRPC_VERSION,
        "id": req_id,
        "error": err,
    }


def _redact_value(value: Any, extra_secrets: Sequence[str]) -> Any:
    if isinstance(value, str):
        return redact_secrets(value, extra_secrets)
    if isinstance(value, Mapping):
        return {str(k): _redact_value(v, extra_secrets) for k, v in value.items()}
    if isinstance(value, list):
        return [_redact_value(v, extra_secrets) for v in value]
    return value


def text_content(text: str) -> dict[str, Any]:
    """Create an MCP text content block."""
    return {"type": "text", "text": str(text)}


def image_content(data_b64: str, mime_type: str = "image/png") -> dict[str, Any]:
    """Create an MCP image content block."""
    return {
        "type": "image",
        "data": str(data_b64),
        "mimeType": str(mime_type),
    }


def tool_result(
    content: list[dict[str, Any]] | str | Mapping[str, Any],
    *,
    is_error: bool = False,
) -> dict[str, Any]:
    """Build an MCP `tools/call` result envelope."""
    if isinstance(content, str):
        blocks = [text_content(content)]
    elif isinstance(content, Mapping):
        blocks = [text_content(json.dumps(content, sort_keys=True, separators=(",", ":")))]
    else:
        blocks = list(content)
    return {
        "content": blocks,
        "isError": bool(is_error),
    }


def tool_error(
    message: str,
    *,
    code: str | None = None,
    status: int | None = None,
    details: Mapping[str, Any] | None = None,
    extra_secrets: Sequence[str] = (),
) -> dict[str, Any]:
    """Build an MCP `tools/call` error result (`isError=True`) with secret redaction."""
    payload: dict[str, Any] = {
        "error": redact_secrets(str(message), extra_secrets),
    }
    if code is not None:
        payload["code"] = redact_secrets(str(code), extra_secrets)
    if status is not None:
        payload["status"] = int(status)
    if details:
        payload["details"] = _redact_value(dict(details), extra_secrets)
    return tool_result(payload, is_error=True)


def validate_arguments(
    arguments: Any,
    schema: Mapping[str, Any],
) -> dict[str, Any]:
    """Strictly validate tool `arguments` against a JSON Schema object definition.

    Raises `JsonRpcError(INVALID_PARAMS, ...)` on any schema violation.
    """
    if arguments is None:
        args: dict[str, Any] = {}
    elif isinstance(arguments, Mapping):
        args = dict(arguments)
    else:
        raise JsonRpcError(
            INVALID_PARAMS,
            f"arguments must be a JSON object, got {type(arguments).__name__}",
        )

    properties = schema.get("properties")
    prop_map: Mapping[str, Any] = properties if isinstance(properties, Mapping) else {}
    required = schema.get("required") or ()

    for req_key in required:
        if req_key not in args or args[req_key] is None:
            raise JsonRpcError(INVALID_PARAMS, f"missing required argument: {req_key}")

    if schema.get("additionalProperties") is False:
        unknown = sorted(k for k in args if k not in prop_map)
        if unknown:
            raise JsonRpcError(
                INVALID_PARAMS,
                f"unknown argument(s): {', '.join(unknown)}",
            )

    validated: dict[str, Any] = {}
    for key, value in args.items():
        if value is None:
            continue
        prop_schema = prop_map.get(key)
        if isinstance(prop_schema, Mapping):
            _validate_value(value, prop_schema, key)
        validated[key] = value
    return validated


def _matches_type(value: Any, expected: str) -> bool:
    if expected == "string":
        return isinstance(value, str)
    if expected == "integer":
        return isinstance(value, int) and not isinstance(value, bool)
    if expected == "number":
        return (
            isinstance(value, (int, float))
            and not isinstance(value, bool)
            and math.isfinite(float(value))
        )
    if expected == "boolean":
        return isinstance(value, bool)
    if expected == "array":
        return isinstance(value, list)
    if expected == "object":
        return isinstance(value, dict)
    if expected == "null":
        return value is None
    return True


def _validate_value(value: Any, schema: Mapping[str, Any], path: str) -> None:
    expected_type = schema.get("type")
    if expected_type is not None:
        if isinstance(expected_type, str):
            allowed = (expected_type,)
        elif isinstance(expected_type, list):
            allowed = tuple(expected_type)
        else:
            allowed = ()
        if allowed and not any(_matches_type(value, t) for t in allowed):
            raise JsonRpcError(
                INVALID_PARAMS,
                f"argument '{path}' must be of type {' or '.join(allowed)}, got {type(value).__name__}",
            )

    if "enum" in schema:
        if value not in schema["enum"]:
            raise JsonRpcError(
                INVALID_PARAMS,
                f"argument '{path}' must be one of {schema['enum']!r}, got {value!r}",
            )

    if isinstance(value, str):
        min_len = schema.get("minLength")
        if min_len is not None and len(value) < int(min_len):
            raise JsonRpcError(
                INVALID_PARAMS,
                f"argument '{path}' must have length >= {min_len}",
            )
        max_len = schema.get("maxLength")
        if max_len is not None and len(value) > int(max_len):
            raise JsonRpcError(
                INVALID_PARAMS,
                f"argument '{path}' must have length <= {max_len}",
            )

    if isinstance(value, (int, float)) and not isinstance(value, bool):
        minimum = schema.get("minimum")
        if minimum is not None and value < minimum:
            raise JsonRpcError(
                INVALID_PARAMS,
                f"argument '{path}' must be >= {minimum}, got {value}",
            )
        maximum = schema.get("maximum")
        if maximum is not None and value > maximum:
            raise JsonRpcError(
                INVALID_PARAMS,
                f"argument '{path}' must be <= {maximum}, got {value}",
            )

    if isinstance(value, list):
        min_items = schema.get("minItems")
        if min_items is not None and len(value) < int(min_items):
            raise JsonRpcError(
                INVALID_PARAMS,
                f"argument '{path}' must contain at least {min_items} item(s)",
            )
        max_items = schema.get("maxItems")
        if max_items is not None and len(value) > int(max_items):
            raise JsonRpcError(
                INVALID_PARAMS,
                f"argument '{path}' must contain at most {max_items} item(s)",
            )
        item_schema = schema.get("items")
        if isinstance(item_schema, Mapping):
            for idx, item in enumerate(value):
                _validate_value(item, item_schema, f"{path}[{idx}]")

    if isinstance(value, dict):
        addl = schema.get("additionalProperties")
        if isinstance(addl, Mapping):
            for k, v in value.items():
                if not isinstance(k, str):
                    raise JsonRpcError(INVALID_PARAMS, f"argument '{path}' keys must be strings")
                _validate_value(v, addl, f"{path}.{k}")
