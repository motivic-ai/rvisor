# Storage Swath Handover Roadmap

Base commit on `main`: `8416dcc` (2026-11-29, third storage lead). Swath crates: `rvisor-blob`, `rvisor-ring`, `rvisor-image`, `rvisor-worker-pager`, `rvisor-infra-registry`, `rvisor-infra-volume`, `rvisor-warden-volume`.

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

Third storage lead, from 2026-11-29 19:50Z. The target every swath is working to is issue `#356`: `rvisor shell`, an interactive shell in a stock Ubuntu image.

Merged since the last hand-over: `#234` (durable `FamilyRegistry`, family/profile HTTP with `DELETE`, `ProfileRecordingBlobStore`), `#392` (`rvisor-image` binary and `ingest_rootfs_tar`), `#413` (compile fix after `#234` met `[contract]` `#260`; see Traps), `#416` (pager: per-job cache bound `max_job_bytes`), `#232` (`ImageOverlay` + `ImageBuildExecutor`, five review rounds), `#354` (real-S3-ready registry GC bench: per-API request counters, `DeleteObjects` and prefix purge confined to the store prefix, session tokens), `#491` (the `rvisor` column of the storage guest workload bench), `#372` (`fcntl` POSIX and OFD record locks + `flock`, with a sandbox-wide cap of 16,384 lock records; written by storage, merged by the kernel lead), `#273` (an `RVIM` image as the sandbox's `/`: `RvimExtentImageSource` into the warden's `RootSource::Image`, `rvisor-warden --image <blob-id-hex> --blob-dir <dir>`, a boot program over 256 MiB refused; merged by the kernel lead), `#505` (pager: a job that takes `LOCK_EX` on a cache-file descriptor it was handed can no longer stall every other job's resolve of that blob, since a resolve never waits for the lock and an unlocked hand-out is recorded so eviction skips it; failed resolves leave no metadata or manifest behind; the warm path opens outside the state lock with a generation re-check: 2.7x-5.6x more direct resolve calls per second with 2 to 32 callers, single-threaded unchanged within the spread), `#455` (registry: a lapsed lease is refused and a new registration is closure-checked; `DELETE /v1/families/<id>/base_image`; stat errors fail closed; a failed family GC run answers 500).

1. **PR `#475` (`storage-image-ingest-hardening`, `[storage]`):** ingest no longer recurses over tree depth (a 6,000-deep tree overflowed the stack); at ingest, names are capped at 255 bytes and each tar entry path and symlink target at 4,095 (measured on what a whiteout names, and refused before the path is split); `ImageIndex::validate` requires a tree with every inode reachable and does not cap depth (a guest can build a tree deeper than `PATH_MAX`, and every walker is iterative); OCI layout import selects the platform. Draft. The first review requested changes (whiteouts measured with their `.wh.` prefix; a path split into components before being measured; a path cap in `validate` that would have refused deep trees a guest can build); fixed at head `1702a5e`. Left: the reviewer's re-check, mark ready, merge.
2. **Branch `storage-image-read-path` (written on `#273`'s branch, pushed at `7663f53`; being moved onto `main` now that `#273` is in, then opened as `[storage][kernel]`):** the guest's first read from an image. Profile: re-reads were page-cache hits; the cost was page-in, 58-85 us per 64 KiB window, of which 44-61 us is the host faulting in fresh pool frames for a second, per-sandbox copy of every page, and 12-21 us the blob read (open, `fstat`, a fresh `Vec`, `pread`, close). Changes: `BlobStore::get_range_into` and an open-descriptor cache in `LocalDirStore` (storage); an off-by-default `ExtentImageSource::direct_reads()` in `rvisor-kernel-fs` (its own commit for the kernel lead) so `read`/`pread` of an unmodified base file on a local store go from the image extents straight into the caller's buffer; `mmap` still pages in. Same-session, six interleaved passes, systrap: first 4 MiB pass 7.4-10.0 ms before, 1.0-1.7 ms after, `runsc` 1.9-6.2 ms; a repeated 4 KiB `pread` is 0.5-1.5 us slower than a page-cache hit and still below `runsc`. Record in `crates/rvisor-warden/BENCHMARKS.md` on the branch.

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
   - Left after `#491`: the re-run with `main`'s warden and the lock cells filled is draft PR `#545` (lock cells run on the warden's tmpfs, so they are labelled not like-for-like); then like-for-like write and volume cells, which need a disk-backed overlay or a volume mount in the warden (neither exists).

4. **Overlay export and FILESYSTEM snapshot for image-rooted sandboxes.**
   - Goal: `ExtentFs` overlay (copy-ups, metadata patches, whiteouts) -> `rvisor_image` overlay commit -> a new `RVIM` reusing untouched extents; `snapshot_live` of an image-rooted sandbox records it under `SnapshotParts::FILESYSTEM` and restores it, instead of refusing.
   - Touches: `crates/rvisor-warden/src/{rootfs,snapshot}.rs`, `crates/rvisor-kernel-fs/src/extentfs.rs` (export accessor, kernel review; the warden creates `/run`, `/run/rvisor` and the mount points inside the overlay and the export must skip them), `crates/rvisor-image/src/overlay.rs`.
   - Done when: `cargo test -p rvisor-warden --test rootfs_extentfs_seam` proves a 4 KiB write in a 16 MiB file commits a new image that shares every other extent's blob with the base, and a snapshot/restore of an image-rooted guest sees its written file.
   - Being started on branch `storage-overlay-export` (not pushed yet; the export function, its tests and benchmark; wiring it into `snapshot_live` waits on the kernel's capture of open files and on the manifest's FILESYSTEM part). Size: `medium`. Before a guest drives the overlay, fix the `#232` follow-up that a small write inside one large buffered write copies the rest of the buffer (64 MiB + 1,000 sequential 4 KiB patches took about a minute).

5. **The image through the registry and the pager, not a local directory.**
   - Goal: the worker resolves a spec's image through `PagerClientBlobStore` (lazy fetch from the object store, the hot-set profile from a previous boot prefetched), so a second worker can start a sandbox from an image it has never seen; image name -> spec digest kept by the control plane rather than printed by a command.
   - Done when: an end-to-end test starts an Ubuntu sandbox on a worker with an empty cache from an S3-compatible store, and the cold-start cost with and without the recorded profile is in `crates/rvisor-worker-pager/BENCHMARKS.md` beside `runsc`'s start from a local root.
   - Being started on branch `storage-image-via-pager` (not pushed yet; a warden flag for the pager's ring socket, a boot through the pager from a mock S3 store, the working-set profile on a real image boot, and the cold-start columns). Depends on control for the rest (`#161`, `#469`: the worker registering jobs with the pager; who maps an image name to a spec). Size: `medium`.

6. **Cut the guest's first-read path from an image** (branch `storage-image-read-path`, see In flight): `#491` measured the in-guest read of a 4 MiB file from the image at 2.6x-4.1x `runsc`'s. Done on the branch: the descriptor cache in `LocalDirStore`, `BlobStore::get_range_into`, and `direct_reads()`; its guest benchmark already meets the "done when" there. Left: land it (the kernel lead reviews the `rvisor-kernel-fs` commit); `mmap` of image files still pages in; non-local stores (`PagerClientBlobStore`) keep the per-sandbox page cache.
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

11. **HTTP/1.1 keep-alive + TLS session reuse in `RustlsHttpTransport`** (`Connection: close` costs `+397–524 us/req` in `real_s3_gc_bench`). Done when the bench's reused-connection delta is below `100 us/req`. Size: `small`–`medium`.

12. **Pager follow-ups** (from `#416` and `#505`): the worker registers and unregisters jobs with the pager and sets `--max-cache-bytes` / `--max-job-bytes` (issue `#469`; until then nothing ends a charge); a file is charged at full length once resolved, so a lazy restore of a snapshot larger than the bound is refused, which needs a different accounting if large sparse restores matter; a per-tenant bound; the external-bucket cache (`<cache_dir>/ext/<tenant>/`) is outside the budget and nothing evicts from it; a process running under the pager's uid can stall the pager for up to 45 s with a file lease (a write lease blocks even read-only opens, including the eviction probe under the state lock; the cheap fix is `O_NONBLOCK` on every cache-file open, the real one a separate uid for wardens; branch `storage-pager-open-hardening`, being started, also takes the quarantine unlink outside the state lock and the manifest refetch on every failed resolve); a failed cold resolve still charges the job.

13. **`rvisor-image` follow-ups:** extended attributes (file capabilities) are not in `RVIM`, so a `setcap` binary loses them; `import` has none of the pull path's byte and entry budgets; no total inode budget across layers; streaming `ADD` extraction with budgets, and a named `ADD` archive silently replaced by a later source writing the same path; a small write inside one large buffered overlay write copies the rest of the buffer; builder-stage `RUN` steps re-run on every build when a step store is used; `WORKDIR` owner ignores `USER`; the default test suite no longer guards overlay patch scaling (only the ignored bench does).

13a. **Registry follow-ups** (from `#455`): the closure trace on every new registration is unmeasured (an 8 GiB memory part is about 16.6k index reads; a tombstone of recently lapsed ids would restrict it to revivals); `rvisor-blob`'s arena `exists()` calls should fail closed; pinning a live leased snapshot checks only the root.

14. **M8 U6/U8 & M9 V2/V4/V7:** signed warden builds as capped blobs and schema-epoch upgrade registration; `SharedVolumeMount` as a guest `FileSystem`, volume roots into `LiveRootSource`, extent compaction, SQLite + small-file unpack against local `ExtentFs` and NFS. Depends on: kernel M8 U1/U3 and the warden VFS (on `main`). Size: `large`.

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
