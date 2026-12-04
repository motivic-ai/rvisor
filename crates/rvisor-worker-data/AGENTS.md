# `rvisor-worker-data`

Owned by the `data` swath.

## Purpose

Per-machine data relay (`rvisor-worker --personality data`) and same-worker shared-memory fast
path built on `rvisor-ring`. Bridges sandbox wardens over Unix-socket `SCM_RIGHTS` + `rvisor-ring`
shared memory to local in-memory `Ring`/`Queue` objects and upstream `rvisor-infra-data` clusters
over mTLS 1.3 with leader failover.

## Module Layout

- `src/daemon/` — `WorkerDataDaemon` (`mod.rs`), object catalog (`catalog.rs`), lifecycle handle
  and Unix-socket `SCM_RIGHTS` + `SO_PEERCRED` accept loop (`handle.rs`), per-session `RVDR`
  dispatch loop (`session.rs`), and `lexopt`-backed CLI parsing (`cli.rs`, `run_data_relay_main`).
- `src/shm_queue.rs` — direct zero-daemon-copy single-reader shared-memory Queue
  (`LocalShmQueueProducer`, `LocalShmQueueMultiProducer`, `LocalShmQueueConsumer`) with adaptive
  spin + `eventfd` wakeup, plus competing multi-reader broker queue (`LocalMultiReaderQueue`).
- `src/shm_ring.rs` — `LocalRing`: bounded append log with monotonic sequence numbers, per-reader
  cursors, batch fetch, and `RingLagged` detection.
- `src/upstream.rs` + `src/upstream_test.rs` — `SocketDataUpstreamRelay`: `RVDT` v2 upstream client
  with leader redirect hopping (`NOT_LEADER` / `DRAINING`), idempotent-read retry, and failover
  timeout enforcement.
- `src/mtls.rs` + `src/mtls_test.rs` — mTLS 1.3 X.509-SVID client TLS configuration and live bundle
  reload for upstream `rvisor-infra-data` connections.
- `src/proto.rs` — compact `RVDR` v3 binary framing over `rvisor_ring::RingPair`, backed by
  `rvisor_common::bin::BinReader` and `rvisor_protocol::wire::rvdr`.
- `src/error.rs`, `src/main.rs` — error/status mapping (`rvisor_protocol::wire::rvdr::STATUS_*`)
  and standalone binary entry point.

## Core Invariants

- `#![forbid(unsafe_code)]` enforced at the crate root; shared-memory ring primitives live in
  `rvisor-ring`.
- **Zero runtime dependency on `rvisor-infra-data`:** `rvisor-worker-data` speaks `RVDT` wire
  framing to upstream nodes in `src/upstream.rs`; `rvisor-infra-data` is a `dev-dependencies`
  entry only (for integration tests).
- **Peer authentication & session bounds:** Unix socket peers are validated via `SO_PEERCRED`;
  sessions, rings, queues, capacities, and batch sizes are strictly bounded by `WorkerDataConfig`.
- **Single-encoding rule:** Keep one current `RVDR` protocol version and reject unsupported
  versions during handshake.
- **Safe failover:** Only idempotent read opcodes retry automatically on ambiguous upstream
  disconnects; mutating opcodes follow explicit redirect/draining status codes.

## Test and Benchmark Commands

```sh
# Unit + integration tests (includes upstream mTLS 3-node Raft failover)
cargo xtask test rvisor-worker-data
cargo xtask linux-test rvisor-worker-data

# Shared-memory ring spin benchmark (see BENCHMARKS.md)
cargo bench -p rvisor-worker-data --bench ring_spin
cargo test --release -p rvisor-worker-data --test bench -- --ignored --nocapture --test-threads=1
```

## References

- [BENCHMARKS.md](BENCHMARKS.md) — shared-memory ring and relay measurements.
- Root [AGENTS.md](../../AGENTS.md) — workspace rules and test isolation requirements.
