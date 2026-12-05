# `rvisor-mcp` — Drop-in MCP Server for rvisor Sandboxes

Zero-dependency Model Context Protocol (MCP) server built on Python 3.10+ stdlib and the `rvisor` Python SDK.

Exposes 27 tools covering sandbox lifecycle, direct filesystem CRUD, sync and managed background exec (including stdin), Wave 4 state & checkpoint primitives (snapshots, fan-out clones, image export, overlay diffs, in-place rollback), and Vivid desktop control (with native MCP PNG image blocks).

## Running

### Stdio transport (local desktop clients)

```bash
RVISOR_API_URL=http://127.0.0.1:8080 \
RVISOR_API_KEY=rvk_... \
rvisor-mcp --transport stdio
```

Or without installing the entry point:

```bash
PYTHONPATH=python/src python3 -m rvisor.mcp --transport stdio
```

### HTTP+SSE & Streamable HTTP transport (remote / shared)

```bash
RVISOR_API_URL=http://127.0.0.1:8080 \
RVISOR_API_KEY=rvk_... \
RVISOR_MCP_AUTH_TOKEN=my-secret-token \
rvisor-mcp --transport sse --host 127.0.0.1 --port 8765
```

Endpoints:
- `GET /healthz` — liveness probe (`200 {"status":"ok","server":"rvisor-mcp"}`)
- `GET /sse` — SSE stream (`event: endpoint`, `event: message`)
- `POST /messages?session_id=<id>` — JSON-RPC 2.0 request ingestion for SSE sessions
- `POST /mcp` — Streamable HTTP synchronous JSON-RPC 2.0 endpoint

## Client Setup

### Claude Desktop (`claude_desktop_config.json`)

```json
{
  "mcpServers": {
    "rvisor": {
      "command": "rvisor-mcp",
      "args": ["--transport", "stdio", "--default-image", "ubuntu-slim:latest"],
      "env": {
        "RVISOR_API_URL": "http://127.0.0.1:8080",
        "RVISOR_API_KEY": "rvk_your_api_key"
      }
    }
  }
}
```

### Cursor / Windsurf (`.cursor/mcp.json` or MCP settings)

Stdio:

```json
{
  "mcpServers": {
    "rvisor": {
      "command": "rvisor-mcp",
      "args": ["--transport", "stdio"],
      "env": {
        "RVISOR_API_URL": "http://127.0.0.1:8080",
        "RVISOR_API_KEY": "rvk_your_api_key"
      }
    }
  }
}
```

SSE / Remote:

```json
{
  "mcpServers": {
    "rvisor": {
      "url": "http://127.0.0.1:8765/sse",
      "headers": {
        "Authorization": "Bearer my-secret-token"
      }
    }
  }
}
```
