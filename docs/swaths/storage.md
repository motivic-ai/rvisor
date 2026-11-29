# Storage Swath Status & Contracts

Swath crates: `rvisor-blob`, `rvisor-ring`, `rvisor-image`, `rvisor-worker-pager`, `rvisor-infra-registry`, `rvisor-warden-volume`, `rvisor-infra-volume`.

## Status

| Crate | Packages | Status | Notes |
|---|---|---|---|
| `rvisor-blob` | B0 (G1), P1a (M2) | **Merged** (`#32`) | Leaf-digest hashing (`rotary-sha256`), `IndexEnvelope`, `ColdBootSpec`, `LocalDirStore`, per-leaf LZ4 framing, split rules; all 5 B0 acceptance tests + 10 P1a tests passing |
| `rvisor-blob` | P1b (M4) | In progress (`storage-p1b-s3`) | `TieredStore`, `MemoryStore`, S3-compatible HTTP/SigV4 backend, BYOB external range store with version/`If-Match` ETag pinning, embedded latency-injected `MockS3Server` |
| `rvisor-ring` | P3 (M4), T5 NIC seam | Ready (`storage-p3-ring`) | Lock-free shared-memory SPSC/MPSC rings, `eventfd` + adaptive spin, `SCM_RIGHTS` + `SO_PEERCRED`, safe `MemfdRegion`, `consumer_idx`/standby attach/`drain_unconsumed_from`/`NicFrameMeta` (24 integration tests + 3 release benchmarks) |
| `rvisor-image` | F4 (M2) | In progress (`storage-f4-image`) | Image-local ID format (multi-image safe) + OCI / `docker save` tarball ingestor |
| `rvisor-worker-pager` | P2, P5, P6 (M4), V8 (M9) | Planned (Wave 3) | Sparse blob cache, pin tracking, restart-safe unit presence, private-copy `put` with freshness rule, external bucket auth, peer range move, volume relay |
| `rvisor-infra-registry` | C7 (M5), U8 (M8) | In progress (`storage-c7-registry`) | Manifest registry, envelope-only mark, dedupe-safe GC sweep (`G > F + max_commit + slack`), template schema-upgrade map |
| `rvisor-infra-volume` | V1, V3, V4, V5, V6 (M9) | Planned (Wave 3) | Per-volume replicated state machine, CoW `VolumeTreeNode` index blobs, file/dir leases, byte-range locks, compaction, bucket import/export |
| `rvisor-warden-volume` | V2, V3 (M9) | Planned (Wave 3) | Close-to-open client over `rvisor-ring` relay, local locks under exclusive lease, strict shared-mmap gating, directory lease batching |

Workspace dependencies added in PR #10 (merged): `rotary-sha256`, `sha2`, `lz4_flex`, `libc`, `flate2`, `tar` (zero proc-macros, pure Rust + `libc`).

---

## Format Benchmarks & Settled Decisions

All measurements below were collected on **x86-64 Linux** (`AMD Ryzen 9 9950X3D`, 16 cores / 32 threads, AVX-512F/BW/VL + SHA-NI, Ubuntu 24.04 under WSL2 kernel `6.6.87.2-microsoft-standard-WSL2`, `rustc 1.100.0`, `--release` with `opt-level = 3, lto = "thin"`).

**Not measured on this host:** arm64 Linux hardware, real WAN S3 latency/egress, 64-thread NUMA scaling, and Linux >= 6.10 `userfaultfd` dirty-page tracking.

### 1. Content Hash (`rotary-sha256` vs `sha2` vs `blake3`)

`rotary-sha256` auto-detects `avx512-16` (16-lane AVX-512) on Zen 5. Measured over a 256 MiB pseudo-random buffer split into leaves (best of 3 runs; digests verified byte-equal against `sha2 0.11`):

| Leaf Size | `rotary-sha256` (auto `avx512-16`) | `rotary-sha256` (`shani-x4`) | `sha2` 0.11 | `blake3` (per-leaf) | 1-Leaf Verify `sha2` | Digest Table / 8 MiB |
|---:|---:|---:|---:|---:|---:|---:|
| 4 KiB | 5.34 GiB/s | 4.12 GiB/s | 2.44 GiB/s | 3.40 GiB/s | 1.58 µs | 64 KiB (0.781%) |
| 16 KiB | 5.71 GiB/s | 4.33 GiB/s | 2.48 GiB/s | 10.26 GiB/s | 6.15 µs | 16 KiB (0.195%) |
| 32 KiB | 5.73 GiB/s | 4.38 GiB/s | 2.49 GiB/s | 8.87 GiB/s | 12.23 µs | 8 KiB (0.098%) |
| **64 KiB** | **5.77 GiB/s** | **4.44 GiB/s** | **2.49 GiB/s** | **8.96 GiB/s** | **24.44 µs** | **4 KiB (0.049%)** |
| 128 KiB | 5.81 GiB/s | 4.45 GiB/s | 2.50 GiB/s | 9.03 GiB/s | 48.77 µs | 2 KiB (0.024%) |
| 256 KiB | 5.83 GiB/s | 4.47 GiB/s | 2.50 GiB/s | 9.09 GiB/s | 97.52 µs | 1 KiB (0.012%) |
| 1 MiB | 5.83 GiB/s | 4.50 GiB/s | 2.50 GiB/s | 9.13 GiB/s | 389.97 µs | 256 B (0.003%) |

Multi-threaded scaling (1 GiB total, 64 KiB leaves, best of 3):

| Threads | `rotary-sha256` | `sha2` 0.11 | `blake3` (per-leaf) |
|---:|---:|---:|---:|
| 1 | 5.78 GiB/s | 2.54 GiB/s | 9.10 GiB/s |
| 4 | 22.96 GiB/s | 10.10 GiB/s | 33.54 GiB/s |
| 8 | 43.37 GiB/s | 19.47 GiB/s | 55.19 GiB/s |
| 16 | 55.36 GiB/s | 30.01 GiB/s | 59.25 GiB/s |
| **32** | **60.95 GiB/s** | **45.30 GiB/s** | **58.36 GiB/s** |

**Decision:**
- Keep `HashAlgorithm::Sha256Leaf` (`rotary-sha256` for `N >= 2` leaves, `sha2` direct fast path for single-leaf and root hashing). Multi-threaded hashing saturates DRAM bandwidth at 60.95 GiB/s (exceeding `blake3` at 32T), single-threaded hashing is 2.32× faster than `sha2`, single 64 KiB leaf verification takes 24.4 µs (negligible vs ms-scale remote fetches), and it matches the existing `rvisor-protocol` tag.
- **Verification leaf size:** `DEFAULT_LEAF_SIZE = 64 KiB` (65,536 bytes). Throughput reaches 99% of peak, digest list per 8 MiB blob is exactly one 4 KiB page (0.049%), single-leaf verification is 24.4 µs, and per-leaf compression ratios are near peak.
- **Exact `Sha256Leaf` digest formula (frozen):**
  - Leaf digests: `D_i = SHA-256(leaf_i)` for `i in 0..raw.len().div_ceil(leaf_size)` (0 leaves for empty blob).
  - Root digest: `SHA-256(b"rvisor-blob-v1\0" || [class as u8] || leaf_size.to_le_bytes() || (raw.len() as u64).to_le_bytes() || D_0 || ... || D_{N-1})`.
  - `BlobId { tag: BlobTag::new(HashAlgorithm::Sha256Leaf, class), digest: root }`.

### 2. Blob Cap & Split Rules

Measured over 256 MiB mixed guest memory written atomically (temp-file + rename) to local disk, plus dedupe ratio across 183 `/usr/bin` binaries (128.5 MiB) duplicated with 5% patched files:

| Blob Cap | Hash + Atomic Write | Write-Only | Blobs / 4 GiB | Blobs / 64 GiB | 2-Image Dedupe |
|---:|---:|---:|---:|---:|---:|
| 2 MiB | 1.61 GiB/s | 1.37 GiB/s | 2,048 | 32,768 | 1.91× (243 blobs) |
| 4 MiB | 2.50 GiB/s | 4.12 GiB/s | 1,024 | 16,384 | 1.86× (213 blobs) |
| **8 MiB** | **2.67 GiB/s** | **4.19 GiB/s** | **512** | **8,192** | **1.86× (200 blobs)** |
| 16 MiB | 2.55 GiB/s | 3.74 GiB/s | 256 | 4,096 | 1.86× (194 blobs) |

**Decision:** `DEFAULT_BLOB_CAP = 8 MiB` (8,388,608 bytes) — peaks on local atomic write throughput, keeps 64 GiB sandbox open-fd count bounded at <= 8,192, and aligns the leaf-digest table to 4 KiB.
- Whole immutable objects (image files, warden builds) split deterministically at `cap` multiples in object offset space.
- Snapshot/volume dirty extents pack sequentially into data blobs up to `cap`.

### 3. Per-Leaf Compression (`lz4_flex` vs `zstd`)

Measured at 64 KiB leaf size across 32 MiB corpora:

| Corpus | Codec | Ratio | Compress | Decompress | 1-Leaf Decompress |
|---|---|---:|---:|---:|---:|
| Mixed guest memory | `lz4_flex` | 3.51× | 2.58 GiB/s | 4.68 GiB/s | 13.0 µs |
| Mixed guest memory | `zstd-1` | 4.13× | 1.54 GiB/s | 3.69 GiB/s | 16.5 µs |
| Real `/usr/bin` ELFs | `lz4_flex` | 2.25× | 0.77 GiB/s | 3.85 GiB/s | 15.9 µs |
| Real `/usr/bin` ELFs | `zstd-1` | 3.23× | 0.70 GiB/s | 1.99 GiB/s | 30.6 µs |
| C headers (text) | `lz4_flex` | 3.97× | 1.08 GiB/s | 4.34 GiB/s | 14.1 µs |
| C headers (text) | `zstd-1` | 5.75× | 0.81 GiB/s | 2.69 GiB/s | 22.7 µs |
| Incompressible random | `lz4_flex` | 1.00× | 3.95 GiB/s | 25.36 GiB/s | 2.4 µs |

**Decision:**
- `BlobId` is always computed over **raw uncompressed** bytes (codec-independent dedupe; local pager cache files stay raw and directly `mmap`-able).
- Optional per-leaf framed compression uses pure-Rust `lz4_flex` (`Codec::Lz4`) with adaptive raw passthrough for incompressible leaves (zero C dependencies for clean static musl cross-compilation). Local directory blobs default to raw (`Codec::None`).

### 4. Fetch Unit, VMA Merging & Range Verification

Measured on Linux 6.6.87 (`vm.max_map_count = 1,048,576`) mapping an 8 MiB sparse file unit-by-unit:

| Fetch Unit | Units / 8 MiB | VMAs (Same Open FD) | VMAs (Separate FDs) | Local Verify + `pwrite` |
|---:|---:|---:|---:|---:|
| 64 KiB | 128 | **1** | 128 | 39.8 µs (1.54 GiB/s) |
| 128 KiB | 64 | **1** | 64 | 64.2 µs (1.90 GiB/s) |
| **256 KiB** | **32** | **1** | **32** | **125.8 µs (1.94 GiB/s)** |
| 512 KiB | 16 | **1** | 16 | 256.5 µs (1.90 GiB/s) |
| 1 MiB | 8 | **1** | 8 | 451.0 µs (2.17 GiB/s) |

**Decision:**
- Wardens keep **one open read-only fd per mapped blob** so the Linux kernel collapses contiguous fetch units into **1 VMA per blob**.
- Default runtime fetch unit = **256 KiB** (4 × 64 KiB leaves; configurable runtime multiple of leaf size).
- Default range verification = **eager on every remote fetch** (98 µs per 256 KiB unit vs ms-scale remote RTT, preventing shared-cache poisoning); lazy and skip-trusted modes remain available as benchmark arms.

### 5. `rvisor-ring` Shared-Memory IPC & `SCM_RIGHTS` Benchmarks

Reproducible benchmark: [`crates/rvisor-ring/tests/bench.rs`](../../crates/rvisor-ring/tests/bench.rs); full raw output and decisions in [`crates/rvisor-ring/BENCHMARKS.md`](../../crates/rvisor-ring/BENCHMARKS.md).

Measured via `cargo test --release -p rvisor-ring --test bench -- --ignored --nocapture --test-threads=1` on `AMD Ryzen 9 9950X3D` (WSL2):

| Benchmark | Linux `6.6.87.2` | Linux `6.18.58.1` (`--test-threads=1`) |
|---|---:|---:|
| SPSC throughput (1 MiB ring, 64 B payload) | 17.41 M msgs/s (1.04 GiB/s) | **13.97 M msgs/s** (0.83 GiB/s) |
| SPSC throughput (1 MiB ring, 1 KiB payload) | 15.17 M msgs/s (14.46 GiB/s) | **12.36 M msgs/s** (11.79 GiB/s) |
| SPSC throughput (1 MiB ring, 4 KiB payload) | 7.21 M msgs/s (27.49 GiB/s) | **6.97 M msgs/s** (26.57 GiB/s) |
| SPSC throughput (1 MiB ring, 16 KiB payload) | 0.70 M msgs/s (10.62 GiB/s) | **2.36 M msgs/s** (**36.04 GiB/s**) |
| Ping-pong RTT (64 B, adaptive spin=4096) | 545 ns p50 / 968 ns p99 | **561 ns p50 / 991 ns p99** (mean 609 ns) |
| Ping-pong RTT (64 B, `eventfd` wakeup spin=0) | 53.1 µs p50 / 78.7 µs p99 | **50.4 µs p50 / 86.0 µs p99** (mean 52.3 µs) |
| `SCM_RIGHTS` RTT (1 fd) | 47.9 µs p50 / 105.0 µs p99 | **38.6 µs p50 / 101.8 µs p99** (mean 44.9 µs) |
| `SCM_RIGHTS` RTT (16 fds) | 56.1 µs p50 / 107.0 µs p99 | **86.3 µs p50 / 158.5 µs p99** (mean 84.7 µs) |

---

## Public Contracts for Other Swaths

### `rvisor-blob` (G1 B0 / M2 P1a — for `rvisor-warden`, `rvisor-worker`, `rvisor-conformance`, `rvisor-warden-snapshot`)
- **Object keys / local dir layout:** `d/<64-lowercase-hex>` (Data) and `i/<64-lowercase-hex>` (Index), stored atomically via same-dir temp-file + `rename` under `<blob_dir>/d/` and `<blob_dir>/i/`.
- **Index-blob envelope (`IndexEnvelope`):** fixed wire header (`b"RVIX"`, `version: u16 = 1`, `kind: IndexKind (u16)`, `ref_count: u32`, reserved `flags: u32 = 0`), then `ref_count * 33`-byte `BlobId`s, then opaque `payload`. Every blob reference MUST appear in `refs` and be addressed by `u32` index inside `payload` so GC and replication traverse envelopes without parsing payloads.
- **`IndexKind`:** `Manifest = 1`, `Spec = 2`, `ImageIndex = 3`, `TableImageIndex = 4`, `ExtentTreeNode = 5`, `VolumeTreeNode = 6`, `WorkingSetList = 7`, `BuildIndex = 8`.
- **`ColdBootSpec`:** `{ image: BlobId, argv: Vec<String>, env: Vec<String> }`, encoded as `IndexKind::Spec` with `image` at `refs[0]`.
- **`LocalDirStore` + `BlobStore`:** `open(dir)`, `put`, `get`, `get_verified`, `get_range`, `head`, `delete`, `list`, `put_data`, `put_index`, `get_index`, `put_cold_boot_spec`, `get_cold_boot_spec`.

### `rvisor-ring` (M4 P3 / M6 T5 — for `rvisor-worker-pager`, `rvisor-worker-switch`, `rvisor-kernel-net`, `rvisor-warden-volume`)
- 100% safe public API encapsulating all `unsafe` mmap/atomics/`SCM_RIGHTS`/`SO_PEERCRED`/`eventfd` internals.
- Supports variable-length frames >= 65,536 bytes + fixed metadata (for 64 KiB GSO/TSO virtual NIC packets).
- Exposes `consumer_idx() -> u64`, `producer_idx() -> u64`, standby attach without index mutation, and unconsumed-frame drain from a published `consumer_idx` for live move / blue-green warden handover.
- Untrusted-peer hardened: readers load indices once, validate bounds, and copy frames safely without panics or UB even under malicious concurrent shared-memory writes.
- `MemfdRegion::read_at_private` reads untrusted peer memfds via `pread` (zero data-race UB, zero `SIGBUS` on truncation).

---

## Cross-Swath Coordination

- `#3` (`[to:storage]` from kernel): Answered with settled format, B0 `ColdBootSpec`/`LocalDirStore` API, and M3 `Manifest` envelope rule.
- `#11` (`[to:storage]` from network): Answered with `rvisor-ring` NIC packet ring capabilities (`consumer_idx`, standby attach, 64 KiB+ GSO frames, batch push/pop, `eventfd`).
- `#16` (`[to:control]` to control): Aligned on `LiveRootSource` trait for `rvisor-infra-registry`, `VolumeLog` trait for `rvisor-infra-volume`, and `rvisor-worker-pager` bundle personality entry point.
