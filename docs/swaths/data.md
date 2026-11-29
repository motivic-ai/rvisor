# Data Swath (`docs/swaths/data.md`)

**Owned crates:** `rvisor-lease`, `rvisor-infra-data`, `rvisor-worker-data`, `rvisor-warden-data`.  
**Coordinated cross-swath items:** Python SDK data surface (`python/src/rvisor/`), `rvisor local up` local-stack launch (`crates/rvisor/src/local.rs`), and `e2e/run_e2e.py` `data` tier (coordinated with `devex`); `rvisor-infra-volume` lease generalization and `rvisor-ring` / `rvisor-blob` integration (coordinated with `storage`); `rvisor-infra-log::raft` quorum log binding, `bare` runtime readiness, and `rvisor-worker --personality data` seam (coordinated with `control`).

## Crate Map & Roles

| Crate | Tier | Unsafe | Role |
|---|---|---|---|
| `rvisor-lease` | Shared | `#![forbid(unsafe_code)]` | Generalized distributed lease, `Lock`, `RLock` (reentrant), `RWLock` (shared/exclusive), monotonic fencing tokens, two-part recall/progress/pause timing, leader-change grace, and injectable `Clock`. Designed to back both `rvisor-infra-data` and `rvisor-infra-volume`. |
| `rvisor-infra-data` | Infra | `#![forbid(unsafe_code)]` | Data primitives service (`Ring`, `Queue`, `Dict`, `Counter`, `Lock`, `RLock`, `RWLock`, `Future`), binary `RVDT` wire protocol (zero JSON, versioned `N`/`N-1`, multiplexed streams/correlation IDs, batching, deadlines/cancellation), named & ephemeral object catalog, WAL/quorum replication, cross-region CRDT merge (`regional`) and home-leader forwarding (`global`), `rvisor-blob` large-value spilling, and standalone `rvisor-infra-data` binary. |
| `rvisor-worker-data` | Worker | `#![forbid(unsafe_code)]` | Per-machine data relay and same-worker shared-memory fast path over `rvisor-ring` (zero network hops for same-machine Rings/Queues; exposes `run_data_relay_main` for future `rvisor-worker --personality data`). |
| `rvisor-warden-data` | Warden | `#![forbid(unsafe_code)]` | In-sandbox data transport over `rvisor-ring` and warden-side lease-expiry guardian (stops guest before lease expiry to prevent split-brain). |

## Status

- **Contract PR:** Adds the `data` swath row to root `AGENTS.md`, declares the 4 crates in `[workspace.dependencies]`, and adds compiling `#![forbid(unsafe_code)]` skeletons.
- **Wave 1 (in flight):** `rvisor-lease`, `rvisor-infra-data`, `rvisor-worker-data` + `rvisor-warden-data`.
- **Wave 2 (planned immediately after Wave 1):** Python SDK binary `RVDT` client (`rvisor.Ring`, `Queue`, `Dict`, `Counter`, `Lock`, `RLock`, `RWLock`, `Future`, `App` ephemeral tracking), `rvisor local up` + `e2e/run_e2e.py` `data` tier, and same-machine comparator benchmarks against Valkey 7.2 (`Dict`, `Counter`, `Lock`) and NATS / JetStream 2.10 (`Ring`, `Queue`).

## Architectural Decisions

1. **Zero new external Rust dependencies & `#![forbid(unsafe_code)]` across all 4 crates:** All shared-memory `unsafe` remains encapsulated inside `rvisor-ring`.
2. **Binary `RVDT` protocol (no JSON):** All client/service and inter-service calls use compact versioned little-endian binary frames (`RVDT` v1) with version negotiation (`N`/`N-1`), request/stream multiplexing, batching, deadlines, cancellation, and explicit status replies; stays aligned with Issue #98.
3. **Generalized lease engine (`rvisor-lease`):** Unifies exclusive locks, reentrant `RLock`, shared/exclusive `RWLock`, TTL leases with `check() -> Expired | Taken`, monotonic fencing tokens, recall silence/progress/pause deadlines, and leader-change grace windows so `rvisor-infra-data` and `rvisor-infra-volume` do not maintain duplicate lease machinery.
4. **Durability defaults:** `Ring`, `Queue`, `Dict`, and `Counter` acknowledge from leader memory by default (`durable=false`) and wait for WAL/quorum when `durable=true`. `Lock`/`RLock`/`RWLock` and `Future` always wait for quorum durability.
5. **Cross-region consistency (`consistency='regional'|'global'`):**
   - Inside a region, one leader per object provides strict read-your-writes order.
   - Across regions: `regional` (default) runs one leader per region and merges asynchronously via LWW-Element-Map CRDT with tombstones (`Dict`) or PN-Counter CRDT (`Counter`, lossless exact sum once converged). `global` routes writes to one home leader for serializable RW-locked transactions/CAS (`Dict`) and exact bounds/CAS (`Counter`), with optional `stale_ok` local reads.
6. **Names and lifetimes:** Named objects live until explicitly deleted; unnamed objects are ephemeral and bound to an owner session/run lease (e.g., `with app.run():`) and automatically collected when the run ends or its lease expires.

## Measurements

*Benchmarks and comparator scoreboards (Valkey 7.2 and NATS / JetStream 2.10 on Linux 6.18.58 x86-64) will be recorded here and in per-crate `BENCHMARKS.md` files as each package lands.*
