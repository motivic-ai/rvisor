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
| `manifest_v2_live_task.bin` | `2` (`LAST_VERSION_WITHOUT_IMAGE_FILES`) | Valid v2 `RVSM` `Delta` manifest (wire version emitted for captures without an `RVIM` image root; added `CapturedTaskState::process` / `ProcessSnapshotState`) with one live `CapturedTaskState` and an inline `parent_manifest` (never in `IndexEnvelope::refs`, per Issue #100). Must load and round-trip identically on HEAD. |
| `manifest_v3_image_root.bin` | `3` (`SNAPSHOT_MANIFEST_VERSION`) | Valid v3 `RVSM` `Delta` manifest for an image-root snapshot (`fs_kind = "image_rvim"` / `RVIM_FS_KIND`) with an image-file-backed VMA (`OBJECT_NS_IMAGE_FILE \| inode`), one live `CapturedTaskState`, and an inline `parent_manifest` (never in `IndexEnvelope::refs`, per Issue #100). Must load and round-trip identically on HEAD, and the same payload presented under version 2 must be rejected. |
| `manifest_v99_future.bin` | `99` | Future unsupported wire version `RVSM` manifest inside a valid `IndexEnvelope`. Must be rejected cleanly on HEAD without panicking. |

## Wire Format

Each `.bin` file is a complete `rvisor_blob::IndexEnvelope` encoded with
`IndexEnvelope::encode()` (`IndexKind::Manifest`), whose payload begins with:

1. `magic`: `[u8; 4]` = `b"RVSM"`
2. `format_version`: `u16` (little-endian; supported range `MIN_SNAPSHOT_MANIFEST_VERSION` (`1`) ..= `SNAPSHOT_MANIFEST_VERSION` (`3`))
3. `flags`: `u16` (little-endian; bit 0 = `MANIFEST_FLAG_INLINE_PARENT`, bit 1 = `MANIFEST_FLAG_HAS_LIVE_TASKS`, bit 2 = `MANIFEST_FLAG_HAS_GUEST_CPU`, bit 3 = `MANIFEST_FLAG_HAS_GUESTFS_STATE`)
4. Remaining `SnapshotManifest` fields as defined in `crates/rvisor-warden-snapshot/src/manifest.rs`.

## Regeneration Rules

Do **not** overwrite these fixtures to silence a compatibility failure — a
decode mismatch on an existing fixture indicates a breaking wire change to
`SnapshotManifest` or `IndexEnvelope`.

Only regenerate when intentionally bumping the wire format or adding a new
corpus case, filtering to the specific test name so existing fixtures stay
byte-identical:

```bash
RVISOR_REGEN_SNAPSHOT_CORPUS=1 cargo test -p rvisor-conformance --test snapshot_compat_u2 <test_name>
```

After regeneration, inspect the diff, confirm every backward-compatibility
invariant still holds, and re-run without `RVISOR_REGEN_SNAPSHOT_CORPUS`:

```bash
cargo test -p rvisor-conformance --test snapshot_compat_u2
```
