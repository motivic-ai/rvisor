# Storage Swath Handover Roadmap

Base commit on `main`: `9726fcb3` (2026-11-30, fourth storage lead). Swath crates: `rvisor-blob`, `rvisor-ring`, `rvisor-image`, `rvisor-worker-pager`, `rvisor-infra-registry`, `rvisor-infra-volume`, `rvisor-warden-volume`.

---

## State on `main`

- **`rvisor-blob` (B0, P1a, P1b, `#100`, `#176`, `#189`):** `#![forbid(unsafe_code)]`; `Sha256Leaf` (`rotary-sha256` + `sha2`), per-leaf LZ4 `RVFB`, `IndexEnvelope` (`RVIX`), `ColdBootSpec`, `LocalDirStore`, `MemoryStore`, `TieredStore`, pure-Rust SigV4 `S3Store` + `RustlsHttpTransport` verified TLS + server-side `CopyObject` + versioning/`?lifecycle` + `ExternalRangeStore` + `MockS3Server`, `SnapshotParts` (with `TryFrom` to/from `rvisor_protocol::SnapshotParts`, PR `#223`), CoW `ExtentTree` (`RVET`), `SnapshotManifest` (`RVMF`), `FamilyOverlayStore`, `FamilyArenaStore`.
  - Verify: `cargo test -p rvisor-blob` -> exit 0, all tests in `lib`, `acceptance_b0`, `p1a_comprehensive`, `p1b_s3_and_tiered`, `snapshot_delta` pass (`format_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1` -> exit 0, prints `rotary-sha256` vs `sha2`, `RVFB` compression, blob cap throughput/dedupe, and fetch-unit verify (recorded in `crates/rvisor-blob/BENCHMARKS.md`).
- **`rvisor-ring` (P3, M6 T5 NIC seam, PR `#43`):** `unsafe`-allowlisted (`#![deny(unsafe_op_in_unsafe_fn)]`), 100% safe public API; SPSC/MPSC shared-memory rings, Dekker-ordered `eventfd` + adaptive spin, `SCM_RIGHTS` + `SO_PEERCRED`, `MemfdRegion::read_at_private`, standby attach/`drain_unconsumed_from`/`NicFrameMeta`.
  - Verify: `cargo test -p rvisor-ring` -> exit 0, all `lib` and `integration` tests pass (`bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-ring --test bench -- --ignored --nocapture --test-threads=1` -> exit 0, prints spin vs `eventfd` RTT, SPSC throughput, and `SCM_RIGHTS` latency (`crates/rvisor-ring/BENCHMARKS.md`).
- **`rvisor-image` (F4, `#99`, `#107`, `#190`, `#202`):** `#![forbid(unsafe_code)]`; `RVIM` image-local format (`ImageInodeId(1..=N)`), `ImageReader`, `ingest_*`, `Dockerfile` + `.dockerignore` parser, hardened HTTPS OCI Distribution v1.1 pull (`OciRegistryClient`), `ingest_build_context`, `BuildPlan`, `StepCacheKey`, `BuildIndex` (`RVBI`), canonical `ImageBuildSpec` (`RVBS` inside `IndexKind::Spec`), 3-column (`native | runsc | rvisor`) VFS storage comparator (`tests/storage_runsc_bench.rs`), `ingest_rootfs_tar`, and the `rvisor-image` binary (`pull`, `import`, `spec`, `inspect`, `ls`; PR `#392`): `rvisor-image pull ubuntu:24.04 --blob-dir <dir> -- /bin/bash` stores the image and a `ColdBootSpec` and prints the `spec_digest` a create request names. Checked by hand, one run: the pull took 6.7 s (29.8 MB downloaded, 3,441 inodes, 169 data blobs), and the listing equals the layer tar inside `docker save ubuntu:24.04` on all 3,443 entries (mode, uid, gid, size, link count, SHA-256, link targets; mtime not compared; `RVIM` holds no extended attributes).
  - Verify: `cargo test -p rvisor-image` -> exit 0, all tests in `lib`, `cli`, `image_ingest`, `vfs_and_coldboot_seam`, `dockerfile_corpus`, `oci_registry`, `build_plan`, `image_build_spec`, `overlay_and_executor` pass (`storage_runsc_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1` -> exit 0, prints `native`, `runsc` and, with `RVISOR_WARDEN_BIN` set to a warden with `--image` (`main` since `#273`), `rvisor` columns (`crates/rvisor-image/BENCHMARKS.md`).
- **`rvisor-worker-pager` (P2, P5, P6, V8 relay, `#100`, `#177`):** `#![forbid(unsafe_code)]`; `RVPG` ring IPC (`PagerDaemon`, `PagerClient`, `PagerAdminClient`, `run_pager_main`), `0o600` admin socket, `SocketVolumeRelayBackend`, CRC-32 `.pres` sparse cache, `VerifyMode::{Eager, Lazy, SkipTrusted}`, `PutMemfd`, `ExternalCache`, `PeerRegistry`, tenant-isolated `BlobProfile` (`RVBP`) + `HotSetHintIndex` (`RVHS`), `PagerClientBlobStore` (open-FD `(dev, ino)`-checked fetch-unit span cache + `put_memfd` + `prefetch_blob_profile`), `PagerCacheBlobStore`.
  - Verify: `cargo test -p rvisor-worker-pager` -> exit 0, all tests in `lib`, `pager_integration`, `process_cli_seam`, `pager_blobstore_seam`, `demo4_pager_kill`, `profile_recording_preload` pass (`bench` and `delta_profile_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1` and `--test delta_profile_bench -- --ignored --nocapture --test-threads=1` -> exit 0 (`crates/rvisor-worker-pager/BENCHMARKS.md`).
- **`rvisor-infra-registry` (C7, U8, `#62`/`#74`/`#125`/`#189`, `#100`):** `#![forbid(unsafe_code)]`; durable checksummed `ManifestRegistry`, U8 `schema_epoch` upgrade map, `ShardLogLiveRootSource`, `LogClientLiveRootSource`, stripe-serialized reservation + fail-closed `GarbageCollector` (versioned S3 default), `StagingGarbageCollector` (`LocalStagingTier`, `StoreStagingTier`, `S3StagingTier` server-side `CopyObject` + `?lifecycle`), durable `FamilyRegistry` with family/profile HTTP routes incl. `DELETE` (PR `#234`; live family snapshots are global GC roots, a registration naming a missing blob is refused, leases capped at 30 days), `FamilyCollector`, and 5-dimension real `rustfs` vs `MockS3Server` comparator (`tests/real_s3_gc_bench.rs`).
  - Verify: `cargo test -p rvisor-infra-registry` -> exit 0, all tests in `lib`, `registry_gc`, `log_roots_seam`, `staging_gc`, `family_http_persistence` pass (`gc_bench`, `fork_tree_gc_bench`, `real_s3_gc_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-infra-registry --test gc_bench -- --ignored --nocapture --test-threads=1`, `--test fork_tree_gc_bench`, and `--test real_s3_gc_bench` (`real_s3_gc_bench` requires `RUSTFS_ENDPOINT` or Docker; `crates/rvisor-infra-registry/BENCHMARKS.md`).
- **`rvisor-infra-volume` (V1–V6, C1 `RaftVolumeLog`, `#110`/`#178`):** `#![forbid(unsafe_code)]`; `VolumeLog` + `LocalWalVolumeLog` + `RaftVolumeLog`, `RVVM` server/client/CLI, 2-level CoW `VolumeTreeNode`, file/dir leases with recall-only `BinaryHeap` expiry (`#178`), POSIX/OFD byte-range locks + handover, snapshots, lazy bucket import/export, quotas, `OwnershipMap`.
  - Verify: `cargo test -p rvisor-infra-volume` -> exit 0, 26 passed (`lib` + `volume_service` + `process_and_relay_seam`; `lease_eval_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1` -> exit 0, 4 passed (`crates/rvisor-infra-volume/BENCHMARKS.md`).
- **`rvisor-warden-volume` (V2, V3, V8 relay, PR `#81`):** `#![forbid(unsafe_code)]`; `SharedVolumeMount` over `RingVolumeTransport` / `RelayVolumeTransport`, `VolumeSession`, 4 KiB dirty overlay, local Exclusive-lease byte-range locks, `SharedMmapRefused`, V3 dir-lease batching, `VolumeMountSnapshot`.
  - Verify: `cargo test -p rvisor-warden-volume` -> exit 0, all `lib` and `warden_volume_client` tests pass (`bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-warden-volume --test bench -- --ignored --nocapture --test-threads=1` -> exit 0 (`crates/rvisor-warden-volume/BENCHMARKS.md`).
- **Live x86-64/arm64 warden snapshot & lazy pager restore (cross-swath with `kernel`, PR `#187` merged):** `RunningSandbox::snapshot_live` (`Full`/`Delta` via `ExtentTree` + `SnapshotManifest`), `restore_native` / `restore_on_backend` / `restore_with_platform` over `PagerClientBlobStore`, 2 MiB `ExtentPool` slabs, 64-page `WarmPageCache` batching, and 3-column `snapshot_runsc_bench.rs`.
  - Verify: `cargo test -p rvisor-warden --test live_snapshot_restore` -> exit 0, 5 passed on x86-64 Linux (the file is `cfg(target_arch = "x86_64")`; arm64 runs `live_snapshot_restore_arm64.rs`). The intermittent teardown count failure (Issue `#227`) was fixed by kernel PR `#283`.
  - Bench: `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` -> exit 0 on `main` when recorded (`runsc` checkpoint/restore cells from PR `#233`); it failed with `live Delta snapshot: SandboxExited` 3 of 3 at `#273`'s `0cf2e13` and 2 of 2 at `kernel-warden-vfs` `946cbfb` on a loaded host, not diagnosed; issue `#483` tracks an intermittent failure of it on `main`.
- **`rvisor-warden --run <elf> --snapshot-roundtrip <blob-dir>` (PR `#236`, merged at `61f006a`):** CLI hook used by `rvisor-bench`'s snapshot rows. It also raised the `live_snapshot_restore.rs` guest sleeps.
- **`rvisor-bench` `runsc` unprivileged checkpoint/restore + `--snapshot-roundtrip` hook (cross-swath with `devex`, PR `#230` merged at `4bb8089`):** Unprivileged `unshare -Urm` OCI `runsc checkpoint`/`restore --background=true --detach` on 4 MiB non-zero guest pages (3-run median: `15.99 ms` snapshot / `45.61 ms` restore), plus `rvisor-warden --snapshot-roundtrip` client wiring (`crates/rvisor-bench/BENCHMARKS.md`).
  - Verify: `cargo test -p rvisor-bench` -> exit 0; live run: `cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024` -> exit 0, prints `Snapshot` and `Restore` rows for `runsc` (`rvisor` row needs `--warden-bin`).

---

## In flight

Fourth storage lead, as of 2026-11-30 02:50Z. The target every swath is working to is issue `#356`: `rvisor shell`, an interactive shell in a stock Ubuntu image.

Merged since the last roadmap update: `#545` (`c9de49c1`, storage VFS bench re-run with `main`'s warden including `--image` and `fcntl` locks).

### Queued on `main`'s merge queue (reviewed `LGTM`, both arches green)
1. **PR `#475` (`storage-image-ingest-hardening`, `[storage]`):** iterative ingest (no depth recursion), path/name limits at ingest (measured before split, whiteouts measured on target name), tree-shaped `ImageIndex::validate`, platform choice for OCI layouts.
2. **PR `#555` (`storage-rootfs-test-race`, `[storage][kernel]`):** fixes flaky `live::guest_reads_file_from_rvim_root_and_exits_zero` snapshot-refusal race against guest exit (`#273`); reviewed and queued by the kernel lead (`#556`).
3. **PR `#572` (`storage-localdir-atomic-delete`, `[storage]`, `Closes #484`):** cross-process atomic conditional delete in `LocalDirStore` via 256-stripe `flock-open` lock files (`std::fs::File::lock()` with `EINTR` retry, `#![forbid(unsafe_code)]`, 0 persistent FDs); shipping store within ~1-3 us/op of unsafe in-process mutex baseline (`55.4 us/put` 4 KiB 1T, `53.6 us/put` 8T, `19.0 us/del`; `crates/rvisor-blob/BENCHMARKS.md`).

### Reviewed (`LGTM`), ready for review, awaiting CI or cross-swath merge
4. **PR `#574` (`storage-pager-open-hardening`, `[storage]`):** `O_NONBLOCK` cache opens, generation-checked lease-stall detachment under lock, quarantine unlink under lock, exact per-job charging on mid-resolve detach/quarantine, per-job failed-resolve rate limiter, and `(dev, ino)`-checked orphan cleanup.
5. **PR `#599` (`storage-s3-keepalive`, `[storage]`, Step 11):** HTTP/1.1 keep-alive connection pooling (`ConnPool`: 8/host, 32 total, 30 s TTL) + `rustls` `Resumption::in_memory_sessions(256)` + safe single stale-idle retry in `RustlsHttpTransport`. Loopback TLS benchmark (3 trials, `crates/rvisor-blob/BENCHMARKS.md`): `HEAD` `548.75 -> 109.18 us/req` (**5.03x faster**, `+23.38 us/req` vs HTTP keep-alive); `GET 64 KiB` `556.72 -> 166.81 us/req` (**3.34x faster**, `+62.35 us/req` vs HTTP keep-alive), well below the `< 100 us/req` bar.
6. **PR `#600` (`storage-overlay-patch-scaling`, `[storage]`, Step 13 `#232`):** zero-copy `&'a [u8]` `PatchSet<'a>` borrowing + single-pass O(N+M) `splice_extents` merge + default-suite scaling guard. 64 MiB + 1,000 sequential 4 KiB patches dropped from ~60 s to `82.1 ms` median (`crates/rvisor-image/BENCHMARKS.md`).
7. **PR `#604` (`storage-registry-followups`, `[storage]`, Step 13a):** fail-closed `try_exists()?` across all `FamilyArenaStore` existence checks + family-arena-isolated (`ClosureScope` lattice) incremental `verified_index_cache` for registration closure checks. 10,000-leaf delta registration dropped from `37.52 ms` (10,161 GETs) to `0.08 ms` (13 GETs) — **450.2x faster** (`crates/rvisor-infra-registry/BENCHMARKS.md`).
8. **PR `#614` (`storage-image-hardening-2`, `[storage]`, Step 13):** `WORKDIR` honors active `USER` (rejecting dangling symlinks), GC-closure-safe `step_build_index_id` for multi-stage builder `RUN` caching (with graceful `NotFound` fallback on purged step store), bounded streaming `ADD` archive extraction with symlink-traversal / hardlink-escape rejection and source-order collision preservation.
9. **PR `#617` (`storage-pager-external-budget`, `[storage]`, Step 12):** `ExternalCache` global (`--max-ext-cache-bytes`) and per-tenant (`--max-ext-tenant-bytes`) budgets, lock-aware LRU eviction, exact per-key concurrent reservation accounting, and `O_NONBLOCK` lease-stall hardening.
10. **PR `#621` (`storage-volume-roots-compactor`, `[storage]`, Step 14):** service-wide paginated `QueryAllGcRoots` RPC (`VolumeService::all_gc_roots_page` / `VolumeClient::query_all_gc_roots`) and iterative conditional `VolumeCompactor` (`CompactInode` swaps preserving CoW snapshots). Compacting 16 files x 64 random 4 KiB writes (1,024 -> 16 extents/blobs) cut sequential read latency from `5.76 ms` to `0.47 ms` — **12.15x faster** (`crates/rvisor-infra-volume/BENCHMARKS.md`).
11. **PR `#586` (`storage-registry-data-roots`, `[storage]`, `Part of #463`, draft until `#572` lands):** `DataServiceLiveRootSource` over `RVDT BlobRoots` + repeatable `--data-addr` and `--max-data-roots` wired via `CompositeLiveRootSource` into both `GarbageCollector` and `FamilyCollector`. Non-author `LGTM` in; waits on `#572` (`#484`) before merging.
12. **Cross-swath `[storage][kernel]` PRs (non-author storage `LGTM` in on current heads; handed to kernel lead in `#556` and `#619`):**
    - **PR `#551` (`storage-image-read-path`, Step 6):** `BlobStore::get_range_into`, `LocalDirStore` fd cache (generation-guarded against concurrent delete), and `ExtentImageSource::direct_reads()` (`7.4-10.0 ms -> 1.0-1.7 ms` vs `runsc` `1.9-6.2 ms`); storage `LGTM` at `262f00aa` (`#551#issuecomment-7267426889`).
    - **PR `#582` (`storage-image-via-pager`, Step 5):** `rvisor-warden --pager-socket --job-id` booting an `RVIM` image through `PagerClientBlobStore` with `RECORD`/`SAVE`/`PREFETCH` working-set prefetch. Both arches green; kernel-reviewer `APPROVE / MERGE` in; warm pager `27.5-40.6 ms` vs `runsc` `62.4-101.5 ms`; cold+profile `301.8-320.0 ms` vs cold demand `819.8-910.3 ms` (**2.72x-2.84x** speedup; confirms `DEFAULT_FETCH_UNIT = 256 KiB`; `crates/rvisor-worker-pager/BENCHMARKS.md`).
    - **PR `#583` (`storage-overlay-export`, Step 4):** `ExtentFs::overlay_changes`, `rootfs.rs` delta export (skipping warden `/run` mount points and unlinking base entries replaced by sockets), and in-place `rvisor-image::commit_image_delta` reusing untouched extents (**2.8x-4.2x** faster than full replay across 5k-500k inodes; `crates/rvisor-image/BENCHMARKS.md`); kernel-reviewer `APPROVE / MERGE` in, `x86_64` green, `arm64` flake rerun queued.

---

## Next steps, in order

Ordered by what puts a real guest workload in a sandbox from a real image soonest (issue `#356`), then down the milestones.

1. **Done:** `#273` is on `main` (`7141248`): `cargo xtask fixtures && cargo test -p rvisor-warden --test rootfs_extentfs_seam` passes there.

2. **Ubuntu `bash` as the sandbox's init, from the pulled image.**
   - Where it stands (measured by hand at `#273`'s `0cf2e13`, systrap, x86-64): Ubuntu 24.04's dynamic `bash`, coreutils, `dpkg`, `apt --version`, `perl`, `find /` and writes into the root all run from the image when a static busybox boots first and `exec`s them. Booting `/bin/bash` directly fails in the warden's boot path, which still calls the static loader (`execve` already uses `load_elf64`). Seen wrong from the guest: `ls -l` prints `Function not implemented` per entry (probably the xattr calls), `df /` shows zeros, `ps` names every process `rvisor`. All posted on `#356`. With `#430` merged into a scratch build of `main`, `/bin/bash` boots directly from the image and `ls -l` is clean.
   - Storage's side is done (`rvisor-image pull ubuntu:24.04 --blob-dir <dir> -- /bin/bash` prints the spec digest a create request names). The boot path, the terminal and the byte stream are kernel's, control's and devex's.
   - Done when: `rvisor-warden --image <ubuntu image id> --blob-dir <dir> -- /bin/bash -c 'cat /etc/os-release'` exits 0 on `main`, in a committed test that uses devex's pinned Ubuntu fixture.
   - Depends on: kernel PR `#430` (the dynamic boot path); the fixture is `cargo xtask fixtures --ubuntu`. Size: `small` on storage's side (the test).

3. **`rvisor` column of the file-system comparator against `runsc`** (`crates/rvisor-image/tests/storage_runsc_bench.rs`, `#107`/`#140`). First numbers are on `main` (PR `#491`, `crates/rvisor-image/BENCHMARKS.md`), interim because the warden was built from `#273`'s branch: in direction, at two host loads with separate ranges, rvisor's start-to-exit from an image is 3.3x-4.7x faster than `runsc do` and its in-guest first read of a 4 MiB file was 2x-4x slower (step 6 addresses that). Factors move with host load; only directions are decided.
   - Goal: the bench's guest workloads (walk, random and sequential read, write under `/`, cold start from an image) under `rvisor-warden --image` beside `native` and `runsc`, one invocation, same image bytes.
   - Done when: `RVISOR_WARDEN_BIN=target/release/rvisor-warden cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1` prints non-empty `native`, `runsc` and `rvisor` columns, recorded in `crates/rvisor-image/BENCHMARKS.md` with the spread of 3 runs.
   - Left after `#491` and `#545` (merged at `c9de49c1`, with `main`'s warden and tmpfs lock cells labelled not like-for-like): like-for-like write and volume cells, which need a disk-backed overlay or a volume mount in the warden (neither exists).

4. **Overlay export and FILESYSTEM snapshot for image-rooted sandboxes.**
   - Goal: `ExtentFs` overlay (copy-ups, metadata patches, whiteouts) -> `rvisor_image` overlay commit -> a new `RVIM` reusing untouched extents; `snapshot_live` of an image-rooted sandbox records it under `SnapshotParts::FILESYSTEM` and restores it, instead of refusing.
   - Touches: `crates/rvisor-warden/src/{rootfs,snapshot}.rs`, `crates/rvisor-kernel-fs/src/extentfs.rs` (export accessor, kernel review; the warden creates `/run`, `/run/rvisor` and the mount points inside the overlay and the export must skip them), `crates/rvisor-image/src/delta.rs`.
   - Done when: `cargo test -p rvisor-warden --test rootfs_extentfs_seam` proves a 4 KiB write in a 16 MiB file commits a new image that shares every other extent's blob with the base, and a snapshot/restore of an image-rooted guest sees its written file.
   - Export function, tests, and benchmark (`2.8x-4.2x` faster than full replay) are ready in PR `#583` (`#619`, storage `LGTM` in, awaiting kernel review/merge). Wiring it into `snapshot_live` waits on the kernel's capture of open files and on the manifest's FILESYSTEM part. The `#232` small-write scaling fix is ready in PR `#600`.

5. **The image through the registry and the pager, not a local directory.**
   - Goal: the worker resolves a spec's image through `PagerClientBlobStore` (lazy fetch from the object store, the hot-set profile from a previous boot prefetched), so a second worker can start a sandbox from an image it has never seen; image name -> spec digest kept by the control plane rather than printed by a command.
   - Done when: an end-to-end test starts an Ubuntu sandbox on a worker with an empty cache from an S3-compatible store, and the cold-start cost with and without the recorded profile is in `crates/rvisor-worker-pager/BENCHMARKS.md` beside `runsc`'s start from a local root.
   - Warden `--pager-socket`, boot through the pager from a mock S3 store, working-set profile recording/prefetch, and 3-run cold-start benchmark against `runsc` are ready and green on both arches in PR `#582` (`#619`, storage `LGTM` in, awaiting kernel review/merge). Depends on control for the rest (`#161`, `#469`: the worker registering jobs with the pager; who maps an image name to a spec).

6. **Cut the guest's first-read path from an image** (PR `#551`, `#556`, storage `LGTM` in, awaiting kernel review/merge): `#491` measured the in-guest read of a 4 MiB file from the image at 2.6x-4.1x `runsc`'s. Done on PR `#551`: the descriptor cache in `LocalDirStore`, `BlobStore::get_range_into`, and `direct_reads()`; its guest benchmark meets the "done when" (`1.0-1.7 ms` vs `runsc` `1.9-6.2 ms`). `mmap` of image files still pages in; non-local stores (`PagerClientBlobStore`) keep the per-sandbox page cache.
   - Done when: the committed in-guest read benchmark shows a warm read from the image at or below `runsc`'s in the same run, or the remaining gap is attributed with numbers to a path outside storage's crates.

7. **Restore full-verify gap vs `runsc` (M3 perf).**
   - Measured at `12bd780` (PR `#233`, 3 runs, loaded host): lazy restore + full 16 MiB verify `148–395 ms` rvisor KVM vs `53–118 ms` runsc, runsc lower in every run. Time-to-`RESUMED` rvisor wins (`5–10 ms` vs `51–118 ms`).
   - Goal: bulk-map preloaded / profiled extents on restore instead of 4,096 demand faults; measure eager vs demand in one run. Kernel has acted on the same lever for anonymous faults (fault-around; issue `#326`, closed); restore still demand-faults each page.
   - Done when: `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` shows rvisor full-verify below runsc in all 3 runs. Note: this ignored bench failed with `live Delta snapshot: SandboxExited` on the branches of `#273` and `#299` on a loaded host; check it runs before measuring.
   - Depends on: kernel (bulk mapping on restore). Size: `small`–`medium`.

8. **Real AWS S3 run of `real_s3_gc_bench`:** requested in issue `#533` (the command block is in `crates/rvisor-infra-registry/BENCHMARKS.md`, "Running the AWS column"). When the output comes back: commit it there, compare the AWS column's request counts with the rustfs column's, and settle the open versioned-vs-staging decision at real scale. Never tried against AWS: the IAM policy and the first request.

9. **Registry roots for snapshots that outlive their job** (issue `#402`): once the log reports stopped jobs' manifests and owner-recorded manifests as roots, add the registry test that they survive a mark and sweep. Until then nothing may run the global sweep against a store holding resumable snapshots.

10. **Wire `JobKind::ImageBuild`:** a live warden `StepRunner` for `ImageBuildExecutor`, a snapshot per step via step 4, the worker hook to the registry (`#161`, `#210`).
    - Done when: an end-to-end test runs a multi-step `Dockerfile` (`RUN` + `COPY`) on a live warden, registers the snapshots, and a rebuild hits the step cache; GC keeps everything reachable.
    - Depends on: step 4, control. Size: `medium`.

11. **HTTP/1.1 keep-alive + TLS session reuse in `RustlsHttpTransport`** (ready with `LGTM` in PR `#599`): reused-connection TLS delta measured at `+23.4 us/req` vs HTTP keep-alive on `HEAD` (**5.03x faster** than close) and `+62.4 us/req` on `GET 64 KiB` (**3.34x faster**), meeting the `< 100 us/req` target.

12. **Pager follow-ups** (from `#416` and `#505`):
    - Done in ready PRs: `O_NONBLOCK` cache opens, lease-stall isolation, quarantine unlink under lock, exact mid-resolve charging, orphan cleanup, and per-job failed-resolve rate limit (PR `#574`, `LGTM`); `ExternalCache` global/per-tenant budgets, lock-aware LRU eviction, and `O_NONBLOCK` lease hardening (PR `#617`, `LGTM`).
    - Remaining: the worker registers and unregisters jobs with the pager and sets `--max-cache-bytes` / `--max-job-bytes` (issue `#469`; control); sparse-restore accounting (charging present units instead of full blob length if large sparse restores exceed `max_job_bytes`); a per-tenant bound on main `PagerCache` (after `#574` merges); separate uid for wardens.

13. **`rvisor-image` follow-ups:**
    - Done in ready PRs: O(1) zero-copy buffered overlay write splitting + default-suite scaling guard (PR `#600`, `LGTM`); `WORKDIR` honoring `USER`, builder-stage `RUN` step caching via `step_build_index_id`, and bounded streaming `ADD` archive extraction with symlink-escape rejection and source-order collision preservation (PR `#614`, `LGTM`).
    - Remaining: extended attributes (file capabilities) in `RVIM`; `import` byte/entry budgets and cross-layer total inode budget (after `#475` merges).

13a. **Registry follow-ups** (from `#455`): done in ready PR `#604` (`LGTM`) — fail-closed `try_exists()?` in `FamilyArenaStore`, family-arena-isolated incremental `verified_index_cache` (**450.2x faster** 10k-leaf delta registration), and documented/tested live-leased pin safety. Data-service GC roots (`#463`) are ready with `LGTM` in PR `#586` (waiting on `#572` / `#484` to merge first).

14. **M8 U6/U8 & M9 V2/V4/V7:**
    - Done in ready PR `#621` (`LGTM`): service-wide paginated `QueryAllGcRoots` RPC and iterative conditional `VolumeCompactor` (**12.15x** sequential read speedup on fragmented workload).
    - Remaining: wire `VolumeClient::query_all_gc_roots` into `rvisor-infra-registry` `LiveRootSource` (after `#586` and `#621` merge); signed warden builds as capped blobs; `SharedVolumeMount` as a guest `FileSystem` (needs kernel-fs VFS hook coordination for non-leaf-lock RPC mutations) and SQLite + small-file unpack benchmark against local `ExtentFs` and NFS.

15. **M10 D5 & M11 (coarse):** NVIDIA userspace libraries as an `RVIM` layer beside the GPU device nodes; dirty extents streamed between workers during a live move with `VolumeSession` hand-off.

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
- **Warden `ExtentPool` slab size & `WarmPageCache` batching (`#187`):** `with_min_slab_pages(512)` (2 MiB slabs) to avoid `EMFILE`/KVM memslot exhaustion; 64-page contiguous `WarmPageCache` batching (`Ptrace` full-verify `772.39 ms` at `0097767` vs `473.67 ms` at `a3c0cf7`, two commits, so indicative only).
  - Settled by: `crates/rvisor-warden/BENCHMARKS.md` ("3-Column Cold-Start & Live 16 MiB Guest Snapshot / Lazy Pager Restore (`snapshot_runsc_bench`)").
  - Reopened if: Step 7 eager `Platform::map` bulk-mapping supersedes per-fault `WarmPageCache` batching.

### Open

- **Real AWS S3 `ListObjectVersions` vs `ListObjectsV2` + `CopyObject` + 24h Lifecycle pricing at `10^5`–`10^7` objects:** Settled by running Step 8 (`real_s3_gc_bench`) against versioned + unversioned AWS S3 buckets (`#139`, `#229`, `#533`).
- **Eager bulk `Platform::map` vs demand fault on warm-profile restore:** Settled by Step 7 comparing `snapshot_runsc_bench` full-16-MiB-verify against `runsc` in the same run (at `12bd780` `runsc`'s lazy full verify was `53–118 ms`).
- **Which storage tier counts as durable for manifest commit & volume `fsync` (M4/M9):** Local NVMe disk with async upload vs synchronous remote S3 upload. Settled by bare-metal NVMe `fsync`/`rename` vs real AWS S3 `PUT` latency measurements on rented hardware (`#139`, `#229`).
- **Live 3-column VFS storage & SQLite/NFS shared-volume performance (`native | runsc | rvisor`):** Settled by Step 3 (`storage_runsc_bench.rs`) and Step 14 (`M9 V7` SQLite rollback-journal + small-file unpack vs local `ExtentFs` and NFS).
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
- **A green tick at a pull request's head is not a green merge.** PR `#234` merged with CI green at its head after `[contract]` `#260` had added a field to `JobCreateRequest`; a test `#234` added built the struct without it, there was no textual conflict, and `main` stopped compiling until `#413`. Before merging: `git fetch`, read `git log <head>..origin/main`, and if `main` moved in a crate the pull request builds against (`rvisor-protocol` and `rvisor-blob` above all), merge `main` into the branch and wait for CI again.
- **Disk on the shared host.** `target/` is removed from worktrees with no running process when space is low (a release warden binary vanished between two commands); copy a binary you need out of `target/`, and remove worktrees you are done with. On the shared development host, dev builds use line-table debug info; `CARGO_PROFILE_DEV_DEBUG=2` restores full debug info for one command.
- **Booting a dynamic binary from an image before the warden's boot path uses the dynamic loader:** put a static busybox in the image at a path whose base name is `busybox` (it dispatches on `argv[0]`) and boot `/busybox sh -c 'exec /bin/bash ...'`.
- **Intermittent CI failures (not caused by storage crates unless noted):**
  - `rvisor-infra-membership::fenced_cloud_termination_atomic_across_rejoins_and_leader_failover`: timing flake observed on PR `#199` and PR `#234` on `Linux (x86_64)`; re-run the failed job.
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
  - The warden's boot path loading a dynamically linked first program: kernel draft PR `#430`. On a scratch merge of it with `main`, `rvisor-warden --platform systrap --image <image_id> --blob-dir <dir> -- /bin/bash -c '...'` (a pulled `ubuntu:24.04`) boots `bash` as init and `ls -l` is clean (reported on `#356` and on `#430`, with the `fs_mount.rs` conflict against `#273`'s boot-program cap). Seen at `0cf2e13` and not re-checked with `#430`: `df /` zeros, `ps` process names.
  - The `rvisor-kernel-fs` commit of the read-path branch (`ExtentImageSource::direct_reads()`), when its PR opens.
  - Step 4's `ExtentFs` overlay export accessor (branch `storage-overlay-export`), and step 7's bulk mapping on restore.
- **`control`:**
  - Issue `#161`: wire the worker's `SnapshotCommittedHook` to the registry's `/v1/families` and `/v1/profiles` (`#234` is on `main`; the rule "write or refresh every blob under a root before registering it" is in the issue); `JobKind::ImageBuild` execution onto `ImageBuildExecutor` after `#232`; `rvisor-infra-volume` roots into `LiveRootSource` for M9.
  - Issue `#402`: the log reporting stopped jobs' manifests and owner-recorded manifests as GC roots (storage answered there; no storage change needed if they come back as further `LiveJobRoot` rows).
  - The worker sending `UNREGISTER` to the pager at job exit (step 12).
- **`devex`:**
  - Issue `#356`: the stack command seeding an Ubuntu shell spec with `rvisor-image` (or `ingest_rootfs_tar` on the pinned fixture tarball, not `ingest_dir` on an unpacked tree, which records the unpacking user as owner of every file).

### Owner / Orchestrator — Rented hardware & AWS S3 (Issues `#139` & `#229`)

1. **Real AWS S3 buckets (`#139`, `#229`): harness on `main` (PR `#354`), AWS column not run yet; the run is requested in issue `#533`.**
   - Everything needed is in `crates/rvisor-infra-registry/BENCHMARKS.md`, "Running the AWS column": one unattended command block, the IAM policy, the lifecycle rule, request counts and runtime per scale, and the purge for an interrupted run.
   - From the owner: one bucket with Versioning `Enabled` and one that never had versioning, both with a 1-day lifecycle expiry on prefix `rvisor-bench/` (required from `RVISOR_S3_BENCH_OBJECTS=100000` up); credentials limited to those two buckets (`s3:PutObject`, `s3:GetObject`, `s3:DeleteObject`, `s3:DeleteObjectVersion`, `s3:ListBucket`, `s3:ListBucketVersions`) that stay valid for the whole run; `rustc 1.100.0`, `gcc`, Docker optional (rustfs column).
   - Requests per run: 5,366 at `1000` and 144,845 at `100000` (measured on rustfs), 1,412,855 at `1000000` (formula, not measured). The harness makes no bucket-admin or IAM calls and writes only under `rvisor-bench/<random hex>/`.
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
