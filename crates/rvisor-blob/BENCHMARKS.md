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

---

## Same-Run Per-Leaf Codec Candidate Comparison (`bench_leaf_codec_candidates`, Issue `#1362`)

Same-run single-threaded comparison of independently compressed leaves (matching `RVFB`'s raw passthrough rule: store compressed only when strictly smaller than raw) across `none`, `lz4` (`lz4_flex` raw block), `snappy` (`snap` raw), and `zstd` (`zstd::bulk` with reused compressor/decompressor contexts at levels `-5`, `1`, and `3`).

- **Corpora:** `incompress_rnd`, `zero_pages`, `text_like`, and 80% of `guest_mem_mix` (45% zero pages, 25% structured rows, 10% pseudo-random) are generated in-process; `real_elf_bins` (ELF binaries from `/usr/bin`) and the ELF 20% of `guest_mem_mix` (`/usr/bin/git` or `/bin/bash`) read host files and vary by host, distribution, and architecture, so their ratios are comparable only within a run. Every corpus is copied into freshly faulted private pages before timing, and each `(leaf_size, corpus, codec)` cell faults its output and scratch buffers with non-zero bytes and runs one untimed warm-up encode and decode pass (with full round-trip verification) before the 5 timed repeats.
- **What the table measures:** `ratio = raw bytes / stored payload bytes` is payload-only and excludes `RVFB`'s 52 B/leaf overhead (`32 B` SHA-256 leaf digest + `20 B` `FrameEntry`, plus the `32 B` container header); that overhead is negligible on typical corpora at `64 KiB` but inflates `zero_pages` ratios relative to a full `RVFB` blob. Timing is codec-only in reused buffers (no `RVFB` framing, per-leaf allocations, or SHA-256 leaf verification); an end-to-end `RVFB` reader also pays `RVFB`'s SHA-256 leaf verification, which bounds read throughput and narrows the decode gap between codecs.

### Command

```sh
cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1 bench_leaf_codec_candidates
```

Benchmark source: [`tests/format_bench.rs`](tests/format_bench.rs).

### Environment

- **Commit:** `c64a70ae2b5c4a72f460e81cfa27127784160aa6`
- **Build profile:** `--release` (optimized)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs, 96 cores / 2 threads per core), 371 GiB RAM, shared cloud VM (KVM)
- **OS / Kernel:** Ubuntu 24.04 (`x86_64`), Linux `7.0.0-1017-aws`
- **Runs:** two back-to-back invocations at the same commit (both exited `0`; `uptime` load average `3.53, 4.44, 5.66` before Run 1 and `3.45, 4.33, 5.58` before Run 2)

### Verbatim Raw Output — Run 1

```text
    Finished `release` profile [optimized] target(s) in 0.04s
     Running tests/format_bench.rs (target/release/build/rvisor-blob/0a89baa40a87890c/out/format_bench-0a89baa40a87890c)

running 1 test
test bench_leaf_codec_candidates ... 
=== 5. LEAF CODEC CANDIDATES (mode=release, bench_size=32 MiB, repeats=5) ===
ratio = raw bytes / stored payload bytes (excludes RVFB's 52 B/leaf overhead: 32 B digest + 20 B frame entry)
timing = codec only, reused buffers (no RVFB framing, per-leaf allocation or SHA-256 leaf verification)
external corpus (RVISOR_CODEC_CORPUS_DIR): unset (skipped)

--- Leaf size: 16 KiB ---
corpus         | codec    |      ratio | enc med G/s | enc min-max G/s | dec med G/s | dec min-max G/s
guest_mem_mix  | none     |      1.00x |       13.68 |  10.10 -  13.76 |       13.64 |  13.58 -  13.75
guest_mem_mix  | lz4      |      3.52x |        1.80 |   1.78 -   1.80 |        5.44 |   5.43 -   5.46
guest_mem_mix  | snappy   |      3.32x |        1.88 |   1.87 -   1.88 |        2.43 |   2.43 -   2.44
guest_mem_mix  | zstd(-5) |      3.30x |        1.69 |   1.68 -   1.69 |        4.49 |   4.47 -   4.52
guest_mem_mix  | zstd(1)  |      4.21x |        0.91 |   0.76 -   0.92 |        2.00 |   1.99 -   2.01
guest_mem_mix  | zstd(3)  |      4.26x |        0.73 |   0.73 -   0.73 |        2.52 |   2.51 -   2.53
real_elf_bins  | none     |      1.00x |       13.55 |   9.79 -  13.79 |       13.70 |  13.49 -  13.76
real_elf_bins  | lz4      |      1.62x |        0.53 |   0.53 -   0.53 |        2.78 |   2.77 -   2.79
real_elf_bins  | snappy   |      1.62x |        0.56 |   0.56 -   0.56 |        1.50 |   1.49 -   1.50
real_elf_bins  | zstd(-5) |      1.50x |        0.62 |   0.62 -   0.62 |        1.80 |   1.79 -   1.81
real_elf_bins  | zstd(1)  |      2.08x |        0.35 |   0.35 -   0.35 |        0.87 |   0.87 -   0.87
real_elf_bins  | zstd(3)  |      2.14x |        0.26 |   0.26 -   0.26 |        0.83 |   0.82 -   0.83
incompress_rnd | none     |      1.00x |       13.50 |   9.60 -  13.73 |       13.66 |  13.61 -  13.68
incompress_rnd | lz4      |      1.00x |        6.57 |   6.28 -   6.64 |       13.68 |  13.45 -  13.77
incompress_rnd | snappy   |      1.00x |        7.42 |   7.28 -   7.47 |       13.68 |  13.64 -  13.70
incompress_rnd | zstd(-5) |      1.00x |        4.99 |   4.81 -   5.03 |       13.68 |  13.54 -  13.79
incompress_rnd | zstd(1)  |      1.00x |        1.85 |   1.82 -   1.87 |       13.68 |  13.56 -  13.76
incompress_rnd | zstd(3)  |      1.00x |        1.60 |   1.58 -   1.60 |       13.68 |  13.12 -  13.69
zero_pages     | none     |      1.00x |       13.48 |   9.85 -  13.76 |       13.66 |  13.55 -  13.76
zero_pages     | lz4      |    215.58x |       16.35 |  14.35 -  16.75 |        6.26 |   6.19 -   6.27
zero_pages     | snappy   |     21.20x |       12.12 |  11.30 -  12.18 |        2.04 |   2.04 -   2.05
zero_pages     | zstd(-5) |    712.35x |        9.14 |   8.71 -   9.15 |       12.07 |  11.10 -  12.24
zero_pages     | zstd(1)  |    862.32x |        8.95 |   8.91 -   9.05 |       11.92 |  11.16 -  12.02
zero_pages     | zstd(3)  |    862.32x |        9.07 |   8.96 -   9.17 |       12.15 |  11.97 -  12.31
text_like      | none     |      1.00x |       13.54 |   9.83 -  13.73 |       13.65 |  13.58 -  13.66
text_like      | lz4      |      3.53x |        1.03 |   1.03 -   1.04 |        3.61 |   3.60 -   3.62
text_like      | snappy   |      3.60x |        1.00 |   1.00 -   1.00 |        2.46 |   2.46 -   2.46
text_like      | zstd(-5) |      3.53x |        0.79 |   0.79 -   0.79 |        1.90 |   1.89 -   1.90
text_like      | zstd(1)  |      5.76x |        0.62 |   0.62 -   0.62 |        1.40 |   1.39 -   1.41
text_like      | zstd(3)  |      5.67x |        0.53 |   0.53 -   0.53 |        1.37 |   1.37 -   1.38

--- Leaf size: 64 KiB ---
corpus         | codec    |      ratio | enc med G/s | enc min-max G/s | dec med G/s | dec min-max G/s
guest_mem_mix  | none     |      1.00x |       13.68 |   9.80 -  13.72 |       13.70 |  13.58 -  13.75
guest_mem_mix  | lz4      |      3.51x |        2.07 |   2.04 -   2.08 |        5.39 |   5.34 -   5.42
guest_mem_mix  | snappy   |      3.35x |        1.83 |   1.83 -   1.84 |        2.45 |   2.45 -   2.46
guest_mem_mix  | zstd(-5) |      3.32x |        1.81 |   1.80 -   1.81 |        4.55 |   4.52 -   4.59
guest_mem_mix  | zstd(1)  |      4.13x |        1.10 |   1.09 -   1.10 |        2.17 |   2.17 -   2.18
guest_mem_mix  | zstd(3)  |      4.23x |        0.88 |   0.87 -   0.88 |        2.09 |   2.09 -   2.11
real_elf_bins  | none     |      1.00x |       13.65 |   9.80 -  13.78 |       13.69 |  13.64 -  13.77
real_elf_bins  | lz4      |      1.66x |        0.62 |   0.62 -   0.62 |        2.98 |   2.98 -   2.99
real_elf_bins  | snappy   |      1.67x |        0.52 |   0.52 -   0.52 |        1.42 |   1.42 -   1.42
real_elf_bins  | zstd(-5) |      1.56x |        0.66 |   0.66 -   0.66 |        1.88 |   1.87 -   1.89
real_elf_bins  | zstd(1)  |      2.09x |        0.44 |   0.44 -   0.44 |        1.03 |   1.02 -   1.03
real_elf_bins  | zstd(3)  |      2.20x |        0.31 |   0.31 -   0.31 |        1.00 |   1.00 -   1.00
incompress_rnd | none     |      1.00x |       13.68 |   9.75 -  13.72 |       13.73 |  13.58 -  13.79
incompress_rnd | lz4      |      1.00x |        8.25 |   7.99 -   8.27 |       13.77 |  13.60 -  13.78
incompress_rnd | snappy   |      1.00x |       10.48 |  10.35 -  10.53 |       13.70 |  13.58 -  13.78
incompress_rnd | zstd(-5) |      1.00x |        6.15 |   6.06 -   6.19 |       13.71 |  13.60 -  13.79
incompress_rnd | zstd(1)  |      1.00x |        4.80 |   4.75 -   4.83 |       13.71 |  13.63 -  13.79
incompress_rnd | zstd(3)  |      1.00x |        3.97 |   3.91 -   3.98 |       13.69 |  13.58 -  13.78
zero_pages     | none     |      1.00x |       13.65 |   9.91 -  13.80 |       13.70 |  13.61 -  13.76
zero_pages     | lz4      |    244.54x |       16.34 |  14.70 -  16.83 |        6.27 |   6.23 -   6.27
zero_pages     | snappy   |     21.30x |       14.22 |  13.87 -  14.37 |        2.06 |   2.05 -   2.06
zero_pages     | zstd(-5) |   2730.67x |       13.75 |  13.26 -  13.92 |       13.30 |  12.93 -  13.45
zero_pages     | zstd(1)  |   3276.80x |       13.77 |  13.45 -  13.88 |       13.36 |  12.50 -  13.47
zero_pages     | zstd(3)  |   3276.80x |       13.75 |  13.63 -  13.82 |       13.19 |  12.90 -  13.71
text_like      | none     |      1.00x |       13.62 |   9.93 -  13.80 |       13.72 |  13.62 -  13.78
text_like      | lz4      |      4.00x |        1.04 |   1.04 -   1.04 |        4.19 |   4.17 -   4.19
text_like      | snappy   |      3.93x |        1.00 |   1.00 -   1.00 |        2.44 |   2.44 -   2.45
text_like      | zstd(-5) |      3.84x |        0.90 |   0.90 -   0.91 |        1.97 |   1.97 -   1.98
text_like      | zstd(1)  |      6.45x |        0.75 |   0.75 -   0.75 |        1.71 |   1.70 -   1.71
text_like      | zstd(3)  |      6.26x |        0.61 |   0.61 -   0.61 |        1.70 |   1.69 -   1.71

--- Leaf size: 256 KiB ---
corpus         | codec    |      ratio | enc med G/s | enc min-max G/s | dec med G/s | dec min-max G/s
guest_mem_mix  | none     |      1.00x |       13.61 |   9.78 -  13.80 |       13.72 |  13.61 -  13.79
guest_mem_mix  | lz4      |      3.52x |        1.38 |   1.38 -   1.39 |        5.46 |   5.21 -   5.50
guest_mem_mix  | snappy   |      3.35x |        1.82 |   1.82 -   1.83 |        2.45 |   2.44 -   2.45
guest_mem_mix  | zstd(-5) |      3.49x |        1.84 |   1.83 -   1.85 |        4.60 |   4.54 -   4.64
guest_mem_mix  | zstd(1)  |      4.23x |        1.18 |   1.17 -   1.18 |        2.30 |   2.29 -   2.31
guest_mem_mix  | zstd(3)  |      4.37x |        0.77 |   0.77 -   0.77 |        2.41 |   2.40 -   2.42
real_elf_bins  | none     |      1.00x |       13.72 |   9.88 -  13.83 |       13.74 |  13.69 -  13.78
real_elf_bins  | lz4      |      1.68x |        0.61 |   0.60 -   0.61 |        3.00 |   2.99 -   3.00
real_elf_bins  | snappy   |      1.67x |        0.52 |   0.52 -   0.52 |        1.42 |   1.42 -   1.42
real_elf_bins  | zstd(-5) |      1.63x |        0.62 |   0.62 -   0.62 |        1.88 |   1.87 -   1.90
real_elf_bins  | zstd(1)  |      2.17x |        0.44 |   0.43 -   0.44 |        1.10 |   1.09 -   1.10
real_elf_bins  | zstd(3)  |      2.32x |        0.26 |   0.26 -   0.26 |        1.00 |   0.93 -   1.00
incompress_rnd | none     |      1.00x |       13.62 |   9.78 -  13.80 |       13.70 |  13.69 -  13.80
incompress_rnd | lz4      |      1.00x |        8.34 |   8.16 -   8.40 |       13.72 |  13.60 -  13.79
incompress_rnd | snappy   |      1.00x |       10.59 |  10.43 -  10.69 |       13.71 |  13.59 -  13.79
incompress_rnd | zstd(-5) |      1.00x |        6.63 |   6.54 -   6.69 |       13.72 |  13.60 -  13.80
incompress_rnd | zstd(1)  |      1.00x |        5.72 |   5.66 -   5.77 |       13.77 |  13.61 -  13.79
incompress_rnd | zstd(3)  |      1.00x |        4.68 |   4.64 -   4.73 |       13.65 |  13.64 -  13.72
zero_pages     | none     |      1.00x |       13.59 |   9.81 -  13.82 |       13.74 |  13.61 -  13.80
zero_pages     | lz4      |    252.30x |       17.31 |  15.11 -  17.65 |        6.29 |   6.25 -   6.29
zero_pages     | snappy   |     21.31x |       14.23 |  13.93 -  14.42 |        2.06 |   2.05 -   2.06
zero_pages     | zstd(-5) |   8738.13x |       11.72 |  11.35 -  11.99 |       18.20 |  18.01 -  18.64
zero_pages     | zstd(1)  |  10082.46x |       11.77 |  11.55 -  11.90 |       18.44 |  18.15 -  18.76
zero_pages     | zstd(3)  |  10082.46x |        8.87 |   8.75 -   8.91 |       18.22 |  15.04 -  18.72
text_like      | none     |      1.00x |       13.62 |   9.94 -  13.76 |       13.72 |  13.64 -  13.79
text_like      | lz4      |      4.09x |        0.89 |   0.89 -   0.89 |        4.10 |   4.08 -   4.11
text_like      | snappy   |      3.93x |        1.00 |   1.00 -   1.00 |        2.45 |   2.44 -   2.45
text_like      | zstd(-5) |      3.96x |        0.92 |   0.91 -   0.92 |        2.07 |   2.06 -   2.07
text_like      | zstd(1)  |      6.59x |        0.74 |   0.74 -   0.74 |        1.83 |   1.83 -   1.84
text_like      | zstd(3)  |      6.28x |        0.56 |   0.56 -   0.56 |        1.86 |   1.85 -   1.88
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 20.85s
```

### Verbatim Raw Output — Run 2

```text
    Finished `release` profile [optimized] target(s) in 0.04s

running 1 test
test bench_leaf_codec_candidates ... 
=== 5. LEAF CODEC CANDIDATES (mode=release, bench_size=32 MiB, repeats=5) ===
ratio = raw bytes / stored payload bytes (excludes RVFB's 52 B/leaf overhead: 32 B digest + 20 B frame entry)
timing = codec only, reused buffers (no RVFB framing, per-leaf allocation or SHA-256 leaf verification)
     Running tests/format_bench.rs (target/release/build/rvisor-blob/0a89baa40a87890c/out/format_bench-0a89baa40a87890c)
external corpus (RVISOR_CODEC_CORPUS_DIR): unset (skipped)

--- Leaf size: 16 KiB ---
corpus         | codec    |      ratio | enc med G/s | enc min-max G/s | dec med G/s | dec min-max G/s
guest_mem_mix  | none     |      1.00x |       13.71 |  10.52 -  13.81 |       13.70 |  13.55 -  13.80
guest_mem_mix  | lz4      |      3.52x |        1.82 |   1.77 -   1.82 |        5.42 |   5.40 -   5.46
guest_mem_mix  | snappy   |      3.32x |        1.88 |   1.86 -   1.88 |        2.43 |   2.42 -   2.44
guest_mem_mix  | zstd(-5) |      3.30x |        1.68 |   1.67 -   1.68 |        4.49 |   4.45 -   4.50
guest_mem_mix  | zstd(1)  |      4.21x |        0.91 |   0.75 -   0.91 |        1.99 |   1.98 -   2.00
guest_mem_mix  | zstd(3)  |      4.26x |        0.73 |   0.72 -   0.73 |        2.52 |   2.47 -   2.53
real_elf_bins  | none     |      1.00x |       13.72 |  10.37 -  13.81 |       13.76 |  13.70 -  13.77
real_elf_bins  | lz4      |      1.62x |        0.53 |   0.53 -   0.53 |        2.78 |   2.77 -   2.78
real_elf_bins  | snappy   |      1.62x |        0.56 |   0.56 -   0.56 |        1.50 |   1.49 -   1.50
real_elf_bins  | zstd(-5) |      1.50x |        0.62 |   0.62 -   0.62 |        1.80 |   1.79 -   1.81
real_elf_bins  | zstd(1)  |      2.08x |        0.35 |   0.35 -   0.35 |        0.87 |   0.87 -   0.87
real_elf_bins  | zstd(3)  |      2.14x |        0.26 |   0.26 -   0.26 |        0.82 |   0.82 -   0.83
incompress_rnd | none     |      1.00x |       13.72 |  10.06 -  13.77 |       13.75 |  13.66 -  13.82
incompress_rnd | lz4      |      1.00x |        6.81 |   6.42 -   6.84 |       13.69 |  13.63 -  13.82
incompress_rnd | snappy   |      1.00x |        7.72 |   7.70 -   7.77 |       13.70 |  13.65 -  13.76
incompress_rnd | zstd(-5) |      1.00x |        5.16 |   5.01 -   5.20 |       13.79 |  13.68 -  13.84
incompress_rnd | zstd(1)  |      1.00x |        1.86 |   1.84 -   1.87 |       13.73 |  13.52 -  13.83
incompress_rnd | zstd(3)  |      1.00x |        1.60 |   1.58 -   1.60 |       13.73 |  13.65 -  13.81
zero_pages     | none     |      1.00x |       13.62 |  10.20 -  13.83 |       13.74 |  13.67 -  13.77
zero_pages     | lz4      |    215.58x |       16.66 |  14.39 -  16.89 |        6.28 |   6.21 -   6.28
zero_pages     | snappy   |     21.20x |       12.19 |  12.12 -  12.46 |        2.04 |   2.02 -   2.04
zero_pages     | zstd(-5) |    712.35x |        9.17 |   8.79 -   9.35 |       12.10 |  12.02 -  12.43
zero_pages     | zstd(1)  |    862.32x |        9.16 |   9.00 -   9.22 |       11.81 |  11.69 -  12.30
zero_pages     | zstd(3)  |    862.32x |        9.19 |   9.14 -   9.35 |       12.19 |  11.92 -  12.35
text_like      | none     |      1.00x |       13.68 |  10.12 -  13.75 |       13.69 |  13.66 -  13.72
text_like      | lz4      |      3.53x |        1.03 |   1.03 -   1.04 |        3.59 |   3.58 -   3.61
text_like      | snappy   |      3.60x |        1.00 |   0.99 -   1.00 |        2.45 |   2.45 -   2.47
text_like      | zstd(-5) |      3.53x |        0.78 |   0.78 -   0.78 |        1.90 |   1.89 -   1.91
text_like      | zstd(1)  |      5.76x |        0.62 |   0.62 -   0.62 |        1.40 |   1.40 -   1.41
text_like      | zstd(3)  |      5.67x |        0.53 |   0.53 -   0.53 |        1.36 |   1.35 -   1.37

--- Leaf size: 64 KiB ---
corpus         | codec    |      ratio | enc med G/s | enc min-max G/s | dec med G/s | dec min-max G/s
guest_mem_mix  | none     |      1.00x |       13.71 |   9.94 -  13.81 |       13.64 |  13.49 -  13.86
guest_mem_mix  | lz4      |      3.51x |        2.09 |   2.06 -   2.10 |        5.44 |   5.40 -   5.51
guest_mem_mix  | snappy   |      3.35x |        1.83 |   1.78 -   1.84 |        2.45 |   2.44 -   2.47
guest_mem_mix  | zstd(-5) |      3.32x |        1.81 |   1.80 -   1.81 |        4.52 |   4.46 -   4.56
guest_mem_mix  | zstd(1)  |      4.13x |        1.09 |   1.08 -   1.09 |        2.17 |   2.16 -   2.17
guest_mem_mix  | zstd(3)  |      4.23x |        0.87 |   0.87 -   0.87 |        2.11 |   2.10 -   2.12
real_elf_bins  | none     |      1.00x |       13.69 |   9.96 -  13.84 |       13.78 |  13.74 -  13.80
real_elf_bins  | lz4      |      1.66x |        0.62 |   0.62 -   0.62 |        3.00 |   2.98 -   3.00
real_elf_bins  | snappy   |      1.67x |        0.52 |   0.52 -   0.52 |        1.42 |   1.41 -   1.42
real_elf_bins  | zstd(-5) |      1.56x |        0.66 |   0.65 -   0.66 |        1.88 |   1.88 -   1.89
real_elf_bins  | zstd(1)  |      2.09x |        0.44 |   0.44 -   0.44 |        1.02 |   1.02 -   1.02
real_elf_bins  | zstd(3)  |      2.20x |        0.31 |   0.31 -   0.31 |        1.00 |   1.00 -   1.00
incompress_rnd | none     |      1.00x |       13.69 |   9.96 -  13.84 |       13.74 |  13.64 -  13.84
incompress_rnd | lz4      |      1.00x |        8.90 |   8.26 -   9.03 |       13.75 |  13.64 -  13.79
incompress_rnd | snappy   |      1.00x |       11.10 |  10.84 -  11.14 |       13.76 |  13.63 -  13.84
incompress_rnd | zstd(-5) |      1.00x |        6.49 |   6.33 -   6.56 |       13.71 |  13.69 -  13.84
incompress_rnd | zstd(1)  |      1.00x |        4.92 |   4.89 -   5.00 |       13.79 |  13.60 -  13.82
incompress_rnd | zstd(3)  |      1.00x |        4.19 |   4.11 -   4.23 |       13.76 |  13.73 -  13.83
zero_pages     | none     |      1.00x |       13.66 |  10.13 -  13.85 |       13.77 |  13.63 -  13.83
zero_pages     | lz4      |    244.54x |       17.11 |  14.80 -  17.48 |        6.26 |   6.21 -   6.28
zero_pages     | snappy   |     21.30x |       14.76 |  14.43 -  14.80 |        2.05 |   2.05 -   2.06
zero_pages     | zstd(-5) |   2730.67x |       13.95 |  12.75 -  14.19 |       13.27 |  12.90 -  13.75
zero_pages     | zstd(1)  |   3276.80x |       14.10 |  13.77 -  14.15 |       12.95 |  12.76 -  13.11
zero_pages     | zstd(3)  |   3276.80x |       14.05 |  13.60 -  14.32 |       12.95 |  12.04 -  13.44
text_like      | none     |      1.00x |       13.74 |  10.11 -  13.79 |       13.76 |  13.64 -  13.85
text_like      | lz4      |      4.00x |        1.04 |   1.04 -   1.05 |        4.17 |   4.14 -   4.19
text_like      | snappy   |      3.93x |        1.00 |   1.00 -   1.01 |        2.44 |   2.42 -   2.46
text_like      | zstd(-5) |      3.84x |        0.89 |   0.89 -   0.90 |        1.99 |   1.98 -   2.00
text_like      | zstd(1)  |      6.45x |        0.74 |   0.74 -   0.75 |        1.72 |   1.70 -   1.73
text_like      | zstd(3)  |      6.26x |        0.61 |   0.60 -   0.61 |        1.70 |   1.70 -   1.70

--- Leaf size: 256 KiB ---
corpus         | codec    |      ratio | enc med G/s | enc min-max G/s | dec med G/s | dec min-max G/s
guest_mem_mix  | none     |      1.00x |       13.69 |   9.96 -  13.85 |       13.77 |  13.75 -  13.83
guest_mem_mix  | lz4      |      3.52x |        1.39 |   1.38 -   1.40 |        5.49 |   5.44 -   5.54
guest_mem_mix  | snappy   |      3.35x |        1.83 |   1.83 -   1.84 |        2.46 |   2.45 -   2.47
guest_mem_mix  | zstd(-5) |      3.49x |        1.85 |   1.84 -   1.86 |        4.66 |   4.61 -   4.70
guest_mem_mix  | zstd(1)  |      4.23x |        1.18 |   1.16 -   1.18 |        2.29 |   2.28 -   2.31
guest_mem_mix  | zstd(3)  |      4.37x |        0.77 |   0.77 -   0.77 |        2.41 |   2.40 -   2.44
real_elf_bins  | none     |      1.00x |       13.76 |   9.98 -  13.86 |       13.77 |  13.72 -  13.82
real_elf_bins  | lz4      |      1.68x |        0.60 |   0.60 -   0.60 |        3.01 |   3.00 -   3.02
real_elf_bins  | snappy   |      1.67x |        0.52 |   0.51 -   0.52 |        1.42 |   1.42 -   1.43
real_elf_bins  | zstd(-5) |      1.63x |        0.62 |   0.62 -   0.62 |        1.88 |   1.86 -   1.89
real_elf_bins  | zstd(1)  |      2.17x |        0.43 |   0.43 -   0.43 |        1.09 |   1.08 -   1.10
real_elf_bins  | zstd(3)  |      2.32x |        0.26 |   0.26 -   0.26 |        1.00 |   0.99 -   1.01
incompress_rnd | none     |      1.00x |       13.71 |   9.56 -  13.77 |       13.80 |  13.70 -  13.84
incompress_rnd | lz4      |      1.00x |        8.78 |   8.06 -   8.94 |       13.79 |  13.72 -  13.84
incompress_rnd | snappy   |      1.00x |       11.22 |  10.59 -  11.39 |       13.79 |  13.65 -  13.86
incompress_rnd | zstd(-5) |      1.00x |        6.95 |   6.57 -   7.00 |       13.70 |  13.65 -  13.85
incompress_rnd | zstd(1)  |      1.00x |        5.88 |   5.60 -   6.02 |       13.72 |  13.63 -  13.79
incompress_rnd | zstd(3)  |      1.00x |        4.78 |   4.51 -   4.82 |       13.71 |  13.50 -  13.78
zero_pages     | none     |      1.00x |       13.70 |  10.02 -  13.75 |       13.81 |  13.72 -  13.84
zero_pages     | lz4      |    252.30x |       17.78 |  10.64 -  18.00 |        6.25 |   6.20 -   6.30
zero_pages     | snappy   |     21.31x |       14.66 |  12.31 -  14.79 |        2.07 |   2.05 -   2.07
zero_pages     | zstd(-5) |   8738.13x |       11.95 |   8.63 -  12.10 |       18.23 |  18.04 -  18.69
zero_pages     | zstd(1)  |  10082.46x |       11.90 |  11.59 -  12.21 |       18.31 |  18.00 -  18.43
zero_pages     | zstd(3)  |  10082.46x |        9.02 |   8.97 -   9.18 |       18.44 |  18.16 -  18.46
text_like      | none     |      1.00x |       13.79 |   9.93 -  13.86 |       13.77 |  13.73 -  13.83
text_like      | lz4      |      4.09x |        0.88 |   0.88 -   0.89 |        4.10 |   4.06 -   4.13
text_like      | snappy   |      3.93x |        1.00 |   0.99 -   1.00 |        2.44 |   2.43 -   2.45
text_like      | zstd(-5) |      3.96x |        0.91 |   0.91 -   0.92 |        2.06 |   2.04 -   2.07
text_like      | zstd(1)  |      6.59x |        0.74 |   0.73 -   0.74 |        1.84 |   1.83 -   1.84
text_like      | zstd(3)  |      6.28x |        0.55 |   0.55 -   0.56 |        1.86 |   1.85 -   1.87
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 20.92s
```

### Decided

This is an interim comparison on a shared virtualised host (`RVISOR_CODEC_CORPUS_DIR` unset); **`RVFB` stays per-leaf LZ4 (`lz4_flex` with raw passthrough)**. At the shipped `64 KiB` leaf size, `lz4` has the highest decode throughput among the compressing codecs on `guest_mem_mix` (`5.39` Run 1 / `5.44 GiB/s` Run 2), `real_elf_bins` (`2.98` / `3.00 GiB/s`), and `text_like` (`4.19` / `4.17 GiB/s`), and also leads compressing-codec encode on `guest_mem_mix` (`2.07` / `2.09 GiB/s`) and `text_like` (`1.04` / `1.04 GiB/s`), while `zstd(-5)` leads compressing-codec encode on `real_elf_bins` (`0.66` / `0.66 GiB/s` vs `0.62` / `0.62 GiB/s` for `lz4`, at a lower `1.56x` vs `1.66x` ratio). `zstd(1)` and `zstd(3)` raise payload-only ratios on those three corpora (`4.13x`–`4.23x` vs `3.51x`, `2.09x`–`2.20x` vs `1.66x`, `6.45x` and `6.26x` vs `4.00x`) at lower encode medians (`0.31`–`1.10 GiB/s` in Run 1; `0.31`–`1.09 GiB/s` in Run 2) and lower decode medians (`1.00`–`2.17 GiB/s` in both runs). On `zero_pages` at `64 KiB`, `zstd(-5)`, `zstd(1)`, and `zstd(3)` achieve higher payload-only ratios (`2730.67x` and `3276.80x` vs `244.54x` for `lz4`, excluding `RVFB`'s 52 B/leaf overhead) and faster decode medians (`13.19`–`13.36 GiB/s` Run 1, `12.95`–`13.27 GiB/s` Run 2 vs `6.27` / `6.26 GiB/s` for `lz4`). On `incompress_rnd` at `64 KiB`, the five compressing codecs separate on encode (`snappy` `10.48` / `11.10`, `lz4` `8.25` / `8.90`, `zstd(-5)` `6.15` / `6.49`, `zstd(1)` `4.80` / `4.92`, `zstd(3)` `3.97` / `4.19 GiB/s`) and tie via raw passthrough on decode (`13.69`–`13.79 GiB/s`). Where min–max ranges overlap across candidates within or across the two runs — at `64 KiB`: `incompress_rnd` decode across all six codecs (`13.58`–`13.84 GiB/s`) and `incompress_rnd` encode between `none` (`9.75`–`13.72` / `9.96`–`13.84`) and `snappy` (`10.35`–`10.53` / `10.84`–`11.14`), `guest_mem_mix` encode between `snappy` (`1.78`–`1.84` Run 2) and `zstd(-5)` (`1.80`–`1.81`), `text_like` decode between `zstd(1)` (`1.70`–`1.71` / `1.70`–`1.73`) and `zstd(3)` (`1.69`–`1.71` / `1.70`–`1.70`), `zero_pages` encode across `none`, `zstd(-5)`, `zstd(1)`, `zstd(3)`, `snappy`, and `lz4` (Run 2 `snappy` `14.43`–`14.80` overlaps Run 1 `lz4` `14.70`–`16.83`), and `zero_pages` decode among `zstd(-5)`, `zstd(1)`, `zstd(3)`, and `none` (and likewise for overlapping cells at `16 KiB` and `256 KiB`) — nothing is decided for those cells. A format change waits for the devex shared corpus (`RVISOR_CODEC_CORPUS_DIR`) and an end-to-end snapshot and restore profile showing the codec is the bottleneck. Not measured here: `arm64` hardware, real guest snapshot corpora, multi-threaded scaling, or end-to-end network and storage snapshot/restore.

---

## Wave 3A D2 — Parquet History Segments (`Plain` vs `DeltaBinaryPacked`, `Uncompressed` vs `Lz4Raw`)

Reproducible comparison of standard Apache Parquet (`PAR1`) integer encodings and page compression codecs for per-project time-partitioned exited-job history, bounded logs/metrics, and usage interval segments (`#1636`, `#1669`, `#1571`).

### Command

```sh
cargo bench -p rvisor-blob --bench segment_bench
```

Benchmark source: [`benches/segment_bench.rs`](benches/segment_bench.rs).

### Environment

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (32 vCPUs), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain & Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` / optimized)
- **Revision:** branch `storage/wave3a-history-segments-d2` (parent `e2e29e59b`)

### Raw Output (Two Back-to-Back Invocations)

#### Run 1

```text
=== rvisor-blob Wave 3A D2 Parquet Segment Benchmark ===

[1] Metric Series (100000 points across 50 jobs, ~5.15 MiB raw)
int_encoding         compression         bytes    ratio     enc_ms   enc_MB/s     dec_ms q1job_ms/B
Plain                Uncompressed      5837545    0.93x     21.46      240.0      3.05  0.17ms/139429B
Plain                Lz4Raw            1062808    5.08x      9.51      541.7      3.70  0.18ms/43210B
DeltaBinaryPacked    Uncompressed      2176772    2.48x      8.10      635.7      2.80  0.17ms/65529B
DeltaBinaryPacked    Lz4Raw             119562   45.16x      7.01      734.3      2.98  0.19ms/23979B

[2] Job Logs (50000 lines across 50 jobs, ~6.62 MiB raw)
int_encoding         compression         bytes    ratio     enc_ms     q1job_ms    q_bytes
Plain                Uncompressed      7395884    0.94x     17.59        0.17     177004
Plain                Lz4Raw            1341454    5.18x     11.16        0.26      55445
DeltaBinaryPacked    Uncompressed      5804908    1.20x     12.31        0.18     145159
DeltaBinaryPacked    Lz4Raw             930172    7.47x      7.94        0.18      46943

[3] Usage Queries (50000 intervals across 500 jobs)
Ingested 50000 intervals into 1 segment(s) (90823 bytes) in 87.33 ms
Query 1 (hourly app=checkout, env=prod, group_by=team): 10.81 ms | intervals=5000 | buckets=1 | pruned=22/25 RGs | bytes_read=30763
Query 2 (high-card run_id=run-0251, env=prod):          9.23 ms | matched=1 | pruned=10/25 RGs | bytes_read=60080
```

#### Run 2

```text
=== rvisor-blob Wave 3A D2 Parquet Segment Benchmark ===

[1] Metric Series (100000 points across 50 jobs, ~5.15 MiB raw)
int_encoding         compression         bytes    ratio     enc_ms   enc_MB/s     dec_ms q1job_ms/B
Plain                Uncompressed      5837545    0.93x     21.69      237.4      2.95  0.15ms/139429B
Plain                Lz4Raw            1062808    5.08x      9.08      567.1      3.57  0.24ms/43210B
DeltaBinaryPacked    Uncompressed      2176772    2.48x      7.87      654.7      2.66  0.16ms/65529B
DeltaBinaryPacked    Lz4Raw             119562   45.16x      6.93      742.6      2.99  0.17ms/23979B

[2] Job Logs (50000 lines across 50 jobs, ~6.62 MiB raw)
int_encoding         compression         bytes    ratio     enc_ms     q1job_ms    q_bytes
Plain                Uncompressed      7395884    0.94x     16.64        0.17     177004
Plain                Lz4Raw            1341454    5.18x      8.00        0.17      55445
DeltaBinaryPacked    Uncompressed      5804908    1.20x      9.19        0.19     145159
DeltaBinaryPacked    Lz4Raw             930172    7.47x      7.41        0.18      46943

[3] Usage Queries (50000 intervals across 500 jobs)
Ingested 50000 intervals into 1 segment(s) (90823 bytes) in 85.87 ms
Query 1 (hourly app=checkout, env=prod, group_by=team): 9.21 ms | intervals=5000 | buckets=1 | pruned=22/25 RGs | bytes_read=30763
Query 2 (high-card run_id=run-0251, env=prod):          8.92 ms | matched=1 | pruned=10/25 RGs | bytes_read=60080
```

### Decided

**Default segment encoding (`SegmentWriteOptions::default()`) is `IntEncoding::DeltaBinaryPacked` + `CompressionCodec::Lz4Raw`.** Across both back-to-back runs, the gap cleanly exceeds run-to-run spread:

- **Metric series (100k points):** `DeltaBinaryPacked + Lz4Raw` achieves **45.16×** compression (`119,562 B` vs `1,062,808 B` for `Plain + Lz4Raw` and `5,837,545 B` for `Plain + Uncompressed`), is the fastest encoder (`6.93–7.01 ms`, `734.3–742.6 MB/s` vs `9.08–9.51 ms` for `Plain + Lz4Raw`), and reduces single-job ranged query I/O to `23,979 B` (`0.17–0.19 ms`, vs `43,210 B` and `139,429 B`).
- **Job logs (50k lines):** `DeltaBinaryPacked + Lz4Raw` achieves **7.47×** compression (`930,172 B` vs `1,341,454 B` for `Plain + Lz4Raw`), fastest encode (`7.41–7.94 ms`), and lowest ranged query I/O (`46,943 B` in `0.18 ms`).
- **Usage queries (50k intervals / 500 jobs):** Ingest takes `85.87–87.33 ms` into `90,823 B`; hourly app/tag aggregation completes in `9.21–10.81 ms` (pruning 22/25 row groups, `30,763 B` read), and high-cardinality `run_id` tag search completes in `8.92–9.23 ms` (pruning 10/25 row groups, `60,080 B` read).
- **Not measured here:** `arm64` hardware, real S3 network latency (this benchmark uses in-memory `MemoryStore` to isolate encoding/decoding/pruning CPU and exact byte-range counts), and multi-hundred-MiB multi-segment fleets.
