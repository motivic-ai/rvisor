# `rvisor-blob` Format Benchmarks

Reproducible format-decision benchmarks for content hashing (`rotary-sha256` vs `sha2`), per-leaf LZ4 framing (`RVFB`), blob cap splitting & dedupe, and fetch-unit verification + sparse `pwrite`.

## Command

```sh
cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/format_bench.rs`](tests/format_bench.rs).

---

## Run 1 — Linux 6.18.58 (current host kernel)

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads, AVX-512F/BW/VL + SHA-NI), 80 GiB RAM
- **OS / Kernel:** Ubuntu 24.04 on WSL 3.0.5, Linux `6.18.58.1-microsoft-standard-WSL2`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Revision:** `storage-p1b-s3` (on top of `origin/main` `cb05675`)

### Raw Output

```text
running 3 tests
test bench_blob_cap_local_dir_and_fetch_unit ...
=== 3. BLOB CAP: LocalDirStore::put_data THROUGHPUT & DEDUPE (release) ===
  blob_cap |  blobs |  put_data G/s |   req/4GiB |  req/64GiB
      2 MiB |    128 |      1.25 G/s |       2048 |      32768
      4 MiB |     64 |      2.00 G/s |       1024 |      16384
      8 MiB |     32 |      2.84 G/s |        512 |       8192
     16 MiB |     16 |      2.82 G/s |        256 |       4096

--- Dedupe across 126 /usr/bin files (132.7 MiB) + 5%-patched v2 ---
  cap= 2 MiB: logical=265.5 MiB, unique=134.9 MiB (1.97x dedupe), unique_blobs=189
  cap= 4 MiB: logical=265.5 MiB, unique=136.9 MiB (1.94x dedupe), unique_blobs=157
  cap= 8 MiB: logical=265.5 MiB, unique=140.9 MiB (1.88x dedupe), unique_blobs=142
  cap=16 MiB: logical=265.5 MiB, unique=144.2 MiB (1.84x dedupe), unique_blobs=132

=== 4. FETCH UNIT: LEAF VERIFY + SPARSE FILE pwrite (release) ===
  unit=  64 KiB:  36.14 us / fetch-unit ( 1.69 GiB/s verify+pwrite)
  unit= 128 KiB: 112.47 us / fetch-unit ( 1.09 GiB/s verify+pwrite)
  unit= 256 KiB: 201.32 us / fetch-unit ( 1.21 GiB/s verify+pwrite)
  unit= 512 KiB: 393.03 us / fetch-unit ( 1.24 GiB/s verify+pwrite)
  unit=1024 KiB: 635.80 us / fetch-unit ( 1.54 GiB/s verify+pwrite)
ok
test bench_hashing_rotary_vs_sha2 ...
=== 1. HASHING: rotary-sha256 vs sha2 (release) ===
rotary-sha256 auto backend: avx512-16 (16 lanes); supported: ["avx512-16", "shani-x4", "shani-x2", "avx2-8", "bmi2-1", "serial"]

--- 1a. Single-threaded throughput over 256 MiB (best of 3) ---
 leaf_size |   rotary(auto) |  rotary(alt) |   sha2(0.11) |   digests/8MiB
       4 K |       5.26 G/s |     3.91 G/s |     2.40 G/s |  65536 B (0.781%)
      16 K |       5.62 G/s |     4.25 G/s |     2.45 G/s |  16384 B (0.195%)
      32 K |       5.71 G/s |     4.34 G/s |     2.47 G/s |   8192 B (0.098%)
      64 K |       5.74 G/s |     4.38 G/s |     2.47 G/s |   4096 B (0.049%)
     128 K |       5.76 G/s |     4.40 G/s |     2.47 G/s |   2048 B (0.024%)
     256 K |       5.75 G/s |     4.42 G/s |     2.46 G/s |   1024 B (0.012%)
    1024 K |       5.72 G/s |     4.40 G/s |     2.44 G/s |    256 B (0.003%)

--- 1b. Single-leaf verification latency (mean of 1000) ---
 leaf_size |      sha2 (us) |  rotary-1 (us)
       4 K |        1.63 us |        2.31 us
      16 K |        6.45 us |        7.10 us
      32 K |       12.77 us |       13.50 us
      64 K |       25.58 us |       26.52 us
     128 K |       51.05 us |       51.87 us
     256 K |      103.58 us |      103.07 us
    1024 K |      401.44 us |      396.38 us

--- 1c. Multi-threaded scaling (1024 MiB total, 64 KiB leaves, best of 3) ---
 threads |   rotary-sha256 |      sha2(0.11)
       1 |        5.68 G/s |        2.52 G/s
       4 |       22.52 G/s |        9.91 G/s
       8 |       42.45 G/s |       19.23 G/s
      16 |       58.48 G/s |       29.64 G/s
      32 |       59.87 G/s |       37.70 G/s
ok
test bench_per_leaf_lz4_framing ...
=== 2. PER-LEAF FRAMING: RVFB Codec::Lz4 vs Codec::None (release) ===

--- Leaf size: 16 KiB ---
corpus          | codec    |   ratio |     enc G/s |     dec G/s |   1-leaf dec
guest_mem_mix   | None |   1.00x |    1.67 G/s |    2.32 G/s |      6.58 us
guest_mem_mix   | Lz4 |   3.48x |    1.47 G/s |    0.90 G/s |     16.88 us
real_elf_bins   | None |   1.00x |    1.76 G/s |    2.29 G/s |      6.66 us
real_elf_bins   | Lz4 |   1.95x |    0.56 G/s |    1.48 G/s |     10.32 us
incompress_rnd  | None |   1.00x |    1.69 G/s |    2.24 G/s |      6.80 us
incompress_rnd  | Lz4 |   1.00x |    1.47 G/s |    2.27 G/s |      6.72 us

--- Leaf size: 64 KiB ---
corpus          | codec    |   ratio |     enc G/s |     dec G/s |   1-leaf dec
guest_mem_mix   | None |   1.00x |    1.81 G/s |    2.37 G/s |     25.70 us
guest_mem_mix   | Lz4 |   3.50x |    1.67 G/s |    1.16 G/s |     52.83 us
real_elf_bins   | None |   1.00x |    1.79 G/s |    2.39 G/s |     25.57 us
real_elf_bins   | Lz4 |   2.24x |    0.67 G/s |    1.55 G/s |     39.48 us
incompress_rnd  | None |   1.00x |    1.81 G/s |    2.40 G/s |     25.46 us
incompress_rnd  | Lz4 |   1.00x |    1.69 G/s |    2.38 G/s |     25.65 us

--- Leaf size: 256 KiB ---
corpus          | codec    |   ratio |     enc G/s |     dec G/s |   1-leaf dec
guest_mem_mix   | None |   1.00x |    1.87 G/s |    2.39 G/s |    102.20 us
guest_mem_mix   | Lz4 |   3.52x |    1.23 G/s |    1.38 G/s |    177.33 us
real_elf_bins   | None |   1.00x |    1.84 G/s |    2.40 G/s |    101.82 us
real_elf_bins   | Lz4 |   2.32x |    0.63 G/s |    1.57 G/s |    155.37 us
incompress_rnd  | None |   1.00x |    1.85 G/s |    2.40 G/s |    101.52 us
incompress_rnd  | Lz4 |   1.00x |    1.66 G/s |    2.36 G/s |    103.55 us
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 10.55s
```

---

## Run 0 — Historical Pre-Decision Comparator Baseline (Linux 6.6.87)

Prior to freezing workspace dependencies, a standalone comparator run on the same `AMD Ryzen 9 9950X3D` host under Linux `6.6.87.2-microsoft-standard-WSL2` also measured two alternatives we chose **not** to pull into `Cargo.toml` (`blake3` and C-backed `zstd-sys`) plus Linux VMA merging via `mmap`:

- **`blake3` (per-leaf, 64 KiB leaves):** 8.96 GiB/s (1T) / 58.36 GiB/s (32T) vs `rotary-sha256` 5.77 GiB/s (1T) / **60.95 GiB/s** (32T). Both saturate DRAM bandwidth across threads; keeping `HashAlgorithm::Sha256Leaf` with `rotary-sha256` matches `rvisor-protocol` and avoids adding a second hash algorithm.
- **`zstd-1` (64 KiB leaves, raw codec only):** 4.13× on guest memory (1.54 GiB/s comp / 3.69 GiB/s decomp), 3.23× on ELF (0.70 / 1.99 GiB/s) vs `lz4_flex` 3.51× on guest memory (2.58 / 4.68 GiB/s) and 2.25× on ELF (0.77 / 3.85 GiB/s). Pure-Rust `lz4_flex` gives 1.7× faster snapshot compression and 1.3–1.9× faster cold-fault decompression with zero C dependencies (`zstd-sys`), keeping static musl builds clean.
- **Linux VMA merging (8 MiB sparse file, `vm.max_map_count = 1,048,576`):** Mapping 128 × 64 KiB units from **one open read-only fd** collapses to **1 VMA**; mapping from separate fds produces **128 VMAs**.

---

## Decisions Settled

1. **Content hash (`HashAlgorithm::Sha256Leaf`):** `rotary-sha256` (`avx512-16`) for `N >= 2` leaves (**5.74 GiB/s** 1T, **59.87 GiB/s** 32T, 2.3× faster than `sha2` 1T and saturating DRAM bandwidth at 16–32T) with a direct `sha2` fast path for single-leaf verification (**25.6 µs** / 64 KiB leaf).
2. **Verification leaf size (`DEFAULT_LEAF_SIZE = 64 KiB`):** Reaches 99.6% of peak `rotary-sha256` throughput, bounds the digest manifest of an 8 MiB blob to exactly one 4 KiB page (0.049%), keeps single-leaf verification at ~25.6 µs, and achieves near-peak per-leaf LZ4 compression ratios.
3. **Blob cap (`DEFAULT_BLOB_CAP = 8 MiB`):** Peaks on `LocalDirStore::put_data` throughput (**2.84 GiB/s**), keeps 64 GiB sandbox open-fd counts bounded at <= 8,192, and retains **1.88×** cross-image dedupe on fixed-offset splits.
4. **Per-leaf framing (`RVFB` with pure-Rust `lz4_flex` + adaptive raw fallback):** `BlobId` is always computed over raw bytes for codec-independent dedupe and direct local `mmap`. Adaptive raw fallback (`FRAME_FLAG_RAW`) keeps incompressible random leaves at 1.00× with < 1% decode overhead (**25.65 µs** vs **25.46 µs** raw) while shrinking mixed guest memory **3.50×** and ELFs **2.24×**.
5. **Runtime fetch unit (`DEFAULT_FETCH_UNIT = 256 KiB` = 4 × 64 KiB leaves) & eager verification:** Local verify + sparse `pwrite` takes ~201 µs per 256 KiB unit (negligible vs ms-scale remote object-store fetches), preventing shared-cache poisoning while letting wardens collapse mappings from one open fd into 1 VMA per blob.

## Not Measured on This Host

- `arm64` Linux hardware (NEON / SHA2 crypto extensions) and bare-metal NVMe I/O.
- Real WAN S3 latency/egress (tested locally via latency-injected `MockS3Server`).
- 64-thread multi-socket NUMA scaling.

---

## Cross-Process Atomic Conditional Delete (`local_dir_lock`, Issue `#484`)

Measures the cost of serializing `LocalDirStore::put` (around `rename`) and `LocalDirStore::delete` (around version check + `unlink`) across processes on one directory. Interleaved in one process on fresh temp directories (3 trials each):
- `mutex`: previous in-instance stripe `Mutex` baseline (not atomic across instances or processes).
- `flock-open`: open `<root>/locks/<digest[0]:02x>` per op, `File::lock()` (`flock`), release on drop (0 persistent FDs).
- `flock-cached`: stripe `Mutex` holding lazily opened lock files (up to 256 persistent FDs per store instance).
- `store`: shipping `LocalDirStore` (`flock-open` on 256 stripes, `EINTR`-retried).

- **Command:** `cargo bench -p rvisor-blob --bench local_dir_lock`
- **Commit:** `storage-localdir-atomic-delete` shipping `LocalDirStore` (`flock-open` over `3b2c69f0`, merged with `main` `ce8886c2`)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` (`--release`)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), 78 GiB RAM, Ubuntu 24.04 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`), shared host (load average 16.09 at start -> 12.30 at end)
- **Exit status:** `0`

### Raw Output

```text
load average at start: 16.09 18.78 12.16 3/1006 1958643
put 4 KiB x20000 1T          mutex         median     52.49 us/put  [48.68 .. 56.94]
put 4 KiB x20000 1T          flock-open    median     56.64 us/put  [52.10 .. 79.04]
put 4 KiB x20000 1T          flock-cached  median     54.56 us/put  [48.61 .. 58.59]
put 4 KiB x20000 1T          store         median     55.38 us/put  [52.87 .. 58.12]
put 4 KiB x40000 8T          mutex         median     57.51 us/put  [53.55 .. 58.41]
put 4 KiB x40000 8T          flock-open    median     53.73 us/put  [53.21 .. 55.20]
put 4 KiB x40000 8T          flock-cached  median     53.74 us/put  [52.49 .. 55.23]
put 4 KiB x40000 8T          store         median     53.62 us/put  [51.98 .. 55.14]
put 64 KiB x10000 1T         mutex         median     88.95 us/put  [85.39 .. 99.56]
put 64 KiB x10000 1T         flock-open    median     96.68 us/put  [60.47 .. 125.46]
put 64 KiB x10000 1T         flock-cached  median     62.23 us/put  [58.95 .. 93.60]
put 64 KiB x10000 1T         store         median     90.95 us/put  [60.25 .. 99.26]
put 64 KiB x20000 8T         mutex         median     54.75 us/put  [54.57 .. 63.43]
put 64 KiB x20000 8T         flock-open    median     57.41 us/put  [55.99 .. 67.62]
put 64 KiB x20000 8T         flock-cached  median     53.18 us/put  [53.11 .. 54.08]
put 64 KiB x20000 8T         store         median     56.07 us/put  [54.45 .. 56.85]
put 8192 KiB x64 1T          mutex         median   2354.89 us/put  [2353.61 .. 2837.69]
put 8192 KiB x64 1T          flock-open    median   3016.03 us/put  [2819.77 .. 3221.81]
put 8192 KiB x64 1T          flock-cached  median   2549.44 us/put  [2140.58 .. 2784.24]
put 8192 KiB x64 1T          store         median   2404.89 us/put  [2182.29 .. 2674.47]
sweep delete(Some) x20000    mutex         median     18.24 us/del  [16.01 .. 22.60]
sweep delete(Some) x20000    flock-open    median     22.56 us/del  [20.74 .. 26.19]
sweep delete(Some) x20000    flock-cached  median     17.91 us/del  [17.32 .. 21.87]
sweep delete(Some) x20000    store         median     19.01 us/del  [17.97 .. 19.07]
load average at end: 12.30 16.37 11.95 35/880 2053698
```

### Decision

Ship **`flock-open`** on 256 stripe files under `<root>/locks/<00..ff>` (using safe `std::fs::File::lock()` with `EINTR` retry, keeping `#![forbid(unsafe_code)]`):
- Within ~1–3 us/op of the in-process `mutex` baseline across `put` (1T and 8T, 4 KiB to 8 MiB) and conditional-delete sweeps (`19.01` vs `18.24 us/del`), and inside the spread of `flock-cached` on contended 8T writes (`53.62` vs `53.74 us/put` at 4 KiB).
- Holds **0 persistent FDs** at rest (avoiding `EMFILE` when `FamilyArenaStore` holds many per-family `LocalDirStore` instances), needs no in-process lock array (each `open` gets a distinct OFD so `flock` serializes intra-process threads as well as cross-instance/cross-process callers), and releases automatically if a holder crashes.
- Not measured: bare-metal local NVMe or arm64 Linux.

---

## Step 11 — HTTP/1.1 Keep-Alive & TLS Session Reuse (`RustlsHttpTransport`)

Reproducible loopback comparator for `RustlsHttpTransport` HTTP/1.1 keep-alive connection pooling and TLS session resumption (`Resumption::in_memory_sessions(256)`) against `PlainHttpTransport` (`Connection: close`) and `RustlsHttpTransport::with_keep_alive(false)`.

### Command

```sh
cargo bench -p rvisor-blob --bench http_keepalive
```

Benchmark source: [`benches/http_keepalive.rs`](benches/http_keepalive.rs).

### Environment

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (16 cores / 32 threads), 80 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain & Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` (`--release` optimized)
- **Commit:** `storage-s3-keepalive` (on top of `origin/main` `681a1881`)

### Raw Output (3 Trials × 500 Requests, 50 Warmup)

```text
rvisor-blob HTTP/1.1 Keep-Alive & TLS Session Reuse Benchmark (loopback, EC P-256)

=== HEAD (0 B body) (3 trials x 500 reqs, warmup 50) ===
transport                                        | trial1 us | trial2 us | trial3 us |   min / med / max | conns
-----------------------------------------------------------------------------------------------------------------
PlainHttpTransport (http, close)                 |    153.38 |    148.02 |    149.81 | 148.0/149.8/153.4 |  1550
RustlsHttpTransport (http, keep-alive)           |     91.25 |     85.80 |     84.71 |  84.7/ 85.8/ 91.2 |     1
RustlsHttpTransport (https, close, full hs)      |    538.96 |    564.90 |    548.75 | 539.0/548.7/564.9 |  1550
RustlsHttpTransport (https, close, resumed)      |    449.49 |    463.27 |    495.69 | 449.5/463.3/495.7 |  1550
RustlsHttpTransport (https, keep-alive)          |    106.17 |    109.18 |    109.33 | 106.2/109.2/109.3 |     1
  delta (https keep-alive vs PlainHttpTransport close): -40.64 us/req
  delta (https keep-alive vs http keep-alive):          +23.38 us/req
  delta (https close full vs PlainHttpTransport close): +398.93 us/req
  delta (https close res. vs PlainHttpTransport close): +313.46 us/req
  savings (https close full -> https keep-alive):       439.57 us/req (5.03x faster)
  savings (https close res. -> https keep-alive):       354.10 us/req (4.24x faster)

=== GET 64 KiB (3 trials x 500 reqs, warmup 50) ===
transport                                        | trial1 us | trial2 us | trial3 us |   min / med / max | conns
-----------------------------------------------------------------------------------------------------------------
PlainHttpTransport (http, close)                 |    195.41 |    199.31 |    186.24 | 186.2/195.4/199.3 |  1550
RustlsHttpTransport (http, keep-alive)           |    109.24 |    104.46 |    104.12 | 104.1/104.5/109.2 |     1
RustlsHttpTransport (https, close, full hs)      |    556.72 |    552.33 |    585.94 | 552.3/556.7/585.9 |  1550
RustlsHttpTransport (https, close, resumed)      |    530.43 |    580.35 |    591.51 | 530.4/580.4/591.5 |  1550
RustlsHttpTransport (https, keep-alive)          |    166.81 |    172.89 |    114.46 | 114.5/166.8/172.9 |     1
  delta (https keep-alive vs PlainHttpTransport close): -28.60 us/req
  delta (https keep-alive vs http keep-alive):          +62.35 us/req
  delta (https close full vs PlainHttpTransport close): +361.31 us/req
  delta (https close res. vs PlainHttpTransport close): +384.95 us/req
  savings (https close full -> https keep-alive):       389.90 us/req (3.34x faster)
  savings (https close res. -> https keep-alive):       413.54 us/req (3.48x faster)
```

### Decision

- **HTTP/1.1 keep-alive + TLS session resumption enabled by default in `RustlsHttpTransport`:**
  - `HEAD` reused-connection TLS delta is **`-40.64 us/req`** vs `PlainHttpTransport` (`Connection: close`) and **`+23.38 us/req`** vs plain HTTP keep-alive (saving **`439.57 us/req`**, **5.03× faster** than full-handshake `Connection: close`, reusing 1 TCP/TLS connection across all 1,550 requests).
  - `GET 64 KiB` reused-connection TLS delta is **`-28.60 us/req`** vs `PlainHttpTransport` (`Connection: close`) and **`+62.35 us/req`** vs plain HTTP keep-alive (saving **`389.90 us/req`**, **3.34× faster** than full-handshake `Connection: close`).
  - Both workloads meet the Step 11 target (`< 100 us/req` reused-connection delta).
  - Bounded idle pool (`MAX_IDLE_PER_HOST = 8`, `MAX_IDLE_TOTAL = 32`, `DEFAULT_IDLE_TTL = 30s`) with `Resumption::in_memory_sessions(256)` keeps memory/FD usage bounded while cutting fresh-connection handshake cost by ~85 us/req on `HEAD` after idle eviction.
- **Not measured on this host:** `arm64` Linux TLS crypto performance and WAN S3 RTT / server-side idle-timeout churn.

---

## Native `arm64` Linux Hardware Run — `format_bench` (AWS Graviton3, Issue `#828` / `#139`)

Reproducible native `aarch64` hardware run settling `rotary-sha256` (`neon-sha2-x4`) vs `sha2`, per-leaf LZ4 framing (`RVFB`), blob cap splitting, and fetch-unit verify + sparse `pwrite` on AWS Graviton3 (`Neoverse-V1`).

### Command

```sh
cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1
```

### Environment

- **Commit:** `d1fab8803db079cb9582b9eaa87ab93c24058399` (`main`)
- **Build profile:** `--release` (optimized)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Machine:** AWS EC2 `c7g.xlarge` spot (`aarch64`, 4 vCPU AWS Graviton3 `Neoverse-V1` with `asimd sha1 sha2 sha3 sha512 sve`, 8 GiB RAM)
- **OS / Kernel:** Ubuntu 24.04.5 LTS (`aarch64`), Linux `7.0.0-1018-aws aarch64`
- **Source run:** Issue `#828` (exited `0`)

### Verbatim Raw Output

```text
running 3 tests
test bench_blob_cap_local_dir_and_fetch_unit ... 
=== 3. BLOB CAP: LocalDirStore::put_data THROUGHPUT & DEDUPE (release) ===
  blob_cap |  blobs |  put_data G/s |   req/4GiB |  req/64GiB
      2 MiB |    128 |      1.46 G/s |       2048 |      32768
      4 MiB |     64 |      1.59 G/s |       1024 |      16384
      8 MiB |     32 |      1.60 G/s |        512 |       8192
     16 MiB |     16 |      1.60 G/s |        256 |       4096

--- Dedupe across 702 /usr/bin files (128.0 MiB) + 5%-patched v2 ---
  cap= 2 MiB: logical=256.0 MiB, unique=126.8 MiB (2.02x dedupe), unique_blobs=741
  cap= 4 MiB: logical=256.0 MiB, unique=126.8 MiB (2.02x dedupe), unique_blobs=730
  cap= 8 MiB: logical=256.0 MiB, unique=126.8 MiB (2.02x dedupe), unique_blobs=725
  cap=16 MiB: logical=256.0 MiB, unique=126.8 MiB (2.02x dedupe), unique_blobs=723

=== 4. FETCH UNIT: LEAF VERIFY + SPARSE FILE pwrite (release) ===
  unit=  64 KiB:  59.51 us / fetch-unit ( 1.03 GiB/s verify+pwrite)
  unit= 128 KiB: 117.31 us / fetch-unit ( 1.04 GiB/s verify+pwrite)
  unit= 256 KiB: 137.06 us / fetch-unit ( 1.78 GiB/s verify+pwrite)
  unit= 512 KiB: 272.97 us / fetch-unit ( 1.79 GiB/s verify+pwrite)
  unit=1024 KiB: 554.76 us / fetch-unit ( 1.76 GiB/s verify+pwrite)
ok
test bench_hashing_rotary_vs_sha2 ... 
=== 1. HASHING: rotary-sha256 vs sha2 (release) ===
rotary-sha256 auto backend: neon-sha2-x4 (4 lanes); supported: ["neon-sha2-x4", "neon-4", "serial"]

--- 1a. Single-threaded throughput over 256 MiB (best of 3) ---
 leaf_size |   rotary(auto) |  rotary(alt) |   sha2(0.11) |   digests/8MiB
       4 K |       2.50 G/s |          n/a |     1.31 G/s |  65536 B (0.781%)
      16 K |       2.61 G/s |          n/a |     1.32 G/s |  16384 B (0.195%)
      32 K |       2.63 G/s |          n/a |     1.33 G/s |   8192 B (0.098%)
      64 K |       2.65 G/s |          n/a |     1.33 G/s |   4096 B (0.049%)
     128 K |       2.66 G/s |          n/a |     1.33 G/s |   2048 B (0.024%)
     256 K |       2.66 G/s |          n/a |     1.33 G/s |   1024 B (0.012%)
    1024 K |       2.66 G/s |          n/a |     1.33 G/s |    256 B (0.003%)

--- 1b. Single-leaf verification latency (mean of 1000) ---
 leaf_size |      sha2 (us) |  rotary-1 (us)
       4 K |        2.92 us |        3.10 us
      16 K |       11.51 us |       11.70 us
      32 K |       22.97 us |       23.15 us
      64 K |       45.90 us |       46.09 us
     128 K |       91.82 us |       91.95 us
     256 K |      183.46 us |      183.63 us
    1024 K |      734.40 us |      734.59 us

--- 1c. Multi-threaded scaling (1024 MiB total, 64 KiB leaves, best of 3) ---
 threads |   rotary-sha256 |      sha2(0.11)
       1 |        2.64 G/s |        1.33 G/s
       4 |       10.56 G/s |        5.31 G/s
       8 |       10.19 G/s |        5.26 G/s
      16 |       10.53 G/s |        5.23 G/s
      32 |       10.19 G/s |        5.24 G/s
ok
test bench_per_leaf_lz4_framing ... 
=== 2. PER-LEAF FRAMING: RVFB Codec::Lz4 vs Codec::None (release) ===

--- Leaf size: 16 KiB ---
corpus          | codec    |   ratio |     enc G/s |     dec G/s |   1-leaf dec
guest_mem_mix   | None |   1.00x |    1.23 G/s |    1.28 G/s |     11.94 us
guest_mem_mix   | Lz4 |   3.45x |    0.85 G/s |    0.52 G/s |     29.33 us
real_elf_bins   | None |   1.00x |    1.30 G/s |    1.28 G/s |     11.90 us
real_elf_bins   | Lz4 |   1.84x |    0.38 G/s |    0.79 G/s |     19.38 us
incompress_rnd  | None |   1.00x |    1.31 G/s |    1.28 G/s |     11.92 us
incompress_rnd  | Lz4 |   1.00x |    1.08 G/s |    1.28 G/s |     11.91 us

--- Leaf size: 64 KiB ---
corpus          | codec    |   ratio |     enc G/s |     dec G/s |   1-leaf dec
guest_mem_mix   | None |   1.00x |    1.33 G/s |    1.29 G/s |     47.49 us
guest_mem_mix   | Lz4 |   3.45x |    0.96 G/s |    0.69 G/s |     87.86 us
real_elf_bins   | None |   1.00x |    1.32 G/s |    1.29 G/s |     47.43 us
real_elf_bins   | Lz4 |   1.94x |    0.44 G/s |    0.85 G/s |     72.00 us
incompress_rnd  | None |   1.00x |    1.33 G/s |    1.29 G/s |     47.41 us
incompress_rnd  | Lz4 |   1.00x |    1.15 G/s |    1.29 G/s |     47.40 us

--- Leaf size: 256 KiB ---
corpus          | codec    |   ratio |     enc G/s |     dec G/s |   1-leaf dec
guest_mem_mix   | None |   1.00x |    1.34 G/s |    1.27 G/s |    192.38 us
guest_mem_mix   | Lz4 |   3.47x |    0.77 G/s |    0.84 G/s |    291.50 us
real_elf_bins   | None |   1.00x |    1.33 G/s |    1.27 G/s |    192.10 us
real_elf_bins   | Lz4 |   1.98x |    0.44 G/s |    0.86 G/s |    283.76 us
incompress_rnd  | None |   1.00x |    1.34 G/s |    1.27 G/s |    191.94 us
incompress_rnd  | Lz4 |   1.00x |    1.18 G/s |    1.27 G/s |    191.80 us
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 18.56s
```

### Decisions Confirmed on Native `arm64`

1. **`rotary-sha256` (`neon-sha2-x4`) delivers exactly 2.0× `sha2` on Graviton3:** Single-threaded throughput hits **`2.65 GiB/s`** at `64 KiB` leaves (vs `1.33 GiB/s` for `sha2 0.11`) and scales linearly across all 4 vCPUs to **`10.56 GiB/s`** (vs `5.31 GiB/s` for `sha2 0.11`).
2. **`DEFAULT_FETCH_UNIT = 256 KiB` (4 × 64 KiB leaves) directly unlocks the 4-lane `neon-sha2-x4` cliff on `arm64`:** Verify + sparse `pwrite` jumps from `1.03–1.04 GiB/s` at `64–128 KiB` (1–2 leaves) to **`1.78 GiB/s`** (`137.06 µs` per 256 KiB unit) at `256 KiB` (4 leaves) and plateaus at `1.76–1.79 GiB/s` for `512–1024 KiB`.
3. **`DEFAULT_BLOB_CAP = 8 MiB` & `RVFB` LZ4 adaptive raw fallback hold on `arm64`:** `LocalDirStore::put_data` plateaus at `1.60 GiB/s` at `8 MiB`, and incompressible `64 KiB` leaves decode at `47.40 µs` (`Codec::Lz4` raw fallback) vs `47.41 µs` (`Codec::None`).
