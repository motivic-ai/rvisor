# `rvisor-image` Storage Guest Workload Benchmarks (`native | runsc | rvisor`)

Reproducible three-column (`native | runsc | rvisor`) storage guest workload benchmarks comparing native Linux against gVisor's `runsc` (`--platform=systrap`), per `AGENTS.md` ("gVisor is the comparison point"). Runs the exact same static musl x86-64 ELF workload binary interleaved across columns in one invocation on the same host.

## Command

```sh
cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/storage_runsc_bench.rs`](tests/storage_runsc_bench.rs).

Once `rvisor-warden` wires guest rootfs, volume, and pager execution, populate the third column in the exact same invocation with zero code changes:

```sh
RVISOR_WARDEN_BIN=target/release/rvisor-warden \
  cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1
```

---

## Environment & Metadata

- **Measured commit:** `c5aaa2bbdc19f0d70b5f1333df78668f7b2ff9a1` (`storage-runsc-workloads`, merged with `origin/main` `485df73`)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`optimized`) profile
- **Guest workload binary:** Self-contained C workload compiled once per run with `musl-gcc` (`x86_64-linux-gnu-gcc (Ubuntu 13.3.0-6ubuntu2~24.04.1) 13.3.0`, `-O2 -static -Wall -Wextra -Werror`) producing a `66,640`-byte static x86-64 ELF
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), ~78 GiB RAM, shared host
- **OS / Kernel / Backing FS:** Ubuntu 24.04 under WSL2 (WSL 3.0.5), `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`, host `ext4` (`/dev/sdd`)
- **gVisor comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap --rootless --ignore-cgroups --network=none`
  - **Workload 1 (`rootfs`):** `--overlay2=none do -quiet -force-overlay=false` (gVisor `directfs`, `cache=fscache`, host `ext4` backing — see methodology note below on why `runsc do`'s default tmpfs overlay is disabled for `rootfs` writes/`fsync`)
  - **Workload 2 (`volume`):** `--overlay2=none do -quiet -force-overlay=false -volume=<vol_dir>` (gVisor shared-volume mount: `9p`, `cache=remote_revalidating,directfs`, no overlay)
  - **Workload 3 (`coldstart`):** `do -quiet` (standard rootless `runsc do`, matching `rvisor-bench runtime` and `e2e/run_e2e.py`)

---

## Summary Table (3 Interleaved Back-to-Back Runs)

All metrics report **median `[min .. max]`** across 3 interleaved back-to-back runs in one invocation (`native`, then `runsc` per run index). Each run gets a fresh writable scratch directory and fresh pre-allocated lock file.

| Workload / Metric | native Linux | `runsc` (`release-20261123.2`, `--platform=systrap`) | `runsc` / native | `rvisor` |
|---|---|---|---|---|
| **Workload 1 — Image rootfs (`RVIM`-materialized: 200 nested files + 4 MiB payload)** | | | | |
| `rootfs_seq_read_mibs` (4 MiB, 64 KiB chunks) | `20265.6 MiB/s` `[20053.0 .. 20511.3]` | `1929.0 MiB/s` `[1621.2 .. 3259.0]` | **10.51× slower** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `rootfs_seq_read_ms` (4 MiB total) | `0.197 ms` `[0.195 .. 0.200]` | `2.074 ms` `[1.227 .. 2.467]` | **10.50×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `rootfs_rand_read_us` (1,000 × 4 KiB `pread`) | `0.34 µs/op` `[0.34 .. 0.35]` | `4.23 µs/op` `[3.58 .. 4.29]` | **12.55×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `rootfs_walk_ms` (200 nested files `opendir`/`readdir`/`lstat`) | `0.475 ms` `[0.462 .. 0.494]` | `31.471 ms` `[22.876 .. 36.313]` | **66.28×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `rootfs_small_write_us` (200 × 4 KiB `open+write+close`) | `28.13 µs/file` `[28.04 .. 29.50]` | `241.74 µs/file` `[241.44 .. 323.75]` | **8.59×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `rootfs_small_fsync_us` (50 × 4 KiB `open+write+fsync+close`) | `1342.2 µs/file` `[1138.4 .. 5675.7]` | `1361.8 µs/file` `[1272.1 .. 1493.0]` | **1.01×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| **Workload 2 — Shared volume (`-volume=<dir>`, `cache=remote_revalidating,directfs`)** | | | | |
| `vol_lock_write_unlock_us` (200 × `fcntl(F_WRLCK)` + 4 KiB `pwrite` + `F_UNLCK`) | `1.81 µs/txn` `[1.70 .. 2.00]` | `12.93 µs/txn` `[8.76 .. 13.86]` | **7.13×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `vol_lock_write_fsync_us` (50 × `fcntl` + 4 KiB `pwrite` + `fdatasync` + `F_UNLCK`) | `436.9 µs/txn` `[417.5 .. 464.7]` | `552.0 µs/txn` `[517.5 .. 557.8]` | **1.26×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `vol_create_tree_ms` (500 × 1 KiB files across 20 dirs) | `20.93 ms` `[19.81 .. 21.12]` | `180.73 ms` `[173.54 .. 181.14]` | **8.64×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `vol_seq_rw_mibs` (4 MiB write + 4 MiB verified read = 8 MiB I/O) | `4887.6 MiB/s` `[4695.7 .. 5092.8]` | `1062.6 MiB/s` `[1046.8 .. 1181.5]` | **4.60× slower** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| **Workload 3 — Cold start from blobs (4 MiB payload via `LocalDirStore` + `ImageReader`, 10 iters/run)** | | | | |
| `coldstart_cold_wall_ms` (evicted cache: spawn + open + 4 MiB + XOR + exit) | `2.03 ms` `[1.91 .. 2.06]` | `36.50 ms` `[36.43 .. 36.99]` | **18.02×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `coldstart_cold_read_ms` (evicted cache: in-guest open + 4 MiB + XOR + close) | `1.660 ms` `[1.568 .. 1.696]` | `3.625 ms` `[3.469 .. 3.710]` | **2.18×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `coldstart_warm_wall_ms` (warm cache: spawn + open + 4 MiB + XOR + exit) | `0.50 ms` `[0.48 .. 0.50]` | `36.20 ms` `[35.00 .. 39.77]` | **72.70×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `coldstart_warm_read_ms` (warm cache: in-guest open + 4 MiB + XOR + close) | `0.185 ms` `[0.184 .. 0.188]` | `2.108 ms` `[1.992 .. 2.354]` | **11.36×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |

---

## Methodology & Truthful Reporting Notes

1. **Real `rvisor-blob` + `rvisor-image` (`RVIM`) fixture pipeline:** Both Workload 1's rootfs tree (`215` inodes: `200` nested files across `10` subdirectories + `4 MiB` structured/PRNG payload) and Workload 3's `4 MiB` blob payload are ingested into a fresh `rvisor_blob::LocalDirStore` via `rvisor_image::ingest_dir` (`10.16 ms`, `2` data blobs, `RVIM` image `839910edc4a95fed..`) and materialized back out via `rvisor_image::ImageReader` with full 64-bit XOR checksum verification on every read.
2. **Why Workload 1 disables `runsc do`'s default tmpfs overlay:** By default, `runsc do` enables `-force-overlay=true`, wrapping `/` in an in-memory tmpfs upper layer where `fsync()` completes in ~40 µs without flushing to host `ext4` (which would falsely appear ~30× faster than native Linux `ext4` `fsync()`). Passing `--overlay2=none` + `-force-overlay=false` routes both reads (`directfs`, `cache=fscache`) and writes/`fsync` to the exact same host `ext4` filesystem as native Linux.
3. **Cold vs. warm host page cache via `POSIX_FADV_DONTNEED` (no root `drop_caches`):** Before each cold iteration in Workload 3, the harness runs the C workload natively in `evict` mode (`posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED)`). On WSL2 Linux `6.18.58.1` (`ext4` on `/dev/sdd`), this reliably evicts the Linux VM's guest page cache and forces a virtual-disk read:
   - **Native Linux:** `coldstart_cold_read_ms` rises **8.97×** (`0.185 ms` warm -> `1.660 ms` cold, `+1.475 ms`), and end-to-end `coldstart_cold_wall_ms` rises **4.06×** (`0.50 ms` -> `2.03 ms`).
   - **`runsc`:** `coldstart_cold_read_ms` rises **1.72×** with zero overlap across runs (`2.108 ms [1.992 .. 2.354]` warm -> `3.625 ms [3.469 .. 3.710]` cold, `+1.517 ms`). Because `runsc` sandbox startup (~34 ms) dominates end-to-end wall time, `coldstart_cold_wall_ms` (`36.50 ms [36.43 .. 36.99]`) and `coldstart_warm_wall_ms` (`36.20 ms [35.00 .. 39.77]`) have overlapping spreads even though the in-guest read delta is cleanly separated.
   - Note that `POSIX_FADV_DONTNEED` evicts only the Linux kernel's page cache inside WSL2; it cannot flush the outer Windows host's VHDX cache or NVMe drive DRAM.
4. **Shared-host `fsync` tail jitter:** On `rootfs_small_fsync_us`, native run 3 observed a `5675.7 µs` host ext4/VHDX commit spike while runs 1–2 were `1138.4–1342.2 µs` (matching `runsc`'s `1272.1–1493.0 µs`). Because the spread on `rootfs_small_fsync_us` spans the ~20 µs median gap, host `fsync` latency dominates both columns on `rootfs_small_fsync_us`; in contrast, `vol_lock_write_fsync_us` shows a clean non-overlapping `+115 µs` `runsc` overhead (`417.5–464.7 µs` native vs `517.5–557.8 µs` `runsc`).

---

## Architectural Analysis: Where `runsc` Spends Cycles (and Where `rvisor` Storage Beats It)

Even with gVisor's modern `--directfs=true` fast path (avoiding cross-process lisafs/gofer RPCs on every file op), `runsc --platform=systrap` pays steep storage overhead on metadata-heavy and uncached-syscall paths:

1. **Metadata walks are ~66× slower (`31.47 ms` vs `0.475 ms` for 200 files):** Every `opendir`/`readdir`/`lstat` pays systrap syscall entry + Go sentry VFS lock/dentry allocation + host `openat`/`fstatat` traversal. `rvisor-image`'s immutable `RVIM` format (`ImageReader`) packs the entire image inode, sorted dirent, and string-pool tables into a single verified buffer: resolving/walking 200 entries requires **zero host syscalls** and runs purely in-memory via O(1) inode indexing and O(log N) binary search.
2. **Sequential & random rootfs reads are 10.5–12.6× slower (`1.93 GiB/s` vs `20.3 GiB/s`; `4.23 µs` vs `0.34 µs` per 4 KiB `pread`):** Every `read`/`pread` crosses systrap + sentry copy-out. `rvisor-worker-pager` maps immutable `RVIM` data blobs into shared memory (`mmap`, single VMA per 8 MiB blob from one open read-only fd) and serves faults over lock-free `rvisor-ring` descriptors, eliminating per-read copy-through on warm host blobs.
3. **Small-file creation & shared-volume metadata are 7–9× slower (`vol_lock_write_unlock_us`: `12.93 µs` vs `1.81 µs`; `vol_create_tree_ms`: `180.7 ms` vs `20.9 ms`; `rootfs_small_write_us`: `241.7 µs` vs `28.1 µs`):** Under gVisor's shared-volume mode (`cache=remote_revalidating`), every open/create/lock revalidates against the host mount. `rvisor-warden-volume`'s local lease caching (holding an exclusive volume lease when uncontended so `fcntl` locks, `pwrite`s, and small-file creates resolve locally until a conflicting lease recall arrives, flushing on `fsync`/lease release) directly targets this 7–9× tax.
4. **Cold-start wall time is 18× slower cold / 73× slower warm (`36.5 ms` vs `2.03 ms` / `0.50 ms`):** ~34 ms of `runsc`'s latency is Go sentry startup before the guest reads byte 0, matching `crates/rvisor-bench/BENCHMARKS.md`'s `34.4 ms` `noop` startup baseline. Keeping `rvisor-warden` + `rvisor-worker-pager` cold-boot under a few milliseconds plus direct shared-memory blob mapping attacks both the ~34 ms startup tax and the 2.2–11.4× in-guest read tax simultaneously.

---

## Verbatim Raw Output (Commit `c5aaa2bbdc19f0d70b5f1333df78668f7b2ff9a1`)

```text
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc` (66640 bytes)
RVIM fixture: image_id=839910edc4a95fed.. (215 inodes, 2 data blobs, payload=4194304 B, nested_files=200, ingest=10.16 ms, materialize=281.74 ms)
runsc: release-20261123.2 (platform=systrap)

--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs(seq=20053.0MiB/s/0.200ms, rand=0.34us, walk=0.494ms, sw=29.50us, fsync=1342.2us) | vol(lock=1.70us, lock_fsync=464.7us, tree=21.12ms, seq_rw=4887.6MiB/s) | coldstart(cold=2.03ms[read=1.660ms], warm=0.50ms[read=0.185ms])
  [runsc  run 1/3] rootfs(seq=1929.0MiB/s/2.074ms, rand=3.58us, walk=31.471ms, sw=241.44us, fsync=1493.0us) | vol(lock=8.76us, lock_fsync=552.0us, tree=180.73ms, seq_rw=1181.5MiB/s) | coldstart(cold=36.43ms[read=3.469ms], warm=35.00ms[read=2.354ms])
  [native run 2/3] rootfs(seq=20511.3MiB/s/0.195ms, rand=0.35us, walk=0.462ms, sw=28.13us, fsync=1138.4us) | vol(lock=1.81us, lock_fsync=417.5us, tree=20.93ms, seq_rw=4695.7MiB/s) | coldstart(cold=2.06ms[read=1.696ms], warm=0.50ms[read=0.188ms])
  [runsc  run 2/3] rootfs(seq=1621.2MiB/s/2.467ms, rand=4.23us, walk=22.876ms, sw=241.74us, fsync=1272.1us) | vol(lock=13.86us, lock_fsync=517.5us, tree=173.54ms, seq_rw=1062.6MiB/s) | coldstart(cold=36.99ms[read=3.710ms], warm=39.77ms[read=2.108ms])
  [native run 3/3] rootfs(seq=20265.6MiB/s/0.197ms, rand=0.34us, walk=0.475ms, sw=28.04us, fsync=5675.7us) | vol(lock=2.00us, lock_fsync=436.9us, tree=19.81ms, seq_rw=5092.8MiB/s) | coldstart(cold=1.91ms[read=1.568ms], warm=0.48ms[read=0.184ms])
  [runsc  run 3/3] rootfs(seq=3259.0MiB/s/1.227ms, rand=4.29us, walk=36.313ms, sw=323.75us, fsync=1361.8us) | vol(lock=12.93us, lock_fsync=557.8us, tree=181.14ms, seq_rw=1046.8MiB/s) | coldstart(cold=36.50ms[read=3.625ms], warm=36.20ms[read=1.992ms])

--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | runsc / native | rvisor |
|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 20265.6 MiB/s [20053.0 .. 20511.3] | 1929.0 MiB/s [1621.2 .. 3259.0] | 10.51x slower | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_seq_read_ms (4 MiB total) | 0.197 ms [0.195 .. 0.200] | 2.074 ms [1.227 .. 2.467] | 10.50x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.34 us/op [0.34 .. 0.35] | 4.23 us/op [3.58 .. 4.29] | 12.55x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_walk_ms (200 nested files lstat) | 0.475 ms [0.462 .. 0.494] | 31.471 ms [22.876 .. 36.313] | 66.28x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_small_write_us (200 x 4 KiB create+write) | 28.13 us/file [28.04 .. 29.50] | 241.74 us/file [241.44 .. 323.75] | 8.59x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 1342.2 us/file [1138.4 .. 5675.7] | 1361.8 us/file [1272.1 .. 1493.0] | 1.01x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 1.81 us/txn [1.70 .. 2.00] | 12.93 us/txn [8.76 .. 13.86] | 7.13x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 436.9 us/txn [417.5 .. 464.7] | 552.0 us/txn [517.5 .. 557.8] | 1.26x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 20.93 ms [19.81 .. 21.12] | 180.73 ms [173.54 .. 181.14] | 8.64x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 4887.6 MiB/s [4695.7 .. 5092.8] | 1062.6 MiB/s [1046.8 .. 1181.5] | 4.60x slower | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 2.03 ms [1.91 .. 2.06] | 36.50 ms [36.43 .. 36.99] | 18.02x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 1.660 ms [1.568 .. 1.696] | 3.625 ms [3.469 .. 3.710] | 2.18x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 0.50 ms [0.48 .. 0.50] | 36.20 ms [35.00 .. 39.77] | 72.70x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.185 ms [0.184 .. 0.188] | 2.108 ms [1.992 .. 2.354] | 11.36x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 4.93s
```

---

## Not Measured on This Host

- **`rvisor` column:** `rvisor-warden` guest rootfs, shared volume, and worker-pager runtime wiring is not yet landed; once ready, set `RVISOR_WARDEN_BIN=target/release/rvisor-warden` (and optional `RVISOR_WARDEN_EXTRA_ARGS`) to populate column 3 in the same invocation.
- **Bare-metal Linux & physical NVMe cold cache:** Measured inside WSL2 (`ext4` on virtual disk `/dev/sdd`); `POSIX_FADV_DONTNEED` evicts the Linux VM page cache, not the outer Windows host cache or NVMe device DRAM.
- **Remote WAN object-store cold start:** Workload 3 measures local materialized blob cold vs. warm host page cache; WAN S3 fetch latency is tracked separately in `rvisor-worker-pager` and `rvisor-blob`.
- **`runsc --directfs=false` (gofer/lisafs) & `--platform=kvm`:** Primary table uses gVisor's default `--directfs=true` and `--platform=systrap` (nested KVM in WSL2 yields unrealistic exit timings).
- **`arm64` Linux hardware:** Host is `x86_64`; native `arm64` storage timings require an `arm64` Linux machine.
