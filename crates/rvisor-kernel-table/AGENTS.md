# `rvisor-kernel-table` — Package R1

## Goal

Implement `rvisor-kernel-table` v0 — the columnar object storage layer used by all kernel subsystems above it:

- **Tables and handles:** Per-table generation header array (generation ONLY in the header: odd while live, even while free) and typed 8-byte `Handle<K: ObjectKind>` (`{ index: u32, generation: u32 }`) scoped to its table set. A slot whose generation reaches saturation (`u32::MAX` / max odd) is permanently retired rather than wrapped.
- **Four column kinds:** Enforce Rust's aliasing and data-race rules by column kind:
  - `atomic`: atomics only, readable lock-free via `&`, multi-word updates bracketed by a seqlock under the row's lock.
  - `guarded`: plain data readable and writable only through a lock guard.
  - `private`: plain data owned by a single task thread (mediated by an atomic ownership word).
  - `frozen`: plain data initialized exclusively before publication, then read lock-free until reclaimed after quiescence.
- **No-padding `Plain` data:** Ensure stored column rows have deterministic zero-padding byte layout so identical table states hash identically.
- **Three guard forms and lock order:** Support own-row locks, container-owned locks (runtime check that the row's recorded owner equals the locked container), and either-or-both locks (readable under either lock, writable only under both), plus exclusive-to-shared `downgrade` and releasing an outer lock while retaining an inner lock. Enforce `rvisor_kernel_core::LockLevel` ordering (measure whether type-level tokens, debug runtime checks, or both give the simplest/fastest ergonomics).
- **arm64-safe seqlock helpers:** Centralize seqlock read/write helpers here with proper acquire/release fences.
- **Chunk directory and containers:** Chunked storage allocated strictly through `rvisor_kernel_core::host()` (Rule H1), per-chunk free state and chunk directory, table-backed list and map containers, and a table-backed per-thread deferred-work list.
- **Quiescence and thread lifecycle:** Thread registration with RAII drop guard, online/offline transitions (offline while running guest code or parked), slot reuse delayed until every online thread passes a quiescent point, and thread parking hooks.
- **Spike-1 benchmarks:** Include benchmarks comparing this table model against an `Arc<RwLock<..>>` object graph (path-walk-like lookups, concurrent neighbouring-row updates, FD-like lookups, dense vs padded hot columns, and table memory footprint).

`unsafe` is allowed in this crate (repo rule 5); keep it minimal, well-commented, and sound.

## Needs Merged First

- Step 0 only (ready in Wave 1).

## Acceptance Command

```sh
cargo xtask test rvisor-kernel-table acceptance_r1
cargo xtask linux-test rvisor-kernel-table acceptance_r1
```

Fill in every test body in `tests/acceptance_r1.rs` against your API, do not drop or weaken any required behaviour, remove `#[ignore]` once passing, and run `cargo xtask check`.

## Known Hazards

- **Header must hold generation ONLY:** Putting locks, sequence counters, or refcounts in the header causes false sharing across adjacent rows and forces clones to copy header pages on read-only paths. Keep locks, seqs, and counts as separate columns; lock columns are never saved in snapshots.
- **Generation wraparound defeats handle safety:** With odd-live parity, recycling a slot through LIFO magazines at syscall rates could wrap a 32-bit generation in under an hour. Saturate and retire the slot at max generation so a stale handle can never resolve to a new object.
- **Seqlock memory ordering on arm64:** An `Acquire` load at the end of a seqlock read does not prevent earlier relaxed loads from reordering after it; x86-64 hides this bug and arm64 does not. Readers require an explicit `Acquire` fence before checking the closing sequence, and writers require a `Release` fence after storing the odd sequence.
- **Released chunks on privately mapped bases:** When a chunk backed by a private file mapping is released (`MADV_DONTNEED`), the host restores the base image bytes rather than zeros. Liveness must come from the chunk directory and header, and slot allocation must initialize every column.
- **macOS hardware differs from Linux servers:** Apple Silicon has 128-byte cache lines and 16 KiB pages (and the Mac Docker VM has no `userfaultfd`), whereas target Linux servers have 64-byte cache lines and 4 KiB pages. Iterate on macOS, but report clearly that 64-thread kill-criteria scaling and padding choices require Linux server measurements.
- **No direct host syscalls (Rule H1):** Allocate all table backing memory through `rvisor_kernel_core::host()`.
