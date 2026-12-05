# rvisor Console (`dashboard/`)

High-density Obsidian & Opal engineering console for managing rvisor sandboxes, warm function pools and variants, data primitives, write-only secrets, multi-locale worker fleets, and billing.

## Architecture

- **Direct `@rvisor/sdk` consumption:** `tsconfig.json` and `vite.config.ts` map `@rvisor/sdk` directly to `../sdk/ts/src/index.ts`. No hand-maintained duplicate API schemas or Python proxy layer.
- **Native Vite proxy to `rvisor-infra-api`:** `vite.config.ts` proxies `/v1` (HTTP + WebSocket `ws: true`) and `/healthz` directly to `RVISOR_API_URL` (default `http://127.0.0.1:8080`), automatically attaching `Authorization: Bearer $RVISOR_API_KEY` when `RVISOR_API_KEY` is set.
- **Live API + Interactive Preview Mode:** Connects to `/v1` by default and falls back cleanly (or toggles via the top bar / `Cmd+K`) to an interactive in-browser preview state when no control plane is running locally.

## Feature Surfaces

- **Sandbox Workbench (`src/features/workbench/`):**
  - **Terminal & Exec:** `@xterm/xterm` + `@xterm/addon-fit` WebSocket PTY attach (`/v1/jobs/{job_id}/attach`) plus interactive Exec Runner (`execStart`, `execOutput`, `execStdin`, `execKill`).
  - **Logs:** `@tanstack/react-virtual` streaming ANSI SGR log viewer with safe regex filtering, stream selector, and auto-follow.
  - **Metrics (`#1543`):** Gap-preserving SVG charts for CPU rate, memory current/peak, GPU, and network throughput with explicit `peaks_sampled` badges and non-`points` empty states (`never_sampled`, `expired`, `runtime_has_no_cgroup`, `not_placed`).
  - **Filesystem:** `sb.fs.*` directory explorer, breadcrumbs, inline file reader/editor, mkdir, and delete.
  - **Desktop (noVNC):** Embedded sandboxed iframe for port-6080 VNC tunnels with resolution selector, reconnect, and open-in-new-tab.
  - **Lineage & Snapshots:** SVG DAG showing `image -> sandbox -> snapshot -> clone` with one-click Snapshot (opt-in GPU checkbox, default `false`), Clone, and Rollback.
- **Apps & Pools (`src/features/apps/`):** Function warm pools with inline scaling and `FunctionPool` variant routing split bars (`/v1/functions/{name}/variants`).
- **Data Inspector (`src/features/data/`):** `#1580` namespace browser, dict prefix scan (`dict_version`, `live_len`, UTF-8/base64), queue peek (`queued`/`in_flight`), and refusal of reserved `rvisor.*` namespaces.
- **Assets & Write-Only Secrets (`src/features/assets/`):** Named images, named snapshots, volumes, and write-only secrets manager (`PUT /v1/secrets/{name}` with MITM `allowed_hosts` chips; values are never displayed or retained).
- **Fleet & Workers (`src/features/fleet/`):** Region-grouped workers, CPU/Vivid tags, GPU/MIG slice occupancy blocks, rolling upgrade progress, and Drain/Uncordon actions.
- **Billing & Usage (`src/features/billing/`):** DictDebit credit balance, hourly allocated vs observed usage bars, and billing ledger table.
- **Global Command Palette (`Cmd+K` / `Ctrl+K`):** Fuzzy jump & action runner across all resources.

## Development, Build, and Test

```bash
cd dashboard
npm install

# Run against a local rvisor-infra-api (default http://127.0.0.1:8080)
RVISOR_API_URL=http://127.0.0.1:8080 RVISOR_API_KEY=... npm run dev

# Type-check and production build (outputs dashboard/dist/)
npm run build

# Run Vitest unit & component test suite
npm test
```
