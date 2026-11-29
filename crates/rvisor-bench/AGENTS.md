# `rvisor-bench` — Package N5 (Null Worker and Load Generator) & Join Scoreboard

The step-0 join scoreboard (`cargo xtask bench join [--json] [--ssh <target>]`) already exists in `src/join.rs` and reports all tracked join phases. As `N3`, `N4`, and `R8` land, wire real timing measurements into `join.rs`.

## Package N5: Null Worker and Load Generator

### Goal

Implement two subcommands in `rvisor-bench` to stress-test the control plane independently of the runtime:

1. **`rvisor-bench null-worker`:** A lightweight worker speaking the exact `rvisor_protocol::WorkerMessage` wire protocol over TCP without launching real wardens:
   - Joins in one round trip (`JoinRequest` -> `JoinResponse`).
   - Enforces `LeaderTerm`, `LeaseTerm`, draining state, capacity limits, and `(request_id, attempt)` tombstones faithfully.
   - Answers every `SpawnBatch` item independently with `SpawnAdmitReply` and (after an optional configurable startup delay) `SpawnReadyEvent::Ready`.
   - Handles `CancelRequest`, `TerminateRequest` (emitting `ExitReport` until `ExitAck`), and `DrainRequest`.
2. **`rvisor-bench loadgen`:** A concurrent control-plane load generator that submits create/retry/terminate workloads against an API endpoint and emits exact-once accounting plus latency percentiles (`creates_per_sec`, `p50_ms`, `p99_ms`, `duplicates`, `losses`) in human-readable and `--json` formats.

Keep the crate `#![forbid(unsafe_code)]`.

### CLI Contract (Used by Black-Box Tests)

```sh
rvisor-bench null-worker --control-plane <host:port> --listen <host:port> [--capacity <n>] [--identity <name>]
rvisor-bench loadgen --target <http://host:port> --requests <n> --concurrency <c> [--retries <r>] [--json]
```

### Needs Merged First

- Step 0 only (ready in Wave 1).

### Acceptance Command

```sh
cargo xtask test rvisor-bench acceptance_n5
```

`tests/acceptance_n5.rs` is a black-box test driving `rvisor-bench null-worker` and `rvisor-bench loadgen` against local ephemeral mock endpoints. Do not weaken it; remove `#[ignore]` once passing and run `cargo xtask check`.

### Known Hazards

- **Null worker must enforce real fencing:** If `null-worker` ignores `LeaderTerm`, `LeaseTerm`, or `Cancel` tombstones, M5 leader-kill and retry stress runs will miss real control-plane bugs.
- **Exact-once verification:** `loadgen` must verify duplicate and loss counts (including deliberately injecting retries with repeated `RequestId`s), not just measure request rate.
- **No fixed ports or `/tmp` paths:** Support ephemeral ports (`127.0.0.1:0`) and clean shutdown on signal/EOF.
