# Snapshot Format Compatibility Corpus (M8 Package U2)

This directory holds committed golden `IndexEnvelope` (`IndexKind::Manifest`,
payload magic `"RVSM"`) wire fixtures used by
`crates/rvisor-conformance/tests/snapshot_compat_u2.rs` to catch accidental
breaking changes to `SnapshotManifest` decoding, version gating, Issue #100
`IndexEnvelope::refs` GC independence, and schema digest stability.

## Files

| File | Wire version | Purpose |
| --- | --- | --- |
| `manifest_v1_no_tasks.bin` | `1` (`MIN_SNAPSHOT_MANIFEST_VERSION`) | Valid v1 `RVSM` manifest with `live_tasks = []`, `parent_manifest = None`, memory tree root, table entry, and filesystem root. Must load cleanly on HEAD. |
| `manifest_v1_with_tasks.bin` | `1` | v1 `RVSM` manifest with `MANIFEST_FLAG_HAS_LIVE_TASKS` set. Must be rejected on HEAD with `SnapshotError::InvalidManifest` so signal state is never silently dropped. |
| `manifest_v2_live_task.bin` | `2` (`SNAPSHOT_MANIFEST_VERSION`) | Valid v2 `RVSM` `Delta` manifest with one live `CapturedTaskState` (registers, FP state, restart record, private state, and `ProcessSnapshotState`) and an inline `parent_manifest` (never in `IndexEnvelope::refs`, per Issue #100). Must load and round-trip identically on HEAD. |
| `manifest_v99_future.bin` | `99` | Future unsupported wire version `RVSM` manifest inside a valid `IndexEnvelope`. Must be rejected cleanly on HEAD without panicking. |

## Wire Format

Each `.bin` file is a complete `rvisor_blob::IndexEnvelope` encoded with
`IndexEnvelope::encode()` (`IndexKind::Manifest`), whose payload begins with:

1. `magic`: `[u8; 4]` = `b"RVSM"`
2. `format_version`: `u16` (little-endian)
3. `flags`: `u16` (little-endian; bit 0 = `MANIFEST_FLAG_INLINE_PARENT`, bit 1 = `MANIFEST_FLAG_HAS_LIVE_TASKS`)
4. Remaining `SnapshotManifest` fields as defined in `crates/rvisor-warden-snapshot/src/manifest.rs`.

## Regeneration Rules

Do **not** overwrite these fixtures to silence a compatibility failure — a
decode mismatch on an existing fixture indicates a breaking wire change to
`SnapshotManifest` or `IndexEnvelope`.

Only regenerate when intentionally bumping the wire format or adding a new
corpus case:

```bash
RVISOR_REGEN_SNAPSHOT_CORPUS=1 cargo test -p rvisor-conformance --test snapshot_compat_u2 u2_corpus_
```

After regeneration, inspect the diff, confirm every backward-compatibility
invariant still holds, and re-run without `RVISOR_REGEN_SNAPSHOT_CORPUS`:

```bash
cargo test -p rvisor-conformance --test snapshot_compat_u2
```
