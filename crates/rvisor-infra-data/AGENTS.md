# `rvisor-infra-data`

Owned by the `data` swath.

## Purpose

Regional and local data primitives service providing `Ring`, `Queue`, `Dict`, `Counter`,
`Lock`/`RLock`/`RWLock`, and `Future`, speaking the binary `RVDT` v2 wire protocol over TCP/mTLS
and Unix domain sockets, backed by either a local group-commit WAL or Raft consensus via
`rvisor-infra-log::raft`.

## Module Layout

- **Primitives:** `src/ring.rs`, `src/queue.rs`, `src/dict.rs`, `src/counter.rs`, `src/lock.rs`,
  `src/future.rs`.
- **Service & catalog:** `src/service.rs` (`DataService`, dispatch, durable apply, snapshots,
  reaper, grants), `src/catalog.rs` (`ObjectMeta`, `BlobSpiller`, `StoredValue`, `JobFence`),
  `src/auth.rs` (role rules, reserved namespace auth, `JobGrant` checks).
- **Durability & replication:** `src/log.rs` (`DataLog`, `LocalWalDataLog`, group-commit WAL with
  CRC32C), `src/raft_log.rs` (`RaftDataLog`, `DataRaftStateMachine`, `raft_log/undecodable.rs`),
  `src/replication.rs` (cross-region blackout / health tracking).
- **Transport & wire:** `src/proto.rs` (`RVDT` v2 framing, `BinReader`/`BinWriter`, opcodes/flags),
  `src/server.rs` (`DataServer`, TCP/Unix/mTLS listener, pipelined burst dispatch), `src/client.rs`
  (`DataClient`), `src/tls.rs` (mTLS 1.3 X.509-SVID config & reload), `src/rpc.rs` (`RVRP`
  benchmark/experimental handler).
- **Utilities & CLI:** `src/error.rs`, `src/util.rs`, `src/main.rs`.
- **Verification & benchmarks:** `tests/` (integration, Raft, mTLS, schedules, Python workloads),
  `benches/` (`harness = false` targets), `workloads/` (Python linearizability/soak checker).

## Core Invariants

- `#![forbid(unsafe_code)]` enforced at the crate root.
- **WAL-before-mutate & apply order:** Every durable mutation commits through `DataLog` (local WAL
  or Raft) before mutating in-memory state, and applies in exact log-index order. WAL poison fails
  closed on subsequent writes.
- **Snapshot & export bracketing:** Per-object durable applies are bracketed against point-in-time
  snapshots and cross-region exports so frozen snapshots never tear mid-mutation.
- **Auth & grant boundaries:** Grant expiry is checked before catalog lookup; reserved namespaces
  enforce `RESERVED_ROLE_RULES`; creation-pending objects are hidden by ID until committed.
- **Single-encoding rule:** Maintain one current `RVDT` protocol version and `RVDS` snapshot
  format; reject unsupported versions cleanly.
- **Zero comparator runtime coupling:** `valkey-server` and `nats-server` are benchmark comparators
  only (never invoked or depended on by product code).

## Test and Benchmark Commands

```sh
# Unit + integration tests
cargo xtask test rvisor-infra-data
cargo xtask linux-test rvisor-infra-data

# Benchmarks (see BENCHMARKS.md and COMPARATOR_BENCHMARKS.md for exact cases)
cargo bench -p rvisor-infra-data --bench loopback
cargo bench -p rvisor-infra-data --bench comparator
cargo bench -p rvisor-infra-data --bench replication
cargo bench -p rvisor-infra-data --bench multiraft
```

## References

- [WIRE_PROTOCOL.md](WIRE_PROTOCOL.md) — `RVDT` v2 framing, opcodes, and status codes.
- [BENCHMARKS.md](BENCHMARKS.md) & [COMPARATOR_BENCHMARKS.md](COMPARATOR_BENCHMARKS.md) —
  committed benchmark records and Valkey/NATS comparisons.
- [MULTIHOST.md](MULTIHOST.md) — multi-host Raft benchmark harness instructions.
