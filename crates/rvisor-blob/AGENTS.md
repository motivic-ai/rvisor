# `rvisor-blob` — Package B0

## Goal

Implement `rvisor-blob` v0 for Gate G1:

- **Blob IDs and keys:** Build on the re-exported `BlobId` (`BlobTag` + 32-byte `Digest`), formatting deterministic class-prefixed hex keys for Data vs Index blobs and computing content digests cleanly behind the algorithm tag (`HashAlgorithm::Sha256Leaf`).
- **Local directory store:** Store and read immutable blobs as files named by class + hex digest inside a local directory, using atomic write-then-rename so concurrent readers never observe partial files.
- **Index-blob envelope:** Encode and decode the fixed index-blob envelope (format version, index kind including `Manifest` and `Spec`, reference count, list of referenced `BlobId`s, and opaque payload). Include the cold-boot `Spec` payload helper naming the cold-boot image `BlobId`, `argv`, and `env`.

Keep the crate `#![forbid(unsafe_code)]`.

## Needs Merged First

- Step 0 only (ready in Wave 1).

## Acceptance Command

```sh
cargo xtask test rvisor-blob acceptance_b0
```

Fill in every test body in `tests/acceptance_b0.rs` against your API, do not drop or weaken any required behaviour, remove `#[ignore]` once passing, and run `cargo xtask check`.

## Known Hazards

- **References live ONLY in index-blob envelopes:** Every reference to another blob (including a cold-boot spec's image binary) MUST appear in the index envelope's `BlobId` reference list, never hidden only inside an opaque payload. Later garbage collection and replication traverse envelopes without understanding payloads.
- **Cold-boot `Spec` is an index blob:** Because a spec names an image blob, it must carry `BlobClass::Index` and its own index-blob kind (`Spec`).
- **Atomic writes to the local directory:** Writing directly to the final digest path lets another process observe a truncated file; write to a unique temp file in the same directory and atomically rename into place.
- **Future leaf-digest hashing:** Persistent image/snapshot blobs in M2 will define `Sha256Leaf` digests over a blob's list of verification-leaf digests plus length and leaf size so ranged fetches can be verified independently. Keep hashing encapsulated cleanly behind `HashAlgorithm` so M2's P1a can drop in without breaking callers.
