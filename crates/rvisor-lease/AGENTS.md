# `rvisor-lease`

Owned by the `data` swath.

## Purpose

Generalized, deterministic distributed lease, lock (`Lock`), reentrant lock (`RLock`), read-write
lock (`RWLock`), monotonic fencing-token, and recall state machine shared across `rvisor-infra-data`,
`rvisor-infra-volume`, and `rvisor-warden-data`.

## Module Layout

- `src/engine.rs` — `LeaseEngine`: pure state machine driven exclusively by explicit `now_ms: u64`
  timestamps and `LeaseCommand` values (no internal wall clock or I/O), safe to embed directly in
  WAL / Raft replicated state machines.
- `src/types.rs` — core domain types (`FencingToken`, `LeaseMode`, `LeaseConfig`, `LeaseGrant`,
  `LeaseCommand`, `AcquireOutcome`, `ReleaseOutcome`, `RecallNotice`, `RecallState`, `LeaseError`).
- `src/codec.rs` — versioned, bounded, little-endian binary codec for `LeaseCommand`
  (`COMMAND_MAGIC`) and canonical `LeaseEngine` snapshots (`SNAPSHOT_MAGIC`).
- `src/clock.rs` — injectable `Clock` trait, `SystemClock`, and deterministic `ManualClock`.
- `src/volume.rs` — `VolumeLeaseAdapter` mapping `(volume_id, inode)` and `JobId` keys onto
  `LeaseEngine` without duplicating recall, pause, or leader-grace logic.
- `src/hash.rs` — fast non-cryptographic hasher for internal maps.

## Core Invariants

- `#![forbid(unsafe_code)]` enforced at the crate root; minimal dependency footprint (only
  `rvisor-protocol`).
- **Determinism:** `LeaseEngine` never reads wall-clock time; every transition takes explicit
  `now_ms: u64` so WAL and Raft replicas converge identically.
- **Monotonic fencing:** `FencingToken` is strictly monotonic per key and preserved across restarts
  and Raft snapshot installs (`encode_snapshot` / `decode_snapshot`).
- **Single-encoding rule:** Keep one current codec version (`CODEC_VERSION` / `MIN_CODEC_VERSION`)
  and reject unsupported versions rather than carrying legacy decoders.
- **Bounded decoding:** Every decoded length/count is bounds-checked against `MAX_KEY_LEN` and
  remaining slice capacity before allocating.

## Test and Benchmark Commands

```sh
# Unit + acceptance tests
cargo xtask test rvisor-lease
cargo xtask linux-test rvisor-lease

# Throughput micro-benchmarks (see BENCHMARKS.md)
cargo test --release -p rvisor-lease --test bench -- --ignored --nocapture --test-threads=1
```

## References

- [BENCHMARKS.md](BENCHMARKS.md) — recorded lease engine throughput measurements.
- Root [AGENTS.md](../../AGENTS.md) — workspace rules and test isolation requirements.
