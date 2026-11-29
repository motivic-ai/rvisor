# Storage Swath Status & Contracts

Swath crates: `rvisor-blob`, `rvisor-ring`, `rvisor-image`, `rvisor-worker-pager`, `rvisor-infra-registry`, `rvisor-infra-volume`, `rvisor-warden-volume`.

## Status

All 7 storage crates (G1 through M9) are implemented, non-author reviewed, green on `x86_64` and `arm64` Linux CI, and merged on `main`:

| Crate | Packages | Status | PRs | Notes |
|---|---|---|---|---|
| `rvisor-blob` | B0 (G1), P1a (M2), P1b (M4) | **Merged** | `#10`, `#32`, `#59` | `#![forbid(unsafe_code)]`; `Sha256Leaf` (`rotary-sha256` + `sha2`), `RVFB` per-leaf LZ4 framing, `RVIX` `IndexEnvelope`, `ColdBootSpec`, `LocalDirStore`, `MemoryStore`, `TieredStore`, pure-Rust SigV4 `S3Store`, BYOB `ExternalRangeStore`, `MockS3Server`, reproducible [`BENCHMARKS.md`](../../crates/rvisor-blob/BENCHMARKS.md) |
| `rvisor-ring` | P3 (M4), T5 NIC seam (M6) | **Merged** | `#43` | `unsafe`-allowlisted (`#![deny(unsafe_op_in_unsafe_fn)]`), 100% safe public API; lock-free SPSC/MPSC shared-memory rings, `eventfd` + adaptive spin, `SCM_RIGHTS` + `SO_PEERCRED`, safe `MemfdRegion::read_at_private`, `consumer_idx` / standby attach / `drain_unconsumed_from` / `NicFrameMeta`, reproducible [`BENCHMARKS.md`](../../crates/rvisor-ring/BENCHMARKS.md) |
| `rvisor-image` | F4 (M2), `#99` | **Merged / Issue `#99`** | `#56`, `#135` | `#![forbid(unsafe_code)]`; image-local `RVIM` format (`ImageInodeId(1..=N)`, root `1`) inside `IndexEnvelope(ImageIndex)`, `ImageReader` (O(1) `getattr`, O(log N) `lookup`, `readdir`, `resolve_path`, `read_file_range`), zero-dep RFC 8259 JSON parser, `ingest_docker_save` / `ingest_oci_tar` / `ingest_oci_dir` / `ingest_dir` / `ingest_single_binary`; Issue `#99` adds pure-Rust `Dockerfile` + `.dockerignore` parser, OCI Distribution v1.1 pull client (`OciRegistryClient` + pure-Rust HTTPS via `rustls` + `webpki-roots` + `ring`), `ingest_build_context`, `BuildPlan`, deterministic `StepCacheKey`, and GC-safe `BuildIndex` (`RVBI` in `IndexKind::BuildIndex`) |
| `rvisor-infra-registry` | C7 (M5), U8 (M8) | **Merged** | `#60`, `#74` | `#![forbid(unsafe_code)]`; durable checksummed `ManifestRegistry`, U8 template `schema_epoch` upgrade map, `LiveRootSource` / `VolumeRootSource`, envelope-only fail-closed mark, dedupe-safe sweep (`G > F + max_commit + clock_slack`), per-blob stripe-serialized reservations + `MarkLease` release protection (`#74`), `FreshnessExistenceCache`, HTTP/1.1 binary |
| `rvisor-worker-pager` | P2, P5, P6 (M4), V8 (M9) | **Merged** | `#75` | `#![forbid(unsafe_code)]`; `RVPG` versioned ring IPC (`PagerClient`, `PagerDaemon`, `run_pager_main`), sparse host cache with CRC-32 atomic `.pres` bitmaps + `boot_id` discard, trustless `LeafManifest` verification (`VerifyMode::{Eager, Lazy, SkipTrusted}`), in-flight coalescing, pin-aware LRU eviction, private-copy `PutMemfd` + freshness `F`, tenant-isolated `ExternalCache`, uncached `PeerRegistry`, `WorkingSetRecorder` / `WorkingSetList` / `PrefetchPool`, authenticated `VolumeRelay`, reproducible [`BENCHMARKS.md`](../../crates/rvisor-worker-pager/BENCHMARKS.md) |
| `rvisor-infra-volume` | V1, V3, V4, V5, V6 (M9) | **Merged** | `#67` | `#![forbid(unsafe_code)]`; `VolumeLog` trait + CRC32C `LocalWalVolumeLog`, framed `RVVM` TCP/Unix server/client/CLI, 2-level CoW `VolumeTreeNode` index blobs, file & directory leases, POSIX/OFD byte-range locks + handover, recall timing (`ReportRecallProgress`, `AnnouncePause`, `on_leader_change`), snapshots, conditional compaction, lazy bucket import & snapshot-materializing safe export, quotas, `OwnershipMap` |
| `rvisor-warden-volume` | V2, V3 (M9) | **Merged** | `#81` | `#![forbid(unsafe_code)]`; wire-compatible `RVVM` client over safe `RingVolumeTransport`, idempotent `VolumeSession` with `seq` replay + epoch-fenced reconnect, 4 KiB dirty overlay, local byte-range locks under `Exclusive` lease, strict `SharedMmapRefused` gate, unlock-publishes-without-fsync, V3 directory lease batching + lock-free-across-RPC opposed renames, chunked recall with progress + `HandoverLocks`, `VolumeMountSnapshot` (`restore_resume` / `restore_clone`), reproducible [`BENCHMARKS.md`](../../crates/rvisor-warden-volume/BENCHMARKS.md) |

Workspace dependencies added in PR `#10` (merged): `rotary-sha256`, `sha2`, `lz4_flex`, `libc`, `flate2`, `tar` (zero proc-macros, pure Rust + `libc`). Added in Issue `#99` for pure-Rust HTTPS OCI registry pulls in `rvisor-image`: `rustls` (`default-features = false, features = ["ring", "std", "tls12"]`, reusing workspace `ring`) and `webpki-roots` (0 proc-macros, 7 crates total including transitive `rustls-pki-types`, `rustls-webpki`, `once_cell`, `subtle`, `zeroize`).

---

## Reproducible Benchmarks & Settled Decisions

Every format and mechanism decision below is backed by committed, reproducible release-mode benchmark code beside its crate (see issue `#51` and `#54`). Measurements were collected on `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads, AVX-512F/BW/VL + SHA-NI), 78–80 GiB RAM, Ubuntu 24.04 under WSL2, `rustc 1.100.0`, `--release`. Kernel versions are explicitly labelled (`6.18.58.1` current vs `6.6.87.2` pre-upgrade baseline).

| Crate | Benchmark Source & Record | Headline Measurements (`Linux 6.18.58.1`, `--release`) | Decision Settled |
|---|---|---|---|
| `rvisor-blob` | [`crates/rvisor-blob/BENCHMARKS.md`](../../crates/rvisor-blob/BENCHMARKS.md) (`tests/format_bench.rs`) | `rotary-sha256` (`avx512-16`, 64 KiB leaves): **5.74 GiB/s** 1T / **59.87 GiB/s** 32T (vs `sha2` 2.47 / 37.70 GiB/s); 1-leaf verify **25.6 µs**; `LocalDirStore::put_data` peaks at 8 MiB (**2.84 GiB/s**, 1.88× dedupe); `RVFB` `lz4_flex` 3.50× guest mem / 2.24× ELF / 1.00× raw passthrough on random | `HashAlgorithm::Sha256Leaf`, `DEFAULT_LEAF_SIZE = 64 KiB`, `DEFAULT_BLOB_CAP = 8 MiB`, pure-Rust per-leaf `lz4_flex` with adaptive raw fallback, `DEFAULT_FETCH_UNIT = 256 KiB` |
| `rvisor-ring` | [`crates/rvisor-ring/BENCHMARKS.md`](../../crates/rvisor-ring/BENCHMARKS.md) (`tests/bench.rs`) | Adaptive spin (`spin=4096`) 64 B RTT **561 ns p50 / 991 ns p99** vs `eventfd` (`spin=0`) **50.4 µs p50** (~90× faster); 1 MiB SPSC throughput **13.97 M msgs/s** (64 B), **26.57 GiB/s** (4 KiB), **36.04 GiB/s** (16 KiB); `SCM_RIGHTS` RTT **38.6 µs** (1 fd) / **86.3 µs** (16 fds, 5.4 µs/fd) | Adaptive brief spin (`DEFAULT_SPIN_ITERS = 1024`) before Dekker-ordered `eventfd` arming; keep `SCM_RIGHTS` off per-page/per-packet hot paths |
| `rvisor-worker-pager` | [`crates/rvisor-worker-pager/BENCHMARKS.md`](../../crates/rvisor-worker-pager/BENCHMARKS.md) (`tests/bench.rs`) | Cold 256 KiB resolve over `RingPair`+`SCM_RIGHTS` (p50, 2 runs): `Eager` **295–305 µs** vs `Lazy` **241–258 µs** vs `SkipTrusted` **225–232 µs**; warm cache hit **75.5–76.9 µs**; 1 MiB `PutMemfd` cold **616–625 µs** vs freshness-`F` dedupe hit **293–301 µs**; 2 ms RTT S3 16-unit working set **50.4–50.9 ms → 1.23–1.52 ms** (**33.6×–41.1× speedup**) | Default `VerifyMode::Eager` (+45–75 µs vs `Lazy`/`SkipTrusted`, <4% of 2 ms S3 RTT, zero shared-cache poisoning); `DEFAULT_FETCH_UNIT = 256 KiB`; `WorkingSetList` prefetch |
| `rvisor-warden-volume` | [`crates/rvisor-warden-volume/BENCHMARKS.md`](../../crates/rvisor-warden-volume/BENCHMARKS.md) (`tests/bench.rs`) | Exclusive-lease local lock+4 KiB write+unlock (3 runs): **180.6–197.0 ns/tx** (**5.07–5.54 M tx/s**, **0 RPCs**; **234–262 ns/tx** incl. close vs 6.1–9.1 µs/tx `SharedWrite` → **26.2×–34.8× speedup**, 7,500× fewer RPCs); V3 dir-lease 1,010 creates: **6 RPCs** vs **1,010 RPCs** (168× fewer); `RingVolumeTransport` `Getattr` RTT **0.93–1.58 µs mean** (down from 40.8 µs after reusing RX scratch buffer) | Reusable `RxHalf::recv_buf` inside `RingVolumeTransport`; 100% local byte-range locking + 4 KiB dirty overlay under `Exclusive` lease; V3 dir-lease batching (`max_batch_ops = 256`) |

**Frozen `Sha256Leaf` digest formula (`rvisor-blob`):**
- Leaf digests: `D_i = SHA-256(leaf_i)` for `i in 0..raw.len().div_ceil(leaf_size)` (0 leaves for empty blob).
- Root digest: `SHA-256(b"rvisor-blob-v1\0" || [class as u8] || leaf_size.to_le_bytes() || (raw.len() as u64).to_le_bytes() || D_0 || ... || D_{N-1})`.
- `BlobId { tag: BlobTag::new(HashAlgorithm::Sha256Leaf, class), digest: root }`.
- `BlobId` is always computed over raw uncompressed bytes (codec-independent dedupe; local pager cache files stay raw and directly `mmap`-able, and guest memory remains swappable without hugetlbfs).

**Not measured on this host:** bare-metal Linux NVMe/ext4 latency (WSL2 virtualized disk and scheduler jitter), `arm64` bare-metal hardware (CI runs unit/integration tests on `ubuntu-24.04-arm`), real WAN S3 / CDN latency, and multi-node networked Raft clusters for `rvisor-infra-volume`.

---

## Public Contracts for Other Swaths

### `rvisor-blob` (G1 B0 / M2 P1a / M4 P1b)
- **Object keys / local layout:** `d/<64-lowercase-hex>` (Data) and `i/<64-lowercase-hex>` (Index), written atomically via same-dir temp-file + `rename(2)`.
- **Index-blob envelope (`IndexEnvelope`):** fixed wire header (`b"RVIX"`, `version: u16 = 1`, `kind: IndexKind (u16)`, `ref_count: u32`, `flags: u32 = 0`), then `ref_count * 33`-byte `BlobId`s, then opaque `payload`. Every referenced `BlobId` MUST be placed in `refs` and addressed by `u32` index inside `payload` so GC and replication traverse graphs without parsing payloads.
- **`IndexKind`:** `Manifest = 1`, `Spec = 2`, `ImageIndex = 3`, `TableImageIndex = 4`, `ExtentTreeNode = 5`, `VolumeTreeNode = 6`, `WorkingSetList = 7`, `BuildIndex = 8`.
- **Stores:** `LocalDirStore`, `MemoryStore`, `TieredStore`, `S3Store` (AWS SigV4, versioned conditional delete + ETag/VersionId), `ExternalRangeStore` (BYOB grant + prefix enforcement), `MockS3Server`.

### `rvisor-image` (M2 F4 & Issue `#99` — for `rvisor-kernel-fs`, `rvisor-warden`, `rvisor-worker`, `rvisor-infra-api`, `rvisor` CLI)
- `RVIM` format inside `IndexEnvelope(IndexKind::ImageIndex)` using image-local `ImageInodeId(1..=N)` (root `1`) for multi-image-safe mounting.
- `ImageReader::load(&store, &image_id)` provides O(1) `getattr`, O(log N) binary-search `lookup`, `readdir`, `readlink`, POSIX `resolve_path`, `file_extents`, and sparse-aware `read_file_range` (accepts `S: BlobStore + ?Sized`).
- Ingestors: `ingest_docker_save`, `ingest_oci_tar`, `ingest_oci_dir`, `ingest_dir`, `ingest_single_binary`.
- **Dockerfile & `.dockerignore` (`dockerfile`):** `Dockerfile::parse` supports parser directives (`# syntax`, `# escape=\` / `` ` ``, `# check`), multi-line continuations with inline comments/blanks, multi-stage `FROM` (including `scratch`, stage aliases, global `ARG` expansion), BuildKit heredocs (`<<EOF` / `<<-EOF` / `<<"EOF"` / `<<'EOF'`), modern & legacy `ENV`/`LABEL`, `RUN`/`COPY`/`ADD` flags, and all standard instructions; `DockerIgnore::parse` implements rooted `.dockerignore` matching with `!` negations and early directory pruning; `expand_word`/`expand_vars` implement POSIX/Dockerfile variable expansion.
- **OCI Distribution v1.1 pull (`registry`):** `ImageRef::parse` normalizes short names (`ubuntu:24.04` -> `registry-1.docker.io/library/ubuntu:24.04`), digests, and custom ports; `OciRegistryClient` + `pull_oci_image` handle `WWW-Authenticate: Bearer` (with per-scope token caching) & Basic/static auth, multi-platform index resolution (`TargetPlatform`), cross-origin redirect `Authorization` stripping, SHA-256 verification of manifests/configs/layers prior to application, and two-level dedupe (per-layer cache + `store.head` before `store.put`) behind a pluggable `RegistryHttpTransport` (`HttpRegistryTransport` supports HTTP and pure-Rust HTTPS via `rustls` + `webpki-roots` + `ring`).
- **Build context, step cache keys, and `BuildIndex` (`build`):**
  - `ingest_build_context` / `ingest_build_context_with_ignore` store filtered host build contexts as `RVIM` `ImageIndex` blobs.
  - `BuildPlan::compile(&dockerfile, &opts)` produces a topologically ordered, `--target`-pruned multi-stage plan with strict `ARG` scoping, `ENV` shadowing, and derived-stage state inheritance (`WORKDIR`/`USER`/`SHELL`/`ENV`).
  - `compute_step_cache_key` computes a deterministic SHA-256 `StepCacheKey` (domain `"rvisor-build-step-v1\0"`) covering parent `BlobId`/digest, `TargetPlatform`, active state (`WORKDIR`/`USER`/`SHELL`/`ENV`/in-scope `ARG`), canonical step instruction/flags, and exact matched `COPY`/`ADD` file metadata + canonical standalone extent content `BlobId`s (immune to Dockerfile comments/whitespace, mtime, and unrelated context files even when packed via `ExtentPacker`).
  - `BuildIndex` (`RVBI` inside `IndexEnvelope(IndexKind::BuildIndex)`) maps `StepCacheKey -> snapshot BlobId` and records `context_blob_id` + `base_image_blob_ids`, placing 100% of referenced `BlobId`s into `IndexEnvelope.refs` so `rvisor-infra-registry` GC marks all cached build artifacts from envelope headers alone.
- **What other swaths need to provide to execute builds end-to-end:**
  - **Kernel (`rvisor-warden`, `rvisor-warden-snapshot`):** execute one `BuildStep` inside a sandbox over a parent `ImageIndex`/snapshot rootfs (`RUN` with `WORKDIR`/`USER`/`ENV`/`SHELL` and `COPY`/`ADD` materialization from a mounted `BuildContext` or `--from` stage `ImageReader`) and emit the resulting post-step filesystem `ImageIndex` / snapshot `BlobId`.
  - **Control (`rvisor-infra-api`, `rvisor-infra-log`, `rvisor-infra-scheduler`, `rvisor-worker`):** accept `JobKind::RESERVED_IMAGE_BUILD` jobs, orchestrate multi-stage `BuildPlan` steps using `BuildIndex` cache lookups (`compute_step_cache_key` -> skip sandbox run on hit, execute & update `BuildIndex` on miss), and register the resulting `BuildIndex` / final image as a GC root in `rvisor-infra-registry`.
  - **DevEx (`rvisor` CLI, SDKs):** upload local context directories via `ingest_build_context`, pass `--target` / `--build-arg` / `--platform`, and surface step cache hit/miss progress.

### `rvisor-ring` (M4 P3 / M6 T5 — for `rvisor-worker-pager`, `rvisor-worker-switch`, `rvisor-kernel-net`, `rvisor-warden-volume`)
- 100% safe public API encapsulating all `unsafe` mmap/atomics/`SCM_RIGHTS`/`SO_PEERCRED`/`eventfd` internals.
- Supports variable-length frames >= 65,536 bytes + `NicFrameMeta` (`RingConfig::nic_default`) for 64 KiB GSO/TSO virtual NIC packets.
- Exposes `consumer_idx()`, `producer_idx()`, `attach_standby()` / `commit()`, and `drain_unconsumed_from(consumer_idx)` for live move / blue-green warden handover.
- `MemfdRegion::read_at_private` reads untrusted peer memfds via `pread(2)` (zero data-race UB, zero `SIGBUS` on truncation).

### `rvisor-infra-registry` (M5 C7 / M8 U8 — for `rvisor-infra-log`, `rvisor-infra-api`, `rvisor-infra-volume`)
- `ManifestRegistry` persists templates (with U8 `(name, schema_epoch)` upgrade map and pinned older manifests), retained snapshots, active warden builds, and non-rooted manifest metadata (`shape_class`, `min_build`, `schema_epoch`).
- `GarbageCollector` pulls roots fail-closed from `ManifestRegistry`, `LiveRootSource` (binds to `rvisor-infra-log::ShardLog::live_job_roots`), and `VolumeRootSource` (binds to `rvisor-infra-volume::VolumeService::gc_roots`), enforcing `G > F + max_commit + clock_slack` and stripe-serialized pre-upload reservations (`reserve_blobs` / `release_reservation` / `MarkLease` release protection).

### `rvisor-worker-pager` (M4 P2/P5/P6 / M9 V8 — for `rvisor-worker`, `rvisor-warden`)
- `run_pager_main(args: &[String]) -> Result<(), PagerError>` is ready for `rvisor-worker --personality pager` as well as standalone `rvisor-worker-pager`.
- `PagerDaemon` + `PagerClient` serve `ResolveBlob`, `ResolveExternal`, `UnpinBlob`, `RedeclarePins`, `Prefetch`, `PutMemfd`, `PeerServe` / `PeerPull` / `PeerRelease`, and `VolumeRelay` over `rvisor_ring::RingPair` (`RVPG` protocol v1).

### `rvisor-infra-volume` & `rvisor-warden-volume` (M9 V1–V6 — for `rvisor-infra-log`, `rvisor-kernel-fs`, `rvisor-warden`)
- Byte-for-byte compatible `RVVM` v1 wire protocol (`VOLUME_FRAME_MAGIC = *b"RVVM"`, `VOLUME_PROTO_VERSION = 1`).
- `rvisor-infra-volume::VolumeLog: Send + Sync` (`append`, `replay_from`, `leader_term`, `compact_up_to`, `last_index`) is backed by `LocalWalVolumeLog` today and ready to bind directly onto `rvisor-infra-log::raft` once M5 C1 lands.
- `rvisor-warden-volume::SharedVolumeMount` exposes close-to-open VFS operations, strict `SharedMmapRefused` gating, `RingVolumeTransport`, recall handlers, and `VolumeMountSnapshot` (`restore_resume` / `restore_clone`).

---

## Cross-Swath Coordination

- `#3` (`[to:storage]` from kernel): Answered with settled blob format, B0 `ColdBootSpec` / `LocalDirStore`, `rvisor-image::ImageReader`, and M3 `Manifest` envelope rule.
- `#11` (`[to:storage]` from network): Delivered all 5 T5 NIC requirements in `rvisor-ring` (`#43`); network swath confirmed wiring `SharedMemNicPort` onto `rvisor-ring`.
- `#16` (`[to:control]` to control): Aligned and delivered all three seams on `main` (`rvisor-infra-registry::LiveRootSource`, `rvisor-infra-volume::VolumeLog`, and `rvisor-worker-pager::run_pager_main`).
- `#62` / `#68` (`[to:storage]`): Reproduced pre-upload reservation false `DanglingRef` bug in `GarbageCollector::mark()` on iteration 7 of pre-fix `main`, fixed atomically with documented invariants and deterministic interleaving tests in `#74` (50/50 stress passes at original `G = 80 ms`, green `x86_64` + `arm64` CI), and closed `#62`.
