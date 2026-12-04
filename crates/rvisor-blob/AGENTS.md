# `rvisor-blob`

Content-addressed blob storage, leaf-digest hashing, per-leaf framed compression, index-blob envelopes, snapshot extent trees, family-scoped arenas, and S3 / multi-region replication stores.

The crate carries `#![forbid(unsafe_code)]`.

## Module Map

- `key.rs`: deterministic class-prefixed keys (`d/<64-hex>`, `i/<64-hex>`), hex helpers, and canonical 66-hex `BlobId` formatting/parsing (`format_blob_id_hex`, `parse_blob_id_hex`).
- `hash.rs`: `Sha256Leaf` (`RVLM`) root and per-leaf hashing (`sha2` single-leaf fast path + `rotary-sha256` SIMD multi-leaf hashing) and ranged verification.
- `frame.rs`: per-leaf framed compression (`RVFB`) with `Codec::Lz4` / raw passthrough for incompressible leaves.
- `envelope.rs`: fixed `RVIX` index-blob envelope (declaring all referenced `BlobId`s for GC/replication traversal without parsing opaque payloads) and `ColdBootSpec` codec.
- `snapshot/`: semantic folder for snapshot extent trees (`RVET`), `SnapshotManifest` (`RVMF`), streaming full/delta writers, and `FamilyArenaStore` / `FamilyOverlayStore` (`mod.rs`, `node.rs`, `tree.rs`, `writer.rs`, `manifest.rs`, `family_arena.rs`, `tests.rs`).
- `vivid_snapshot.rs`: Vivid VM snapshot manifest codec.
- `split.rs`: fixed-cap blob splitting, `ExtentPacker`, and signed `WardenBuildManifest` (`RVWB`) with `WardenBuildTrustStore`.
- `store.rs` / `tiered.rs`: `BlobStore` trait, atomic write-then-rename `LocalDirStore`, `MemoryStore`, and `TieredStore`.
- `s3.rs` / `sigv4.rs` / `tls.rs`: S3-compatible store backend, AWS SigV4 request signing, versioned lifecycle GC XML, and rustls HTTP transport.
- `replication.rs`: multi-region blob replication and evacuation (`ReplicatedRegionStore`, `evacuate_region_*`).
- `external.rs`: external bucket mount range-store abstractions (`BucketMountGrant`, `ExternalRangeStore`).
- `mock_s3.rs`: in-process S3 mock server gated behind `#[cfg(any(test, feature = "mock-s3"))]` so it is excluded from production binaries.

## Verification

```sh
cargo xtask check
cargo xtask test rvisor-blob
```

Benchmarks live in `benches/` (`format_bench`, `http_keepalive`, `local_dir_lock`) and run via `cargo bench -p rvisor-blob --bench <name>`.

## Core Invariants

- **References live ONLY in index-blob envelopes:** Every blob reference must appear in `IndexEnvelope::refs` so GC and replication traverse blob graphs without decoding opaque payloads.
- **Provenance is not a GC root:** `SnapshotManifest::parent_snapshot` is lineage metadata only and never placed in `IndexEnvelope::refs`.
- **Atomic local writes:** `LocalDirStore` writes to a unique temp file in the destination directory and atomically renames into place so concurrent readers never observe partial blobs.
