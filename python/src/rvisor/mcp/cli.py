"""CLI entry point for `rvisor-mcp` (`python3 -m rvisor.mcp`)."""

from __future__ import annotations

import argparse
import os
import sys
from typing import Sequence

from .protocol import SERVER_NAME, SERVER_VERSION
from .server import RvisorMcpServer
from .tools import DEFAULT_FS_READ_BYTES, MAX_FS_READ_BYTES, McpConfig
from .transport import run_stdio, serve_sse


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog=SERVER_NAME,
        description="Drop-in Model Context Protocol (MCP) server for rvisor sandboxes.",
    )
    parser.add_argument(
        "--transport",
        choices=("stdio", "sse"),
        default="stdio",
        help="MCP transport mode (default: stdio).",
    )
    parser.add_argument(
        "--host",
        default="127.0.0.1",
        help="Bind host for SSE / Streamable HTTP transport (default: 127.0.0.1).",
    )
    parser.add_argument(
        "--port",
        type=int,
        default=8765,
        help="Bind port for SSE / Streamable HTTP transport (default: 8765).",
    )
    parser.add_argument(
        "--api-url",
        default=None,
        help="rvisor API URL (defaults to RVISOR_API_URL).",
    )
    parser.add_argument(
        "--api-key",
        default=None,
        help="rvisor API key (defaults to RVISOR_API_KEY).",
    )
    parser.add_argument(
        "--api-key-file",
        default=None,
        help="Path to file containing rvisor API key (defaults to RVISOR_API_KEY_FILE).",
    )
    parser.add_argument(
        "--auth-token",
        default=None,
        help="Optional Bearer token required on HTTP/SSE endpoints (defaults to RVISOR_MCP_AUTH_TOKEN).",
    )
    parser.add_argument(
        "--default-image",
        default=None,
        help="Default sandbox image when sandbox_create omits 'image'.",
    )
    parser.add_argument(
        "--max-read-bytes",
        type=int,
        default=DEFAULT_FS_READ_BYTES,
        help=f"Default max bytes for fs_read (1..={MAX_FS_READ_BYTES}, default: {DEFAULT_FS_READ_BYTES}).",
    )
    parser.add_argument(
        "--version",
        action="version",
        version=f"{SERVER_NAME} {SERVER_VERSION}",
    )
    return parser


def _env_or_arg(arg: str | None, env_var: str) -> str | None:
    if arg is not None and arg.strip():
        return arg.strip()
    val = os.environ.get(env_var, "").strip()
    return val or None


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(list(argv) if argv is not None else None)

    api_url = _env_or_arg(args.api_url, "RVISOR_API_URL")
    api_key = _env_or_arg(args.api_key, "RVISOR_API_KEY")
    api_key_file = _env_or_arg(args.api_key_file, "RVISOR_API_KEY_FILE")
    auth_token = _env_or_arg(args.auth_token, "RVISOR_MCP_AUTH_TOKEN")
    default_image = args.default_image.strip() if args.default_image else None

    try:
        config = McpConfig(
            api_url=api_url,
            api_key=api_key,
            api_key_file=api_key_file,
            auth_token=auth_token,
            default_image=default_image,
            max_read_bytes=args.max_read_bytes,
        )
    except ValueError as exc:
        print(f"{SERVER_NAME}: {exc}", file=sys.stderr)
        return 2

    server = RvisorMcpServer(config=config)
    try:
        if args.transport == "stdio":
            run_stdio(server)
        else:
            serve_sse(
                server,
                host=args.host,
                port=args.port,
                auth_token=auth_token,
            )
    except KeyboardInterrupt:
        return 0
    finally:
        server.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
