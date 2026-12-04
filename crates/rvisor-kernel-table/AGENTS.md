# `rvisor-kernel-table`

Columnar object storage, typed handles, lock guards, quiescence, table-backed containers, and binary persistence (`RVTB0001`) shared by all kernel subsystems above it.

## Architecture & Module Layout

- `table/` (`config.rs`, `core.rs`, `magazine.rs`, `slot.rs`, `snapshot.rs`, `restore.rs`): Generation-header `Table<K>`, `TableSet`, chunk directory, per-thread allocation magazines, limbo reclamation, and full/incremental snapshot + restore.
- `column/` (`atomic.rs`, `plain_storage.rs`, `lock.rs`, `guarded.rs`, `ownership.rs`, `snapshot.rs`, `factory.rs`): Four column kinds (`AtomicColumn`, `GuardedColumn`, `PrivateColumn` + `OwnershipColumn`, `FrozenColumn`), plus `LockColumn`, `ContainerGuardedColumn` + `OwnerColumn`, and `DualGuardedColumn`.
- `handle.rs`: 8-byte typed `Handle<K: ObjectKind>` (`{ index: u32, generation: u32 }`) and `AtomicHandle<K>`.
- `plain.rs`: Zero-padding `Plain`, `AtomicRow`, `DirectMapSafe`, and `CachePadded` traits/macros (`define_plain!`, `define_atomic_row!`).
- `lock.rs` & `seqlock.rs`: `RowLock`, `GlobalLock`, `ShardedLock`, `LockLevel` ordering enforcement, and arm64-safe `SeqLock`.
- `quiescence.rs`: `QuiescenceDomain`, RAII `RegisteredThread`, online/offline transitions, parking hooks, and snapshot safe-point flush.
- `storage.rs`: Chunked `HostRegion` storage (`ChunkedArray`, `SparseRadixArray`) allocated strictly through `rvisor_kernel_core::host()`.
- `containers.rs`: Table-backed `ListHead`/`ListLinks`, `AtomicCellMap`/`AtomicCellSlab`, `ChainedHashTable`, and `DeferredList`/`DeferredPool`.
- `persist.rs`: `RVTB0001` full and dirty-delta binary format, schema descriptors, `TableSchemaUpgrade` hooks, and `persist::wire` offline encoding helpers.

`unsafe` is allowed in this crate (repo rule 4); keep it minimal, well-commented with `// SAFETY:`, and sound.

## Test Commands

```sh
cargo xtask test rvisor-kernel-table
cargo xtask linux-test rvisor-kernel-table
```

## Key Invariants & Hazards

- **Header must hold generation ONLY:** Putting locks, sequence counters, or refcounts in `Header` causes false sharing across adjacent rows and forces clones to copy header pages on read-only paths. Keep locks, seqs, and counts as separate columns; lock columns are never persisted.
- **Generation saturation retirement:** Odd generation = live, even = free. Recycling a slot at high rates could wrap a 32-bit generation; slots saturate at `RETIRED_GEN` and are permanently retired so stale handles never resolve to newly allocated rows.
- **Seqlock memory ordering on arm64:** An `Acquire` load at the end of a seqlock read does not prevent earlier relaxed loads from reordering after it on arm64. Readers require an explicit `Acquire` fence before checking the closing sequence, and writers require a `Release` fence after storing the odd sequence.
- **Released chunks on privately mapped bases:** When a chunk backed by a private file mapping is released (`MADV_DONTNEED`), the host restores base image bytes rather than zeros. Liveness comes from the chunk directory and header, and slot allocation initializes every column cleanly.
- **No direct host syscalls (Rule H1):** All table backing memory, read-only private mappings, and dirty-page queries flow strictly through `rvisor_kernel_core::host()`.
