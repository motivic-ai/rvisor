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
- `src/relay_file.rs` — `WorkerRelayDataFile`: `/run/rvisor/data` implementation backed by the
  per-machine `rvisor-worker-data` relay and `DataScope`.
- `src/scope.rs` — `DataScope`: sandbox identity, namespace scoping, grant/job binding, and
  remote-global alias handle separation for guest requests.
- `src/client.rs` — `WardenDataClient`: `RVDR` binary client over `rvisor_ring::RingPair` with
  reusable TX/RX scratch buffers (zero per-RPC heap allocation on the hot path).
- `src/guardian.rs` — `LeaseGuardian`: tracks held `Lock`/`RLock`/`RWLock` leases against
  monotonic `Instant` deadlines, firing a guest freeze/stop callback strictly before server TTL
  expiry (`now + safety_margin >= monotonic_deadline`).
- `src/snapshot.rs` — `DataSessionSnapshot`: versioned binary snapshot encode/decode with safe
  `restore_resume` (marks held leases for server verification) and `restore_clone` (strips 100% of
  held leases and in-flight queue claims while preserving read-only `Ring` cursors).
- `src/proto.rs`, `src/error.rs` — `RVDR` client framing and error types.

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
