# rvisor Examples, Fleet Operations & CLI Guide

This directory contains end-to-end runnable demo applications covering every major capability in rvisor, plus a complete guide for compiling from source, standing up a single-machine local stack, connecting multiple Linux machines into a fleet, and operating apps with the `rvisor` CLI.

---

## 1. Prerequisites & Compiling rvisor

rvisor targets **Linux** (`x86_64` or `arm64`) for workers/wardens/Vivid and **Linux or macOS** for the `rvisor` CLI and Python SDK.

- **Rust toolchain:** pinned in `rust-toolchain.toml` (`rustc 1.100.0`).
- **Python:** Python `3.10+` (the Python SDK in `python/src/rvisor/` is **zero-dependency** pure stdlib).
- **Optional:** `/dev/kvm` for `rvisor-vivid-monitor` microVMs; `CAP_NET_ADMIN` for `rvisor-infra-edge service-router --tun` (`rvisor local up --edge`).

### Build all control-plane, worker, warden, and CLI binaries

```bash
# Release build of the full runnable stack (add -p rvisor-vivid for Vivid KVM microVMs)
cargo build --release \
  -p rvisor \
  -p rvisor-warden \
  -p rvisor-worker \
  -p rvisor-infra-membership \
  -p rvisor-infra-log \
  -p rvisor-infra-scheduler \
  -p rvisor-infra-api \
  -p rvisor-infra-data \
  -p rvisor-infra-autoscaler \
  -p rvisor-infra-edge \
  -p rvisor-infra-volume \
  -p rvisor-infra-registry \
  -p rvisor-vivid

# Put binaries on PATH
export PATH="$PWD/target/release:$PATH"
```

### Build guest fixtures

```bash
# Minimal musl/BusyBox fixtures + pinned Ubuntu 24.04 rootfs (recommended for --shell and demos)
cargo xtask fixtures --ubuntu

# Optional: also build the Vivid Linux 6.1 guest kernel + rootfs + PID 1 agent cpio
cargo xtask fixtures --vivid
```

### Install the Python SDK (zero third-party dependencies)

```bash
pip install -e python
# Or run straight from a checkout with no install:
export PYTHONPATH="$PWD/python/src"
```

---

## 2. Standing Up a Local Multi-Worker Stack (`rvisor local up`)

For development, testing, or single-machine demos, `rvisor local up` (alias `rvisor up`) starts the full real control plane (`rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-infra-data`, optional data relay + edge router) and `N` real `rvisor-worker` + `rvisor-warden` workers in one command:

```bash
mkdir -p /tmp/rvisor-demo

rvisor local up \
  --mode real \
  --worker real \
  --workers 2 \
  --bin-dir "$PWD/target/release" \
  --state-dir /tmp/rvisor-demo/state \
  --log-dir /tmp/rvisor-demo/logs \
  --pid-file /tmp/rvisor-demo/pids.jsonl \
  --env-file /tmp/rvisor-demo/stack.env \
  --client-env /tmp/rvisor-demo/client.env \
  --api-key-file /tmp/rvisor-demo/api.key \
  --shell \
  --data-relay
```

Optional flags you can add to `rvisor local up`:
- `--edge` — starts `rvisor-infra-edge service-router --tun` (requires Linux `CAP_NET_ADMIN`) and writes `RVISOR_EDGE_URL` into `stack.env` so sandbox tunnels serve live external HTTP traffic.
- `--vivid` — wires `rvisor-vivid-monitor` and `target/fixtures/<arch>-vivid` into real workers so `runtime="vivid"` microVMs can boot alongside `runtime="rvisor"` sandboxes.
- `--listen 0.0.0.0:8080` — exposes the API to remote clients on your LAN (requires `--api-key` or `--api-key-file`; `--client-env` writes the exact `RVISOR_API_URL`, `RVISOR_RPC_URL`, `RVISOR_API_KEY`, and `RVISOR_SPEC_DIGEST` file to copy to another machine).

In a second terminal, load the stack environment and verify:

```bash
source /tmp/rvisor-demo/stack.env
rvisor health
rvisor version
rvisor workers
```

### Built-in smoke test & web dashboard

```bash
# Ephemeral self-contained smoke check (starts and tears down its own stack)
rvisor local smoke --mode real --worker real --bin-dir "$PWD/target/release"

# Local read-only web dashboard UI (proxies /v1/* to RVISOR_API_URL)
rvisor dashboard --listen 127.0.0.1:8090
```

---

## 3. Connecting Multiple Machines into a Fleet (Sysadmin Guide)

`rvisor local up` is single-machine only. To run a real multi-machine fleet across separate hosts, start the control-plane daemons on a control-plane machine (**Machine A**, e.g. `10.0.0.10`) and join any number of worker machines (**Machines B, C, D**, e.g. `10.0.0.21`, `10.0.0.22`, `10.0.0.23`) with `rvisor-worker`.

### Step 3.1: Provision shared keys (once, mode `0600`)

```bash
mkdir -p /etc/rvisor/keys && chmod 700 /etc/rvisor/keys

# API admin key, API<->worker console peer key, switch tunnel key (64 hex chars), tunnel-token HMAC key
openssl rand -hex 32 > /etc/rvisor/keys/api.key
openssl rand -hex 32 > /etc/rvisor/keys/peer.key
openssl rand -hex 32 > /etc/rvisor/keys/tunnel.key
openssl rand -hex 32 > /etc/rvisor/keys/tunnel-token.key
chmod 600 /etc/rvisor/keys/*.key
```

Copy `peer.key` (and `api.key` only if using `--net-api` before scoped worker credentials land) to each worker machine.

> **SPIFFE X.509-SVID mTLS 1.3 (Production):** `rvisor-infra-membership`, `rvisor-infra-log`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-infra-data`, and `rvisor-infra-volume` all support `--tls-cert`, `--tls-key`, `--tls-trust-bundle`, `--tls-trust-domain`, and `--tls-region` with zero-downtime `SIGHUP` certificate hot-reload.

### Step 3.2: Start the Control Plane on Machine A (`10.0.0.10`)

```bash
STATE=/var/lib/rvisor
mkdir -p "$STATE"/{membership,log,data,blobs}

# 1. Cluster membership (single node; add --node-id/--raft-listen/--peer for 3-node Raft HA)
rvisor-infra-membership \
  --listen 10.0.0.10:7100 \
  --state-dir "$STATE/membership" &

# 2. Request shard log (single node; add --raft-node-id/--raft-listen/--raft-peer for 3-node Raft HA)
rvisor-infra-log \
  --listen 10.0.0.10:7200 \
  --state-dir "$STATE/log" \
  --shard-id 0 &

# 3. Distributed data primitives service (Queue, Dict, Ring, Counter, Lock, Future)
rvisor-infra-data \
  --listen 10.0.0.10:7300 \
  --state-dir "$STATE/data" \
  --region us-east-1 &

# 4. Scheduler (workers connect here; --tunnel-key-file distributes the intra-region switch MAC key)
rvisor-infra-scheduler \
  --listen 10.0.0.10:7400 \
  --log 10.0.0.10:7200 \
  --membership-addr 10.0.0.10:7100 \
  --tunnel-key-file /etc/rvisor/keys/tunnel.key &

# 5. Public HTTP + RVRP binary RPC API front
rvisor-infra-api \
  --listen 10.0.0.10:8080 \
  --rpc-listen 10.0.0.10:8443 \
  --scheduler 10.0.0.10:7400 \
  --membership-addr 10.0.0.10:7100 \
  --data-addr 10.0.0.10:7300 \
  --blob-dir "$STATE/blobs" \
  --api-key-file /etc/rvisor/keys/api.key \
  --peer-key-file /etc/rvisor/keys/peer.key \
  --tunnel-token-key-file /etc/rvisor/keys/tunnel-token.key \
  --apps-domain apps.example.com &

# 6. Optional: Regional L7 Edge Router (requires CAP_NET_ADMIN for --tun)
rvisor-infra-edge service-router \
  --listen 0.0.0.0:443 \
  --service-id default \
  --policy least-in-flight \
  --api http://10.0.0.10:8080 \
  --api-token-file /etc/rvisor/keys/api.key \
  --api-host-check \
  --tun rvisor0 \
  --tunnel-bind 10.0.0.10:4790 \
  --tunnel-key-file /etc/rvisor/keys/tunnel.key \
  --region 1 \
  --edge-ingress-addr fd00:7276:3::1 &

# 7. Optional: Autoscaler daemon (for Function pool scaling + fleet drain/bursting)
rvisor-infra-autoscaler \
  --driver static \
  --api-url http://10.0.0.10:8080 \
  --api-key-file /etc/rvisor/keys/api.key \
  --data-addr 10.0.0.10:7300 &
```

### Step 3.3: Join Worker Machines into the Fleet

First probe each candidate worker's hardware facts against the built-in Machine Registry:

```bash
rvisor machines probe
rvisor machines ls
```

**Machine B (`10.0.0.21`) — Standard On-Demand CPU Worker (with cross-host switch + edge ingress):**

```bash
rvisor-worker \
  --identity worker-cpu-01 \
  --control-plane 10.0.0.10:7400 \
  --listen 10.0.0.21:7500 \
  --blob-dir /var/lib/rvisor/blobs \
  --journal-dir /var/lib/rvisor/journal \
  --peer-key-file /etc/rvisor/keys/peer.key \
  --net \
  --net-tunnel-bind 10.0.0.21:4789 \
  --net-edge 10.0.0.10:4790 \
  --warden-pool-size 4
```

**Machine C (`10.0.0.22`) — Spot / Reclaimable Worker + Vivid KVM MicroVM Support:**

```bash
rvisor-worker \
  --identity worker-spot-vivid-01 \
  --control-plane 10.0.0.10:7400 \
  --listen 10.0.0.22:7500 \
  --blob-dir /var/lib/rvisor/blobs \
  --journal-dir /var/lib/rvisor/journal \
  --peer-key-file /etc/rvisor/keys/peer.key \
  --reclaimable \
  --reclaim-notice-ms 120000 \
  --net \
  --net-tunnel-bind 10.0.0.22:4789 \
  --net-edge 10.0.0.10:4790 \
  --vivid-monitor-bin /usr/local/bin/rvisor-vivid-monitor \
  --vivid-cache-dir /var/lib/rvisor/vivid-cache \
  --vivid-initrd /var/lib/rvisor/vivid/initramfs.cpio
```

**Machine D (`10.0.0.23`) — NVIDIA GPU Worker (confined broker + scrubber + driver layer):**

```bash
rvisor-worker \
  --identity worker-gpu-01 \
  --control-plane 10.0.0.10:7400 \
  --listen 10.0.0.23:7500 \
  --blob-dir /var/lib/rvisor/blobs \
  --journal-dir /var/lib/rvisor/journal \
  --peer-key-file /etc/rvisor/keys/peer.key \
  --net \
  --net-tunnel-bind 10.0.0.23:4789 \
  --gpu-scrub-command /usr/local/bin/rvisor-gpu-scrub \
  --nvidia-driver-layer /var/lib/rvisor/nvidia-driver-layer \
  --gpu-broker-cgroup-parent /sys/fs/cgroup/rvisor-gpu \
  --gpu-broker-uid 65534 \
  --gpu-broker-gid 65534
```

Verify the full fleet joined from any operator machine:

```bash
export RVISOR_API_URL="http://10.0.0.10:8080"
export RVISOR_RPC_URL="rvrp://10.0.0.10:8443"
export RVISOR_DATA_URL="10.0.0.10:7300"
export RVISOR_API_KEY="$(cat /etc/rvisor/keys/api.key)"

rvisor health
rvisor workers
rvisor frontend workers
```

---

## 4. Running Apps & Operating Sandboxes with the `rvisor` CLI

### Interactive & everyday sandbox commands

```bash
# Instant interactive shell in an ephemeral sandbox
rvisor shell

# Create a sandbox, execute commands, inspect logs, attach
SB=$(rvisor --json create --tier on-demand --wait-ready --spec-digest "$RVISOR_SPEC_DIGEST" | python3 -c "import json,sys; print(json.load(sys.stdin)['job_id'])")
rvisor exec "$SB" -- uname -a
rvisor output "$SB"
rvisor attach "$SB"

# Snapshot, branch (clone / fork), pause & resume
SNAP=$(rvisor --json snapshot "$SB" --mode fork | python3 -c "import json,sys; print(json.load(sys.stdin)['manifest_digest'])")
rvisor clone --manifest-digest "$SNAP" --tier spot --wait-ready
rvisor fork "$SB" --tier spot --wait-ready
rvisor snapshot "$SB" --mode stop
rvisor resume "$SB" --wait-ready

# Expose a guest port with a token-authenticated tunnel, rotate, list, close
rvisor tunnel "$SB" 8080
rvisor tunnels "$SB"
rvisor untunnel "$SB" 8080

# Bind a friendly alias & inspect fleet views
rvisor alias set my-app "$SB"
rvisor frontend sandboxes
rvisor quotas
rvisor terminate "$SB"
```

### Serverless Functions, Cron, Workflows, Ingress & Tokens

```bash
rvisor function create my-fn --queue-object-id 1001 --spec-digest "$RVISOR_SPEC_DIGEST" --min-replicas 0 --max-replicas 4
rvisor function status my-fn
rvisor cron create nightly --expr "0 2 * * *" --target-function my-fn
rvisor workflow create etl --entry-function my-fn --step extract --step transform --step load
rvisor token issue svc-api --label ci-bot
```

---

## 5. Included End-to-End Demo Applications

| App | Path | What it exercises end-to-end |
|---|---|---|
| **Eval Arena** | [`examples/eval_arena/`](eval_arena/README.md) | Warm template sandbox, `exec`, `output`, `fork` snapshot, parallel `fork()` (with idempotency retry) + `clone()` across `on-demand`/`spot` tiers, CoW isolation, `stop` → `resume` keeping `job_id`, job-scoped tunnel + token rotate + alias, and **all 6 `rvisor-infra-data` primitives** (`Lock`, `Queue`, `Dict` CAS/tx, `Counter`, `Ring`, `Future`). |
| **Doc Pipeline** | [`examples/doc_pipeline/`](doc_pipeline/README.md) | `Function` pools (revisions, optimistic `expected_revision` 409 guard, rollback, cold admission, retire, optional live `deploy_function().call()`), durable 3-step `Workflow` runs (idempotency, runner claim, retry recovery, SHA-256 checkpoints), `Cron` triggers, `Ingress` routes, `rvst_` service bearer tokens, and `/v1/frontend/*` views. |
| **Fleet Ops** | [`examples/fleet_ops/`](fleet_ops/README.md) | Live HTTP server inside a networked sandbox + job-scoped tunnel + edge Bearer auth probe (`401` vs `200`), optional side-by-side **`rvisor` vs `vivid` KVM microVM** comparison, plus `demo_cli.sh` (a **pure-CLI** bash walkthrough requiring zero Python SDK). |

### Run the entire demo suite against a local stack

```bash
source /tmp/rvisor-demo/stack.env
PYTHONPATH="$PWD/python/src" python3 examples/eval_arena/app.py --branches 3 --require-data
PYTHONPATH="$PWD/python/src" python3 examples/doc_pipeline/app.py
PYTHONPATH="$PWD/python/src" python3 examples/fleet_ops/live_web_tunnel.py
RVISOR_BIN="$PWD/target/release/rvisor" bash examples/fleet_ops/demo_cli.sh
```

---

## 6. Honest UX & Sysadmin Audit Notes (Dogfooding Observations)

Things that worked smoothly and concrete friction points surfaced while building and running these demos:

1. **No single `rvisor node join` / `rvisor control-plane up` wrapper yet for multi-machine fleets:** `rvisor local up` is ergonomic for one machine, but standing up a real multi-machine cluster requires launching 5–7 individual `rvisor-infra-*` binaries with matching key files and addresses. A declarative `rvisor.toml` or `rvisor cluster init` / `rvisor node join <token>` command would dramatically simplify sysadmin onboarding.
2. **No `rvisor run` / `rvisor deploy <file.py>` app runner CLI yet:** Deploying Python functions/workflows currently means running a Python script (`python3 app.py`) with `RVISOR_API_URL` and `RVISOR_DATA_URL` set, rather than `rvisor deploy examples/doc_pipeline/app.py`.
3. **Spec digest / image bootstrap friction:** Creating a sandbox via `rvisor create` without `--spec-digest` or `--image` requires either sourcing `RVISOR_SPEC_DIGEST` from `rvisor local up --env-file` or passing `--image` + `--argv` explicitly; a default image alias (e.g., `ubuntu:24.04` auto-imported) would make `rvisor create` work with zero env boilerplate.
4. **CLI JSON extraction & non-interactive scripting:** `rvisor --json ...` is consistent and scriptable, though adding `--quiet` / `-q` (print only `job_id` / `manifest_digest`) would remove `python3`/`jq` parsing boilerplate in shell scripts like `demo_cli.sh`.
5. **Tunnel browser UX & local port-forward:** Job-scoped tunnels default cleanly to `Authorization: Bearer rvst_...` (fail-closed `401` at the edge), which is great for APIs/SDKs; browser previews and raw TCP services will benefit from the roadmap follow-ons (`Console SSO` tunnel-scoped cookies and `rvisor forward <sandbox> <port>`, tracked in `#2868`).
6. **Worker credential for `GET /v1/internal/locations`:** Multi-host worker switches currently need an admin/signer key via `--net-api-key-file` until a scoped worker locations credential lands (`#2352`).
7. **Small CLI/SDK ergonomics rough edges spotted while dogfooding these demos:**
   - `rvisor local up` without `--shell` seeds `spinloop` (`RVISOR_SPEC_DIGEST`) which has no `/bin/sh`; passing `--shell` seeds the Ubuntu 24.04 rootfs (`RVISOR_SHELL_SPEC_DIGEST`).
   - `rvisor function rm` and `rvisor cron rm` use `rm`, while `rvisor workflow delete` and `rvisor alias delete` use `delete`.
   - `rvisor alias --help` still shows `<SHARD:SEQ>` in usage text even though canonical IDs are `job-...`, and `rvisor tunnel-rotate --help` prints `rvisor sandbox tunnel-rotate`.
   - `Client.update_function(..., expected_revision=...)` takes the *next* revision number (`pool.next_revision`), not the current revision.
   - `Client.issue_workspace_service_token(...)` requires explicit `tenant_id` under the admin key, whereas `create_function` / `create_workflow` / `upsert_ingress_route` do not.
   - Under the admin key, `rvisor function create` defaults to `tenant_id=0` while `create`, `cron create`, `workflow create`, and `alias set` default to `tenant_id=1`.
   - `rvisor ls` prints `-` in the `RUNTIME` column for standard `rvisor` jobs, and `rvisor frontend sandboxes` prints `-` in the `TIER` column (`#2418`).
   - `sb.terminate()` delivers a graceful terminate signal asynchronously and returns immediately; PID 1 shells (`sleep`) that do not trap `SIGTERM` remain `running` until `grace_ms` elapses unless `grace_ms=0` is passed.
