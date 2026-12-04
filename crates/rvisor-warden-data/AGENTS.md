# `rvisor-warden-data`

Owned by the `data` swath.

## Purpose

Warden client side of rvisor data primitives: exposes the guest-visible `/run/rvisor/data` VFS
device, transports `RVDR` frames over `rvisor-ring` shared memory to `rvisor-worker-data`,
enforces monotonic local lease expiry via `LeaseGuardian`, and handles snapshot/resume/clone
hygiene for sandbox data sessions.

## Module Layout

- `src/guest_file.rs` — `DataFile`: guest-visible `/run/rvisor/data` character device forwarding
  `RVDT` frames to `rvisor-infra-data` over a host Unix socket with bounded connections and buffers.
- `src/relay_file/` — `WorkerRelayDataFile` (`mod.rs`), object registry (`registry.rs`),
  per-connection state & reconnect (`conn.rs`), frame routing & upstream relay (`dispatch.rs`),
  local shared-memory ring/queue handlers (`handlers_ring.rs`, `handlers_queue.rs`), `RVDT` wire
  helpers (`wire.rs`), and unit tests (`tests.rs`).
- `src/scope/` — `DataScope` and `ScopeState` (`mod.rs`), upstream response observer &
  `LeaseGuardian` capture (`rx.rs`), streaming connection filter (`conn_filter.rs`), synchronous
  upstream frame filter (`upstream.rs`), and unit tests (`tests.rs`).
- `src/client.rs` — `WardenDataClient`: `RVDR` binary client over `rvisor_ring::RingPair` with
  reusable TX/RX scratch buffers (zero per-RPC heap allocation on the hot path).
- `src/guardian/` — `LeaseGuardian`: tracks held `Lock`/`RLock`/`RWLock` leases against monotonic
  `Instant` deadlines, firing a guest freeze/stop callback strictly before server TTL expiry
  (`now + safety_margin >= monotonic_deadline`).
- `src/snapshot.rs` — `DataSessionSnapshot`: versioned binary snapshot encode/decode with safe
  `restore_resume` (marks held leases for server verification) and `restore_clone` (strips 100% of
  held leases and in-flight queue claims while preserving read-only `Ring` cursors).
- `src/proto.rs`, `src/error.rs` — `RVDR` client framing (backed by `rvisor_common::bin::BinReader`
  and `rvisor_protocol::wire::rvdr`) and error types.

## Core Invariants

- `#![forbid(unsafe_code)]` enforced at the crate root.
- **Zero runtime dependency on `rvisor-infra-data` or `rvisor-worker-data`:** Both are
  `dev-dependencies` only; the warden speaks `RVDR` / `RVDT` wire formats across process boundaries.
- **Monotonic lease safety:** `LeaseGuardian` uses `std::time::Instant` (never wall clock) and
  triggers its breach callback strictly before server lease expiry so a frozen/stalled sandbox
  cannot act on an expired lock.
- **Clone/fork hygiene:** `restore_clone` must never retain held distributed leases or in-flight
  queue delivery claims in cloned sandboxes; only read-only `Ring` cursors survive cloning.
- **Single-encoding rule:** Keep one current `RVDR` client version and `DataSessionSnapshot`
  format version (`WARDEN_DATA_SNAPSHOT_VERSION`); reject unsupported versions.

## Test and Benchmark Commands

```sh
# Unit + VFS/guardian/snapshot/relay tests
cargo xtask test rvisor-warden-data
cargo xtask linux-test rvisor-warden-data

# 3-column guest & Python benchmarks (native vs runsc vs rvisor; see BENCHMARKS.md)
cargo bench -p rvisor-warden-data --bench guest_data_3col
cargo bench -p rvisor-warden-data --bench python_data_3col
```

## References

- [BENCHMARKS.md](BENCHMARKS.md) — 3-column guest and Python SDK data primitive benchmarks.
- Root [AGENTS.md](../../AGENTS.md) — workspace rules and test isolation requirements.
