# `rvisor-image` Storage Guest Workload Benchmarks (`native | runsc | rvisor`)

Reproducible three-column (`native | runsc | rvisor`) storage guest workload benchmarks comparing native Linux against gVisor's `runsc` (`--platform=systrap`), per `AGENTS.md` ("gVisor is the comparison point"). Runs the exact same static musl x86-64 ELF workload binary interleaved across columns in one invocation on the same host.

## Command

```sh
cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/storage_runsc_bench.rs`](tests/storage_runsc_bench.rs).

The harness includes an `RVISOR_WARDEN_BIN` (plus optional `RVISOR_WARDEN_EXTRA_ARGS`) hook that currently invokes `<warden> [extra_args...] --run <workload_bin> -- <args...>`. Once `rvisor-warden` lands guest rootfs, shared-volume, and worker-pager mount CLI flags, wire those mount flags via `RVISOR_WARDEN_EXTRA_ARGS` (or extend `RunnerKind::RvisorWarden` for per-workload mount args) to populate the third column in the same invocation:

```sh
RVISOR_WARDEN_BIN=target/release/rvisor-warden \
  cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1
```

---

## Environment & Metadata

- **Measured commit:** `ec4ea03702d5f361b9afcfd9b1100cdf0e82177c` (`storage-runsc-workloads`, merged with `origin/main` `485df73`)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`optimized`) profile
- **Guest workload binary:** Self-contained C workload compiled once per run with `musl-gcc` (`x86_64-linux-gnu-gcc (Ubuntu 13.3.0-6ubuntu2~24.04.1) 13.3.0`, `-O2 -static -Wall -Wextra`) producing a `66,712`-byte static x86-64 ELF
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
| `rootfs_seq_read_mibs` (4 MiB, 64 KiB chunks) | `15739.9 MiB/s` `[15340.5 .. 16531.7]` | `2214.3 MiB/s` `[1169.4 .. 2642.4]` | **7.11× slower** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `rootfs_seq_read_ms` (4 MiB total) | `0.254 ms` `[0.242 .. 0.261]` | `1.806 ms` `[1.514 .. 3.421]` | **7.11×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `rootfs_rand_read_us` (1,000 × 4 KiB `pread`) | `0.37 µs/op` `[0.35 .. 0.37]` | `4.20 µs/op` `[3.51 .. 5.22]` | **11.49×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `rootfs_walk_ms` (200 nested files `opendir`/`readdir`/`lstat`) | `0.511 ms` `[0.498 .. 0.514]` | `35.236 ms` `[30.430 .. 44.653]` | **69.00×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `rootfs_small_write_us` (200 × 4 KiB `open+write+close`) | `28.75 µs/file` `[28.71 .. 29.83]` | `329.11 µs/file` `[310.84 .. 385.75]` | **11.45×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `rootfs_small_fsync_us` (50 × 4 KiB `open+write+fsync+close`) | `1200.2 µs/file` `[1129.6 .. 1237.4]` | `1356.9 µs/file` `[1330.9 .. 1439.9]` | **1.13×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| **Workload 2 — Shared volume (`-volume=<dir>`, `cache=remote_revalidating,directfs`)** | | | | |
| `vol_lock_write_unlock_us` (200 × `fcntl(F_WRLCK)` + 4 KiB `pwrite` + `F_UNLCK`) | `1.94 µs/txn` `[1.75 .. 2.03]` | `13.55 µs/txn` `[13.54 .. 14.38]` | **6.99×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `vol_lock_write_fsync_us` (50 × `fcntl` + 4 KiB `pwrite` + `fdatasync` + `F_UNLCK`) | `448.6 µs/txn` `[442.0 .. 487.5]` | `543.5 µs/txn` `[520.5 .. 574.4]` | **1.21×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `vol_create_tree_ms` (500 × 1 KiB files across 20 dirs) | `20.18 ms` `[19.91 .. 20.43]` | `203.51 ms` `[175.38 .. 205.53]` | **10.09×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `vol_seq_rw_mibs` (4 MiB write + 4 MiB verified read = 8 MiB I/O) | `2351.8 MiB/s` `[2238.3 .. 3519.5]` | `733.6 MiB/s` `[695.6 .. 745.4]` | **3.21× slower** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| **Workload 3 — Cold start from blobs (4 MiB payload via `LocalDirStore` + `ImageReader`, 10 iters/run)** | | | | |
| `coldstart_cold_wall_ms` (evicted cache: spawn + open + 4 MiB + XOR + exit) | `2.13 ms` `[2.04 .. 2.15]` | `38.84 ms` `[37.51 .. 38.91]` | **18.19×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `coldstart_cold_read_ms` (evicted cache: in-guest open + 4 MiB + XOR + close) | `1.771 ms` `[1.712 .. 1.780]` | `3.584 ms` `[3.357 .. 3.738]` | **2.02×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `coldstart_warm_wall_ms` (warm cache: spawn + open + 4 MiB + XOR + exit) | `0.49 ms` `[0.49 .. 0.50]` | `36.86 ms` `[36.39 .. 37.65]` | **74.58×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| `coldstart_warm_read_ms` (warm cache: in-guest open + 4 MiB + XOR + close) | `0.193 ms` `[0.192 .. 0.195]` | `2.310 ms` `[2.262 .. 2.566]` | **11.97×** | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |

---

## Methodology & Truthful Reporting Notes

1. **Real `rvisor-blob` + `rvisor-image` (`RVIM`) fixture pipeline:** Both Workload 1's rootfs tree (`215` inodes: `200` nested files across `10` subdirectories + `4 MiB` structured/PRNG payload) and Workload 3's `4 MiB` blob payload are ingested into a fresh `rvisor_blob::LocalDirStore` via `rvisor_image::ingest_dir` (`10.88 ms`, `2` data blobs, `RVIM` image `5905529a270108bd..`) and materialized back out via `rvisor_image::ImageReader`. Every run verifies exact sequential XOR checksum (streaming across arbitrary short `read()` boundaries), deterministic random-`pread` XOR checksum, walked file count, and walked byte count.
2. **Why Workload 1 disables `runsc do`'s default tmpfs overlay:** By default, `runsc do` enables `-force-overlay=true`, wrapping `/` in an in-memory tmpfs upper layer where `fsync()` completes in ~40 µs without flushing to host `ext4` (which would falsely appear ~30× faster than native Linux `ext4` `fsync()`). Passing `--overlay2=none` + `-force-overlay=false` routes both reads (`directfs`, `cache=fscache`) and writes/`fsync` to the exact same host `ext4` filesystem as native Linux.
3. **Cold vs. warm host page cache via `POSIX_FADV_DONTNEED` (no root `drop_caches`):** Before each cold iteration in Workload 3, the harness runs the C workload natively in `evict` mode (`posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED)`). On WSL2 Linux `6.18.58.1` (`ext4` on `/dev/sdd`), this reliably evicts the Linux VM's guest page cache and forces a virtual-disk read:
   - **Native Linux:** `coldstart_cold_read_ms` rises **9.18×** (`0.193 ms` warm -> `1.771 ms` cold, `+1.578 ms`), and end-to-end `coldstart_cold_wall_ms` rises **4.35×** (`0.49 ms` -> `2.13 ms`).
   - **`runsc`:** `coldstart_cold_read_ms` rises **1.55×** with zero overlap across runs (`2.310 ms [2.262 .. 2.566]` warm -> `3.584 ms [3.357 .. 3.738]` cold, `+1.274 ms`). Because `runsc` sandbox startup (~34–36 ms) dominates end-to-end wall time, `coldstart_cold_wall_ms` (`38.84 ms [37.51 .. 38.91]`) and `coldstart_warm_wall_ms` (`36.86 ms [36.39 .. 37.65]`) have a small range overlap (`37.51..37.65 ms`) even though the in-guest read delta is cleanly separated.
   - Note that `POSIX_FADV_DONTNEED` evicts only the Linux kernel's page cache inside WSL2; it cannot flush the outer Windows host's VHDX cache or NVMe drive DRAM.
4. **Host `fsync`/`fdatasync` overhead separation:** Both `rootfs_small_fsync_us` (`1200.2 µs [1129.6 .. 1237.4]` native vs `1356.9 µs [1330.9 .. 1439.9]` `runsc`, `+157 µs`) and `vol_lock_write_fsync_us` (`448.6 µs [442.0 .. 487.5]` native vs `543.5 µs [520.5 .. 574.4]` `runsc`, `+95 µs`) show non-overlapping spreads where host ext4/VHDX commit latency dominates both columns while `runsc` adds ~95–157 µs of sentry/directfs overhead per transaction.

---

## Architectural Analysis: Where `runsc` Spends Cycles (and Where `rvisor` Storage Beats It)

Even with gVisor's modern `--directfs=true` fast path (avoiding cross-process lisafs/gofer RPCs on every file op), `runsc --platform=systrap` pays steep storage overhead on metadata-heavy and uncached-syscall paths:

1. **Metadata walks are ~69× slower (`35.24 ms` vs `0.511 ms` for 200 files):** Every `opendir`/`readdir`/`lstat` pays systrap syscall entry + Go sentry VFS lock/dentry allocation + host `openat`/`fstatat` traversal. `rvisor-image`'s immutable `RVIM` format (`ImageReader`) packs the entire image inode, sorted dirent, and string-pool tables into a single verified buffer: resolving/walking 200 entries requires **zero host syscalls** and runs purely in-memory via O(1) inode indexing and O(log N) binary search.
2. **Sequential & random rootfs reads are 7.1–11.5× slower (`2.16 GiB/s` vs `15.37 GiB/s`; `4.20 µs` vs `0.37 µs` per 4 KiB `pread`):** Every `read`/`pread` crosses systrap + sentry copy-out. `rvisor-worker-pager` maps immutable `RVIM` data blobs into shared memory (`mmap`, single VMA per 8 MiB blob from one open read-only fd) and serves faults over lock-free `rvisor-ring` descriptors, eliminating per-read copy-through on warm host blobs.
3. **Small-file creation & shared-volume operations are 7–11.5× slower (`vol_lock_write_unlock_us`: `13.55 µs` vs `1.94 µs`; `vol_create_tree_ms`: `203.5 ms` vs `20.2 ms`; `rootfs_small_write_us`: `329.1 µs` vs `28.8 µs`):** Under gVisor's shared-volume mode (`cache=remote_revalidating`), `open`/`create`/`stat` revalidate against the host mount and `pwrite` writes through, while POSIX `fcntl` advisory locks are handled in-sentry (still paying systrap syscall overhead per lock/unlock). `rvisor-warden-volume`'s local lease caching (holding an exclusive volume lease when uncontended so `fcntl` locks, buffered writes, and small-file creates resolve locally in the warden until a conflicting lease recall arrives, flushing on `fsync`/lease release) directly targets this 7–11.5× tax.
4. **Cold-start wall time is 18× slower cold / 75× slower warm (`38.84 ms` vs `2.13 ms` / `36.86 ms` vs `0.49 ms`):** ~34–36 ms of `runsc`'s latency is Go sentry startup before the guest reads byte 0, matching `crates/rvisor-bench/BENCHMARKS.md`'s `34.4 ms` `noop` startup baseline. Keeping `rvisor-warden` + `rvisor-worker-pager` cold-boot under a few milliseconds plus direct shared-memory blob mapping attacks both the ~35 ms startup tax and the 2.0–12.0× in-guest read tax simultaneously.

---

## Verbatim Raw Output (Commit `ec4ea03702d5f361b9afcfd9b1100cdf0e82177c`)

```text
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66712 bytes)
RVIM fixture: image_id=5905529a270108bd.. (215 inodes, 2 data blobs, payload=4194304 B, nested_files=200, ingest=10.88 ms, materialize=264.35 ms)
runsc: release-20261123.2 (platform=systrap)

--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs(seq=15340.5MiB/s/0.261ms, rand=0.35us, walk=0.514ms, sw=28.71us, fsync=1129.6us) | vol(lock=2.03us, lock_fsync=442.0us, tree=19.91ms, seq_rw=3519.5MiB/s) | coldstart(cold=2.13ms[read=1.771ms], warm=0.50ms[read=0.193ms])
  [runsc  run 1/3] rootfs(seq=2642.4MiB/s/1.514ms, rand=3.51us, walk=30.430ms, sw=385.75us, fsync=1356.9us) | vol(lock=13.54us, lock_fsync=520.5us, tree=203.51ms, seq_rw=733.6MiB/s) | coldstart(cold=38.84ms[read=3.357ms], warm=37.65ms[read=2.566ms])
  [native run 2/3] rootfs(seq=16531.7MiB/s/0.242ms, rand=0.37us, walk=0.498ms, sw=29.83us, fsync=1200.2us) | vol(lock=1.75us, lock_fsync=448.6us, tree=20.43ms, seq_rw=2351.8MiB/s) | coldstart(cold=2.04ms[read=1.712ms], warm=0.49ms[read=0.192ms])
  [runsc  run 2/3] rootfs(seq=2214.3MiB/s/1.806ms, rand=5.22us, walk=35.236ms, sw=329.11us, fsync=1439.9us) | vol(lock=14.38us, lock_fsync=574.4us, tree=205.53ms, seq_rw=695.6MiB/s) | coldstart(cold=38.91ms[read=3.738ms], warm=36.86ms[read=2.262ms])
  [native run 3/3] rootfs(seq=15739.9MiB/s/0.254ms, rand=0.37us, walk=0.511ms, sw=28.75us, fsync=1237.4us) | vol(lock=1.94us, lock_fsync=487.5us, tree=20.18ms, seq_rw=2238.3MiB/s) | coldstart(cold=2.15ms[read=1.780ms], warm=0.49ms[read=0.195ms])
  [runsc  run 3/3] rootfs(seq=1169.4MiB/s/3.421ms, rand=4.20us, walk=44.653ms, sw=310.84us, fsync=1330.9us) | vol(lock=13.55us, lock_fsync=543.5us, tree=175.38ms, seq_rw=745.4MiB/s) | coldstart(cold=37.51ms[read=3.584ms], warm=36.39ms[read=2.310ms])

--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | runsc / native | rvisor |
|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 15739.9 MiB/s [15340.5 .. 16531.7] | 2214.3 MiB/s [1169.4 .. 2642.4] | 7.11x slower | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_seq_read_ms (4 MiB total) | 0.254 ms [0.242 .. 0.261] | 1.806 ms [1.514 .. 3.421] | 7.11x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.37 us/op [0.35 .. 0.37] | 4.20 us/op [3.51 .. 5.22] | 11.49x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_walk_ms (200 nested files lstat) | 0.511 ms [0.498 .. 0.514] | 35.236 ms [30.430 .. 44.653] | 69.00x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_small_write_us (200 x 4 KiB create+write) | 28.75 us/file [28.71 .. 29.83] | 329.11 us/file [310.84 .. 385.75] | 11.45x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 1200.2 us/file [1129.6 .. 1237.4] | 1356.9 us/file [1330.9 .. 1439.9] | 1.13x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 1.94 us/txn [1.75 .. 2.03] | 13.55 us/txn [13.54 .. 14.38] | 6.99x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 448.6 us/txn [442.0 .. 487.5] | 543.5 us/txn [520.5 .. 574.4] | 1.21x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 20.18 ms [19.91 .. 20.43] | 203.51 ms [175.38 .. 205.53] | 10.09x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 2351.8 MiB/s [2238.3 .. 3519.5] | 733.6 MiB/s [695.6 .. 745.4] | 3.21x slower | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 2.13 ms [2.04 .. 2.15] | 38.84 ms [37.51 .. 38.91] | 18.19x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 1.771 ms [1.712 .. 1.780] | 3.584 ms [3.357 .. 3.738] | 2.02x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 0.49 ms [0.49 .. 0.50] | 36.86 ms [36.39 .. 37.65] | 74.58x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.193 ms [0.192 .. 0.195] | 2.310 ms [2.262 .. 2.566] | 11.97x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 4.85s
```

---

## Not Measured on This Host

- **`rvisor` column:** `rvisor-warden` guest rootfs, shared volume, and worker-pager runtime wiring is not yet landed; once ready, set `RVISOR_WARDEN_BIN=target/release/rvisor-warden` (plus mount flags once supported by `rvisor-warden` CLI) to populate column 3 in the same invocation.
- **Bare-metal Linux & physical NVMe cold cache:** Measured inside WSL2 (`ext4` on virtual disk `/dev/sdd`); `POSIX_FADV_DONTNEED` evicts the Linux VM page cache, not the outer Windows host cache or NVMe device DRAM.
- **Remote WAN object-store cold start:** Workload 3 measures local materialized blob cold vs. warm host page cache; WAN S3 fetch latency is tracked separately in `rvisor-worker-pager` and `rvisor-blob`.
- **`runsc --directfs=false` (gofer/lisafs) & `--platform=kvm`:** Primary table uses gVisor's default `--directfs=true` and `--platform=systrap` (nested KVM in WSL2 yields unrealistic exit timings).
- **`arm64` Linux hardware:** Host is `x86_64`; native `arm64` storage timings require an `arm64` Linux machine.

---

# `rvisor-image` Overlay Commit (`ImageOverlay`) & Step-Cached `ImageBuildExecutor` Benchmarks

Crate-level storage micro-benchmark comparing:
1. **Zero-copy extent-level overlay splicing (`apply_overlay_to_image` + `ImageOverlay::patch_file_extents`)** vs **full-file rewrite (`ImageOverlay::write_file`)** vs **metadata-only copy-up (`chmod` + `chown`)** on a 100 MiB multi-extent file + 200 small files in `LocalDirStore` (`blob_cap = 8 MiB`).
2. **Multi-stage `ImageBuildExecutor`** cold builds (with `FamilyArenaStore` isolation + live-closure copy-out + O(1) prefix purge) vs warm 100% cache-hit rebuilds vs partial-invalidation rebuilds.

## Command

```sh
timeout 1800 cargo test --release -p rvisor-image --test overlay_executor_bench -- --ignored --nocapture --test-threads=1
```

Run three times back to back. Each invocation runs 3 trials and prints its own median `[min .. max]`.

Benchmark source: [`tests/overlay_executor_bench.rs`](tests/overlay_executor_bench.rs).

## Environment & Metadata

- **Measured commit:** `6fd99a8b00f319e3d552c574e8055ee97c56a25a` (`storage-image-overlay-executor`, after the PR #232 round-2 review fixes: `ImageOverlay` is an ordered op log replayed on commit)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`optimized`) profile
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), ~78 GiB RAM, shared host
- **OS / Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Load:** the host was shared with other builds; `uptime` right after the runs reported a load average of `15.69, 15.57, 17.73` on 32 threads. The previous recording (`a5ad534`) ran at a load average near 67, so the two are not comparable.

## Summary Table (3 Invocations x 3 Trials)

Per-invocation medians, then `[min .. max]` over all 9 trials.

| Benchmark | Invocation medians | All trials `[min .. max]` | Key Counters |
|---|---|---|---|
| Overlay 4 KiB extent splice (100 MiB file + 200 files) | `0.279 / 0.304 / 0.281 ms` | `[0.225 .. 0.633]` | `4,096 B` written (`1` blob), `214` base extents reused |
| Overlay full 100 MiB rewrite baseline (same 4 KiB edit) | `129.442 / 148.263 / 145.111 ms` | `[118.884 .. 211.388]` | `104,857,600 B` written (`13` blobs), `25,600x` more bytes |
| Overlay metadata-only `chmod`+`chown` (100 files) | `0.224 / 0.261 / 0.260 ms` | `[0.202 .. 0.526]` | `0 B` written (`0` data blobs) |
| `ImageBuildExecutor` cold multi-stage (`FamilyArenaStore` + copy-out) | `29.687 / 27.674 / 31.491 ms` | `[26.915 .. 33.924]` | `family=17,842,823 B`, `copied_out=2 blobs / 1,049,375 B` (**17.0x less copied**) |
| `FamilyArenaStore` O(1) dead build family purge | `1.357 / 1.546 / 1.503 ms` | `[1.090 .. 2.270]` | `17,842,823 B` reclaimed, `0 B` metadata read |
| `ImageBuildExecutor` cold multi-stage (shared store, 9 steps) | `31.140 / 25.977 / 29.655 ms` | `[24.946 .. 35.959]` | `0` hits / `9` misses (`1` `RUN`) |
| `ImageBuildExecutor` warm 100% cache-hit rebuild (9 steps) | `0.580 / 0.646 / 0.648 ms` | `[0.566 .. 1.234]` | `9` hits / `0` misses (`0` `RUN`s) |
| `ImageBuildExecutor` partial invalidation (1 downstream file changed) | `1.218 / 0.933 / 0.805 ms` | `[0.709 .. 1.657]` | `5` hits / `4` misses (`0` `RUN`s) |

## What Was Decided

- **Extent-level splicing (`ImageOverlay::patch_file_extents`):** a 4 KiB edit inside a 100 MiB multi-extent file commits in `0.28 .. 0.30 ms` (invocation medians) writing exactly `4,096 B`, against `129 .. 148 ms` and `104,857,600 B` for a full-file rewrite in the same runs; metadata-only `chmod`+`chown` of 100 files writes `0 B`.
- **Per-build `FamilyArenaStore` isolation + live-closure copy-out:** keeps dead multi-stage builder outputs (`16 MiB` intermediate objects + intermediate `RVIM` step indexes) out of the global shared store, copying out only the surviving `1 MiB` binary + final `RVIM` index (`2` blobs, `1,049,375 B`) and purging `17.0 MiB` of dead step state in `1.4 .. 1.5 ms` (invocation medians) with `0 B` GC mark traversal. The `BuildIndex` it writes to the shared store lists only images resident there.
- **Step-level `BuildIndex` caching:** warm 100% hit rebuilds take `0.58 .. 0.65 ms` and single-file downstream changes `0.81 .. 1.22 ms` (invocation medians), against `26 .. 31 ms` cold in the same runs, with `0` `StepRunner` invocations.
- **Not decided here:** these runs do not compare against an earlier commit in the same session, so they say nothing about whether the review fixes (including the op-log replay) changed any of these timings.

## Verbatim Raw Output (Commit `6fd99a8b00f319e3d552c574e8055ee97c56a25a`)

Test stdout of the three invocations; the `=== RUN n ===` and `exit n` lines come from the shell loop that ran them.

```text
=== RUN 1 ===

running 1 test
test bench_overlay_commit_and_build_executor ... === rvisor-image Overlay Commit & Build Executor Benchmark ===
host: linux/x86_64 (32 logical CPUs) | profile: release | trials: 3

--- Raw Per-Trial Measurements ---
  [trial 1/3] overlay(splice_4k=0.248ms, rewrite_100m=129.442ms, meta_100=0.273ms) | build(cold_fam=31.040ms, purge_o1=1.090ms, cold_shared=35.959ms, warm_hit=0.566ms, partial=0.709ms)
  [trial 2/3] overlay(splice_4k=0.279ms, rewrite_100m=118.884ms, meta_100=0.202ms) | build(cold_fam=29.020ms, purge_o1=1.357ms, cold_shared=26.413ms, warm_hit=0.580ms, partial=1.218ms)
  [trial 3/3] overlay(splice_4k=0.633ms, rewrite_100m=156.839ms, meta_100=0.224ms) | build(cold_fam=29.687ms, purge_o1=1.912ms, cold_shared=31.140ms, warm_hit=0.933ms, partial=1.657ms)

--- Summary Table (median [min .. max] across 3 trials) ---
| Benchmark | Median [min .. max] | Key Counters |
|---|---|---|
| Overlay 4 KiB extent splice (100 MiB file + 200 files) | 0.279 ms [0.248 .. 0.633] | 4096 B written (1 blob), 214 base extents reused |
| Overlay full 100 MiB rewrite baseline (same 4 KiB edit) | 129.442 ms [118.884 .. 156.839] | 104857600 B written (13 blobs); 463.9x slower, 25600x more bytes |
| Overlay metadata-only chmod+chown (100 files) | 0.224 ms [0.202 .. 0.273] | 0 B written (0 data blobs) |
| BuildExecutor cold multi-stage (FamilyArenaStore + copy-out) | 29.687 ms [29.020 .. 31.040] | family=17842823 B, copied_out=2 blobs / 1049375 B |
| FamilyArenaStore O(1) dead build family purge | 1.357 ms [1.090 .. 1.912] | 17842823 B reclaimed, 0 B metadata read |
| BuildExecutor cold multi-stage (shared store, 9 steps) | 31.140 ms [26.413 .. 35.959] | 0 hits / 9 misses (1 RUN) |
| BuildExecutor warm 100% cache-hit rebuild (9 steps) | 0.580 ms [0.566 .. 0.933] | 9 hits / 0 misses (0 RUNs); 53.6x faster than cold |
| BuildExecutor partial invalidation (1 downstream file changed) | 1.218 ms [0.709 .. 1.657] | 5 hits / 4 misses (0 RUNs); 25.6x faster than cold |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.53s

exit 0
=== RUN 2 ===

running 1 test
test bench_overlay_commit_and_build_executor ... === rvisor-image Overlay Commit & Build Executor Benchmark ===
host: linux/x86_64 (32 logical CPUs) | profile: release | trials: 3

--- Raw Per-Trial Measurements ---
  [trial 1/3] overlay(splice_4k=0.241ms, rewrite_100m=148.263ms, meta_100=0.261ms) | build(cold_fam=33.924ms, purge_o1=2.270ms, cold_shared=25.977ms, warm_hit=1.234ms, partial=1.029ms)
  [trial 2/3] overlay(splice_4k=0.304ms, rewrite_100m=156.441ms, meta_100=0.224ms) | build(cold_fam=26.915ms, purge_o1=1.338ms, cold_shared=24.946ms, warm_hit=0.616ms, partial=0.803ms)
  [trial 3/3] overlay(splice_4k=0.363ms, rewrite_100m=133.601ms, meta_100=0.526ms) | build(cold_fam=27.674ms, purge_o1=1.546ms, cold_shared=28.965ms, warm_hit=0.646ms, partial=0.933ms)

--- Summary Table (median [min .. max] across 3 trials) ---
| Benchmark | Median [min .. max] | Key Counters |
|---|---|---|
| Overlay 4 KiB extent splice (100 MiB file + 200 files) | 0.304 ms [0.241 .. 0.363] | 4096 B written (1 blob), 214 base extents reused |
| Overlay full 100 MiB rewrite baseline (same 4 KiB edit) | 148.263 ms [133.601 .. 156.441] | 104857600 B written (13 blobs); 488.1x slower, 25600x more bytes |
| Overlay metadata-only chmod+chown (100 files) | 0.261 ms [0.224 .. 0.526] | 0 B written (0 data blobs) |
| BuildExecutor cold multi-stage (FamilyArenaStore + copy-out) | 27.674 ms [26.915 .. 33.924] | family=17842823 B, copied_out=2 blobs / 1049375 B |
| FamilyArenaStore O(1) dead build family purge | 1.546 ms [1.338 .. 2.270] | 17842823 B reclaimed, 0 B metadata read |
| BuildExecutor cold multi-stage (shared store, 9 steps) | 25.977 ms [24.946 .. 28.965] | 0 hits / 9 misses (1 RUN) |
| BuildExecutor warm 100% cache-hit rebuild (9 steps) | 0.646 ms [0.616 .. 1.234] | 9 hits / 0 misses (0 RUNs); 40.2x faster than cold |
| BuildExecutor partial invalidation (1 downstream file changed) | 0.933 ms [0.803 .. 1.029] | 5 hits / 4 misses (0 RUNs); 27.8x faster than cold |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.49s

exit 0
=== RUN 3 ===

running 1 test
test bench_overlay_commit_and_build_executor ... === rvisor-image Overlay Commit & Build Executor Benchmark ===
host: linux/x86_64 (32 logical CPUs) | profile: release | trials: 3

--- Raw Per-Trial Measurements ---
  [trial 1/3] overlay(splice_4k=0.225ms, rewrite_100m=211.388ms, meta_100=0.287ms) | build(cold_fam=31.491ms, purge_o1=1.746ms, cold_shared=29.655ms, warm_hit=0.815ms, partial=0.971ms)
  [trial 2/3] overlay(splice_4k=0.281ms, rewrite_100m=125.579ms, meta_100=0.231ms) | build(cold_fam=28.847ms, purge_o1=1.503ms, cold_shared=26.376ms, warm_hit=0.591ms, partial=0.753ms)
  [trial 3/3] overlay(splice_4k=0.298ms, rewrite_100m=145.111ms, meta_100=0.260ms) | build(cold_fam=33.510ms, purge_o1=1.356ms, cold_shared=30.851ms, warm_hit=0.648ms, partial=0.805ms)

--- Summary Table (median [min .. max] across 3 trials) ---
| Benchmark | Median [min .. max] | Key Counters |
|---|---|---|
| Overlay 4 KiB extent splice (100 MiB file + 200 files) | 0.281 ms [0.225 .. 0.298] | 4096 B written (1 blob), 214 base extents reused |
| Overlay full 100 MiB rewrite baseline (same 4 KiB edit) | 145.111 ms [125.579 .. 211.388] | 104857600 B written (13 blobs); 516.2x slower, 25600x more bytes |
| Overlay metadata-only chmod+chown (100 files) | 0.260 ms [0.231 .. 0.287] | 0 B written (0 data blobs) |
| BuildExecutor cold multi-stage (FamilyArenaStore + copy-out) | 31.491 ms [28.847 .. 33.510] | family=17842823 B, copied_out=2 blobs / 1049375 B |
| FamilyArenaStore O(1) dead build family purge | 1.503 ms [1.356 .. 1.746] | 17842823 B reclaimed, 0 B metadata read |
| BuildExecutor cold multi-stage (shared store, 9 steps) | 29.655 ms [26.376 .. 30.851] | 0 hits / 9 misses (1 RUN) |
| BuildExecutor warm 100% cache-hit rebuild (9 steps) | 0.648 ms [0.591 .. 0.815] | 9 hits / 0 misses (0 RUNs); 45.7x faster than cold |
| BuildExecutor partial invalidation (1 downstream file changed) | 0.805 ms [0.753 .. 0.971] | 5 hits / 4 misses (0 RUNs); 36.9x faster than cold |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.61s

exit 0
```


## Not Measured in This Benchmark

- **Live warden `RUN` execution & remote S3/WAN object store latency:** `BenchBuildRunner` exercises the storage/overlay/cache-key/copy-out/purge paths deterministically in-process against `LocalDirStore` and `FamilyArenaStore`; end-to-end guest `RUN` execution latency (once `rvisor-worker` wires a live warden `StepRunner`) and remote S3 copy-out/purge latency are not measured here.
- **Bare-metal NVMe & `arm64` Linux hardware:** Measured on `x86_64` under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`).
