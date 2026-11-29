# Storage Swath Handover Roadmap

Base commit on `main`: `12ef452` (`origin/main`, 2026-11-29). Swath crates: `rvisor-blob`, `rvisor-ring`, `rvisor-image`, `rvisor-worker-pager`, `rvisor-infra-registry`, `rvisor-infra-volume`, `rvisor-warden-volume`.

---

## State on `main`

- **`rvisor-blob` (B0, P1a, P1b, `#100`, `#176`, `#189`):** `#![forbid(unsafe_code)]`; `Sha256Leaf` (`rotary-sha256` + `sha2`), per-leaf LZ4 `RVFB`, `IndexEnvelope` (`RVIX`), `ColdBootSpec`, `LocalDirStore`, `MemoryStore`, `TieredStore`, pure-Rust SigV4 `S3Store` + `RustlsHttpTransport` verified TLS + server-side `CopyObject` + versioning/`?lifecycle` + `ExternalRangeStore` + `MockS3Server`, `SnapshotParts` (with `TryFrom` to/from `rvisor_protocol::SnapshotParts`, PR `#223`), CoW `ExtentTree` (`RVET`), `SnapshotManifest` (`RVMF`), `FamilyOverlayStore`, `FamilyArenaStore`.
  - Verify: `cargo test -p rvisor-blob` -> exit 0, all tests in `lib`, `acceptance_b0`, `p1a_comprehensive`, `p1b_s3_and_tiered`, `snapshot_delta` pass (`format_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1` -> exit 0, prints `rotary-sha256` vs `sha2`, `RVFB` compression, blob cap throughput/dedupe, and fetch-unit verify (recorded in `crates/rvisor-blob/BENCHMARKS.md`).
- **`rvisor-ring` (P3, M6 T5 NIC seam, PR `#43`):** `unsafe`-allowlisted (`#![deny(unsafe_op_in_unsafe_fn)]`), 100% safe public API; SPSC/MPSC shared-memory rings, Dekker-ordered `eventfd` + adaptive spin, `SCM_RIGHTS` + `SO_PEERCRED`, `MemfdRegion::read_at_private`, standby attach/`drain_unconsumed_from`/`NicFrameMeta`.
  - Verify: `cargo test -p rvisor-ring` -> exit 0, all `lib` and `integration` tests pass (`bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-ring --test bench -- --ignored --nocapture --test-threads=1` -> exit 0, prints spin vs `eventfd` RTT, SPSC throughput, and `SCM_RIGHTS` latency (`crates/rvisor-ring/BENCHMARKS.md`).
- **`rvisor-image` (F4, `#99`, `#107`, `#190`, `#202`):** `#![forbid(unsafe_code)]`; `RVIM` image-local format (`ImageInodeId(1..=N)`), `ImageReader`, `ingest_*`, `Dockerfile` + `.dockerignore` parser, hardened HTTPS OCI Distribution v1.1 pull (`OciRegistryClient`), `ingest_build_context`, `BuildPlan`, `StepCacheKey`, `BuildIndex` (`RVBI`), canonical `ImageBuildSpec` (`RVBS` inside `IndexKind::Spec`), and 3-column (`native | runsc | rvisor`) VFS storage comparator (`tests/storage_runsc_bench.rs`).
  - Verify: `cargo test -p rvisor-image` -> exit 0, all tests in `lib`, `image_ingest`, `vfs_and_coldboot_seam`, `dockerfile_corpus`, `oci_registry`, `build_plan`, `image_build_spec` pass (`storage_runsc_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1` -> exit 0, prints `native` and `runsc` columns (`rvisor` column requires `RVISOR_WARDEN_BIN` + guest VFS syscalls; `crates/rvisor-image/BENCHMARKS.md`).
- **`rvisor-worker-pager` (P2, P5, P6, V8 relay, `#100`, `#177`):** `#![forbid(unsafe_code)]`; `RVPG` ring IPC (`PagerDaemon`, `PagerClient`, `PagerAdminClient`, `run_pager_main`), `0o600` admin socket, `SocketVolumeRelayBackend`, CRC-32 `.pres` sparse cache, `VerifyMode::{Eager, Lazy, SkipTrusted}`, `PutMemfd`, `ExternalCache`, `PeerRegistry`, tenant-isolated `BlobProfile` (`RVBP`) + `HotSetHintIndex` (`RVHS`), `PagerClientBlobStore` (open-FD `(dev, ino)`-checked fetch-unit span cache + `put_memfd` + `prefetch_blob_profile`), `PagerCacheBlobStore`.
  - Verify: `cargo test -p rvisor-worker-pager` -> exit 0, all tests in `lib`, `pager_integration`, `process_cli_seam`, `pager_blobstore_seam` pass (`bench` and `delta_profile_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1` and `--test delta_profile_bench -- --ignored --nocapture --test-threads=1` -> exit 0 (`crates/rvisor-worker-pager/BENCHMARKS.md`).
- **`rvisor-infra-registry` (C7, U8, `#62`/`#74`/`#125`/`#189`, `#100`):** `#![forbid(unsafe_code)]`; durable checksummed `ManifestRegistry`, U8 `schema_epoch` upgrade map, `ShardLogLiveRootSource`, `LogClientLiveRootSource`, stripe-serialized reservation + fail-closed `GarbageCollector` (versioned S3 default), `StagingGarbageCollector` (`LocalStagingTier`, `StoreStagingTier`, `S3StagingTier` server-side `CopyObject` + `?lifecycle`), `FamilyRegistry` (in-memory on `main`; persistence is in PR `#234`), `FamilyCollector`, 5-dimension real `rustfs` vs `MockS3Server` comparator, and the three-column `MockS3 | rustfs | AWS S3` run (`bench_0`, AWS column from env only) in `tests/real_s3_gc_bench.rs`.
  - Verify: `cargo test -p rvisor-infra-registry` -> exit 0, all tests in `lib`, `registry_gc`, `log_roots_seam`, `staging_gc` pass (`gc_bench`, `fork_tree_gc_bench`, `real_s3_gc_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-infra-registry --test gc_bench -- --ignored --nocapture --test-threads=1`, `--test fork_tree_gc_bench`, and `--test real_s3_gc_bench` (`real_s3_gc_bench` dimensions 1-5 require Docker, `bench_0` fills the AWS column only from the env vars in Owner/Orchestrator item 1; `crates/rvisor-infra-registry/BENCHMARKS.md`).
- **`rvisor-infra-volume` (V1–V6, C1 `RaftVolumeLog`, `#110`/`#178`):** `#![forbid(unsafe_code)]`; `VolumeLog` + `LocalWalVolumeLog` + `RaftVolumeLog`, `RVVM` server/client/CLI, 2-level CoW `VolumeTreeNode`, file/dir leases with recall-only `BinaryHeap` expiry (`#178`), POSIX/OFD byte-range locks + handover, snapshots, lazy bucket import/export, quotas, `OwnershipMap`.
  - Verify: `cargo test -p rvisor-infra-volume` -> exit 0, 26 passed (`lib` + `volume_service` + `process_and_relay_seam`; `lease_eval_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1` -> exit 0, 4 passed (`crates/rvisor-infra-volume/BENCHMARKS.md`).
- **`rvisor-warden-volume` (V2, V3, V8 relay, PR `#81`):** `#![forbid(unsafe_code)]`; `SharedVolumeMount` over `RingVolumeTransport` / `RelayVolumeTransport`, `VolumeSession`, 4 KiB dirty overlay, local Exclusive-lease byte-range locks, `SharedMmapRefused`, V3 dir-lease batching, `VolumeMountSnapshot`.
  - Verify: `cargo test -p rvisor-warden-volume` -> exit 0, all `lib` and `warden_volume_client` tests pass (`bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-warden-volume --test bench -- --ignored --nocapture --test-threads=1` -> exit 0 (`crates/rvisor-warden-volume/BENCHMARKS.md`).
- **Live x86-64/arm64 warden snapshot & lazy pager restore (cross-swath with `kernel`, PR `#187` merged):** `RunningSandbox::snapshot_live` (`Full`/`Delta` via `ExtentTree` + `SnapshotManifest`), `restore_native` / `restore_on_backend` / `restore_with_platform` over `PagerClientBlobStore`, 2 MiB `ExtentPool` slabs, 64-page `WarmPageCache` batching, and 3-column `snapshot_runsc_bench.rs`.
  - Verify: `cargo test -p rvisor-warden --test live_snapshot_restore` -> exit 0, 3 passed on x86-64 Linux (intermittent CI race tracked in Issue `#227` and fixed in open PR `#236`).
  - Bench: `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` -> exit 0 (`runsc` checkpoint/restore cells filled in open PR `#233`).
- **`rvisor-bench` `runsc` unprivileged checkpoint/restore + `--snapshot-roundtrip` hook (cross-swath with `devex`, PR `#230` merged at `4bb8089`):** Unprivileged `unshare -Urm` OCI `runsc checkpoint`/`restore --background=true --detach` on 4 MiB non-zero guest pages (3-run median: `15.99 ms` snapshot / `45.61 ms` restore), plus `rvisor-warden --snapshot-roundtrip` client wiring (`crates/rvisor-bench/BENCHMARKS.md`).
  - Verify: `cargo test -p rvisor-bench` -> exit 0; live run: `cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024` -> exit 0, prints `Snapshot` and `Restore` rows for `runsc` (`rvisor` row awaits PR `#236` + `--warden-bin`).

---

## In flight

1. **PR `#233` (`origin/storage-runsc-ckpt-bench`, HEAD `0c1b696`, `[storage][kernel]`):**
   - What: Fills real unprivileged `runsc release-20261123.2 --platform=systrap` (`unshare -Urm`) 16 MiB checkpoint/restore cells in `crates/rvisor-warden/tests/snapshot_runsc_bench.rs` and `crates/rvisor-warden/BENCHMARKS.md` (measured at `a3c0cf7`).
   - Build/test status: Builds and passes; non-author `LGTM` posted; both `Linux (x86_64)` and `Linux (arm64)` CI green.
   - Left: `kernel` lead review and merge (touches `rvisor-warden`; do not self-merge from storage).
   - Unanswered review findings: None.

2. **PR `#236` (`origin/storage-warden-snapshot-roundtrip-cli`, HEAD `75cdfa4`, `[storage][kernel]`):**
   - What: Adds `rvisor-warden --run <elf> --snapshot-roundtrip <blob-dir>` (`crates/rvisor-warden/src/cli.rs`, `src/direct.rs`, paired with merged PR `#230`) and raises Phase 1 guest sleep in all 3 tests of `crates/rvisor-warden/tests/live_snapshot_restore.rs` (`400 -> 2_000`, `350 -> 1_200`, `300 -> 2_000` ms) against the debug-CI teardown race (Issue `#227`).
   - Build/test status: Built and passed locally (`cargo test -p rvisor-warden`, `cargo xtask check`); non-author `LGTM` posted; GitHub CI `IN_PROGRESS` at handover (**not verified green on GitHub runners**).
   - Left: Verify GitHub CI green, verify under 1-CPU load whether Issue `#227` has an additional teardown-order race beyond the Phase 1 sleep window, then `kernel` lead review and merge.
   - Unanswered review findings: None.

3. **PR `#232` (`origin/storage-image-overlay-executor`, HEAD `b191f85`, `[storage]`, worktree `subagent-Image-Overlay---Build-Executor-Engineer-self-70a8ce48`):**
   - What: Adds `InodeKind::d_type`, `ImageInode::mtime_ns`, zero-copy `ImageOverlay` / `apply_overlay_to_image` (`overlay.rs`), step-cached `ImageBuildExecutor` / `StepRunner` / `BaseImageResolver` (`executor.rs`), tests, and `--release` benchmark (`crates/rvisor-image/BENCHMARKS.md`, measured at `3a6fb16`).
   - Build/test status: Builds and passes `rvisor-image` tests; `Linux (arm64)` CI green; `Linux (x86_64)` CI failed on unrelated Issue `#227` `live_snapshot_restore.rs` flake.
   - Left: Fix all unanswered review findings below, re-run `--release` `overlay_executor_bench` and update `BENCHMARKS.md` commit SHA, get Round-2 non-author `LGTM`, confirm both CI arches green, merge.
   - Unanswered review findings:
     - **P0 (GC safety, `executor.rs:553, 599-620`):** When `step_store` / `FamilyArenaStore` is used, `BuildIndex` written to `shared_store` puts intermediate step snapshots (stored only in `step_store`) into `IndexEnvelope::refs`, causing `GarbageCollector::mark()` to abort with `MarkAborted`. Keep every `IndexEnvelope::refs` entry in `shared_store` transitively resident in `shared_store` (write full `step_build_index_id` in `step_store` and shared-safe `BuildIndex` in `shared_store`).
     - **P1 (`overlay.rs:385-423, 617-654, 809-896`):** `whiteout(path)` + `patch_file_extents(path, ...)` clears the whiteout and splices onto deleted base extents/meta; repeated `patch_file_extents` or `write_file` + `patch_file_extents` overwrites earlier entries; `prepare_create_at` fails to clear `metadata_patches[norm]`; `mkdir_opaque` fails to clear queued child entries/hardlinks/metadata_patches.
     - **P1 (`overlay.rs:1057-1062`, `executor.rs:738-750`):** External extent verification checks `store.head(blob_id)` presence without checking `u64::from(blob_offset) + u64::from(len) <= meta.size`; also verify `RunStepOutput::CommittedImage` `refs`.
     - **P1 (`build.rs:1052-1073, 1141-1151`, `dockerfile.rs:1139`, `executor.rs:883-928`):** `COPY` cache key hardcodes `target_exists_as_dir = false` while execution checks `base_reader`; heredoc names allow `.`/`..` path traversal overwriting parent dirs; `dest_is_dir` misses `/`, `/.`, `/..`; empty directory `COPY` without trailing `/` skips creating dest.
     - **P1 (`build.rs:364-370`, `executor.rs:693-703, 767, 812-823, 1137-1162`):** Inherited `base_config.working_dir` diverges between `BuildPlan`/`COPY` (`"/"`) and `RUN` (`base_config.working_dir`); `build_run_env` lets `ARG` override base `ENV` (must be `ARG < base ENV < step ENV`); `set_env_var` updates only first duplicate key; `WORKDIR /existing_file` silently replaces a file with a dir instead of erroring.
     - **P2/P3:** `Patched`-on-`Patched` merge must clip by `prev_new_size` and reject duplicate normalized keys (`overlay.rs:853-878`); `ensure_parent_dir` clobbers existing files/symlinks (`overlay.rs:1271-1285`); empty symlink target (`overlay.rs:1347-1361`); chained hardlinks fail in lexicographic order (`overlay.rs:1009-1027`); hardlink break on `ExtentPatches` (`overlay.rs:899-910`); dead packed bytes from overlapping `Bytes` patches (`overlay.rs:1506-1527`); recursive `assign_inodes_dfs` stack depth (`overlay.rs:1402-1440`); `--chown=<user>` primary GID from `/etc/passwd`, reject `--chown=:`, support comma/`=`/`X`/`s`/`t` in `--chmod`, scope `DefaultBaseImageResolver` on multi-stage builds, 4 MiB caps on `Dockerfile`/`/etc/passwd`/`/etc/group` (`executor.rs`); fix `BENCHMARKS.md:174` typo (`17.8 MiB -> 17.0 MiB`).

4. **PR `#234` (`origin/storage-compute-registry-profile`, HEAD `9f648af`, `[storage]`, worktree `subagent-Compute-Registry---Profile-Engineer-self-10411af1`):**
   - What: Durable checksummed `FamilyRegistry` (`families.bin`), `CompositeLiveRootSource`, `GarbageCollector`/`StagingGarbageCollector::with_family_registry`, HTTP/daemon routes (`/v1/families`, `/v1/profiles`, `/v1/gc/families/run`) in `rvisor-infra-registry`, plus `ProfileRecordingBlobStore` in `rvisor-worker-pager`.
   - Build/test status: Builds and passes `cargo test -p rvisor-infra-registry` (38 passed) and `cargo test -p rvisor-worker-pager` (25 passed) locally; `Linux (arm64)` CI green; `Linux (x86_64)` CI failed on unrelated `rvisor-infra-membership` timing flake (`fenced_cloud_termination_atomic_across_rejoins_and_leader_failover`).
   - Left: Fix all unanswered review findings below, add regression tests for each, get Round-2 non-author `LGTM`, confirm both CI arches green, merge.
   - Unanswered review findings:
     - **Critical (`gc.rs:224-231, 252-303`, `staging.rs:1504-1585`, `main.rs:73-98`):** Global `GarbageCollector` / `StagingGarbageCollector` share `live_roots` with `FamilyCollector`. Any live job in `rvisor-infra-log` running from a family-scoped snapshot `S` (stored only in `families/<hex>/`) causes global `mark()` to hit `BlobError::NotFound` and abort global GC (`MarkAborted` / HTTP 409) until the job exits (same hazard if a profile/hot-set blob lives in a family arena). Fix: add optional `FamilyArenaStore` awareness (`with_family_registry_and_arena`) so global `mark()` resolves family-scoped index blobs in active family arenas to mark shared-store refs while still failing closed if missing from both global and active family arenas; add a regression test calling `POST /v1/gc/run` while the live job on `inv_snap_id` is active (and reference `base_tree` from `base_image` in `tests/family_http_persistence.rs:578-579`).
     - **High (`family.rs:1334-1340`):** `FamilyCollector::collect_direct` Phase A swallows `fam_store.head()` errors via `.ok().flatten().is_some()` (fail-OPEN data loss on transient I/O errors). Propagate with `?`.
     - **High (`main.rs:95-97`):** `FamilyCollector::with_shared_store(store)` is gated behind `if args.family_arena_dir.is_none()` (inverted — breaks `--family-arena-dir <separate>`). Attach unconditionally.
     - **High (`http.rs:1462, 1589-1597, 766-782`, `family.rs:1120-1124`):** `parse_string` calls `std::str::from_utf8(&self.bytes[start..])` per char -> O(N^2) CPU DoS on 4 MiB JSON bodies; `workload_key` length uncapped. Make `JsonParser` O(N) over `&'a str` and cap `workload_key.len() <= u16::MAX` (or 4096).
     - **Medium (`http.rs:933, 1258-1274, 1488`):** `/v1/profiles` HPP & parsing gaps: parse query params strictly in one pass (reject missing `=`, `%` in keys, duplicate/unknown keys); reject leading `+` in `tenant_id` (`all(is_ascii_digit)`); reject duplicate keys in `parse_json_object`.
     - **Medium (`rvisor-worker-pager/src/store_adapter.rs:785-793, 897-916`):** `ProfileRecordingBlobStore::register_memory_tree` sorts+dedups per run (`O(N^2 log N)`). Batch push then sort+dedup each touched `blob_id` once.
     - **Low (`http.rs:686, 845-867`, `family.rs:310-311, 416`, `gc.rs:224-226`, `staging.rs:1504-1506`, `store_adapter.rs:1060-1076`):** Reject `ttl_ms == 0` (400) and verify `BlobClass::Index` on profile/hot-set IDs; reject empty `workload_key` and inverted death timestamps in `FamilyRegistryState::decode`; add `global_roots_at(mark_start_ms)`; skip writing empty 0-byte `HotSetHintIndex` when no memory range fits `max_hot_set_bytes`.

5. **Branch `origin/storage-rootfs-extentfs-seam` (HEAD `2f30a5e`, worktree `subagent-M2-Rootfs-ExtentFs-Seam-Engineer-self-646102c5`, no PR yet — WIP):**
   - What: Merge-base branch stacking `origin/kernel-f2-w2-w5-fs` (PR `#215`), `origin/storage-image-overlay-executor` (PR `#232`), and `origin/main` (`d5581d0`) to implement Issue `#221` (`ExtentFs::export_overlay` + `RvimExtentImageSource` + `mount_image_rootfs`). Zero new implementation commits yet.
   - Build/test status: **Not verified** (no implementation edits made before stop).
   - Left: Implement Step 4 in "Next steps" below once PR `#215` and PR `#232` merge.

---

## Next steps, in order

Ordered to get real guest workloads running and measured against `runsc` soonest, then down `design-notes/milestones.md` (M2 -> M3 -> M4 -> M5/compute -> M8 -> M9 -> M10/M11).

1. **Resolve Issue `#227` root cause and land PRs `#233` & `#236` for 3-column `rvisor-bench` snapshot/restore**
   - Goal: Confirm under 1-CPU load whether `live_snapshot_restore.rs` has a teardown-order leak beyond Phase 1 sleep timing, land PR `#236` + PR `#233` via `kernel`, and record the 3rd (`rvisor`) column in `rvisor-bench`.
   - Touches: `crates/rvisor-warden/tests/live_snapshot_restore.rs`, `crates/rvisor-warden/src/{cli,direct,runtime}.rs`, `crates/rvisor-bench/BENCHMARKS.md`.
   - Done when: `for i in $(seq 1 20); do taskset -c 0 cargo test -p rvisor-warden --test live_snapshot_restore || break; done` exits 0 on all 20 iterations, PRs `#233` & `#236` merge on `main`, and `cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024` exits 0 printing non-empty `native`, `runsc`, and `rvisor` `Snapshot`/`Restore` rows.
   - Depends on: `kernel` review/merge of PR `#233` & PR `#236` (and PR `#217` for full x86-64 CLI coverage).
   - Size: `small`.

2. **Finish and merge PR `#232` (`rvisor-image` `ImageOverlay` + `ImageBuildExecutor`)**
   - Goal: Fix the P0 GC-safety bug and all P1/P2/P3 review findings listed under PR `#232` in "In flight", re-run `--release` benchmarks on the final commit, and merge.
   - Touches: `crates/rvisor-image/src/{overlay,executor,build,dockerfile}.rs`, `crates/rvisor-image/tests/overlay_and_executor.rs`, `crates/rvisor-image/BENCHMARKS.md`.
   - Done when: `cargo test -p rvisor-image` exits 0 (including new regression tests for `verify_reachable_closure(shared, &[build_index_id])` after family purge, whiteout+patch, out-of-bounds external extent, `COPY` dir/heredoc traversal, and `WORKDIR`/env precedence), `cargo test --release -p rvisor-image --test overlay_executor_bench -- --ignored --nocapture --test-threads=1` exits 0 with SHA recorded in `BENCHMARKS.md`, `cargo xtask check` exits 0, and non-author review is `LGTM`.
   - Depends on: None.
   - Size: `medium`.

3. **Finish and merge PR `#234` (durable `FamilyRegistry`, HTTP/daemon API, global GC arena awareness, `ProfileRecordingBlobStore`)**
   - Goal: Fix the Critical live-job global-GC abort bug and all High/Medium/Low review findings listed under PR `#234` in "In flight" and merge.
   - Touches: `crates/rvisor-infra-registry/src/{gc,staging,family,http,main}.rs`, `crates/rvisor-infra-registry/tests/family_http_persistence.rs`, `crates/rvisor-worker-pager/src/store_adapter.rs`.
   - Done when: `cargo test -p rvisor-infra-registry && cargo test -p rvisor-worker-pager && cargo xtask check` exits 0 (including a regression test calling `POST /v1/gc/run` while a live job runs from a family-scoped snapshot, Phase A `head()` error propagation, `--family-arena-dir` + `--blob-dir` split test, O(N) `parse_string`, and HPP/duplicate JSON key rejection), and non-author review is `LGTM`.
   - Depends on: None.
   - Size: `medium`.

4. **Implement M2 rootfs seam: `RVIM` + pager <-> `ExtentFs` + `rvisor-warden` mount & overlay commit (Issue `#221`)**
   - Goal: Mount content-addressed `RVIM` images as `/` via `ExtentFs` + `PagerClientBlobStore` + `ProfileRecordingBlobStore` and export dirty overlays back to `RVIM` without copying untouched extents.
   - Touches: `crates/rvisor-kernel-fs/src/extentfs.rs`, `crates/rvisor-warden/src/{rootfs,cli,lib}.rs`, `crates/rvisor-warden/tests/rootfs_extentfs_seam.rs`.
   - Done when: `cargo test -p rvisor-kernel-fs && cargo test -p rvisor-warden --test rootfs_extentfs_seam && cargo xtask check` exits 0 — proving real static `/usr/bin/busybox` `RVIM` ingest/mount, 4 KiB partial copy-up inside a 16 MiB file copying 1 extent only, 0-byte metadata-only copy-up, whiteouts, `commit_extentfs_overlay_to_image` round-trip, and `BlobProfile` first-touch capture — plus `kernel` lead review/merge.
   - Depends on: Step 2 (PR `#232`), `kernel` PR `#215` (`ExtentFs`).
   - Size: `medium`.

5. **Populate `rvisor` 3rd column in `rvisor-image` VFS workload comparator against `runsc` (`#107`/`#140`)**
   - Goal: Wire `rvisor-warden` rootfs/volume mount flags into `storage_runsc_bench.rs` and measure `rootfs_walk`, `rootfs_rand_read`, `rootfs_seq_read`, `vol_lock_write_unlock`, and `coldstart_cold` side-by-side against `native` and `runsc`.
   - Touches: `crates/rvisor-image/tests/storage_runsc_bench.rs`, `crates/rvisor-image/BENCHMARKS.md`.
   - Done when: `RVISOR_WARDEN_BIN=target/release/rvisor-warden cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1` exits 0 printing non-empty `native`, `runsc`, and `rvisor` columns, recorded in `crates/rvisor-image/BENCHMARKS.md`.
   - Depends on: Step 4, `kernel` M2 VFS syscalls (`openat`, `pread`, `pwrite`, `getdents64`, `statx`, `fcntl`, `fsync`).
   - Size: `small`.

6. **Eliminate per-page restore fault overhead via eager `WarmPageCache` `Platform::map` bulk-mapping (M3 perf)**
   - Goal: Close the full-16-MiB-verify gap vs `runsc` (`90.84–117.47 ms` rvisor vs `37.12–37.82 ms` `runsc` at `a3c0cf7`) by bulk-mapping preloaded `WarmPageCache` extents directly into `Platform::map` on restore instead of taking 4,096 faults.
   - Touches: `crates/rvisor-warden/src/runtime.rs`, `crates/rvisor-warden-snapshot`, `crates/rvisor-warden/BENCHMARKS.md`.
   - Done when: `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` exits 0 with `rvisor KVM` warm-profile full-16-MiB-verify beating `runsc` in the same run, recorded in `crates/rvisor-warden/BENCHMARKS.md`, and `kernel` reviews/merges.
   - Depends on: Step 1 (PR `#233`), `kernel` PR `#237`.
   - Size: `small`.

7. **Run `real_s3_gc_bench` against real AWS S3 (Issues `#139`, `#229`) — harness ready, waiting on the owner's buckets**
   - Built (this PR): `S3Store` per-API request counter (`S3RequestCounter`, shared across stores), `DeleteObjects` (`POST ?delete`, quiet, `Content-MD5`) + `purge_prefix`, `S3Config::aws` (regional `https://s3.<region>.amazonaws.com`, virtual-hosted, path-style only for dotted bucket names), SigV4 session-token signing checked against the AWS test-suite vectors, `MockS3Server` `DeleteObjects`, and `bench_0_three_columns_mock_rustfs_aws` (`MockS3 | rustfs (local) | AWS S3` in one invocation, per-API counts, random `rvisor-bench/<hex>/` prefix, full purge + zero-leftover check, scrubbed errors). Verified against real AWS only up to authentication (bogus keys -> `HTTP 403 InvalidAccessKeyId`, nothing else printed).
   - Left: the owner runs Owner/Orchestrator item 1 below; record the output in `crates/rvisor-infra-registry/BENCHMARKS.md` and re-check the `#62` GC decision against the AWS column.
   - Depends on: owner AWS buckets + short-lived credentials (`#139`/`#229`).
   - Size: `small`.

8. **Wire `JobKind::ImageBuild` `StepRunner`, `SnapshotParts::FILESYSTEM`, and worker->registry family/profile hooks (`#161`, `#210`)**
   - Goal: Implement a live warden `StepRunner` for `ImageBuildExecutor`, wire `SnapshotParts::FILESYSTEM` through `commit_extentfs_overlay_to_image`, and connect `rvisor-worker`'s `SnapshotCommittedHook` (PR `#219`) to `rvisor-infra-registry` `/v1/families` & `/v1/profiles`.
   - Touches: `crates/rvisor-warden/src/rootfs.rs`, `crates/rvisor-worker/src/` (coordinate with `control`), `crates/rvisor-image/src/executor.rs`.
   - Done when: An end-to-end test runs a multi-step `Dockerfile` `RUN` + `COPY` via `ImageBuildExecutor` on a live warden, registers snapshots in `rvisor-infra-registry`, and verifies cached rebuild hits + GC safety (`cargo test -p rvisor-warden && cargo test -p rvisor-worker`).
   - Depends on: Steps 2, 3, 4, `kernel` M2 `execve`/VFS, `control` `#161`.
   - Size: `medium`.

9. **HTTP/1.1 keep-alive + TLS session resumption in `rvisor-blob::S3Store` & M4 Demo 4 pager crash/budget test**
   - Goal: Eliminate the `+397–524 us/req` per-request TLS handshake overhead measured in `real_s3_gc_bench` (`Connection: close`) by pooling persistent HTTP/TLS connections in `RustlsHttpTransport`, and add an automated M4 Demo 4 test (kill/restart `PagerDaemon` mid-fetch under cache size budget).
   - Touches: `crates/rvisor-blob/src/s3.rs`, `crates/rvisor-worker-pager/tests/pager_integration.rs`, `crates/rvisor-infra-registry/BENCHMARKS.md`.
   - Done when: `cargo test -p rvisor-blob && cargo test -p rvisor-worker-pager` exits 0 and `real_s3_gc_bench` TLS latency delta drops below `100 us/req` on reused connections.
   - Depends on: None.
   - Size: `medium`.

10. **M8 U6/U8 & M9 V2/V4/V7 live guest shared-volume mount, compaction, and NFS comparator**
    - Goal (M8 U6/U8): Store signed warden builds as capped blobs (`rvisor-blob`) and wire template schema-epoch upgrade registration into `ManifestRegistry` (`rvisor-infra-registry`). Depends on: `kernel` M8 U1/U3. Size: `small`.
    - Goal (M9 V2/V4/V7): Mount `rvisor-warden-volume::SharedVolumeMount` as a `rvisor-kernel-fs::FileSystem`, feed `rvisor-infra-volume` active roots + unflushed tail into `rvisor-infra-registry`'s `LiveRootSource`, add conditional-swap extent compaction (`V4`), and benchmark SQLite rollback-journal + small-file unpack against local `ExtentFs` and NFS (`V7`). Depends on: `kernel` M2 VFS (`PR #215` + VFS syscalls). Size: `large`.

11. **M10 D5 & M11 cross-host live move (coarse)**
    - Goal (M10 D5): Ingest NVIDIA driver userspace libraries as an `RVIM` blob layer mounted alongside GPU device nodes (`rvisor-image`, `rvisor-warden`). Depends on: `gpu` swath + native GPU host (`#134`). Size: `small`.
    - Goal (M11): Stream dirty extents/memfds directly between workers during live migration and hand off `VolumeSession` with placement-epoch fencing (`rvisor-worker-pager`, `rvisor-warden-volume`, `rvisor-infra-volume`). Depends on: M5/M9 + multi-machine network (`#229`). Size: `large`.

---

## Decisions

### Made

- **Blob hash, leaf size, cap, compression, fetch unit:** `HashAlgorithm::Sha256Leaf` (`rotary-sha256` multi-lane SHA-256), `DEFAULT_LEAF_SIZE = 64 KiB`, `DEFAULT_BLOB_CAP = 8 MiB`, per-leaf `lz4_flex` (`RVFB`) with raw passthrough on incompressible leaves, `DEFAULT_FETCH_UNIT = 256 KiB`.
  - Settled by: `crates/rvisor-blob/BENCHMARKS.md` ("Run 1 — Linux 6.18.58").
  - Reopened if: real WAN S3 request pricing + 64 GiB cold-fault measurements show a 16 MiB cap or 1 MiB fetch unit cuts cold-start latency or API bill without hurting dedupe (`#139`/`#229`).
- **Ring wakeup & FD passing:** Adaptive brief spin (`DEFAULT_SPIN_ITERS = 1024`) before Dekker-ordered `eventfd` arming (~90x lower p50 RTT than immediate `eventfd`); keep `SCM_RIGHTS` off per-page/per-packet hot paths (`38.6 us` for 1 fd).
  - Settled by: `crates/rvisor-ring/BENCHMARKS.md` ("Run 1 — Linux 6.18.58").
  - Reopened if: high-density CPU oversubscription on 64+ sandboxes/host shows spin waste exceeding `eventfd` wakeup savings.
- **Pager range verification mode:** `VerifyMode::Eager` by default (`295–305 us` eager vs `241–258 us` lazy cold 256 KiB resolve; avoids cross-tenant unverified cache poisoning).
  - Settled by: `crates/rvisor-worker-pager/BENCHMARKS.md` ("Run 1 & Repeat Run 2 — Linux 6.18.58" / "Decisions Settled").
  - Reopened if: native arm64 without SHA2 hardware extensions shows verification dominating local-NVMe fetch latency (`#139`).
- **Delta snapshots & working-set prefetch (`#100`):** Flat CoW 64-way `ExtentTree` (`RVET`, depth-invariant `0.17–0.26 ms` warm restore across depth 1/10/100/full) + tenant-isolated `BlobProfile` (`RVBP`, empty `IndexEnvelope::refs`, `7.74x` cold S3 speedup) + `HotSetHintIndex` (`RVHS`, `60.6x` cold S3 speedup) + `FamilyArenaStore` / `FamilyCollector` for fork trees.
  - Settled by: `crates/rvisor-worker-pager/BENCHMARKS.md` ("Issue `#100` — Delta Snapshots (`ExtentTree`), `BlobProfile`, `HotSetHintIndex`, and Family Copy-Out") and `crates/rvisor-infra-registry/BENCHMARKS.md` ("Issue `#100` — Wide/Deep Agent Fork-Tree 3-Way GC Comparison").
  - Reopened if: real multi-GiB guest workloads show extent-tree fragmentation or `HotSetHintIndex` bloat exceeding upload savings.
- **Global GC vs staging-tier GC (`#62` / `#139`):** Keep `GarbageCollector` (grace period + versioned `DELETE ?versionId=`) as default for versioned S3 (`1,644.7 ms`, `103 req`, `0.07 MiB` vs `S3StagingTier` `5,532.0 ms`, `410 req`, `0.19 MiB` on real `rustfs 1.0.7`); use `S3StagingTier` (`CopyObject`, lazy-del) for unversioned S3 opt-in and `LocalStagingTier` for unversioned POSIX.
  - Settled by: `crates/rvisor-infra-registry/BENCHMARKS.md` ("Headline Summary", "Decision & Recommendation", and "Real S3 Comparator (`rustfs 1.0.7` in Local Docker) vs `MockS3Server` (Issues `#62` & `#139`)").
  - Reopened if: real AWS S3 `10^6–10^7` object `ListObjectVersions` tail latency / cost under heavy overwrite churn reverses the comparison (`#139`/`#229`).
- **Shared-volume lease engine (`#110`):** Retain `rvisor-infra-volume`'s native integer-keyed lease engine + recall-only `BinaryHeap` expiry (`2.0x–63x` faster than `rvisor-lease` adapter and `10.07x` W3 / `18.5x` RPC speedup at 2,000 leases); keep `rvisor-lease` in `[dev-dependencies]` only.
  - Settled by: `crates/rvisor-infra-volume/BENCHMARKS.md` ("Authoritative Run (Issue `#110` Evaluation)" and "Decision for Issue `#110`").
  - Reopened if: `rvisor-lease` adds integer keys, exclusive-vs-shared-read/write transitions, directory leases, and recall grace windows at parity speed.
- **Warden volume client hot path:** Local Exclusive-lease byte-range locks + 4 KiB dirty overlay (`180.6–197.0 ns/tx`, `0` RPCs; `26.2x–34.8x` faster than `SharedWrite`), V3 dir-lease batching (`6` vs `1,010` RPCs), reusable `RxHalf::recv_buf`.
  - Settled by: `crates/rvisor-warden-volume/BENCHMARKS.md` ("Run Set 1 — Reusable `RingVolumeTransport` RX Buffer" / "Decisions Settled").
  - Reopened if: multi-sandbox contended workloads show batching latency hurting close-to-open recall tail latency.
- **Warden `ExtentPool` slab size & `WarmPageCache` batching (`#187`):** `with_min_slab_pages(512)` (2 MiB slabs) to avoid `EMFILE`/KVM memslot exhaustion; 64-page contiguous `WarmPageCache` batching (`1.63x` `Ptrace` restore speedup).
  - Settled by: `crates/rvisor-warden/BENCHMARKS.md` ("3-Column Cold-Start & Live 16 MiB Guest Snapshot / Lazy Pager Restore (`snapshot_runsc_bench`)").
  - Reopened if: Step 6 eager `Platform::map` bulk-mapping supersedes per-fault `WarmPageCache` batching.

### Open

- **Real AWS S3 `ListObjectVersions` vs `ListObjectsV2` + `CopyObject` + 24h Lifecycle pricing at `10^5`–`10^7` objects:** Settled by running Step 7 (`real_s3_gc_bench`) against the rented versioned + unversioned AWS S3 buckets (`#139`, `#229`).
- **Eager bulk `Platform::map` vs demand fault on warm-profile restore:** Settled by Step 6 comparing `snapshot_runsc_bench` full-16-MiB-verify against `runsc`'s `37.12–37.82 ms` in the same run.
- **Which storage tier counts as durable for manifest commit & volume `fsync` (M4/M9):** Local NVMe disk with async upload vs synchronous remote S3 upload. Settled by bare-metal NVMe `fsync`/`rename` vs real AWS S3 `PUT` latency measurements on rented hardware (`#139`, `#229`).
- **Live 3-column VFS storage & SQLite/NFS shared-volume performance (`native | runsc | rvisor`):** Settled by Step 5 (`storage_runsc_bench.rs`) and Step 10 (`M9 V7` SQLite rollback-journal + small-file unpack vs local `ExtentFs` and NFS).
- **Same-host fork child start latency on large dirty heaps (M3 decision 6: peer frozen-extent handoff vs hash+upload):** Settled by measuring 256 MiB / 4 GiB / 64 GiB dirty-heap fork pause + child-start latency once M3 Demo 3 runs on non-nested KVM (`#229`).
- **Concurrent writers inside one 4 KiB shared-volume extent (M9 decision 5: last-publish-wins vs client rebase on stale extent version):** Settled by M9 V2/V4 workload testing and owner sign-off.

---

## Traps

- **Backticks inside double-quoted shell arguments (`gh ... --body "..."`):** Bash executes backtick command substitutions inside double quotes, and `x86_64` is a real Linux command (`setarch x86_64`) that opens an interactive shell and hangs forever waiting on stdin. Always pass PR/issue bodies via `--body-file` or a single-quoted heredoc (`--body "$(cat <<'EOF' ... EOF)"`).
- **Unprivileged `runsc` checkpoint/restore (`release-20261123.2 --platform=systrap`):**
  - `runsc --rootless` rejects `create` and `restore` (`Rootless mode not supported with "create"`), and `unshare -Ur` alone fails mount setup. Run standard OCI `create`/`start`/`checkpoint`/`restore --detach` inside one persistent `unshare -Urm` (user+mount) namespace with `--platform=systrap --ignore-cgroups --network=none`.
  - `runsc create` and `runsc restore --detach` spawn background sentry/gofer children that inherit open stdout/stderr FDs. Using `Command::output()` / pipes hangs forever waiting for EOF; always redirect stdio to files (`</dev/null >out 2>err`) and tear down tracked IDs with `runsc delete -force` in an `EXIT` trap or RAII `Drop`.
  - gVisor freezes `CLOCK_MONOTONIC` across `checkpoint`/`restore`; use `CLOCK_REALTIME` (or an explicit barrier) for guest Phase 1 sleeps across checkpoint windows.
  - Always pass `--overlay2=none -force-overlay=false` to `runsc` for VFS disk-write benchmarks (`storage_runsc_bench.rs`), or writes are silently absorbed by `runsc`'s tmpfs overlay.
  - In snapshot memory probes, writing `(i ^ 0x5A) & 0xff` leaves every 256th page zero (`4` of `1,024` pages) and gets elided; force non-zero bytes (`((i ^ 0x5A) & 0xff) | 1`).
- **Intermittent CI failures (not caused by storage crates unless noted):**
  - `crates/rvisor-warden/tests/live_snapshot_restore.rs` (`Issue #227`, `x86_64` debug CI): fails intermittently with `original sandbox leaked ExtentPool frames` (`35` or `67` != `0`). Short `300–400 ms` Phase 1 sleeps let the guest exit while `frozen.commit_to_store` still held `ExtentSlice` refs; PR `#236` raises them to `1_200–2_000 ms`, but **1-CPU stress verification for any remaining teardown-ordering race is not yet verified** (Next step 1).
  - `rvisor-infra-membership::fenced_cloud_termination_atomic_across_rejoins_and_leader_failover`: timing flake observed on PR `#199` and PR `#234` on `Linux (x86_64)`; re-run the failed job.
  - Unrelated workspace flakes tracked in Issues `#149` (raft cluster) and `#150` (`rvisor-kernel-task` stop-the-world).
- **Host & environment limits:**
  - The x86-64 development host runs shared WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`, nested `/dev/kvm`). Background builds from other agents cause tail spikes on benchmark runs; always run 3+ trials and report full spread.
  - Real `rustfs 1.0.7` in local Docker catches S3 protocol quirks `MockS3Server` misses (HTTP `200` with XML `<Error>` body on `CopyObject`, `204` without `x-amz-version-id` on unversioned delete, real `x-amz-expiration` header), but cannot test WAN tail latency, 24h lifecycle expiration, `10^6–10^7` cost, or bare-metal NVMe `fsync` (`#139`).
  - No local arm64 hardware (`Linux (arm64)` is checked only on GitHub Actions CI). Shared machine rules apply: unique temp dirs, port `0`, RAII `Child` guards, never `pkill`/`killall`.
- **Recurring review findings to check proactively before review:**
  - **GC closure across shared store vs family arenas:** Never let family-only step/delta `BlobId`s appear in `IndexEnvelope::refs` of an index persisted in `shared_store` (PR `#232`), and never let global `GarbageCollector::mark()` treat family-scoped live job roots as globally dangling without checking active family arenas (PR `#234`). Both abort cluster-wide GC (`MarkAborted`).
  - **Fail-open error swallowing in GC:** Never write `store.head(id).ok().flatten().is_some()` in collector reachability checks; propagate errors via `?` so transient `EMFILE`/`EACCES` aborts instead of deleting live data.
  - **Custom parser & path hardening:** Avoid per-char `str::from_utf8(&bytes[start..])` (O(N^2) CPU DoS), reject duplicate JSON keys, parse query strings strictly in one pass (no HPP `%`-encoded duplicate keys, no leading `+` in `u64` tenant IDs), cap all untrusted file/string reads (`Dockerfile`, `/etc/passwd`, `workload_key`), and reject `.`/`..` in heredoc/overlay targets.
  - **External extent bounds:** Always validate `u64::from(blob_offset) + u64::from(len) <= meta.size` on `store.head()`, not just existence.
  - **Cross-swath merge discipline:** Storage must not self-merge PRs touching `rvisor-warden`, `rvisor-kernel-fs`, or `rvisor-bench`; hand off with non-author `LGTM` and green CI on both arches.

---

## Asked of others

### Other swaths

- **`kernel`:**
  - Review and merge cross-swath PR `#233` (`runsc` 16 MiB checkpoint/restore cells; `LGTM`, both CI arches green) and PR `#236` (`--snapshot-roundtrip` CLI + `live_snapshot_restore.rs` sleep fix; `LGTM`).
  - Merge PR `#215` (`ExtentFs` F2) and review the upcoming M2 rootfs seam PR (`Issue #221`, Next step 4), plus land M2 VFS syscalls (`openat`, `pread`, `pwrite`, `getdents64`, `statx`, `fcntl`, `fsync`) so `storage_runsc_bench.rs` can fill its `rvisor` column (`#107`/`#140`).
  - Jointly verify `Issue #227` (`live_snapshot_restore.rs` teardown frame count under 1-CPU load, Next step 1) and review Next step 6 (`WarmPageCache` eager `Platform::map` bulk-mapping, building on `#160` / PR `#237`).
- **`control`:**
  - `Issue #161` / `#16`: Wire `rvisor-worker`'s `SnapshotCommittedHook` (PR `#219`) into `rvisor-infra-registry`'s `/v1/families` & `/v1/profiles` HTTP routes once PR `#234` merges; wire `JobKind::ImageBuild` execution onto `rvisor-image::ImageBuildExecutor` once PR `#232` merges; wire `rvisor-infra-volume` roots into `LiveRootSource` for M9.
- **`devex`:**
  - `Issue #140`: PR `#230` (`runsc` unprivileged checkpoint/restore + `--snapshot-roundtrip` client wiring) is merged on `main`. Once PR `#236` (and `#217`) lands, run `cargo xtask bench runtime --warden-bin target/release/rvisor-warden` to fill the 3rd column, and integrate `rvisor-image/tests/storage_runsc_bench.rs` once M2 VFS syscalls land.
- **`data`:**
  - `Issue #110`: Volume lease adoption is settled (`#178` merged). No concrete contract request has been opened yet for `rvisor-blob` spilling or `rvisor-ring` fast-path changes.

### Owner / Orchestrator — Rented hardware & AWS S3 (Issues `#139` & `#229`)

1. **Real AWS S3 buckets (`#139`, `#229`), harness ready (Next step 7):**
   - **Bucket settings, made once up front (the harness makes no bucket-admin or IAM calls and writes only under `rvisor-bench/<random hex>/`):**
     - `RVISOR_S3_BUCKET_VERSIONED`: Versioning `Enabled`. IAM on this bucket only: `s3:PutObject`, `s3:GetObject`, `s3:DeleteObject`, `s3:DeleteObjectVersion`, `s3:ListBucket`, `s3:ListBucketVersions`.
     - `RVISOR_S3_BUCKET_UNVERSIONED`: Versioning never enabled. IAM on this bucket only: `s3:PutObject`, `s3:GetObject`, `s3:DeleteObject`, `s3:DeleteObjectVersion`, `s3:ListBucket`, `s3:ListBucketVersions` (`CopyObject` = `GetObject` on source + `PutObject` on destination; cleanup and the leftover check go through `ListObjectVersions` and delete `null` versions, so a bucket that is versioned by mistake is still emptied).
     - **Leak backstop, required for `RVISOR_S3_BENCH_OBJECTS` >= `100000`** (optional below): on both buckets, a lifecycle rule on prefix `rvisor-bench/` that expires current versions after 1 day, noncurrent versions after 1 day, expired delete markers, and incomplete multipart uploads after 1 day. The in-process cleanup cannot run if the process is killed (`timeout`, SIGKILL, Ctrl-C) or the session expires, and at `10^6` up to ~1.3M objects would be left behind.
   - **Command (one invocation, all three columns; Docker optional for the rustfs column):**
     ```sh
     AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... AWS_REGION=... \
     RVISOR_S3_BUCKET_VERSIONED=... RVISOR_S3_BUCKET_UNVERSIONED=... RVISOR_S3_BENCH_OBJECTS=1000 \
     cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench bench_0 -- --ignored --nocapture --test-threads=1
     ```
     `AWS_SESSION_TOKEN` is optional, but **the credentials are read once and never refreshed, so the session must outlive the whole run including cleanup** (ask for at least twice the runtime estimate below, e.g. `aws sts assume-role --duration-seconds 43200` where the role's maximum session allows it; role chaining caps at 1 h). `RVISOR_S3_BENCH_OBJECTS` defaults to `1000`. Nothing about the account (keys, bucket names, endpoint host, account or request ids) is printed; errors are reduced to `HTTP <status> <S3 code>`. The test exits non-zero if any run column fails or leaves anything under its prefix; on failure a drop guard still purges the prefix. Needs `rustc 1.100.0`, `gcc`.
   - **Requests per run by API**, release, 3 runs, GC at 100 live + 100 dead × 64 KiB. `N = 1000` and `N = 100000` are measured (the rustfs column in `crates/rvisor-infra-registry/BENCHMARKS.md` matches the formula exactly); `10^6` and `10^7` are this formula, not measured: PUT `1.1N + 1,206`, CopyObject `300`, GET `9`, HEAD `0.1N + 900`, DELETE `0.2N + 1,500`, ListObjectsV2 `3·⌈0.9N/1000⌉ + 26`, ListObjectVersions `3·⌈1.2N/1000⌉ + ⌈(1.3N + 303)/1000⌉ + 11`, DeleteObjects `⌈(1.3N + 303)/1000⌉ + 1`.

     | `RVISOR_S3_BENCH_OBJECTS` | PUT | CopyObject | GET | HEAD | DELETE (free) | ListObjectsV2 | ListObjectVersions | DeleteObjects | total |
     |---|---|---|---|---|---|---|---|---|---|
     | `1000` (measured) | 2,306 | 300 | 9 | 1,000 | 1,700 | 29 | 19 | 3 | 5,366 |
     | `100000` (measured) | 111,206 | 300 | 9 | 10,900 | 21,500 | 296 | 502 | 132 | 144,845 |
     | `1000000` | 1,101,206 | 300 | 9 | 100,900 | 201,500 | 2,726 | 4,912 | 1,302 | 1,412,855 |
     | `10000000` | 11,001,206 | 300 | 9 | 1,000,900 | 2,001,500 | 27,026 | 49,012 | 13,002 | 14,092,955 |

     PUT, CopyObject, List* and DeleteObjects (a POST) bill at the PUT tier; GET/HEAD at the GET tier. Cleanup is batched, so it costs `~1.3N/1000` DeleteObjects instead of `1.3N` single DELETEs. The single DELETEs left are the workload itself (churn deletes and GC sweeps). Run the scales in order (`1000`, then `100000`, then `1000000`); `10000000` only if it is budgeted. Every request opens a new TCP+TLS connection (`Connection: close`, keep-alive is Next step 9), so the AWS column's wall time is dominated by round trips; populate and churn use 32 threads, while GC sweeps and cleanup run serially. The local columns at `1000000` take tens of minutes (rustfs here: ~620 PUT/s, 4-7 ms per object inside DeleteObjects; the `100000` run took 982 s).
   - **Rough runtime per N.** These are estimates, not measurements. They assume ~50 ms per AWS request, which is plausible in-region with a new TLS connection each time; from outside AWS multiply by ~4.
     - AWS column at `1000`: ~3 min, mostly the fixed serial GC sweeps.
     - AWS column at `100000`: ~15 min.
     - AWS column at `1000000`: ~1.5–2 h.
     - AWS column at `10000000`: ~15–20 h.
     - The parallel phases, about `1.5N` requests over 32 threads, scale as `N`. The serial phases are the `~2.1N/1000` listing pages (×3 runs) and the `~1.3N/1000` `DeleteObjects` of about 1 s each.
     - The local columns come first and are measured on this host: 25–45 s together at `1000`, 982 s at `100000`. Expect ~3 h at `1000000`, dominated by rustfs's ~4 ms per object inside `DeleteObjects`. Without Docker the rustfs column is skipped.
   - **Manual purge** of a run that died before its cleanup, using the `run prefix rvisor-bench/<hex>/` printed in the header, with the same AWS env:
     `RVISOR_S3_BENCH_PURGE_PREFIX=rvisor-bench/<hex> cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench purge_aws_run_prefix -- --ignored --nocapture`
     This deletes every version and delete marker under that prefix in both buckets and checks that none are left.
2. **1x small Linux VM with local NVMe (4 vCPUs, ~10 min):**
   - Purpose: Real NVMe `fsync`/`rename` latency to settle local-disk vs S3 durability (M4/M9) and `LocalDirStore` throughput.
   - Command: `cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1` (plus NVMe WAL/registry `fsync` microbench — **not yet written**). Needs `rustc 1.100.0`, `gcc`.
3. **1x native `arm64` Linux VM (4 vCPUs, with `userfaultfd`, ~15 min):**
   - Purpose: Measure `rotary-sha256` NEON/SHA2 hashing and `VerifyMode::Eager` vs `Lazy` on native arm64 (`#139`).
   - Command: `cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1 && cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1`. Needs `rustc 1.100.0`, `gcc`.
4. **2x–3x small Linux VMs on a real network (4 vCPUs each, ~15 min, later):**
   - Purpose: Cross-host pager cold-fetch/profile prefetch (M4) and 3-node `RaftVolumeLog` failover (M9). Multi-machine env-driven harness **not yet written**.
5. **Bare-metal x86-64 / arm64 with non-nested KVM (pending quota in `#229`):**
   - Purpose: Non-nested KVM 3-column `rvisor` vs `runsc` snapshot/restore (`crates/rvisor-warden/tests/snapshot_runsc_bench.rs` and `cargo xtask bench runtime`). Needs `rustc 1.100.0`, `gcc`, `runsc`.
