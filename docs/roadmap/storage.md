# Storage Swath Roadmap

Base commit on `main`: `c0f5e1fd` (2026-11-30). Swath crates: `rvisor-blob`, `rvisor-ring`, `rvisor-image`, `rvisor-worker-pager`, `rvisor-infra-registry`, `rvisor-infra-volume`, `rvisor-warden-volume`.

---

## State on `main`

- **`rvisor-blob` (B0, P1a, P1b, `#100`, `#176`, `#189`, `#484`, `#533`, `#688`):** `#![forbid(unsafe_code)]`; `Sha256Leaf` (`rotary-sha256` + `sha2`), per-leaf LZ4 `RVFB`, `IndexEnvelope` (`RVIX`), `ColdBootSpec`, `LocalDirStore` with 256-stripe `flock-open` cross-process atomic conditional delete (`#572`, closed `#484`) and generation-guarded descriptor cache (`#551`), `BlobStore::get_range_into`, `MemoryStore`, `TieredStore`, pure-Rust SigV4 `S3Store` with `RustlsHttpTransport` HTTP/1.1 keep-alive connection pooling + `rustls` TLS session resumption (`#599`), bounded transient error retry with exponential backoff and jitter (`#663`), server-side `CopyObject`, versioning/`?lifecycle`, `ExternalRangeStore`, `MockS3Server`, `SnapshotParts`, CoW `ExtentTree` (`RVET`), `SnapshotManifest` (`RVMF`), `FamilyOverlayStore`, `FamilyArenaStore`, NVMe durability microbench (`#647`), and cross-region blob replication groups (`ReplicationTopology`, `ReplicatedRegionStore`, bounded deduplicated async worker pool, dependency-ordered `enqueue_closure`, instant blackout fencing, verified raw+`RVFB` eager cross-region fetch, `#698`, closed `#688`).
  - Verify: `cargo test -p rvisor-blob` -> exit 0 (`lib`, `acceptance_b0`, `local_dir_atomic_delete`, `p1a_comprehensive`, `p1b_s3_and_tiered`, `replication_groups`, `s3_retry`, `snapshot_delta`; `format_bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1`, `cargo bench -p rvisor-blob --bench http_keepalive`, and `cargo bench -p rvisor-blob --bench nvme_durability` (`crates/rvisor-blob/BENCHMARKS.md`).
- **`rvisor-ring` (P3, M6 T5 NIC seam, PR `#43`):** `unsafe`-allowlisted (`#![deny(unsafe_op_in_unsafe_fn)]`), 100% safe public API; SPSC/MPSC shared-memory rings, Dekker-ordered `eventfd` + adaptive spin, `SCM_RIGHTS` + `SO_PEERCRED`, `MemfdRegion::read_at_private`, standby attach/`drain_unconsumed_from`/`NicFrameMeta`.
  - Verify: `cargo test -p rvisor-ring` -> exit 0 (`bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-ring --test bench -- --ignored --nocapture --test-threads=1` (`crates/rvisor-ring/BENCHMARKS.md`).
- **`rvisor-image` (F4, `#99`, `#107`, `#190`, `#202`, `#232`, `#392`, `#475`, `#600`, `#614`, `#668`):** `#![forbid(unsafe_code)]`; `RVIM` image-local format (`ImageInodeId(1..=N)`), iterative `ImageReader` and tree-shaped `ImageIndex::validate`, `ingest_*` with `PATH_MAX`/`NAME_MAX` caps, OCI multi-platform selection, streaming byte/entry/cross-layer inode budgets (`#668`), zero-copy `PatchSet<'a>` + single-pass O(N+M) `splice_extents` (`#600`), `WORKDIR` honoring `USER`, GC-closure-safe `step_build_index_id`, bounded streaming `ADD` extraction (`#614`), `Dockerfile` + `.dockerignore` parser, hardened HTTPS OCI Distribution v1.1 pull (`OciRegistryClient`), `BuildPlan`, `StepCacheKey`, `BuildIndex` (`RVBI`), canonical `ImageBuildSpec` (`RVBS`), 3-column (`native | runsc | rvisor`) VFS storage comparator (`tests/storage_runsc_bench.rs`), and the `rvisor-image` CLI (`pull`, `import`, `spec`, `inspect`, `ls`).
  - Verify: `cargo test -p rvisor-image` -> exit 0 (`storage_runsc_bench` ignored by default).
  - Bench: `RVISOR_WARDEN_BIN=target/release/rvisor-warden cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1` (`crates/rvisor-image/BENCHMARKS.md`).
- **`rvisor-worker-pager` (P2, P5, P6, V8 relay, `#100`, `#177`, `#574`, `#582`, `#679`):** `#![forbid(unsafe_code)]`; `RVPG` ring IPC (`PagerDaemon`, `PagerClient`, `PagerAdminClient`, `run_pager_main`), `0o600` admin socket, `SocketVolumeRelayBackend`, CRC-32 `.pres` sparse cache, `VerifyMode::{Eager, Lazy, SkipTrusted}`, `O_NONBLOCK` cache opens, lock-safe lease-stall detachment & quarantine, exact per-job charging, orphan cleanup, per-job failed-resolve rate limiter (`#574`), `PutMemfd`, `ExternalCache`, `PeerRegistry`, tenant-isolated `BlobProfile` (`RVBP`) + `HotSetHintIndex` (`RVHS`), `PagerClientBlobStore`, `PagerCacheBlobStore`, cross-host profile prefetch regression suite & remote S3/multi-VM harness (`#679`), and `rvisor-warden --pager-socket --job-id` with `RECORD`/`SAVE`/`PREFETCH` (`#582`).
  - Verify: `cargo test -p rvisor-worker-pager` -> exit 0 (`bench`, `delta_profile_bench`, and env-gated remote multi-VM harness ignored by default).
  - Bench: `cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1` and `--test delta_profile_bench -- --ignored --nocapture --test-threads=1` (`crates/rvisor-worker-pager/BENCHMARKS.md`).
- **`rvisor-infra-registry` (C7, U6/U8, `#62`/`#74`/`#125`/`#189`, `#100`, `#463`, `#533`, `#586`, `#604`, `#699`):** `#![forbid(unsafe_code)]`; durable checksummed `ManifestRegistry`, U6/U8 `/v1/builds` and `/v1/templates/<name>/{upgrade,pin}` + `?min_epoch=&max_epoch=` HTTP routes (`#699`), `ShardLogLiveRootSource`, `LogClientLiveRootSource`, `DataServiceLiveRootSource` over `RVDT BlobRoots` + `--data-addr` (`#586`, closed `#463`), fail-closed `try_exists()?` + family-arena-isolated incremental `verified_index_cache` (`#604`, 450.2x speedup on 10k-leaf deltas), stripe-serialized reservation + fail-closed `GarbageCollector` (versioned S3 default, verified at 100k objects on real AWS S3 in `#533`), `StagingGarbageCollector`, `FamilyRegistry`, `FamilyCollector`, and 3-column MockS3/rustfs/AWS S3 GC comparator (`tests/real_s3_gc_bench.rs`).
  - Verify: `cargo test -p rvisor-infra-registry` -> exit 0 (`gc_bench`, `fork_tree_gc_bench`, `real_s3_gc_bench` ignored by default).
  - Bench: `cargo bench -p rvisor-infra-registry --bench registration_closure` and `cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1` (`crates/rvisor-infra-registry/BENCHMARKS.md`).
- **`rvisor-infra-volume` (V1–V6, V7, C1 `RaftVolumeLog`, M11, `#110`/`#178`, `#621`, `#672`, `#677`, `#686`):** `#![forbid(unsafe_code)]`; `VolumeLog` + `LocalWalVolumeLog` + `RaftVolumeLog`, `RVVM` server/client/CLI, 2-level CoW `VolumeTreeNode`, file/dir leases with recall-only `BinaryHeap` expiry (`#178`), POSIX/OFD byte-range locks + handover, snapshots, lazy bucket import/export, quotas, `OwnershipMap`, paginated `QueryAllGcRoots` RPC + iterative conditional `VolumeCompactor` (`#621`, 12.15x read speedup), V7 workload comparator (`#672`), 3-node `RaftVolumeLog` leader-failover tests & multi-VM harness (`#677`), and M11 live-move `VolumeSession` hand-off/clone/recall tests (`#686`).
  - Verify: `cargo test -p rvisor-infra-volume` -> exit 0 (`lease_eval_bench` and multi-VM harness ignored by default).
  - Bench: `cargo bench -p rvisor-infra-volume --bench extent_compaction` and `cargo test --release -p rvisor-infra-volume --test v7_volume_bench -- --ignored --nocapture --test-threads=1` (`crates/rvisor-infra-volume/BENCHMARKS.md`).
- **`rvisor-warden-volume` (V2, V3, V8 relay, PR `#81`):** `#![forbid(unsafe_code)]`; `SharedVolumeMount` over `RingVolumeTransport` / `RelayVolumeTransport`, `VolumeSession`, 4 KiB dirty overlay, local Exclusive-lease byte-range locks, `SharedMmapRefused`, V3 dir-lease batching, `VolumeMountSnapshot`.
  - Verify: `cargo test -p rvisor-warden-volume` -> exit 0 (`bench` ignored by default).
  - Bench: `cargo test --release -p rvisor-warden-volume --test bench -- --ignored --nocapture --test-threads=1` (`crates/rvisor-warden-volume/BENCHMARKS.md`).
- **Warden & `rvisor-bench` storage seams on `main` (`#187`, `#230`, `#236`, `#273`, `#551`, `#555`, `#582`):** `ExtentImageSource::direct_reads()` (`1.0-1.7 ms` warm 4 MiB in-guest read vs `runsc` `1.9-6.2 ms`, `#551`, closed `#556`), `rvisor-warden --pager-socket --job-id` (`#582`), live x86-64/arm64 STW snapshot & lazy pager restore (`#187`), and `--snapshot-roundtrip` (`#236`).

---

## In Flight

1. **PR `#617` (`storage-pager-external-budget`, `[storage]`, Trunk MQ `IN_PROGRESS`):** `ExternalCache` global (`--max-ext-cache-bytes`) and per-tenant (`--max-ext-tenant-bytes`) budgets, lock-aware LRU eviction, concurrent reservation accounting, and `O_NONBLOCK` lease hardening.
2. **PR `#712` (`storage-pager-peer-stream`, `[storage]`, Trunk MQ `QUEUED`):** M11 cross-worker dirty-extent streaming (`PeerStreamServer` / `PeerStreamClient`, `RVPM` v1, constant-time `PeerTransferToken`, `256 KiB` uncached streaming + CRC-32; loopback `--release` `502.6 MiB/s` 4K pre-copy, `518.6 MiB/s` 256K pre-copy, `2.42 ms` 1 MiB stop-and-copy).
3. **PR `#717` (`storage-warden-volume-vfs`, `[storage]`, draft, Round-2 review running):** M9 V2 `VolumeFs` guest `rvisor_kernel_fs::Filesystem` adapter + `VolumeFsRegistry` over `SharedVolumeMount` (`VOLUME_FILE_KIND = CUSTOM_BASE + 20`, atomic `write_append`, per-inode I/O serialization, zero kernel edits; non-blocking `[to:kernel]` `#719` opened for optional lock-free fallible `FsBacking` hooks).
4. **PR `#727` (`storage-warden-build-signing`, `[storage]`, draft, fixing Round-1 review finding):** M8 U6 signed warden build packaging, Ed25519 manifest verification, and chunked reassembly (`RVWB` v1 inside `IndexKind::BuildIndex`, workspace `ring 0.17`). Round-1 review caught `IndexEnvelope::refs` duplicate/reordering malleability; fix enforces canonical first-seen `refs` equality.
5. **PR `#583` (`storage-overlay-export`, `[storage][kernel]`, `#619`):** `ExtentFs::overlay_changes`, `rootfs.rs` delta export, and in-place `rvisor-image::commit_image_delta` (`2.8x-4.2x` faster than replay). Needs mechanical merge of `crates/rvisor-kernel-fs/src/extentfs.rs` with newly merged `#551`, then hand-off to kernel lead for `/trunk merge`.

---

## Next Phase Roadmap (Ordered)

### Phase A — Finish Active PRs & `#356` End-to-End Target

1. **Land in-flight PRs `#717`, `#727`, and `#583` (`#619`):**
   - Complete Round-2 review & `/trunk merge` on `#717` (`VolumeFs`) and `#727` (`RVWB` signed warden builds).
   - Resolve `#583`'s `extentfs.rs` conflict against `#551`, verify `rvisor-image` + `rvisor-kernel-fs` + `rvisor-warden --test rootfs_overlay_export`, and hand off to kernel on `#619`.
   - Done when: `#617`, `#712`, `#717`, `#727`, and `#583` are all merged on `main` with worktrees/branches cleaned up.
2. **Committed Ubuntu `bash` init boot test (`#356`):**
   - Depends on: kernel PR `#430` (`kernel-ubuntu-userland`) merging on `main`.
   - Goal: committed test booting `rvisor-warden --image <ubuntu> --blob-dir <dir> -- /bin/bash -c 'cat /etc/os-release'` using `cargo xtask fixtures --ubuntu`, verifying exit 0 and expected output (both local `--blob-dir` and `--pager-socket`).
   - Verify: `cargo xtask fixtures --ubuntu && cargo test -p rvisor-warden --test rootfs_extentfs_seam`.

### Phase B — Production Storage Gaps & 2026-11-30 Architecture Alignment

3. **M9/C7: Wire `VolumeServiceLiveRootSource` + `--volume-addr` into `rvisor-infra-registry` (Unblocked now — `#586` and `#621` are both on `main`):**
   - Goal: implement `VolumeServiceLiveRootSource` backed by `rvisor_infra_volume::VolumeClient::query_all_gc_roots` with repeatable `--volume-addr` and `--max-volume-roots` flags in `rvisor-infra-registry`, wired into `CompositeLiveRootSource` for both `GarbageCollector` and `FamilyCollector`.
   - Fail-closed behavior: any unreachable volume service or truncated root page aborts mark/sweep (`MarkAborted`) rather than deleting live volume tree nodes or unflushed tails.
   - Verify: `cargo test -p rvisor-infra-registry --test volume_roots_seam` (end-to-end live `VolumeServer` + `GarbageCollector` + `FamilyCollector` protecting active volume extents, snapshots, and unflushed tails while sweeping orphaned blobs).
4. **M4/P2: Main `PagerCache` per-tenant cache bound (`max_tenant_bytes`) + sparse-restore accounting (Unblocked now — `#574` on `main`, `#617` landing):**
   - Goal: add `max_tenant_bytes: Option<u64>` (`--max-tenant-bytes`) and job-to-tenant registration to `PagerCache` and `PagerDaemon`. Charge each distinct `(BlobId, generation)` once per tenant across all active jobs of that tenant (so warm pools of identical sandboxes share cache files on disk without double-charging while distinct blobs remain strictly bounded per tenant, retaining unlinked-FD charges until the last holding job calls `release_job`). Add optional unit-level sparse-restore accounting mode (`present_units` vs full-blob charge) evaluated against large sparse restores.
   - Verify: `cargo test -p rvisor-worker-pager --test tenant_cache_bound`.
5. **M5/M12: S3 delete-marker lifecycle hygiene + multi-region replication HTTP/CLI & planned region-evacuation blob pass:**
   - **S3 lifecycle helper (`#533` follow-up):** `#533` showed `ListObjectVersions` running `2.41x` slower than `ListObjectsV2` on AWS S3 under 10% overwrite + 10% delete-marker churn (`17.17 s` vs `7.13 s` at 100k objects). Add a versioned-bucket lifecycle helper in `rvisor-blob` (`install_versioned_gc_lifecycle` configuring `ExpiredObjectDeleteMarker = true` and `NoncurrentVersionExpiration`) with unit & `MockS3Server` tests so `ListObjectVersions` stays flat at `10^6–10^7` objects.
   - **Multi-region replication & evacuation (`rvisor-infra-registry` + `rvisor-blob`):** Build on `#698` (`ReplicationTopology` / `ReplicatedRegionStore`) to expose replication-group status & region blackout fencing (`GET /v1/replication/status`, `POST /v1/regions/<id>/state` for `Healthy`/`Degraded`/`Blackout`/`Recovering`) and a repeatable closure-copy evacuation pass (`evacuate_region_blobs` with sweep-pause guard that walks all live roots' `IndexEnvelope` closures until a pass copies zero new blobs, proving the storage postcondition of planned region evacuation).
   - Verify: `cargo test -p rvisor-blob` and `cargo test -p rvisor-infra-registry --test region_evacuation`.
6. **M8 U5/U6/U8: Signed `vN` warden build delivery + worker side-by-side (`SCM_RIGHTS`) / pager restart continuity:**
   - Wire `#727`'s `RVWB` + Ed25519 manifest verification into `rvisor-infra-registry` `/v1/builds` (`#699`) and a pager/worker build-fetch helper supporting monotonic `vN` build versions and `WardenBuildTrustStore` key rotation.
   - Add protocol version `N` / `N-1` negotiation regression tests across `RVPG` (pager), `RVVM` (volume), and `RVPM` (peer stream).
   - Add a pager live-restart + re-registration continuity test confirming mapped blob FDs and `redeclare_pins` survive both pager restart and worker side-by-side `AF_UNIX`/`SCM_RIGHTS` handover with zero guest fault interruption.
   - Verify: `cargo test -p rvisor-infra-registry -p rvisor-worker-pager -p rvisor-infra-volume`.
7. **M5/M8/M9 Security: `rvisor-infra-svid` mTLS 1.3 transport for internal storage links:**
   - Depends on: `control` swath implementing X.509-SVID issuance, verification, and `rustls` mTLS 1.3 config builders in `rvisor-infra-svid` (currently a stub crate on `main` from `#685`).
   - Goal: add optional mTLS 1.3 transport (verified X.509-SVID URI SAN peer authorization + zero-downtime cert reload) to `rvisor-infra-volume` (`RVVM`), `rvisor-infra-registry` HTTP/replication endpoints, and `rvisor-worker-pager` `PeerStreamServer`/`PeerStreamClient` (`RVPM`).
   - Verify: mTLS handshake, peer-SVID authorization rejection, and live cert-rotation integration tests per crate.
8. **M2/M10: `RVIM` extended attributes (`security.capability`) + NVIDIA userspace library `RVIM` layer helper (D5):**
   - Add bounded, backward-compatible extended attributes (`xattrs`) to `RVIM` format, `ingest_*`, overlay delta commit (`#583`), and `ImageReader` (keeping v1 `RVIM` readable with zero migration break).
   - Add a deterministic `ingest_gpu_userspace_layer` helper + test producing a reusable `RVIM` layer of NVIDIA userspace `.so` / tool binaries beside GPU device nodes (M10 D5).
   - Verify: `cargo test -p rvisor-image --test xattrs_and_gpu_layer`.
9. **M9 V2/V4/V7: Guest-VFS `VolumeFs` SQLite + small-file unpack benchmark & kernel `#719` follow-up:**
   - Once `#717` merges, run and record a committed guest-VFS SQLite rollback-journal + small-file unpack benchmark comparing `ExtentFs` vs `VolumeFs` (`SharedVolumeMount`) in `crates/rvisor-warden-volume/BENCHMARKS.md`.
   - Adopt optional fallible lock-free `FsBacking` mutation hooks in `rvisor-warden-volume/src/vfs.rs` once kernel lands `#719` (eliminating `DentryRow` write-lock-across-RPC and phantom-dentry limitations).
10. **Rented Hardware Benchmarks (`#139` / `#229` — harnesses already on `main` via `#647`, `#677`, `#679`):**
    - File a single concise `[to:orchestrator]` hardware request with exact unattended one-command blocks for:
      - **1x local NVMe Linux VM (~10 min):** `cargo bench -p rvisor-blob --bench nvme_durability` + `format_bench` (settle local-NVMe `fsync`/`rename` vs remote S3 commit durability for M4/M9).
      - **1x native `arm64` Linux VM (~15 min):** `format_bench` + `rvisor-worker-pager --test bench` (measure `rotary-sha256` NEON/SHA2 and `VerifyMode::Eager` vs `Lazy` on native arm64).
      - **Optional 3x small Linux VMs on real VPC (~15 min):** `rvisor-infra-volume` 3-node `RaftVolumeLog` failover (`#677`) + `rvisor-worker-pager` cross-host profile prefetch (`#679`).
    - Record all verbatim outputs in the owning crates' `BENCHMARKS.md` files.
11. **Cross-swath tracking (waiting on kernel/control):**
    - **Step 4b (`#583` follow-up):** wire `rootfs.rs` overlay export into `RunningSandbox::snapshot_live` (`SnapshotParts::FILESYSTEM`) once kernel captures open-file descriptors and enables image-rooted live snapshots.
    - **Step 7 (M3 restore perf vs `runsc`):** bulk-map preloaded/profiled extents on restore with kernel to bring full-16-MiB verify below `runsc` in all 3 runs (`crates/rvisor-warden/tests/snapshot_runsc_bench.rs`).
    - **Step 9 (`#402`):** add registry GC survival test for stopped-job & owner-recorded snapshot roots once control's request log reports them as `LiveJobRoot` rows.
    - **Step 10 (`JobKind::ImageBuild`):** connect `ImageBuildExecutor` to a live warden `StepRunner` and worker->registry registration (`#161`, `#210`) once `#583` and control's image-build dispatch land.

---

## Decisions

### Settled

- **Blob hash, leaf size, cap, compression, fetch unit:** `HashAlgorithm::Sha256Leaf` (`rotary-sha256` + `sha2`), `DEFAULT_LEAF_SIZE = 64 KiB`, `DEFAULT_BLOB_CAP = 8 MiB`, per-leaf `lz4_flex` (`RVFB`) with raw passthrough, `DEFAULT_FETCH_UNIT = 256 KiB` (`crates/rvisor-blob/BENCHMARKS.md`).
- **LocalDirStore cross-process conditional delete (`#484`, `#572`):** 256-stripe `flock-open` lock files (`std::fs::File::lock()`, `#![forbid(unsafe_code)]`, 0 persistent FDs), within ~1–3 us/op of unsafe in-process mutex (`55.4 us/put` 1T, `53.6 us/put` 8T, `19.0 us/del`; `crates/rvisor-blob/BENCHMARKS.md`).
- **HTTP/1.1 keep-alive + TLS session reuse (`#599`):** `ConnPool` (8/host, 32 total, 30 s TTL) + `rustls` `Resumption::in_memory_sessions(256)` in `RustlsHttpTransport`: `HEAD` `548.75 -> 109.18 us/req` (**5.03x**, `+23.4 us` vs HTTP keep-alive), `GET 64 KiB` `556.72 -> 166.81 us/req` (**3.34x**, `+62.4 us` vs HTTP keep-alive; `crates/rvisor-blob/BENCHMARKS.md`).
- **Global GC vs staging-tier GC on real AWS S3 (`#62` / `#139` / `#533`, settled at 100k objects in `us-east-1`):** `GarbageCollector` (grace period + versioned `DELETE ?versionId=`) stays the production default for versioned S3 (`2.05 s` / `309 req` vs `S3StagingTier` P1 `9.85 s` / `1,215 req` [4.81x slower] + P2 `6.23 s` / `1,215 req` [7.85x slower combined] and zero billed `CopyObject` calls; `crates/rvisor-infra-registry/BENCHMARKS.md`). Pair with bucket lifecycle cleanup of expired delete markers & noncurrent versions so `ListObjectVersions` stays flat (`2.41x` slower than `ListObjectsV2` under 10% overwrite + 10% delete-marker churn without lifecycle expiry). Use `S3StagingTier` (`CopyObject`, lazy-del) for unversioned S3 opt-in and `LocalStagingTier` for unversioned POSIX.
- **Registration closure verification (`#604`):** Family-arena-isolated incremental `verified_index_cache` enabled by default (`37.52 ms` / 10,161 GETs -> `0.08 ms` / 13 GETs on 10k-leaf deltas, **450.2x** faster; `crates/rvisor-infra-registry/BENCHMARKS.md`).
- **Ring wakeup & FD passing (`#43`):** Adaptive spin (`DEFAULT_SPIN_ITERS = 1024`) before Dekker-ordered `eventfd` (~90x lower p50 RTT); keep `SCM_RIGHTS` off per-page/per-packet hot paths (`crates/rvisor-ring/BENCHMARKS.md`).
- **Pager range verification & image boot (`#582`):** `VerifyMode::Eager` default; `DEFAULT_FETCH_UNIT = 256 KiB` confirmed (warm pager `27.5–40.6 ms` vs `runsc` `62.4–101.5 ms`; cold+profile `301.8–320.0 ms` vs cold demand `819.8–910.3 ms`, **2.72x–2.84x** speedup; `crates/rvisor-worker-pager/BENCHMARKS.md`).
- **Delta snapshots, `BlobProfile`, `HotSetHintIndex`, `FamilyArenaStore` (`#100`):** CoW 64-way `ExtentTree` (`0.17–0.26 ms` warm restore depth-invariant), tenant-isolated `BlobProfile` (`7.74x` cold S3 speedup), `HotSetHintIndex` (`60.6x` cold S3 speedup), and prefix-deletable `FamilyArenaStore` (`crates/rvisor-worker-pager/BENCHMARKS.md`, `crates/rvisor-infra-registry/BENCHMARKS.md`).
- **Cross-region blob replication groups (`#688`, `#698`):** Optional named replication groups with async background replication and blackout peer recovery; ungrouped regions do eager on-demand cross-region fetch only.
- **Image read path & overlay scaling (`#551`, `#600`, `#583`):** `BlobStore::get_range_into` + `LocalDirStore` fd cache + `ExtentImageSource::direct_reads()` (`7.4–10.0 ms -> 1.0–1.7 ms` vs `runsc` `1.9–6.2 ms`, `#551`); zero-copy `PatchSet<'a>` + single-pass `splice_extents` (`~60 s -> 82.1 ms` on 64 MiB + 1k patches, `#600`); in-place `commit_image_delta` (`2.8x–4.2x` faster than replay, `#583`).
- **Shared-volume lease engine & compaction (`#110`, `#178`, `#621`):** Retain `rvisor-infra-volume`'s native integer-keyed lease engine + recall-only `BinaryHeap` expiry (`2.0x–63x` faster than `rvisor-lease` adapter); iterative conditional `VolumeCompactor` (`5.76 ms -> 0.47 ms`, **12.15x** sequential read speedup; `crates/rvisor-infra-volume/BENCHMARKS.md`).

### Still Open (Pending Hardware or Cross-Swath Milestones)

- **Local NVMe `fsync`/`rename` vs synchronous remote S3 commit durability (M4/M9):** Settled by Phase B step 10 rented NVMe VM run (`#647` harness ready on `main`).
- **Native `arm64` `VerifyMode::Eager` vs `Lazy` and `rotary-sha256` NEON/SHA2:** Settled by Phase B step 10 rented arm64 VM run.
- **Eager bulk `Platform::map` vs demand fault on warm-profile restore (M3 Step 7):** Pending kernel bulk mapping on restore.
- **Same-host fork child start latency on large dirty heaps (peer frozen-extent handoff vs hash+upload):** Pending non-nested KVM bare-metal run (`#229`).
- **Concurrent writers inside one 4 KiB shared-volume extent (last-publish-wins vs client rebase on stale extent version):** Revisit during M9 V2/V4 workload testing (`#717`).

---

## Traps & Operational Rules

- **Merge queue:** `main` uses **Trunk Merge Queue** (`#734`). Queue ready, reviewed, green swath PRs via `gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"`. Never use `[skip ci]`, `gh pr merge`, or GitHub `merge-async`.
- **Backticks in double quotes:** Always use `--body-file` or a single-quoted heredoc (`<<'EOF'`); never put backticks inside double-quoted shell arguments.
- **Unprivileged `runsc` (`release-20261123.2 --platform=systrap`):** Run OCI `create`/`start`/`checkpoint`/`restore --detach` inside one persistent `unshare -Urm` namespace with redirected stdio (`</dev/null >out 2>err`), `CLOCK_REALTIME` across checkpoints, and `--overlay2=none -force-overlay=false` for honest VFS writes.
- **Shared host & test isolation:** Unique temp dirs, port `0`, RAII `Child`/thread cleanup, never `pkill`/`killall`. Delete merged worktrees promptly to save host disk (`target/` in idle worktrees may be evicted under disk pressure).
- **Recurring review catches to check before review:**
  - Never allow `IndexEnvelope::refs` malleability (enforce exact canonical `refs` order/uniqueness when verifying signed manifests).
  - Never let family-only `BlobId`s leak into shared-store `IndexEnvelope::refs`, and never swallow `store.head()`/`try_exists()` errors in GC (fail closed).
  - Validate `u64::from(offset) + u64::from(len) <= meta.size` on external/ranged reads, and enforce lock-ordering discipline whenever holding VFS/cache mutexes across I/O.
  - Cross-swath PRs touching `rvisor-warden`, `rvisor-kernel-fs`, or `rvisor-bench` are always handed off to their owning lead to merge.
