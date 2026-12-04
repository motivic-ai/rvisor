# `fleet_ops` — Live Networked Web Tunnel, Vivid MicroVM & Pure-CLI Walkthrough

Two runnable scripts covering the operator/networking side of rvisor:

1. **`live_web_tunnel.py`** (Python SDK):
   - Boots a networked `rvisor` sandbox, starts a real HTTP server on port `8080` inside the guest, and checks loopback connectivity via `sb.exec()`.
   - Opens a token-authenticated job-scoped tunnel (`sb.tunnel(8080)`), rotates its token (`generation: 1 -> 2`), and — if `RVISOR_EDGE_URL` is present (`rvisor local up --edge`) — fires live HTTP requests through the edge router verifying **`401 Unauthorized`** without the Bearer token and **`200 OK`** with `Authorization: Bearer <token>`.
   - Pass `--vivid` on a `--vivid`-enabled stack to boot a real **`runtime="vivid"`** KVM microVM right next to the `rvisor` userspace-kernel sandbox and compare boot/exec latency side by side.
2. **`demo_cli.sh`** (pure `bash` + `rvisor` CLI, zero Python SDK):
   - Exercises the raw `rvisor` CLI end-to-end: `health`, `version`, `workers`, `machines ls`, `create`, `get`, `exec`, `output`, `snapshot` (`fork` and `stop`), `clone`, `fork`, `resume`, `tunnel` / `tunnels` / `tunnel-rotate` / `untunnel`, `alias`, `function`, `cron`, `workflow`, `frontend`, `quotas`, `ls`, and `terminate`.

## Run

```bash
source /tmp/rvisor-demo/stack.env

# Python web + tunnel demo (add --vivid if stack started with --vivid)
PYTHONPATH=python/src python3 examples/fleet_ops/live_web_tunnel.py

# Pure-CLI operator walkthrough
RVISOR_BIN=./target/release/rvisor bash examples/fleet_ops/demo_cli.sh
```
