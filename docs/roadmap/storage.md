# Storage Swath Handover Roadmap

Base commit on `main`: `7e90e8a` (2026-11-29, second storage lead). Swath crates: `rvisor-blob`, `rvisor-ring`, `rvisor-image`, `rvisor-worker-pager`, `rvisor-infra-registry`, `rvisor-infra-volume`, `rvisor-warden-volume`.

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
- **`rvisor-infra-registry` (C7, U8, `#62`/`#74`/`#125`/`#189`, `#100`):** `#![forbid(unsafe_code)]`; durable checksummed `ManifestRegistry`, U8 `schema_epoch` upgrade map, `ShardLogLiveRootSource`, `LogClientLiveRootSource`, stripe-serialized reservation + fail-closed `GarbageCollector` (versioned S3 default), `StagingGarbageCollector` (`LocalStagingTier`, `StoreStagingTier`, `S3StagingTier` server-side `CopyObject` + `?lifecycle`), `FamilyRegistry` (in-memory on `main`; persistence is in PR `#234`), `FamilyCollector`, and 5-dimension real `rustfs` vs `MockS3Server` comparator (`tests/real_s3_gc_bench.rs`).
  - Verify: `cargo test -p rvisor-infra-registry` -> exit 0, all tests in `lib`, `registry_gc`, `log_roots_seam`, `staging_gc` pass (`gc_bench`, `fork_tree_gc_bench`, `real_s3_gc_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-infra-registry --test gc_bench -- --ignored --nocapture --test-threads=1`, `--test fork_tree_gc_bench`, and `--test real_s3_gc_bench` (`real_s3_gc_bench` requires `RUSTFS_ENDPOINT` or Docker; `crates/rvisor-infra-registry/BENCHMARKS.md`).
- **`rvisor-infra-volume` (V1–V6, C1 `RaftVolumeLog`, `#110`/`#178`):** `#![forbid(unsafe_code)]`; `VolumeLog` + `LocalWalVolumeLog` + `RaftVolumeLog`, `RVVM` server/client/CLI, 2-level CoW `VolumeTreeNode`, file/dir leases with recall-only `BinaryHeap` expiry (`#178`), POSIX/OFD byte-range locks + handover, snapshots, lazy bucket import/export, quotas, `OwnershipMap`.
  - Verify: `cargo test -p rvisor-infra-volume` -> exit 0, 26 passed (`lib` + `volume_service` + `process_and_relay_seam`; `lease_eval_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1` -> exit 0, 4 passed (`crates/rvisor-infra-volume/BENCHMARKS.md`).
- **`rvisor-warden-volume` (V2, V3, V8 relay, PR `#81`):** `#![forbid(unsafe_code)]`; `SharedVolumeMount` over `RingVolumeTransport` / `RelayVolumeTransport`, `VolumeSession`, 4 KiB dirty overlay, local Exclusive-lease byte-range locks, `SharedMmapRefused`, V3 dir-lease batching, `VolumeMountSnapshot`.
  - Verify: `cargo test -p rvisor-warden-volume` -> exit 0, all `lib` and `warden_volume_client` tests pass (`bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-warden-volume --test bench -- --ignored --nocapture --test-threads=1` -> exit 0 (`crates/rvisor-warden-volume/BENCHMARKS.md`).
- **Live x86-64/arm64 warden snapshot & lazy pager restore (cross-swath with `kernel`, PR `#187` merged):** `RunningSandbox::snapshot_live` (`Full`/`Delta` via `ExtentTree` + `SnapshotManifest`), `restore_native` / `restore_on_backend` / `restore_with_platform` over `PagerClientBlobStore`, 2 MiB `ExtentPool` slabs, 64-page `WarmPageCache` batching, and 3-column `snapshot_runsc_bench.rs`.
  - Verify: `cargo test -p rvisor-warden --test live_snapshot_restore` -> exit 0, 4 passed on x86-64 Linux (the file is `cfg(target_arch = "x86_64")`; arm64 CI does not run it). Intermittent teardown count failure (Issue `#227`) is fixed by open PR `#258`.
  - Bench: `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` -> exit 0 (`runsc` checkpoint/restore cells filled in open PR `#233`).
- **`rvisor-warden --run <elf> --snapshot-roundtrip <blob-dir>` (PR `#236`, merged at `61f006a`):** CLI hook used by `rvisor-bench`'s snapshot rows. It also raised the `live_snapshot_restore.rs` guest sleeps; PR `#258` restores them.
- **`rvisor-bench` `runsc` unprivileged checkpoint/restore + `--snapshot-roundtrip` hook (cross-swath with `devex`, PR `#230` merged at `4bb8089`):** Unprivileged `unshare -Urm` OCI `runsc checkpoint`/`restore --background=true --detach` on 4 MiB non-zero guest pages (3-run median: `15.99 ms` snapshot / `45.61 ms` restore), plus `rvisor-warden --snapshot-roundtrip` client wiring (`crates/rvisor-bench/BENCHMARKS.md`).
  - Verify: `cargo test -p rvisor-bench` -> exit 0; live run: `cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024` -> exit 0, prints `Snapshot` and `Restore` rows for `runsc` (`rvisor` row awaits PR `#236` + `--warden-bin`).

---

## In flight

Updated by the second storage lead, 2026-11-29. Worktrees sit beside this one as `../<branch>`; remove a worktree's `target/` when its PR merges.

1. **PR `#258` (`storage-227-teardown`, `[storage][kernel]`): fix for Issue `#227`.**
   - Cause: `snapshot_live` dropped the teardown gate after stop-the-world, while `commit_to_store` still held the `FrozenExtentHold` refs (one per captured page). A guest that exited mid-commit (debug commit ~360 ms vs 300–400 ms guest sleeps) was torn down and counted before the hold dropped; the leaked counts (35 = 32+3, 67 = 64+3) are exactly the hold's pages. Not a lasting leak.
   - Fix: hold the gate's read lock through `commit_to_store`. Cost: a sandbox that exits during a commit reports exit after the commit ends. Also restores the original 400/350/300 ms guest sleeps that PR `#236` had raised.
   - Verified: `for i in $(seq 1 30); do taskset -c 0 timeout 600 cargo test -p rvisor-warden --test live_snapshot_restore || break; done` 30/30 (before: 20/30), 30/30 unpinned, 15/15 pinned with two busy loops on the CPU; 10/10 pinned after restoring the sleeps. CI green. Non-author review LGTM. Left: kernel lead merge.
2. **PR `#233` (`storage-runsc-ckpt-bench`, `[storage][kernel]`): runsc 16 MiB checkpoint/restore cells.** Kernel-lead review had 2 blocking items (subprocess timeouts, `Drop` deadlock/orphaned runsc daemons); both fixed, plus a mislabelled cell (`--run` now defaults to SeccompTrap after `#217`; the bench pins `RVISOR_PLATFORM=ptrace`). Re-run 3x at `12bd780`, recorded in `crates/rvisor-warden/BENCHMARKS.md`. CI green. Left: kernel lead re-verify and merge.
3. **PR `#232` (`storage-image-overlay-executor`): `ImageOverlay` + `ImageBuildExecutor`.** Round-1 findings (P0 GC closure through P3) fixed with 28 regression tests. Round-2 review (`#232` comments) found 5 P1 (COPY through a symlinked base dir, link/edit then whiteout ordering, COPY of a symlink source, ADD of a local tar, ENTRYPOINT clearing a same-stage CMD) and 2 P2 (non-UTF-8 names, recursive context walk); round 3 in progress. Left: round-3 review, merge.
4. **PR `#234` (`storage-compute-registry-profile`): durable `FamilyRegistry`, family/profile HTTP API, `ProfileRecordingBlobStore`.** Round-1 findings being fixed; left: round-2 review, merge.
5. **PR `#273` (`storage-rootfs-seam`, `[storage][kernel]`): M2 rootfs, Issue `#221`.** `RvimExtentImageSource` (in `rvisor-warden/src/rootfs.rs`), `GuestFs` (ExtentFs root + `/proc`, `/dev`, `/tmp`), `rvisor-warden --image <blob-id-hex> --blob-dir <dir> [-- argv]`, a control-socket cold boot of an `RVIM` image gets `/` automatically. A musl guest reads files from the image root and exits 0 (`cargo test -p rvisor-warden --test rootfs_extentfs_seam`). Round-1 review: WORKDIR not applied (blocking), snapshot of an image-rooted sandbox loses its FS, unchecked crafted sizes; round 2 pushed. Left: review, kernel lead merge. Not in it: overlay export to `RVIM` (needs `#232`), first-touch profile capture, FILESYSTEM snapshot.
6. **PR `#295` (`storage-pager-demo4`): M4 Demo 4 against the real pager binary.** SIGKILLs the pager 30x per run mid-fetch under a 3 MiB budget with 4 clients. Found and fixed: in-flight ring calls hung until timeout when the peer died (`rvisor-ring` now watches the companion socket), held blobs evicted and stored twice (shared `flock` on handed-out fds; eviction skips held blobs), unaccounted disk bytes after a kill, unlink outside the state lock. 20/20 loop. Review: LGTM after fail-closed held check; round 2 in progress. Ring bench before/after: spread wider than the gap, nothing decided.
7. **Branch `storage-s3-session-counters`: Next step 7** (SigV4 session tokens, per-API request counters, `DeleteObjects` cleanup, 3-column MockS3 | rustfs | AWS harness). In progress.

---

## Next steps, in order

Ordered to get real guest workloads running and measured against `runsc` soonest, then down `design-notes/milestones.md` (M2 -> M3 -> M4 -> M5/compute -> M8 -> M9 -> M10/M11).

1. **Land the in-flight PRs** (`#258`, `#233`, `#273` via the kernel lead; `#232`, `#234`, `#295`, the S3 PR by storage after non-author review).
   - Done when: each is merged and its worktree's `target/` removed; `gh pr list --search "[storage] in:title" --state open` lists none of them.
   - Size: `small` each (review rounds).

2. **Overlay export and FILESYSTEM snapshot for image-rooted sandboxes**
   - Goal: `ExtentFs` overlay (copy-ups, metadata patches, whiteouts) -> `rvisor_image::apply_overlay_to_image` -> new `RVIM` reusing untouched extents; `snapshot_live` of an image-rooted sandbox records it under `SnapshotParts::FILESYSTEM` (and restores it) instead of refusing (PR `#273` makes it refuse).
   - Touches: `crates/rvisor-warden/src/{rootfs,snapshot}.rs`, `crates/rvisor-kernel-fs/src/extentfs.rs` (export accessor, kernel review), `crates/rvisor-image/src/overlay.rs`.
   - Done when: `cargo test -p rvisor-warden --test rootfs_extentfs_seam` proves a 4 KiB write in a 16 MiB file commits a new image that shares every other extent's blob with the base, and a snapshot/restore of an image-rooted guest sees its written file.
   - Depends on: `#232`, `#273`. Size: `medium`.

3. **`rvisor` column of `rvisor-image`'s VFS comparator (`storage_runsc_bench.rs`, `#107`/`#140`)**
   - Goal: run the bench's guest workloads under `rvisor-warden --image` (PR `#273`) beside `native` and `runsc` in one invocation.
   - Done when: `RVISOR_WARDEN_BIN=target/release/rvisor-warden cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1` prints non-empty `native`, `runsc` and `rvisor` columns, recorded in `crates/rvisor-image/BENCHMARKS.md`.
   - Depends on: `#273`; guest syscalls the workloads use that the warden may not route to the VFS yet (`pread64`, `getdents64`, `statx`, `fcntl` locks, `fsync`; list in PR `#273`). Size: `small` once those exist.

4. **Restore full-verify gap vs `runsc` (M3 perf)**
   - Measured at `12bd780` (PR `#233`, 3 runs, loaded host): lazy restore + full 16 MiB verify `148–395 ms` rvisor KVM vs `53–118 ms` runsc, runsc lower in every run; warm-profile verify mixed. Time-to-`RESUMED` rvisor wins (`5–10 ms` vs `51–118 ms`).
   - Goal: bulk-map preloaded / profiled extents on restore instead of 4,096 demand faults; measure eager vs demand in one run.
   - Touches: `crates/rvisor-warden/src/runtime.rs`, `crates/rvisor-warden-snapshot` (kernel swath; coordinate, `#237` reworks restore).
   - Done when: `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` shows rvisor KVM full-verify below runsc in all 3 runs.
   - Depends on: kernel PR `#237`. Size: `small`–`medium`.

5. **Real AWS S3 run of `real_s3_gc_bench`** (`#139`, `#229`): once the S3 PR merges, ask on `#139` with the command and env it documents; commit the raw output to `crates/rvisor-infra-registry/BENCHMARKS.md`; settle the open versioned-vs-staging decision at real scale.

6. **M2 demo from storage's side: ubuntu base image booted from an ingested copy**
   - Goal: `docker save ubuntu` -> `ingest_*` -> `rvisor-warden --image` runs `bash -lc 'ls /; cat /etc/os-release'`, then 4 KiB written inside a 100 MiB file shows one extent copied up.
   - Depends on: `#273`; kernel `execve`, dynamic ELF (`PT_INTERP`), the W3 syscalls. Size: `small` on storage's side.

7. **Wire `JobKind::ImageBuild`: a live warden `StepRunner` for `ImageBuildExecutor`, snapshot per step via step 2, worker `SnapshotCommittedHook` -> registry `/v1/families` & `/v1/profiles`** (`#161`, `#210`).
   - Done when: an end-to-end test runs a multi-step `Dockerfile` (`RUN` + `COPY`) on a live warden, registers the snapshots, and a rebuild hits the step cache; GC keeps everything reachable.
   - Depends on: steps 2, 6, `#234`, `control` (`#161`). Size: `medium`.

8. **HTTP/1.1 keep-alive + TLS session reuse in `RustlsHttpTransport`** (`Connection: close` costs `+397–524 us/req` in `real_s3_gc_bench`). Done when the bench's reused-connection delta is below `100 us/req`. Size: `small`–`medium`.

9. **Pager follow-ups from PR `#295`:** per-job quota on held-but-unpinned blobs (a sandbox can keep descriptors and grow the cache past budget; it is now counted, not bounded); `BlobStore::get_range_into` to cut the 3 copies / 2 allocations per 64 KiB rootfs page-in (PR `#273` review).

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

1. **Real AWS S3 buckets (`#139`, `#229`) — run ONLY after Next step 7 lands (`AWS_SESSION_TOKEN` signing + 3-column env-var harness + request counters):**
   - **Pre-provisioned bucket settings (created once up front; harness makes zero bucket-admin or IAM calls):**
     - `RVISOR_S3_BUCKET_VERSIONED`: S3 Versioning `Enabled`; optional 1-day expiration on noncurrent versions + incomplete multiparts. IAM: `s3:PutObject`, `s3:GetObject`, `s3:GetObjectVersion`, `s3:DeleteObject`, `s3:DeleteObjectVersion`, `s3:ListBucket`, `s3:ListBucketVersions` on this bucket only.
     - `RVISOR_S3_BUCKET_UNVERSIONED`: S3 Versioning `Disabled`; pre-configured Lifecycle rule expiring prefix `staging/` after `1` day. IAM: `s3:PutObject`, `s3:GetObject`, `s3:DeleteObject`, `s3:ListBucket` on this bucket only (`CopyObject` uses `GetObject` + `PutObject`).
   - **Estimated request counts per scale (budget check before running; exact counts will be printed by Next step 7):**
     - Functional + 1 MiB sweep comparison (`100` live + `100` dead objects, 3 trials, ~5 min): ~`3,500` requests (`~1,200 PUT`, `~450 CopyObject`, `~1,300 DELETE`, `~400 GET/HEAD`, `~150 List*`).
     - `10^5` object listing scale (`100k` objects + `10k` overwrites/delete markers, ~15 min): `~110k PUT`, `~10k DELETE` markers, `~100 ListObjectsV2`, `~120 ListObjectVersions`, plus cleanup (`~120k` single `DELETE`, or `~120` if `DeleteObjects` batching is added first).
     - `10^6` object listing scale (~45–60 min): `~1.1M PUT`, `~1,000 ListObjectsV2`, `~1,200 ListObjectVersions`, plus cleanup (`~1.2M` single `DELETE`, or `~1.2k` batched).
     - `10^7` object listing scale: `~10M PUT` (~$50 in `PUT` fees alone before cleanup) — skip unless owner explicitly budgets it; `10^5` and `10^6` settle the listing curve.
   - **Command (once Next step 7 merges):** `cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1` with `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_REGION`, `RVISOR_S3_BUCKET_VERSIONED`, `RVISOR_S3_BUCKET_UNVERSIONED` in env (plus optional `RUSTFS_ENDPOINT` / Docker for the middle column). Needs `rustc 1.100.0`, `gcc`, optional Docker.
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
