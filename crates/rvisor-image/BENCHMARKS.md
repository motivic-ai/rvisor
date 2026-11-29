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

- **Measured commit:** `101acd9` (`storage-image-overlay-executor`, after the PR #232 round-4 review fixes: the COPY/ADD key covers the named-source flag and hardlink groups, which adds one `getattr` per copied entry to plan resolution)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`optimized`) profile
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), ~78 GiB RAM, shared host
- **OS / Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Load:** the host was heavily shared; `uptime` right after the runs reported a load average of `88.98, 90.05, 76.21` on 32 threads (the previous record, at `152d7ae`, ran at about `12.5`). The two records are not comparable with each other.

## Summary Table (3 Invocations x 3 Trials)

Per-invocation medians, then `[min .. max]` over all 9 trials.

| Benchmark | Invocation medians | All trials `[min .. max]` | Key Counters |
|---|---|---|---|
| Overlay 4 KiB extent splice (100 MiB file + 200 files) | `0.374 / 0.622 / 0.397 ms` | `[0.365 .. 4.229]` | `4,096 B` written (`1` blob), `214` base extents reused |
| Overlay full 100 MiB rewrite baseline (same 4 KiB edit) | `468.081 / 291.715 / 454.362 ms` | `[277.173 .. 599.641]` | `104,857,600 B` written (`13` blobs), `25,600x` more bytes |
| Overlay metadata-only `chmod`+`chown` (100 files) | `1.171 / 0.457 / 0.370 ms` | `[0.351 .. 5.254]` | `0 B` written (`0` data blobs) |
| `ImageBuildExecutor` cold multi-stage (`FamilyArenaStore` + copy-out) | `108.816 / 41.031 / 35.487 ms` | `[28.320 .. 137.152]` | `family=17,842,823 B`, `copied_out=2 blobs / 1,049,375 B` (**17.0x less copied**) |
| `FamilyArenaStore` O(1) dead build family purge | `2.068 / 3.298 / 2.272 ms` | `[1.685 .. 13.979]` | `17,842,823 B` reclaimed, `0 B` metadata read |
| `ImageBuildExecutor` cold multi-stage (shared store, 9 steps) | `44.172 / 30.265 / 65.085 ms` | `[22.288 .. 69.828]` | `0` hits / `9` misses (`1` `RUN`) |
| `ImageBuildExecutor` warm 100% cache-hit rebuild (9 steps) | `1.004 / 1.045 / 0.904 ms` | `[0.866 .. 4.990]` | `9` hits / `0` misses (`0` `RUN`s) |
| `ImageBuildExecutor` partial invalidation (1 downstream file changed) | `1.258 / 1.239 / 3.581 ms` | `[0.934 .. 7.421]` | `5` hits / `4` misses (`0` `RUN`s) |
| Commit of 4,000 one-patch calls on one file | `27.300 / 43.309 / 22.884 ms` | `[16.570 .. 108.047]` | |
| Commit of 16,000 one-patch calls on one file | `85.418 / 67.459 / 81.711 ms` | `[63.509 .. 371.050]` | |
| Commit of 64,000 one-patch calls on one file | `432.827 / 272.254 / 709.217 ms` | `[272.154 .. 962.616]` | |

## What Was Decided

- **Extent-level splicing (`ImageOverlay::patch_file_extents`):** a 4 KiB edit inside a 100 MiB multi-extent file commits in `0.37 .. 0.62 ms` (invocation medians) writing exactly `4,096 B`, against `292 .. 468 ms` and `104,857,600 B` for a full-file rewrite in the same runs; metadata-only `chmod`+`chown` of 100 files writes `0 B`.
- **Per-build `FamilyArenaStore` isolation + live-closure copy-out:** keeps dead multi-stage builder outputs (`16 MiB` intermediate objects + intermediate `RVIM` step indexes) out of the global shared store, copying out only the surviving `1 MiB` binary + final `RVIM` index (`2` blobs, `1,049,375 B`) and purging `17.0 MiB` of dead step state in `2.1 .. 3.3 ms` (invocation medians) with `0 B` GC mark traversal. The `BuildIndex` it writes to the shared store lists only images resident there.
- **Step-level `BuildIndex` caching:** warm 100% hit rebuilds take `0.90 .. 1.05 ms` and single-file downstream changes `1.24 .. 3.58 ms` (invocation medians), against `30 .. 109 ms` cold in the same runs, with `0` `StepRunner` invocations.
- **Many patch calls on one file (`bench_many_patch_calls_scale_linearly`):** commit time per 4x more calls grows `1.6 .. 3.6x` (4k to 16k) and `4.0 .. 8.7x` (16k to 64k) across the invocation medians; under this load the spread is too wide to call the second step linear, and it stays below the `16x` per step that the quadratic replay removed in round 3 would give. The default suite checks this path by output (`r3_p1_many_patch_calls_commit_exactly_the_patched_bytes`), not by time.
- **Not decided here:** these runs do not compare against an earlier commit in the same session, and the load during them was about seven times that of the previous record.

## Verbatim Raw Output (Commit `101acd9`)

Test stdout of the three invocations; the `=== RUN n ===` and `exit n` lines come from the shell loop that ran them (stderr, which carries only cargo's build lines, was discarded).

```text
=== RUN 1 ===

running 2 tests
test bench_many_patch_calls_scale_linearly ... 4000 patch calls: commit 27.300 ms [24.950 .. 58.021]
16000 patch calls: commit 85.418 ms [80.810 .. 161.003]
64000 patch calls: commit 432.827 ms [378.736 .. 962.616]
ok
test bench_overlay_commit_and_build_executor ... === rvisor-image Overlay Commit & Build Executor Benchmark ===
host: linux/x86_64 (32 logical CPUs) | profile: release | trials: 3

--- Raw Per-Trial Measurements ---
  [trial 1/3] overlay(splice_4k=3.912ms, rewrite_100m=599.641ms, meta_100=1.171ms) | build(cold_fam=137.152ms, purge_o1=1.765ms, cold_shared=46.758ms, warm_hit=1.173ms, partial=1.258ms)
  [trial 2/3] overlay(splice_4k=0.374ms, rewrite_100m=468.081ms, meta_100=0.377ms) | build(cold_fam=54.586ms, purge_o1=2.068ms, cold_shared=44.172ms, warm_hit=0.879ms, partial=1.344ms)
  [trial 3/3] overlay(splice_4k=0.365ms, rewrite_100m=298.407ms, meta_100=3.081ms) | build(cold_fam=108.816ms, purge_o1=2.331ms, cold_shared=41.529ms, warm_hit=1.004ms, partial=1.062ms)

--- Summary Table (median [min .. max] across 3 trials) ---
| Benchmark | Median [min .. max] | Key Counters |
|---|---|---|
| Overlay 4 KiB extent splice (100 MiB file + 200 files) | 0.374 ms [0.365 .. 3.912] | 4096 B written (1 blob), 214 base extents reused |
| Overlay full 100 MiB rewrite baseline (same 4 KiB edit) | 468.081 ms [298.407 .. 599.641] | 104857600 B written (13 blobs); 1252.7x slower, 25600x more bytes |
| Overlay metadata-only chmod+chown (100 files) | 1.171 ms [0.377 .. 3.081] | 0 B written (0 data blobs) |
| BuildExecutor cold multi-stage (FamilyArenaStore + copy-out) | 108.816 ms [54.586 .. 137.152] | family=17842823 B, copied_out=2 blobs / 1049375 B |
| FamilyArenaStore O(1) dead build family purge | 2.068 ms [1.765 .. 2.331] | 17842823 B reclaimed, 0 B metadata read |
| BuildExecutor cold multi-stage (shared store, 9 steps) | 44.172 ms [41.529 .. 46.758] | 0 hits / 9 misses (1 RUN) |
| BuildExecutor warm 100% cache-hit rebuild (9 steps) | 1.004 ms [0.879 .. 1.173] | 9 hits / 0 misses (0 RUNs); 44.0x faster than cold |
| BuildExecutor partial invalidation (1 downstream file changed) | 1.258 ms [1.062 .. 1.344] | 5 hits / 4 misses (0 RUNs); 35.1x faster than cold |
ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 6.45s

exit 0
=== RUN 2 ===

running 2 tests
test bench_many_patch_calls_scale_linearly ... 4000 patch calls: commit 43.309 ms [22.941 .. 73.994]
16000 patch calls: commit 67.459 ms [65.369 .. 371.050]
64000 patch calls: commit 272.254 ms [272.154 .. 608.753]
ok
test bench_overlay_commit_and_build_executor ... === rvisor-image Overlay Commit & Build Executor Benchmark ===
host: linux/x86_64 (32 logical CPUs) | profile: release | trials: 3

--- Raw Per-Trial Measurements ---
  [trial 1/3] overlay(splice_4k=0.398ms, rewrite_100m=277.173ms, meta_100=0.423ms) | build(cold_fam=47.722ms, purge_o1=13.979ms, cold_shared=30.265ms, warm_hit=1.022ms, partial=0.934ms)
  [trial 2/3] overlay(splice_4k=0.622ms, rewrite_100m=291.715ms, meta_100=0.457ms) | build(cold_fam=29.643ms, purge_o1=2.588ms, cold_shared=25.475ms, warm_hit=1.045ms, partial=1.239ms)
  [trial 3/3] overlay(splice_4k=4.229ms, rewrite_100m=337.967ms, meta_100=5.254ms) | build(cold_fam=41.031ms, purge_o1=3.298ms, cold_shared=36.287ms, warm_hit=4.990ms, partial=7.132ms)

--- Summary Table (median [min .. max] across 3 trials) ---
| Benchmark | Median [min .. max] | Key Counters |
|---|---|---|
| Overlay 4 KiB extent splice (100 MiB file + 200 files) | 0.622 ms [0.398 .. 4.229] | 4096 B written (1 blob), 214 base extents reused |
| Overlay full 100 MiB rewrite baseline (same 4 KiB edit) | 291.715 ms [277.173 .. 337.967] | 104857600 B written (13 blobs); 469.0x slower, 25600x more bytes |
| Overlay metadata-only chmod+chown (100 files) | 0.457 ms [0.423 .. 5.254] | 0 B written (0 data blobs) |
| BuildExecutor cold multi-stage (FamilyArenaStore + copy-out) | 41.031 ms [29.643 .. 47.722] | family=17842823 B, copied_out=2 blobs / 1049375 B |
| FamilyArenaStore O(1) dead build family purge | 3.298 ms [2.588 .. 13.979] | 17842823 B reclaimed, 0 B metadata read |
| BuildExecutor cold multi-stage (shared store, 9 steps) | 30.265 ms [25.475 .. 36.287] | 0 hits / 9 misses (1 RUN) |
| BuildExecutor warm 100% cache-hit rebuild (9 steps) | 1.045 ms [1.022 .. 4.990] | 9 hits / 0 misses (0 RUNs); 29.0x faster than cold |
| BuildExecutor partial invalidation (1 downstream file changed) | 1.239 ms [0.934 .. 7.132] | 5 hits / 4 misses (0 RUNs); 24.4x faster than cold |
ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.15s

exit 0
=== RUN 3 ===

running 2 tests
test bench_many_patch_calls_scale_linearly ... 4000 patch calls: commit 22.884 ms [16.570 .. 108.047]
16000 patch calls: commit 81.711 ms [63.509 .. 185.835]
64000 patch calls: commit 709.217 ms [351.244 .. 860.468]
ok
test bench_overlay_commit_and_build_executor ... === rvisor-image Overlay Commit & Build Executor Benchmark ===
host: linux/x86_64 (32 logical CPUs) | profile: release | trials: 3

--- Raw Per-Trial Measurements ---
  [trial 1/3] overlay(splice_4k=0.383ms, rewrite_100m=454.362ms, meta_100=0.370ms) | build(cold_fam=79.324ms, purge_o1=2.272ms, cold_shared=69.828ms, warm_hit=0.866ms, partial=7.421ms)
  [trial 2/3] overlay(splice_4k=0.397ms, rewrite_100m=305.149ms, meta_100=0.351ms) | build(cold_fam=35.487ms, purge_o1=1.685ms, cold_shared=22.288ms, warm_hit=0.904ms, partial=1.262ms)
  [trial 3/3] overlay(splice_4k=0.489ms, rewrite_100m=568.691ms, meta_100=0.515ms) | build(cold_fam=28.320ms, purge_o1=6.453ms, cold_shared=65.085ms, warm_hit=2.829ms, partial=3.581ms)

--- Summary Table (median [min .. max] across 3 trials) ---
| Benchmark | Median [min .. max] | Key Counters |
|---|---|---|
| Overlay 4 KiB extent splice (100 MiB file + 200 files) | 0.397 ms [0.383 .. 0.489] | 4096 B written (1 blob), 214 base extents reused |
| Overlay full 100 MiB rewrite baseline (same 4 KiB edit) | 454.362 ms [305.149 .. 568.691] | 104857600 B written (13 blobs); 1144.9x slower, 25600x more bytes |
| Overlay metadata-only chmod+chown (100 files) | 0.370 ms [0.351 .. 0.515] | 0 B written (0 data blobs) |
| BuildExecutor cold multi-stage (FamilyArenaStore + copy-out) | 35.487 ms [28.320 .. 79.324] | family=17842823 B, copied_out=2 blobs / 1049375 B |
| FamilyArenaStore O(1) dead build family purge | 2.272 ms [1.685 .. 6.453] | 17842823 B reclaimed, 0 B metadata read |
| BuildExecutor cold multi-stage (shared store, 9 steps) | 65.085 ms [22.288 .. 69.828] | 0 hits / 9 misses (1 RUN) |
| BuildExecutor warm 100% cache-hit rebuild (9 steps) | 0.904 ms [0.866 .. 2.829] | 9 hits / 0 misses (0 RUNs); 72.0x faster than cold |
| BuildExecutor partial invalidation (1 downstream file changed) | 3.581 ms [1.262 .. 7.421] | 5 hits / 4 misses (0 RUNs); 18.2x faster than cold |
ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 7.38s

exit 0
```


## Not Measured in This Benchmark

- **Live warden `RUN` execution & remote S3/WAN object store latency:** `BenchBuildRunner` exercises the storage/overlay/cache-key/copy-out/purge paths deterministically in-process against `LocalDirStore` and `FamilyArenaStore`; end-to-end guest `RUN` execution latency (once `rvisor-worker` wires a live warden `StepRunner`) and remote S3 copy-out/purge latency are not measured here.
- **Bare-metal NVMe & `arm64` Linux hardware:** Measured on `x86_64` under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`).
